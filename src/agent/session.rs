use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::env::WorkspaceEnv;
use crate::process::sanitize_claude_subprocess_env;

use super::AgentSettings;
use super::args::{
    build_settings_json, build_stdin_message_with_uuid, build_steering_stdin_message,
    native_scheduling_disallow,
};
use super::binary::resolve_claude_path;
use super::environment::{apply_teammate_command_override, build_agent_command};
use super::process::{AgentEvent, TurnHandle};
use super::turn_arbiter::{LocalSend, TaskNotificationTrigger, TurnArbiter, TurnOrigin, TurnStart};
use super::types::{ControlResponsePayload, FileAttachment, StreamEvent, parse_stream_line};

const CLAUDE_CODE_EXIT_AFTER_STOP_DELAY: &str = "CLAUDE_CODE_EXIT_AFTER_STOP_DELAY";
const PERSISTENT_SESSION_IDLE_KEEPALIVE_MS: &str = "2147483647";
const PERSISTENT_SESSION_STDIN_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(1);

type PersistentStdin = Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>;
type SharedArbiter = Arc<std::sync::Mutex<TurnArbiter>>;

/// A turn the CLI started on its own (no pending local send), e.g. after a
/// background task completed. `handle` forwards that turn's events exactly
/// like the handle returned by a local send.
pub struct UnsolicitedTurn {
    pub handle: TurnHandle,
    /// Terminal top-level task notifications seen since the previous turn.
    pub trigger: Vec<TaskNotificationTrigger>,
    /// Resolves with the top-level user echo whose uuid Claudette did not
    /// write that opens the turn (a Remote Control message, relayed before or
    /// after its `init`), or `None` once the turn's first top-level output
    /// shows there is none. Resolved before the deciding event reaches
    /// `handle`. A dropped sender (process gone) means `None`.
    pub anchor_echo: oneshot::Receiver<Option<StreamEvent>>,
}

/// Outcome of [`PersistentSession::send_turn_or_fold`].
pub enum TurnDispatch {
    /// The prompt starts its own turn; consume it through the handle.
    Started(TurnHandle),
    /// The prompt was written while a CLI-started turn runs: the CLI folds it
    /// into that turn, whose consumer (the unsolicited-turn listener) already
    /// owns the stream. No handle is returned.
    Folded,
}

/// A persistent Claude CLI process that stays alive across turns.
///
/// Instead of spawning a new `claude --print` per turn (which kills MCP server
/// subprocesses), this keeps a single process alive and sends turns via stdin
/// using `--input-format stream-json`. MCP servers and their state (e.g.
/// playwright browser) persist for the session lifetime.
pub struct PersistentSession {
    pid: u32,
    stdin: PersistentStdin,
    event_tx: tokio::sync::broadcast::Sender<AgentEvent>,
    /// Redacted `claude …` argv captured at process spawn. Replayed into
    /// `event_tx` from inside [`send_turn`] (after the first subscribe)
    /// because `broadcast::Sender::send` silently drops messages when
    /// the receiver count is zero — emitting at start time would lose
    /// the banner before any subscriber attaches.
    invocation_line: String,
    /// Set to true on first replay so subsequent turns don't re-emit.
    /// The DB and UI both gate on first-emit-wins, but skipping the
    /// re-broadcast avoids wasted work on every turn.
    invocation_emitted: AtomicBool,
    keep_alive_task: tokio::task::JoinHandle<()>,
    /// Classifies each turn as local or CLI-started, in stream order.
    arbiter: SharedArbiter,
    /// Receiver of CLI-started turns, handed out once by
    /// [`Self::take_unsolicited_turns`].
    unsolicited_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<UnsolicitedTurn>>>,
    /// Set once the receiver has been taken. Until then no unsolicited
    /// forwarder is created (it would block on a channel nobody reads).
    unsolicited_listener_attached: Arc<AtomicBool>,
    /// Weak handle on the router's sender, to tell whether the listener still
    /// holds the receiver. Weak so the channel still closes when the stdout
    /// reader ends (which is how the listener learns the process is gone).
    unsolicited_tx: mpsc::WeakUnboundedSender<UnsolicitedTurn>,
}

impl PersistentSession {
    /// Start a new persistent session process.
    ///
    /// The process is spawned with `--input-format stream-json` and no prompt
    /// argument. Turns are sent via [`send_turn`] which writes `SDKUserMessage`
    /// lines to stdin.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        level = "debug",
        target = "claudette::agent",
        skip_all,
        fields(
            working_dir = %working_dir.display(),
            session_id = %session_id,
            is_resume,
            allowed_tools_count = allowed_tools.len(),
            has_custom_instructions = custom_instructions.is_some(),
        ),
    )]
    pub async fn start(
        working_dir: &Path,
        session_id: &str,
        is_resume: bool,
        allowed_tools: &[String],
        custom_instructions: Option<&str>,
        settings: &AgentSettings,
        ws_env: Option<&WorkspaceEnv>,
        resolved_env: Option<&crate::env_provider::ResolvedEnv>,
    ) -> Result<Self, String> {
        let args = build_persistent_args(
            session_id,
            is_resume,
            allowed_tools,
            custom_instructions,
            settings,
        );

        // Pre-check the working directory exists so a deleted worktree does
        // not surface as a misleading MISSING_CLI sentinel — see
        // [`crate::missing_cli`] module docs.
        crate::missing_cli::precheck_cwd(working_dir)?;

        let claude_path = resolve_claude_path().await;
        let built_command =
            build_agent_command(claude_path.as_os_str(), &args, working_dir, resolved_env).await;
        let invocation_program = built_command.invocation_program.clone();
        let invocation_args = built_command.invocation_args.clone();
        let mut cmd = built_command.command;
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        sanitize_claude_subprocess_env(&mut cmd);

        // build_agent_command applies the merged env-provider map for direct
        // spawns, or wraps Nix workspaces in `nix develop --command` so the
        // persistent agent gets the clean devshell instead of direnv/profile
        // output.
        settings.backend_runtime.apply_to_command(&mut cmd);

        cmd.env_remove("CLAUDE_CODE_DISABLE_1M_CONTEXT");
        if settings.disable_1m_context {
            cmd.env("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1");
        }
        if let Some(ref bridge) = settings.hook_bridge {
            cmd.env(
                crate::agent_mcp::server::ENV_SOCKET_ADDR,
                &bridge.socket_addr,
            );
            cmd.env(crate::agent_mcp::server::ENV_TOKEN, &bridge.token);
        }

        apply_teammate_command_override(&mut cmd, settings.team_agent_session_tabs_enabled);

        if let Some(env) = ws_env {
            env.apply(&mut cmd);
        }

        // Claude Code's headless SDK path can otherwise let the process exit
        // after a Remote Control-origin turn leaves stdin idle. Claudette owns
        // process lifetime for PersistentSession, so keep the child alive.
        apply_persistent_session_idle_keepalive(&mut cmd);

        let mut child = cmd.spawn().map_err(|e| {
            crate::missing_cli::map_spawn_err(&e, "claude", || {
                format!("Failed to spawn persistent session at {claude_path:?}: {e}")
            })
        })?;

        let pid = child
            .id()
            .ok_or_else(|| "Process exited immediately".to_string())?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to capture stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to capture stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Failed to capture stderr".to_string())?;

        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let keep_alive_task = start_persistent_session_stdin_keep_alive(stdin.clone());

        let (event_tx, _) = tokio::sync::broadcast::channel::<AgentEvent>(2048);

        // Capture the redacted invocation here (argv is only built once for
        // a persistent session) and replay it on the first `send_turn` —
        // see the field doc on `invocation_line` for why we don't emit now.
        let invocation_line =
            super::args::format_redacted_invocation(&invocation_program, &invocation_args);

        let arbiter: SharedArbiter = Arc::new(std::sync::Mutex::new(TurnArbiter::new()));
        let (unsolicited_tx, unsolicited_rx) = mpsc::unbounded_channel();
        let unsolicited_tx_weak = unsolicited_tx.downgrade();
        let unsolicited_listener_attached = Arc::new(AtomicBool::new(false));
        let router = Arc::new(StdoutRouter {
            pid,
            tx: event_tx.clone(),
            arbiter: arbiter.clone(),
            unsolicited_tx,
            listener_attached: unsolicited_listener_attached.clone(),
            pending_anchor: std::sync::Mutex::new(None),
        });

        // Background stdout reader — runs for the session lifetime.
        let stdout_router = router.clone();
        tokio::spawn(async move {
            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                stdout_router.publish_line(&line);
            }
        });

        // Background stderr reader. Auth and transport failures can be
        // stderr-only, so forward lines through the same broadcast channel the
        // per-turn receiver already consumes.
        let stderr_pid = pid;
        let tx_stderr = event_tx.clone();
        let stderr_task = tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    tracing::warn!(
                        target: "claudette::agent",
                        subsystem = "persistent",
                        pid = stderr_pid,
                        line = %line,
                        "claude stderr"
                    );
                    let _ = tx_stderr.send(AgentEvent::Stderr(line));
                }
            }
        });

        // Process exit watcher — broadcasts ProcessExited when the child dies.
        // Owns the child handle; the process stays alive until it exits naturally
        // (stdin closed) or is killed via stop_agent(pid).
        tokio::spawn(async move {
            let status = child.wait().await.ok().and_then(|s| s.code());
            let _ = stderr_task.await;
            router.publish(AgentEvent::ProcessExited(status), true);
        });

        Ok(Self {
            pid,
            stdin,
            event_tx,
            invocation_line,
            invocation_emitted: AtomicBool::new(false),
            keep_alive_task,
            arbiter,
            unsolicited_rx: std::sync::Mutex::new(Some(unsolicited_rx)),
            unsolicited_listener_attached,
            unsolicited_tx: unsolicited_tx_weak,
        })
    }

    /// Send a turn's prompt and return a handle for receiving that turn's events.
    ///
    /// The returned `TurnHandle` receives events until a `Result` event (turn
    /// complete) or `ProcessExited` (session died).
    /// Send a new turn to the persistent process via stdin.
    ///
    /// # Single-turn invariant
    ///
    /// Only one turn may be in flight at a time. The CLI serializes turns
    /// internally via `--input-format stream-json`, and the Tauri command
    /// layer checks `agent_status == Running` before allowing a new send.
    /// The returned `TurnHandle` forwards events until the first `Result`
    /// event, which marks the turn as complete.
    pub async fn send_turn(
        &self,
        prompt: &str,
        attachments: &[FileAttachment],
    ) -> Result<TurnHandle, String> {
        self.send_turn_with_uuid(prompt, attachments, &uuid::Uuid::new_v4().to_string())
            .await
    }

    /// Send a turn with a caller-provided user-message UUID.
    ///
    /// Claudette uses this when Remote Control is enabled so its raw monitor
    /// can ignore `--replay-user-messages` echoes for local stdin turns.
    pub async fn send_turn_with_uuid(
        &self,
        prompt: &str,
        attachments: &[FileAttachment],
        user_message_uuid: &str,
    ) -> Result<TurnHandle, String> {
        match self
            .dispatch_turn(prompt, attachments, user_message_uuid, false)
            .await?
        {
            TurnDispatch::Started(handle) => Ok(handle),
            TurnDispatch::Folded => {
                unreachable!("dispatch_turn never folds without allow_fold")
            }
        }
    }

    /// Like [`Self::send_turn_with_uuid`], but when the CLI is running a turn
    /// it started on its own and a listener consumes those turns (see
    /// [`Self::take_unsolicited_turns`]), the prompt is folded into that turn
    /// and [`TurnDispatch::Folded`] is returned instead of a new handle.
    pub async fn send_turn_or_fold(
        &self,
        prompt: &str,
        attachments: &[FileAttachment],
        user_message_uuid: &str,
    ) -> Result<TurnDispatch, String> {
        self.dispatch_turn(prompt, attachments, user_message_uuid, true)
            .await
    }

    async fn dispatch_turn(
        &self,
        prompt: &str,
        attachments: &[FileAttachment],
        user_message_uuid: &str,
        allow_fold: bool,
    ) -> Result<TurnDispatch, String> {
        // Subscribe BEFORE registering with the arbiter and writing to stdin:
        // once registered, the reader may classify and broadcast this turn's
        // `init` at any moment, and broadcast doesn't replay.
        let broadcast_rx = self.event_tx.subscribe();

        // Replay the captured invocation now that we have a receiver. Gated
        // by the AtomicBool so we only do the round-trip once per session;
        // both the DB write helper and the UI's `applyCommandLineEvent` are
        // first-emit-wins anyway, so a missed gate would be cosmetic, not
        // correctness — but skipping is cheap.
        if !self.invocation_emitted.swap(true, Ordering::Relaxed) {
            let event = AgentEvent::Stream(StreamEvent::system_command_line(
                self.invocation_line.clone(),
            ));
            let _ = self.event_tx.send(event);
        }

        // The arbiter folds only into a turn it handed to the listener; also
        // require that listener to still be there to consume it.
        let allow_fold = allow_fold && self.unsolicited_listener_open();
        let outcome = lock_arbiter(&self.arbiter).register_local(user_message_uuid, allow_fold);
        if let Err(e) = self
            .write_user_message(build_stdin_message_with_uuid(
                prompt,
                attachments,
                user_message_uuid,
            ))
            .await
        {
            if outcome == LocalSend::Started {
                lock_arbiter(&self.arbiter).unregister_local(user_message_uuid);
            }
            return Err(e);
        }
        Ok(match outcome {
            LocalSend::Folded => TurnDispatch::Folded,
            LocalSend::Started => TurnDispatch::Started(TurnHandle {
                event_rx: spawn_turn_forwarder(broadcast_rx),
                pid: self.pid,
            }),
        })
    }

    /// Take the receiver of turns the CLI starts on its own. Returns `Some`
    /// once per process; unsolicited turns are only materialized after it has
    /// been taken.
    pub fn take_unsolicited_turns(&self) -> Option<mpsc::UnboundedReceiver<UnsolicitedTurn>> {
        let rx = self
            .unsolicited_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        self.unsolicited_listener_attached
            .store(true, Ordering::Release);
        Some(rx)
    }

    fn unsolicited_listener_open(&self) -> bool {
        self.unsolicited_listener_attached.load(Ordering::Acquire)
            && self
                .unsolicited_tx
                .upgrade()
                .is_some_and(|tx| !tx.is_closed())
    }

    /// Origin of the turn the CLI is running right now, as seen in stream
    /// order (ahead of any consumer). `None` while idle.
    pub fn current_turn_origin(&self) -> Option<TurnOrigin> {
        lock_arbiter(&self.arbiter).in_turn()
    }

    /// Number of turns the CLI has started on its own since it spawned.
    pub fn unsolicited_turns_started(&self) -> u64 {
        lock_arbiter(&self.arbiter).unsolicited_turns_started()
    }

    /// Send a user message to the currently active turn without creating a
    /// new per-turn receiver. This is used for mid-turn steering, where the
    /// existing active `TurnHandle` must continue to own stream attribution.
    ///
    /// `user_message_uuid` is the uuid the CLI echoes back: callers remember
    /// it as local so a steer that lands after the turn's `result` (and opens
    /// a CLI-started turn) is not mistaken for a remote-origin message.
    pub async fn steer_user_message(
        &self,
        prompt: &str,
        attachments: &[FileAttachment],
        user_message_uuid: &str,
    ) -> Result<(), String> {
        self.write_user_message(build_steering_stdin_message(
            prompt,
            attachments,
            user_message_uuid,
        ))
        .await
    }

    async fn write_user_message(&self, message: String) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;

        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(message.as_bytes())
            .await
            .map_err(|e| format!("Failed to write to persistent session: {e}"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| format!("Failed to write newline: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("Failed to flush stdin: {e}"))?;
        Ok(())
    }

    /// Subscribe to the persistent process's raw stream-json events without
    /// sending a new turn. Used by session-level infrastructure that must
    /// observe SDK events emitted while no user turn receiver is active.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<AgentEvent> {
        self.event_tx.subscribe()
    }

    /// Write a `control_response` line to the CLI's stdin, answering a
    /// prior `control_request: can_use_tool`. The inner `response` value is
    /// either a permission-allow (`{ behavior: "allow", updatedInput }`) or
    /// a permission-deny (`{ behavior: "deny", message }`); see
    /// `PermissionPromptToolResultSchema` in the upstream CLI.
    pub async fn send_control_response(
        &self,
        request_id: &str,
        response: serde_json::Value,
    ) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        let message = serde_json::json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": response,
            },
        })
        .to_string();
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(message.as_bytes())
            .await
            .map_err(|e| format!("Failed to write control_response: {e}"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| format!("Failed to write control_response newline: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("Failed to flush control_response: {e}"))?;
        Ok(())
    }

    /// Ask the persistent Claude CLI process to stop an agent-owned
    /// background task. The CLI accepts this as an SDK `control_request` on
    /// the same stream-json stdin used for user turns and permission responses.
    pub async fn send_task_stop(&self, task_id: &str) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        let request_id = format!("claudette-stop-task-{}", uuid::Uuid::new_v4());
        let message = build_task_stop_message(&request_id, task_id);
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(message.as_bytes())
            .await
            .map_err(|e| format!("Failed to write stop_task control_request: {e}"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| format!("Failed to write stop_task control_request newline: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("Failed to flush stop_task control_request: {e}"))?;
        Ok(())
    }

    /// Enable or disable Claude Code Remote Control for this persistent
    /// stream-json session. The Claude CLI owns the actual bridge; Claudette
    /// only sends the control request and waits for the matching response.
    pub async fn set_remote_control(
        &self,
        enabled: bool,
    ) -> Result<ControlResponsePayload, String> {
        use tokio::io::AsyncWriteExt;

        let request_id = format!("claudette-remote-control-{}", uuid::Uuid::new_v4());
        let mut broadcast_rx = self.event_tx.subscribe();
        let message = build_remote_control_message(&request_id, enabled);

        {
            let mut stdin = self.stdin.lock().await;
            stdin
                .write_all(message.as_bytes())
                .await
                .map_err(|e| format!("Failed to write remote_control control_request: {e}"))?;
            stdin.write_all(b"\n").await.map_err(|e| {
                format!("Failed to write remote_control control_request newline: {e}")
            })?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("Failed to flush remote_control control_request: {e}"))?;
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now())
            else {
                return Err("Timed out waiting for Claude Remote Control response".to_string());
            };
            let event = match tokio::time::timeout(remaining, broadcast_rx.recv()).await {
                Ok(Ok(event)) => event,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    return Err("Claude process closed before Remote Control responded".to_string());
                }
                Err(_) => {
                    return Err("Timed out waiting for Claude Remote Control response".to_string());
                }
            };

            match event {
                AgentEvent::Stream(StreamEvent::ControlResponse { response })
                    if response.request_id == request_id =>
                {
                    if response.subtype == "success" {
                        return Ok(response);
                    }
                    return Err(control_response_error_message(&response));
                }
                AgentEvent::ProcessExited(_) => {
                    return Err("Claude process exited before Remote Control responded".to_string());
                }
                _ => {}
            }
        }
    }

    /// Get the process ID.
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for PersistentSession {
    fn drop(&mut self) {
        self.keep_alive_task.abort();
    }
}

fn lock_arbiter(arbiter: &std::sync::Mutex<TurnArbiter>) -> std::sync::MutexGuard<'_, TurnArbiter> {
    arbiter
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Feeds the persistent process's output to the turn arbiter and the
/// broadcast channel, in stream order.
struct StdoutRouter {
    pid: u32,
    tx: tokio::sync::broadcast::Sender<AgentEvent>,
    arbiter: SharedArbiter,
    unsolicited_tx: mpsc::UnboundedSender<UnsolicitedTurn>,
    listener_attached: Arc<AtomicBool>,
    /// Anchor sender of the last unsolicited turn handed to the listener,
    /// until the arbiter decides that turn's anchor.
    pending_anchor: std::sync::Mutex<Option<oneshot::Sender<Option<StreamEvent>>>>,
}

impl StdoutRouter {
    fn publish_line(&self, line: &str) {
        match parse_stream_line(line) {
            Ok(event) => {
                let probed = matches!(
                    &event,
                    StreamEvent::System { subtype, .. } if subtype == "init"
                ) || matches!(
                    &event,
                    StreamEvent::Result { .. }
                        | StreamEvent::User { .. }
                        | StreamEvent::Assistant { .. }
                        | StreamEvent::Stream { .. }
                );
                let top_level = !probed || !line_has_parent_tool_use_id(line);
                self.publish(AgentEvent::Stream(event), top_level);
            }
            Err(e) => {
                // Stamp the persistent CLI's PID so concurrent sessions in a
                // multi-instance dev run can be demuxed in the log file.
                tracing::warn!(
                    target: "claudette::agent",
                    subsystem = "persistent",
                    pid = self.pid,
                    error = %e,
                    line = %line,
                    "stream-json parse failed"
                );
            }
        }
    }

    /// Classify `event`, then broadcast it. A CLI-started turn gets its
    /// receiver subscribed *before* its `init` is broadcast, so the consumer
    /// sees the whole turn.
    fn publish(&self, event: AgentEvent, top_level: bool) {
        {
            // One lock for classifying and handing over: a send registered in
            // between would see an unhanded unsolicited turn and attach a
            // second consumer to it.
            let mut arbiter = lock_arbiter(&self.arbiter);
            let start = arbiter.observe(&event, top_level);
            let mut pending_anchor = self
                .pending_anchor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(TurnStart::Unsolicited { trigger }) = start {
                // A sender left from an earlier turn is stale: drop it.
                *pending_anchor = None;
                if self.listener_attached.load(Ordering::Acquire)
                    && !self.unsolicited_tx.is_closed()
                {
                    let handle = TurnHandle {
                        event_rx: spawn_turn_forwarder(self.tx.subscribe()),
                        pid: self.pid,
                    };
                    let (anchor_tx, anchor_echo) = oneshot::channel();
                    if self
                        .unsolicited_tx
                        .send(UnsolicitedTurn {
                            handle,
                            trigger,
                            anchor_echo,
                        })
                        .is_ok()
                    {
                        arbiter.mark_unsolicited_handed();
                        *pending_anchor = Some(anchor_tx);
                    }
                }
            }
            if let Some(decision) = arbiter.take_anchor_decision()
                && let Some(anchor_tx) = pending_anchor.take()
            {
                let _ = anchor_tx.send(decision);
            }
        }
        let _ = self.tx.send(event);
    }
}

/// True when a raw stream-json line carries a non-null `parent_tool_use_id`,
/// i.e. it was emitted by a subagent. `StreamEvent` does not parse the field.
fn line_has_parent_tool_use_id(line: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct ParentProbe {
        #[serde(default)]
        parent_tool_use_id: Option<serde_json::Value>,
    }
    serde_json::from_str::<ParentProbe>(line)
        .ok()
        .and_then(|probe| probe.parent_tool_use_id)
        .is_some()
}

/// Forward one turn's events from the session broadcast into a per-turn
/// channel, until the turn's `result` or the process exit.
///
/// Safety net: if broadcast lag dropped events, the turn's `result` may be
/// among them; the next `init` then closes the forwarder so it does not
/// swallow the following turn.
fn spawn_turn_forwarder(
    mut broadcast_rx: tokio::sync::broadcast::Receiver<AgentEvent>,
) -> mpsc::Receiver<AgentEvent> {
    let (mpsc_tx, mpsc_rx) = mpsc::channel::<AgentEvent>(128);
    tokio::spawn(async move {
        let mut seen_init = false;
        let mut lagged = false;
        loop {
            match broadcast_rx.recv().await {
                Ok(event) => {
                    if matches!(&event, AgentEvent::Stream(StreamEvent::System { subtype, .. }) if subtype == "init")
                    {
                        if seen_init && lagged {
                            tracing::warn!(
                                target: "claudette::agent",
                                subsystem = "persistent",
                                "per-turn receiver lagged past its result — closing at the next init"
                            );
                            break;
                        }
                        seen_init = true;
                    }
                    let is_turn_end =
                        matches!(&event, AgentEvent::Stream(StreamEvent::Result { .. }));
                    let is_process_exit = matches!(&event, AgentEvent::ProcessExited(_));
                    // Forward to per-turn channel.
                    if mpsc_tx.send(event).await.is_err() {
                        break;
                    }
                    if is_turn_end || is_process_exit {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    // Lag here means events were produced faster than the
                    // per-turn receiver consumed them and the broadcast
                    // buffer dropped some — directly observable as missing
                    // tool calls or a frozen streaming UI for the affected
                    // session. Logging at WARN with the count makes this
                    // diagnosable from the log file alone.
                    lagged = true;
                    tracing::warn!(
                        target: "claudette::agent",
                        subsystem = "persistent",
                        dropped_events = n,
                        "broadcast lag — per-turn receiver missed events"
                    );
                }
            }
        }
    });
    mpsc_rx
}

fn build_task_stop_message(request_id: &str, task_id: &str) -> String {
    serde_json::json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {
            "subtype": "stop_task",
            "task_id": task_id,
        },
    })
    .to_string()
}

fn build_remote_control_message(request_id: &str, enabled: bool) -> String {
    serde_json::json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {
            "subtype": "remote_control",
            "enabled": enabled,
        },
    })
    .to_string()
}

fn build_keep_alive_message() -> String {
    serde_json::json!({
        "type": "keep_alive",
    })
    .to_string()
}

fn control_response_error_message(response: &ControlResponsePayload) -> String {
    response
        .error
        .as_deref()
        .or(response.message.as_deref())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("Claude Remote Control failed: {}", response.subtype))
}

fn apply_persistent_session_idle_keepalive(cmd: &mut Command) {
    cmd.env(
        CLAUDE_CODE_EXIT_AFTER_STOP_DELAY,
        PERSISTENT_SESSION_IDLE_KEEPALIVE_MS,
    );
}

fn start_persistent_session_stdin_keep_alive(
    stdin: PersistentStdin,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(PERSISTENT_SESSION_STDIN_KEEP_ALIVE_INTERVAL).await;
            if write_keep_alive_to_stdin(&stdin).await.is_err() {
                break;
            }
        }
    })
}

async fn write_keep_alive_to_stdin(stdin: &PersistentStdin) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let message = build_keep_alive_message();
    let mut stdin = stdin.lock().await;
    stdin.write_all(message.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}

/// Build CLI arguments for a persistent session (no prompt, with `--input-format stream-json`).
///
/// When `is_resume` is true, uses `--resume` to restore conversation history
/// from a prior session. Otherwise uses `--session-id` for a fresh session.
fn build_persistent_args(
    session_id: &str,
    is_resume: bool,
    allowed_tools: &[String],
    custom_instructions: Option<&str>,
    settings: &AgentSettings,
) -> Vec<String> {
    let mut args = vec![
        "--print".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        // Claude Remote Control's bridge runner uses this flag so inbound
        // remote prompts are echoed back on stdout with their UUID. Claudette's
        // monitor relies on that replay to persist remote-origin user turns
        // into the local chat instead of letting the browser side fork ahead.
        "--replay-user-messages".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        // See build_claude_args for rationale.
        "--permission-prompt-tool".to_string(),
        "stdio".to_string(),
    ];

    let bypass_permissions = crate::permissions::is_bypass_tools(allowed_tools);

    if is_resume {
        args.push("--resume".to_string());
    } else {
        args.push("--session-id".to_string());
    }
    args.push(session_id.to_string());

    // The Claude CLI accepts --model during --resume startup and applies it
    // before loading the transcript. Keep passing the UI-selected model so
    // restored Claudette sessions do not silently fall back to Claude Code's
    // saved/default model, especially for custom backend model IDs.
    if let Some(ref model) = settings.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }

    // Chrome is session-level — only applied on the first turn (matches
    // `build_claude_args` and the `AgentSettings::chrome_enabled` doc).
    if !is_resume && settings.chrome_enabled {
        args.push("--chrome".to_string());
    }

    if let Some(ref mcp_json) = settings.mcp_config {
        args.push("--mcp-config".to_string());
        args.push(mcp_json.clone());
    }
    if let Some(disallow) = native_scheduling_disallow(settings.mcp_config.as_deref()) {
        // `=` form: the flag is variadic, so a separate value token would
        // also swallow any positional that follows it (the prompt).
        args.push(format!("--disallowedTools={disallow}"));
    }

    if settings.plan_mode {
        args.push("--permission-mode".to_string());
        args.push("plan".to_string());
    } else if bypass_permissions {
        args.push("--permission-mode".to_string());
        args.push("bypassPermissions".to_string());
    }

    if let Some(settings_json) = build_settings_json(settings) {
        args.push("--settings".to_string());
        args.push(settings_json);
    }

    // Effort level — "auto" and unknown values are skipped (let the CLI use
    // its default). Mirrors the filter in `build_claude_args` so persistent
    // sessions and one-shot turns behave identically.
    if let Some(ref effort) = settings.effort
        && matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max")
    {
        args.push("--effort".to_string());
        args.push(effort.clone());
    }

    if !bypass_permissions && !allowed_tools.is_empty() {
        args.push("--allowedTools".to_string());
        args.push(allowed_tools.join(","));
    }

    // System prompt is session-level — only set on fresh sessions, not resumes.
    if !is_resume
        && let Some(instructions) = custom_instructions
        && !instructions.trim().is_empty()
    {
        args.push("--append-system-prompt".to_string());
        args.push(instructions.to_string());
    }

    // Append user-toggled extra flags (Settings → Claude flags).
    // Mirrors the loop in `build_claude_args` so persistent sessions and
    // one-shot turns deliver the same argv shape.
    for (name, value) in &settings.extra_claude_flags {
        args.push(name.clone());
        if let Some(v) = value {
            args.push(v.clone());
        }
    }

    // No prompt argument — prompts come via stdin as SDKUserMessage.

    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_args_hide_native_scheduling_only_with_claudette_server() {
        let with_server = AgentSettings {
            mcp_config: Some(
                r#"{"mcpServers":{"claudette":{"type":"stdio","command":"x"}}}"#.to_string(),
            ),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &with_server);
        assert!(
            args.contains(
                &"--disallowedTools=ScheduleWakeup,CronCreate,CronList,CronDelete".to_string()
            ),
            "native scheduling tools hidden: {args:?}"
        );

        let without = AgentSettings {
            mcp_config: Some(r#"{"mcpServers":{"s":{"type":"stdio","command":"x"}}}"#.to_string()),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &without);
        assert!(!args.iter().any(|a| a.starts_with("--disallowedTools")));
    }

    #[test]
    fn test_build_persistent_args_includes_input_format() {
        let settings = AgentSettings::default();
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        assert!(args.contains(&"--input-format".to_string()));
        assert!(args.contains(&"stream-json".to_string()));
        assert!(args.contains(&"--session-id".to_string()));
        assert!(!args.contains(&"--resume".to_string()));
    }

    #[test]
    fn test_build_persistent_args_replays_user_messages() {
        let settings = AgentSettings::default();
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        assert!(args.contains(&"--replay-user-messages".to_string()));
    }

    #[test]
    fn test_build_persistent_args_resume_mode() {
        let settings = AgentSettings::default();
        let args = build_persistent_args("old-session-id", true, &[], None, &settings);
        assert!(args.contains(&"--resume".to_string()));
        assert!(args.contains(&"old-session-id".to_string()));
        assert!(!args.contains(&"--session-id".to_string()));
    }

    #[test]
    fn test_build_persistent_args_includes_mcp_config() {
        let settings = AgentSettings {
            mcp_config: Some(r#"{"mcpServers":{"s":{"type":"stdio","command":"x"}}}"#.to_string()),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        let idx = args.iter().position(|a| a == "--mcp-config").unwrap();
        assert!(args[idx + 1].contains("mcpServers"));
    }

    #[test]
    fn test_build_persistent_args_includes_model() {
        let settings = AgentSettings {
            model: Some("opus".to_string()),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        let idx = args
            .iter()
            .position(|a| a == "--model")
            .expect("--model should be present");
        assert_eq!(args[idx + 1], "opus");
    }

    #[test]
    fn test_build_persistent_args_preserves_model_on_resume() {
        let settings = AgentSettings {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", true, &[], None, &settings);
        assert!(args.contains(&"--resume".to_string()));
        let idx = args
            .iter()
            .position(|a| a == "--model")
            .expect("--model should be present");
        assert_eq!(args[idx + 1], "gpt-5.4");
    }

    #[test]
    fn test_build_persistent_args_extra_claude_flags() {
        let settings = AgentSettings {
            extra_claude_flags: vec![
                ("--debug".to_string(), None),
                ("--add-dir".to_string(), Some("/tmp/foo".to_string())),
            ],
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &settings);

        let debug_idx = args
            .iter()
            .position(|a| a == "--debug")
            .expect("--debug should be in args");
        let add_idx = args
            .iter()
            .position(|a| a == "--add-dir")
            .expect("--add-dir should be in args");
        // Value-taking flag has its value adjacent.
        assert_eq!(args[add_idx + 1], "/tmp/foo");
        // Boolean flag has nothing or another flag adjacent (NOT a value).
        let next = args.get(debug_idx + 1).map(String::as_str).unwrap_or("");
        assert!(
            next.is_empty() || next.starts_with("--"),
            "boolean --debug should not have a value adjacent, got: {next:?}",
        );
    }

    #[test]
    fn test_build_persistent_args_no_prompt_argument() {
        let settings = AgentSettings::default();
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        // The last arg should be either a flag or flag value, not a bare prompt.
        // Verify --print is present but no trailing prompt string.
        assert!(args.contains(&"--print".to_string()));
        assert!(args.contains(&"--output-format".to_string()));
        // Verify no bare text that could be mistaken for a prompt (not a flag).
        let non_flag_args: Vec<&String> = args
            .iter()
            .enumerate()
            .filter(|(i, a)| !a.starts_with("--") && *i > 0 && !args[i - 1].starts_with("--"))
            .map(|(_, a)| a)
            .collect();
        assert!(
            non_flag_args.is_empty(),
            "Found unexpected non-flag args: {non_flag_args:?}"
        );
    }

    #[test]
    fn persistent_session_idle_keepalive_uses_valid_node_timeout() {
        let delay: u64 = PERSISTENT_SESSION_IDLE_KEEPALIVE_MS.parse().unwrap();
        assert_eq!(
            CLAUDE_CODE_EXIT_AFTER_STOP_DELAY,
            "CLAUDE_CODE_EXIT_AFTER_STOP_DELAY"
        );
        assert_eq!(delay, i32::MAX as u64);
        assert_eq!(
            PERSISTENT_SESSION_STDIN_KEEP_ALIVE_INTERVAL,
            Duration::from_secs(1)
        );
    }

    #[test]
    fn persistent_session_idle_keepalive_is_applied_to_command_env() {
        let mut cmd = crate::process::command("claude");
        apply_persistent_session_idle_keepalive(&mut cmd);

        let actual = cmd
            .as_std()
            .get_envs()
            .find_map(|(key, value)| {
                (key == std::ffi::OsStr::new(CLAUDE_CODE_EXIT_AFTER_STOP_DELAY))
                    .then_some(value)
                    .flatten()
            })
            .and_then(std::ffi::OsStr::to_str);

        assert_eq!(actual, Some(PERSISTENT_SESSION_IDLE_KEEPALIVE_MS));
    }

    #[test]
    fn test_build_persistent_args_includes_custom_instructions() {
        let settings = AgentSettings::default();
        let args = build_persistent_args("sess-1", false, &[], Some("be concise"), &settings);
        let idx = args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .unwrap();
        assert_eq!(args[idx + 1], "be concise");
    }

    #[test]
    fn test_build_persistent_args_includes_allowed_tools() {
        let settings = AgentSettings::default();
        let tools = vec!["Read".to_string(), "Bash".to_string()];
        let args = build_persistent_args("sess-1", false, &tools, None, &settings);
        let idx = args.iter().position(|a| a == "--allowedTools").unwrap();
        assert_eq!(args[idx + 1], "Read,Bash");
    }

    #[test]
    fn test_build_persistent_args_bypass_permissions() {
        let settings = AgentSettings::default();
        let tools = vec!["*".to_string()];
        let args = build_persistent_args("sess-1", false, &tools, None, &settings);
        assert!(args.contains(&"bypassPermissions".to_string()));
        // Should NOT have --allowedTools when bypassing.
        assert!(!args.iter().any(|a| a == "--allowedTools"));
    }

    #[test]
    fn test_build_persistent_args_empty_allowed_tools() {
        let settings = AgentSettings::default();
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        // Empty allowed tools should not produce any --allowedTools flags.
        assert!(!args.iter().any(|a| a == "--allowedTools"));
        // And should not produce bypassPermissions either.
        assert!(!args.contains(&"bypassPermissions".to_string()));
    }

    #[test]
    fn test_build_persistent_args_mcp_with_allowed_tools() {
        // Verify MCP config and allowed tools don't interfere with each other.
        let settings = AgentSettings {
            mcp_config: Some(r#"{"mcpServers":{"s":{"type":"stdio","command":"x"}}}"#.to_string()),
            ..Default::default()
        };
        let tools = vec!["Bash".to_string(), "Read".to_string()];
        let args = build_persistent_args("sess-1", false, &tools, None, &settings);

        // Both should be present.
        let mcp_idx = args.iter().position(|a| a == "--mcp-config").unwrap();
        assert!(args[mcp_idx + 1].contains("mcpServers"));

        let idx = args.iter().position(|a| a == "--allowedTools").unwrap();
        assert_eq!(args[idx + 1], "Bash,Read");
    }

    #[test]
    fn test_build_persistent_args_all_flags_combined() {
        // Kitchen-sink test: all settings at once.
        let settings = AgentSettings {
            model: Some("claude-opus-4-20250514".to_string()),
            fast_mode: true,
            thinking_enabled: true,
            plan_mode: true,
            effort: Some("high".to_string()),
            chrome_enabled: true,
            mcp_config: Some(r#"{"mcpServers":{}}"#.to_string()),
            disable_1m_context: false,
            hook_bridge: None,
            ..Default::default()
        };
        let args = build_persistent_args(
            "sess-1",
            false,
            &["Bash".to_string()],
            Some("Be concise"),
            &settings,
        );

        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"claude-opus-4-20250514".to_string()));
        assert!(args.contains(&"--chrome".to_string()));
        assert!(args.contains(&"--mcp-config".to_string()));
        assert!(args.contains(&"--effort".to_string()));
        assert!(args.contains(&"high".to_string()));
        assert!(args.contains(&"--append-system-prompt".to_string()));
        assert!(args.contains(&"Be concise".to_string()));
        // plan_mode takes precedence over allowedTools.
        assert!(args.contains(&"plan".to_string()));
        // --settings should contain fastMode and alwaysThinkingEnabled.
        let settings_idx = args.iter().position(|a| a == "--settings").unwrap();
        let settings_json: serde_json::Value =
            serde_json::from_str(&args[settings_idx + 1]).unwrap();
        assert_eq!(settings_json["fastMode"], true);
        assert_eq!(settings_json["alwaysThinkingEnabled"], true);
    }

    #[test]
    fn test_build_persistent_args_chrome_skipped_on_resume() {
        // Chrome is session-level (per `AgentSettings::chrome_enabled` docs)
        // and must not be re-applied on resume — same as `build_claude_args`.
        let settings = AgentSettings {
            chrome_enabled: true,
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", true, &[], None, &settings);
        assert!(!args.contains(&"--chrome".to_string()));
    }

    #[test]
    fn test_build_persistent_args_chrome_set_on_first_turn() {
        let settings = AgentSettings {
            chrome_enabled: true,
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        assert!(args.contains(&"--chrome".to_string()));
    }

    #[test]
    fn test_build_persistent_args_effort_auto_omitted() {
        // "auto" means let the CLI use its default — don't pass --effort.
        // Mirrors the behavior of `build_claude_args` so persistent sessions
        // and one-shot turns stay in sync.
        let settings = AgentSettings {
            effort: Some("auto".to_string()),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        assert!(!args.contains(&"--effort".to_string()));
    }

    #[test]
    fn test_build_persistent_args_effort_unknown_omitted() {
        // Unknown values are skipped — same as `build_claude_args`.
        let settings = AgentSettings {
            effort: Some("bogus".to_string()),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        assert!(!args.contains(&"--effort".to_string()));
    }

    #[test]
    fn test_build_persistent_args_effort_xhigh_passed() {
        let settings = AgentSettings {
            effort: Some("xhigh".to_string()),
            ..Default::default()
        };
        let args = build_persistent_args("sess-1", false, &[], None, &settings);
        let idx = args.iter().position(|a| a == "--effort").unwrap();
        assert_eq!(args[idx + 1], "xhigh");
    }

    #[test]
    fn test_build_persistent_args_empty_custom_instructions_ignored() {
        // Whitespace-only instructions should be treated as absent.
        let settings = AgentSettings::default();
        let args = build_persistent_args("sess-1", false, &[], Some("   "), &settings);
        assert!(!args.iter().any(|a| a == "--append-system-prompt"));
    }

    #[test]
    fn build_persistent_args_includes_stdio_permission_prompt() {
        let args = build_persistent_args(
            "sid",
            false,
            &["Read".to_string()],
            None,
            &AgentSettings::default(),
        );
        let idx = args
            .iter()
            .position(|a| a == "--permission-prompt-tool")
            .expect("--permission-prompt-tool missing in persistent args");
        assert_eq!(args.get(idx + 1).map(String::as_str), Some("stdio"));
    }

    #[test]
    fn build_task_stop_message_writes_out_of_band_control_shape() {
        let raw = build_task_stop_message("req_123", "task_123");
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["type"], "control_request");
        assert_eq!(parsed["request_id"], "req_123");
        assert_eq!(parsed["request"]["subtype"], "stop_task");
        assert_eq!(parsed["request"]["task_id"], "task_123");
    }

    #[test]
    fn build_remote_control_message_writes_expected_control_shape() {
        let raw = build_remote_control_message("req_remote", true);
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["type"], "control_request");
        assert_eq!(parsed["request_id"], "req_remote");
        assert_eq!(parsed["request"]["subtype"], "remote_control");
        assert_eq!(parsed["request"]["enabled"], true);
    }

    #[test]
    fn build_keep_alive_message_writes_supported_stdin_shape() {
        let raw = build_keep_alive_message();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["type"], "keep_alive");
        assert_eq!(parsed.as_object().unwrap().len(), 1);
    }

    fn stream(line: &str) -> AgentEvent {
        AgentEvent::Stream(parse_stream_line(line).expect("fixture line parses"))
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s1"}"#;
    const RESULT: &str = r#"{"type":"result","subtype":"success"}"#;
    const ASSISTANT: &str =
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;

    async fn drain(mut rx: mpsc::Receiver<AgentEvent>) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(event) = rx.recv().await {
            out.push(match event {
                AgentEvent::Stream(StreamEvent::System { subtype, .. }) => subtype,
                AgentEvent::Stream(StreamEvent::Assistant { .. }) => "assistant".to_string(),
                AgentEvent::Stream(StreamEvent::Result { .. }) => "result".to_string(),
                AgentEvent::ProcessExited(_) => "exited".to_string(),
                other => format!("{other:?}"),
            });
        }
        out
    }

    #[tokio::test]
    async fn turn_forwarder_stops_after_result() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let turn_rx = spawn_turn_forwarder(rx);
        for line in [INIT, ASSISTANT, RESULT, INIT, ASSISTANT] {
            tx.send(stream(line)).unwrap();
        }
        assert_eq!(drain(turn_rx).await, vec!["init", "assistant", "result"]);
    }

    #[tokio::test]
    async fn turn_forwarder_stops_at_process_exit() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let turn_rx = spawn_turn_forwarder(rx);
        tx.send(stream(INIT)).unwrap();
        tx.send(AgentEvent::ProcessExited(Some(1))).unwrap();
        tx.send(stream(ASSISTANT)).unwrap();
        assert_eq!(drain(turn_rx).await, vec!["init", "exited"]);
    }

    /// Safety net: when broadcast lag dropped this turn's `result`, the next
    /// turn's `init` closes the forwarder instead of swallowing that turn.
    #[tokio::test]
    async fn turn_forwarder_stops_at_next_init_after_lag() {
        let (tx, rx) = tokio::sync::broadcast::channel(2);
        let mut turn_rx = spawn_turn_forwarder(rx);
        tx.send(stream(INIT)).unwrap();
        assert!(matches!(
            turn_rx.recv().await,
            Some(AgentEvent::Stream(StreamEvent::System { .. }))
        ));
        // No await between sends: the forwarder lags and only the last two
        // events survive — the next turn's init and its first event.
        for line in [ASSISTANT, ASSISTANT, RESULT, ASSISTANT, INIT, ASSISTANT] {
            tx.send(stream(line)).unwrap();
        }
        assert_eq!(drain(turn_rx).await, Vec::<String>::new());
    }

    /// Without lag a second `init` is not treated as a turn boundary: the
    /// CLI's turn always ends with `result`, and cutting a turn short on an
    /// unverified mid-turn `init` would leave it without its `result`.
    #[tokio::test]
    async fn turn_forwarder_keeps_a_second_init_without_lag() {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let turn_rx = spawn_turn_forwarder(rx);
        for line in [INIT, INIT, ASSISTANT, RESULT] {
            tx.send(stream(line)).unwrap();
        }
        assert_eq!(
            drain(turn_rx).await,
            vec!["init", "init", "assistant", "result"]
        );
    }

    fn test_router() -> (
        StdoutRouter,
        tokio::sync::broadcast::Sender<AgentEvent>,
        mpsc::UnboundedReceiver<UnsolicitedTurn>,
    ) {
        let (tx, _) = tokio::sync::broadcast::channel(64);
        let (unsolicited_tx, unsolicited_rx) = mpsc::unbounded_channel();
        let router = StdoutRouter {
            pid: 42,
            tx: tx.clone(),
            arbiter: Arc::new(std::sync::Mutex::new(TurnArbiter::new())),
            unsolicited_tx,
            listener_attached: Arc::new(AtomicBool::new(true)),
            pending_anchor: std::sync::Mutex::new(None),
        };
        (router, tx, unsolicited_rx)
    }

    #[tokio::test]
    async fn unsolicited_turn_handle_receives_its_own_init() {
        let (router, _tx, mut unsolicited_rx) = test_router();
        let notification = r#"{"type":"system","subtype":"task_notification","task_id":"b1","status":"completed","summary":"done"}"#;
        router.publish_line(notification);
        router.publish_line(INIT);
        router.publish_line(ASSISTANT);
        router.publish_line(RESULT);
        let turn = unsolicited_rx.try_recv().expect("unsolicited turn pushed");
        assert_eq!(turn.handle.pid, 42);
        assert_eq!(turn.trigger.len(), 1);
        assert_eq!(turn.trigger[0].task_id, "b1");
        assert_eq!(
            drain(turn.handle.event_rx).await,
            vec!["init", "assistant", "result"]
        );
    }

    const REMOTE_ECHO: &str = r#"{"type":"user","uuid":"remote-1","isReplay":true,"message":{"role":"user","content":"from claude.ai"}}"#;

    fn anchor_uuid(decision: Option<StreamEvent>) -> Option<String> {
        decision.map(|event| match event {
            StreamEvent::User { uuid, .. } => uuid.unwrap_or_default(),
            other => panic!("anchor is not a user event: {other:?}"),
        })
    }

    #[tokio::test]
    async fn remote_echo_before_init_resolves_the_anchor() {
        let (router, _tx, mut unsolicited_rx) = test_router();
        router.publish_line(REMOTE_ECHO);
        router.publish_line(INIT);
        let mut turn = unsolicited_rx.try_recv().expect("unsolicited turn pushed");
        let decision = turn.anchor_echo.try_recv().expect("decided at init");
        assert_eq!(anchor_uuid(decision).as_deref(), Some("remote-1"));
    }

    #[tokio::test]
    async fn anchor_is_resolved_before_the_deciding_event_is_forwarded() {
        let (router, _tx, mut unsolicited_rx) = test_router();
        router.publish_line(INIT);
        let mut turn = unsolicited_rx.try_recv().expect("unsolicited turn pushed");
        router.publish_line(
            r#"{"type":"user","parent_tool_use_id":"toolu_a1","uuid":"sub-1","message":{"role":"user","content":"sub"}}"#,
        );
        assert!(
            turn.anchor_echo.try_recv().is_err(),
            "subagent echo must not decide"
        );
        router.publish_line(REMOTE_ECHO);
        let decision = turn.anchor_echo.try_recv().expect("decided by the echo");
        assert_eq!(anchor_uuid(decision).as_deref(), Some("remote-1"));
        router.publish_line(RESULT);
        assert_eq!(
            drain(turn.handle.event_rx).await,
            vec![
                "init".to_string(),
                format!(
                    "{:?}",
                    stream(
                        r#"{"type":"user","parent_tool_use_id":"toolu_a1","uuid":"sub-1","message":{"role":"user","content":"sub"}}"#
                    )
                ),
                format!("{:?}", stream(REMOTE_ECHO)),
                "result".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn turn_without_echo_resolves_the_anchor_to_none() {
        let (router, _tx, mut unsolicited_rx) = test_router();
        router.publish_line(INIT);
        let mut turn = unsolicited_rx.try_recv().expect("unsolicited turn pushed");
        router.publish_line(ASSISTANT);
        assert_eq!(anchor_uuid(turn.anchor_echo.try_recv().unwrap()), None);
    }

    #[tokio::test]
    async fn local_turn_is_not_pushed_as_unsolicited() {
        let (router, _tx, mut unsolicited_rx) = test_router();
        router.arbiter.lock().unwrap().register_local("u1", true);
        router.publish_line(INIT);
        router.publish_line(RESULT);
        assert!(unsolicited_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn no_unsolicited_turn_is_created_before_a_listener_attaches() {
        let (router, _tx, mut unsolicited_rx) = test_router();
        router.listener_attached.store(false, Ordering::Release);
        router.publish_line(INIT);
        assert!(unsolicited_rx.try_recv().is_err());
        // The arbiter still tracks the turn so sends are classified correctly.
        assert_eq!(
            router.arbiter.lock().unwrap().in_turn(),
            Some(TurnOrigin::Unsolicited)
        );
    }

    #[tokio::test]
    async fn turn_handed_to_the_listener_absorbs_a_fold() {
        let (router, _tx, _unsolicited_rx) = test_router();
        router.publish_line(INIT);
        assert_eq!(
            router.arbiter.lock().unwrap().register_local("u1", true),
            LocalSend::Folded
        );
    }

    #[tokio::test]
    async fn turn_not_handed_to_a_listener_does_not_absorb_a_fold() {
        let (router, _tx, unsolicited_rx) = test_router();
        // The listener is gone: its channel is closed.
        drop(unsolicited_rx);
        router.publish_line(INIT);
        assert_eq!(
            router.arbiter.lock().unwrap().register_local("u1", true),
            LocalSend::Started
        );

        let (router, _tx, _unsolicited_rx) = test_router();
        router.listener_attached.store(false, Ordering::Release);
        router.publish_line(INIT);
        assert_eq!(
            router.arbiter.lock().unwrap().register_local("u1", true),
            LocalSend::Started
        );
    }

    #[tokio::test]
    async fn subagent_init_does_not_start_a_turn() {
        let (router, _tx, mut unsolicited_rx) = test_router();
        router.publish_line(
            r#"{"type":"system","subtype":"init","session_id":"s1","parent_tool_use_id":"toolu_a1"}"#,
        );
        assert!(unsolicited_rx.try_recv().is_err());
        assert_eq!(router.arbiter.lock().unwrap().in_turn(), None);
    }

    #[test]
    fn parent_tool_use_id_probe_treats_null_as_top_level() {
        assert!(!line_has_parent_tool_use_id(INIT));
        assert!(!line_has_parent_tool_use_id(
            r#"{"type":"system","subtype":"init","parent_tool_use_id":null}"#
        ));
        assert!(line_has_parent_tool_use_id(
            r#"{"type":"system","subtype":"init","parent_tool_use_id":"toolu_1"}"#
        ));
    }
}
