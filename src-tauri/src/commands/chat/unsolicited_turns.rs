//! Claims the turns the Claude CLI starts on its own — after a background
//! task (Bash, `Agent`, `Workflow`) completes while the chat is idle, or when
//! Claude Remote Control relays a message typed on claude.ai — and runs each
//! one through the same bridge as a local turn, so it is streamed, persisted,
//! checkpointed and notified.
//!
//! Detection lives in `claudette::agent::turn_arbiter`; this module is the
//! session-level consumer of `AgentSession::take_unsolicited_turns`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};

use claudette::agent::{
    AgentEvent, AgentSession, StreamEvent, TaskNotificationTrigger, UnsolicitedTurn,
};
use claudette::db::Database;
use claudette::model::{ChatMessage, ChatRole};

use crate::state::{AgentSessionState, AppState};

use super::now_iso;
use super::remote_control::user_visible_text;
use super::send::{
    TurnBridgeCtx, apply_task_notification_status, run_turn_bridge, team_agent_session_tabs_enabled,
};

/// Prefix of the System row persisted as the anchor of a CLI-started turn.
/// The JSON payload is either `{"kind":"task_notification","tasks":[…]}` or
/// `{"kind":"resumed"}` when no top-level task explains the turn.
pub(crate) const TASK_NOTIFICATION_PREFIX: &str = "TASK_NOTIFICATION:";

/// Safety net on how long a claim waits for the previous turn's bridge to
/// return. It normally takes well under a second after `result` (checkpoint,
/// metrics, notification); this only bounds a bridge stuck on a hung stream.
const PREVIOUS_TURN_RELEASE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UnsolicitedTurnStartedPayload<'a> {
    workspace_id: &'a str,
    chat_session_id: &'a str,
}

/// Whether CLI-started turns of process `pid` are claimed by this module's
/// listener (and so may absorb a folded local send).
pub(crate) fn listener_owns_unsolicited_turns(session: &AgentSessionState, pid: u32) -> bool {
    listener_owns(session.unsolicited_turn_listener_pid, pid)
}

fn listener_owns(listener_pid: Option<u32>, pid: u32) -> bool {
    listener_pid == Some(pid)
}

/// The row that anchors a CLI-started turn.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnsolicitedAnchor {
    /// A message relayed by Claude Remote Control: persisted as a User row.
    RemoteUser(String),
    /// No user message opens the turn: the `TASK_NOTIFICATION:` System row.
    Marker,
}

/// Classify one event as the anchor of a CLI-started turn. `None` means
/// `event` does not decide (System, stderr).
///
/// A replayed, non-synthetic user message with visible text whose uuid is not
/// one Claudette wrote is a Remote Control message. `take_local_uuid` is only
/// called for such a candidate and consumes the uuid when it is local.
pub(crate) fn classify_unsolicited_anchor(
    event: &AgentEvent,
    take_local_uuid: impl FnOnce(&str) -> bool,
) -> Option<UnsolicitedAnchor> {
    match event {
        AgentEvent::Stderr(_) | AgentEvent::Stream(StreamEvent::System { .. }) => None,
        AgentEvent::Stream(StreamEvent::User {
            message,
            uuid,
            is_synthetic: false,
            ..
        }) => {
            let Some(text) = user_visible_text(message).filter(|text| !text.trim().is_empty())
            else {
                return Some(UnsolicitedAnchor::Marker);
            };
            if uuid.as_deref().is_some_and(take_local_uuid) {
                Some(UnsolicitedAnchor::Marker)
            } else {
                Some(UnsolicitedAnchor::RemoteUser(text))
            }
        }
        _ => Some(UnsolicitedAnchor::Marker),
    }
}

/// The anchor of a CLI-started turn from the arbiter's candidate echo (see
/// `UnsolicitedTurn::anchor_echo`): a Remote Control user row when the
/// candidate is a foreign message with visible text, the marker otherwise.
/// The candidate's uuid may still be one Claudette wrote without the arbiter
/// knowing (a steer, a fold), hence `take_local_uuid`.
pub(crate) fn anchor_from_candidate(
    candidate: Option<StreamEvent>,
    take_local_uuid: impl FnOnce(&str) -> bool,
) -> UnsolicitedAnchor {
    candidate
        .and_then(|event| classify_unsolicited_anchor(&AgentEvent::Stream(event), take_local_uuid))
        .unwrap_or(UnsolicitedAnchor::Marker)
}

/// Start the listener for `ps` unless one already runs for its process.
/// Idempotent: called on every send where spawn and reuse converge.
pub(super) async fn ensure_unsolicited_turn_listener(
    app: AppHandle,
    db_path: PathBuf,
    workspace_id: String,
    chat_session_id: String,
    ps: Arc<AgentSession>,
) {
    let pid = ps.pid();
    let mut rx = {
        let app_state = app.state::<AppState>();
        let mut agents = app_state.agents.write().await;
        let Some(session) = agents.get_mut(&chat_session_id) else {
            return;
        };
        if session.unsolicited_turn_listener_pid == Some(pid) {
            return;
        }
        // `None` for harnesses without an arbiter, or if already taken.
        let Some(rx) = ps.take_unsolicited_turns() else {
            return;
        };
        session.unsolicited_turn_listener_pid = Some(pid);
        rx
    };
    drop(ps);

    // Ends when the process exits: its stdout reader owns the sender.
    tokio::spawn(async move {
        while let Some(turn) = rx.recv().await {
            claim_unsolicited_turn(&app, &db_path, &workspace_id, &chat_session_id, pid, turn)
                .await;
        }
    });
}

async fn claim_unsolicited_turn(
    app: &AppHandle,
    db_path: &Path,
    workspace_id: &str,
    chat_session_id: &str,
    pid: u32,
    turn: UnsolicitedTurn,
) {
    let UnsolicitedTurn {
        handle,
        trigger,
        mut anchor_echo,
    } = turn;
    // Drop turns of a stale process right away instead of after the release
    // wait.
    if !claimable(app, chat_session_id, pid).await {
        return;
    }
    // Wait for the previous turn's bridge and for the anchor decision
    // together, reading this turn's events meanwhile so a long wait cannot
    // overflow the session broadcast. The events read are replayed to the
    // bridge.
    //
    // Remote Control's echo can arrive before `init` or after other events;
    // the arbiter picks it from top-level events only (subagent events carry
    // a `parent_tool_use_id` it reads from the raw line) and resolves
    // `anchor_echo` before the deciding event is forwarded.
    let mut event_rx = handle.event_rx;
    let mut buffered = Vec::new();
    let release = wait_for_previous_turn_release(app, chat_session_id, pid);
    tokio::pin!(release);
    let mut released = false;
    let mut candidate = None;
    let mut decided = false;
    let mut stream_open = true;
    while !(released && (decided || !stream_open)) {
        tokio::select! {
            biased;
            () = &mut release, if !released => released = true,
            decision = &mut anchor_echo, if !decided => {
                candidate = decision.ok().flatten();
                decided = true;
            }
            event = event_rx.recv(), if stream_open => match event {
                Some(event) => buffered.push(event),
                None => stream_open = false,
            },
        }
    }
    if !decided {
        candidate = anchor_echo.try_recv().ok().flatten();
    }

    let anchor_id = uuid::Uuid::new_v4().to_string();
    let top_level_tasks = {
        let app_state = app.state::<AppState>();
        let mut agents = app_state.agents.write().await;
        let Some(session) = agents.get_mut(chat_session_id) else {
            return;
        };
        if !can_claim(session, pid) {
            // Dropping `handle` stops its forwarder.
            return;
        }
        session.active_pid = Some(pid);
        session.turn_count = session.turn_count.saturating_add(1);
        session.last_user_msg_id = Some(anchor_id.clone());
        if let Ok(db) = Database::open(db_path) {
            let _ = db.save_chat_session_state(
                chat_session_id,
                &session.session_id,
                session.turn_count,
            );
            let _ = db.update_agent_session_turn(&session.session_id, session.turn_count);
        }
        session.running_background_tasks.clone()
    };

    let marker = task_notification_marker(&trigger, |task| {
        top_level_tasks.contains(&task.task_id)
            || task
                .tool_use_id
                .as_ref()
                .is_some_and(|id| top_level_tasks.contains(id))
    });
    let anchor = {
        let app_state = app.state::<AppState>();
        let mut agents = app_state.agents.write().await;
        anchor_from_candidate(candidate, |uuid| {
            agents
                .get_mut(chat_session_id)
                .is_some_and(|session| session.take_local_user_message_uuid(uuid))
        })
    };
    let (role, content) = match anchor {
        UnsolicitedAnchor::RemoteUser(text) => (ChatRole::User, text),
        UnsolicitedAnchor::Marker => (ChatRole::System, marker),
    };
    persist_anchor_row(
        app,
        db_path,
        workspace_id,
        chat_session_id,
        anchor_id.clone(),
        role,
        content,
    );
    emit_turn_started(app, workspace_id, chat_session_id);
    crate::tray::rebuild_tray(app);

    for task in &trigger {
        apply_task_notification_status(
            app,
            db_path,
            workspace_id,
            chat_session_id,
            &task.task_id,
            task.tool_use_id.as_deref(),
            &task.status,
            task.summary.as_deref(),
            task.output_file.as_deref(),
        )
        .await;
    }

    let Some(ctx) = turn_bridge_ctx(app, db_path, workspace_id, chat_session_id, pid, anchor_id)
    else {
        release_active_pid(app, chat_session_id, pid).await;
        return;
    };
    run_turn_bridge(ctx, replay_then_forward(buffered, event_rx)).await;
}

/// A receiver yielding `buffered`, then everything `rest` yields.
fn replay_then_forward(
    buffered: Vec<AgentEvent>,
    mut rest: tokio::sync::mpsc::Receiver<AgentEvent>,
) -> tokio::sync::mpsc::Receiver<AgentEvent> {
    let (tx, rx) = tokio::sync::mpsc::channel(128);
    tokio::spawn(async move {
        for event in buffered {
            if tx.send(event).await.is_err() {
                return;
            }
        }
        while let Some(event) = rest.recv().await {
            if tx.send(event).await.is_err() {
                return;
            }
        }
    });
    rx
}

fn can_claim(session: &AgentSessionState, pid: u32) -> bool {
    session
        .persistent_session
        .as_ref()
        .is_some_and(|ps| ps.pid() == pid)
        && listener_owns_unsolicited_turns(session, pid)
}

async fn claimable(app: &AppHandle, chat_session_id: &str, pid: u32) -> bool {
    let app_state = app.state::<AppState>();
    let agents = app_state.agents.read().await;
    agents
        .get(chat_session_id)
        .is_some_and(|session| can_claim(session, pid))
}

/// The previous turn's bridge keeps running after its `result` (it clears
/// `active_pid`, then checkpoints, notifies and forwards the `result` the
/// frontend goes Idle on). Claiming before it returns would let that tail
/// flip this turn to idle, so wait until every bridge of the session is done.
async fn wait_for_previous_turn_release(app: &AppHandle, chat_session_id: &str, pid: u32) {
    let released = app
        .state::<AppState>()
        .wait_for_turn_bridges_idle(chat_session_id, PREVIOUS_TURN_RELEASE_TIMEOUT)
        .await;
    if !released {
        tracing::warn!(
            target: "claudette::chat",
            chat_session_id = %chat_session_id,
            pid,
            "previous turn's bridge still running after the release timeout; claiming anyway"
        );
    }
}

async fn release_active_pid(app: &AppHandle, chat_session_id: &str, pid: u32) {
    {
        let app_state = app.state::<AppState>();
        let mut agents = app_state.agents.write().await;
        if let Some(session) = agents.get_mut(chat_session_id)
            && session.active_pid == Some(pid)
        {
            session.active_pid = None;
        }
    }
    crate::tray::rebuild_tray(app);
}

/// Build the bridge context for an automatic turn of `chat_session_id`.
pub(crate) fn turn_bridge_ctx(
    app: &AppHandle,
    db_path: &Path,
    workspace_id: &str,
    chat_session_id: &str,
    pid: u32,
    anchor_msg_id: String,
) -> Option<TurnBridgeCtx> {
    let db = Database::open(db_path).ok()?;
    let workspace = db
        .list_workspaces()
        .ok()?
        .into_iter()
        .find(|w| w.id == workspace_id)?;
    Some(TurnBridgeCtx {
        app: app.clone(),
        db_path: db_path.to_path_buf(),
        ws_id: workspace_id.to_string(),
        chat_session_id_for_stream: chat_session_id.to_string(),
        wt_path: workspace.worktree_path.unwrap_or_default(),
        user_msg_id: anchor_msg_id,
        repo_id_for_mcp: workspace.repository_id,
        spawned_pid: pid,
        team_agent_tabs_enabled: team_agent_session_tabs_enabled(&db),
        remote_control_reenable_after_result: None,
    })
}

/// Persist the System marker row that anchors an automatic turn with no user
/// message and push it to the frontend.
pub(crate) fn persist_turn_anchor(
    app: &AppHandle,
    db_path: &Path,
    workspace_id: &str,
    chat_session_id: &str,
    anchor_id: String,
    marker: String,
) {
    persist_anchor_row(
        app,
        db_path,
        workspace_id,
        chat_session_id,
        anchor_id,
        ChatRole::System,
        marker,
    );
}

fn persist_anchor_row(
    app: &AppHandle,
    db_path: &Path,
    workspace_id: &str,
    chat_session_id: &str,
    anchor_id: String,
    role: ChatRole,
    content: String,
) {
    let msg = ChatMessage {
        id: anchor_id,
        workspace_id: workspace_id.to_string(),
        chat_session_id: chat_session_id.to_string(),
        role,
        content,
        cost_usd: None,
        duration_ms: None,
        created_at: now_iso(),
        thinking: None,
        input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_creation_tokens: None,
        scheduled_task_id: None,
    };
    if let Ok(db) = Database::open(db_path) {
        let _ = db.insert_chat_message(&msg);
    }
    let _ = app.emit("chat-message", &msg);
}

pub(crate) fn emit_turn_started(app: &AppHandle, workspace_id: &str, chat_session_id: &str) {
    let _ = app.emit(
        "chat-turn-started",
        &UnsolicitedTurnStartedPayload {
            workspace_id,
            chat_session_id,
        },
    );
}

/// `TASK_NOTIFICATION:{json}` for the tasks of `trigger` accepted by
/// `is_top_level` (a subagent's own background tasks also notify, without any
/// parent marker), or `{"kind":"resumed"}` when none is.
pub(crate) fn task_notification_marker(
    trigger: &[TaskNotificationTrigger],
    is_top_level: impl Fn(&TaskNotificationTrigger) -> bool,
) -> String {
    let tasks: Vec<serde_json::Value> = trigger
        .iter()
        .filter(|task| is_top_level(task))
        .map(|task| {
            serde_json::json!({
                "task_id": task.task_id,
                "tool_use_id": task.tool_use_id,
                "status": task.status,
                "summary": task.summary,
            })
        })
        .collect();
    let payload = if tasks.is_empty() {
        serde_json::json!({ "kind": "resumed" })
    } else {
        serde_json::json!({ "kind": "task_notification", "tasks": tasks })
    };
    format!("{TASK_NOTIFICATION_PREFIX}{payload}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger(task_id: &str, summary: Option<&str>) -> TaskNotificationTrigger {
        TaskNotificationTrigger {
            task_id: task_id.to_string(),
            tool_use_id: Some(format!("toolu_{task_id}")),
            status: "completed".to_string(),
            summary: summary.map(ToOwned::to_owned),
            output_file: Some(format!("/tmp/{task_id}.out")),
        }
    }

    fn payload(marker: &str) -> serde_json::Value {
        let json = marker
            .strip_prefix(TASK_NOTIFICATION_PREFIX)
            .expect("marker prefix");
        serde_json::from_str(json).expect("marker json")
    }

    #[test]
    fn marker_lists_top_level_tasks_without_output_paths() {
        let marker = task_notification_marker(
            &[trigger("b1", Some("Build finished")), trigger("sub", None)],
            |task| task.task_id == "b1",
        );
        assert_eq!(
            payload(&marker),
            serde_json::json!({
                "kind": "task_notification",
                "tasks": [{
                    "task_id": "b1",
                    "tool_use_id": "toolu_b1",
                    "status": "completed",
                    "summary": "Build finished",
                }],
            })
        );
    }

    #[test]
    fn marker_falls_back_to_resumed_without_top_level_tasks() {
        assert_eq!(
            payload(&task_notification_marker(&[], |_| true)),
            serde_json::json!({ "kind": "resumed" })
        );
        assert_eq!(
            payload(&task_notification_marker(&[trigger("sub", None)], |_| {
                false
            })),
            serde_json::json!({ "kind": "resumed" })
        );
    }

    #[test]
    fn listener_owns_only_its_process() {
        assert!(listener_owns(Some(7), 7));
        assert!(!listener_owns(Some(3), 7));
        assert!(!listener_owns(None, 7));
    }

    fn ev(line: &str) -> AgentEvent {
        AgentEvent::Stream(claudette::agent::parse_stream_line(line).expect("fixture parses"))
    }

    const REMOTE_ECHO: &str = r#"{"type":"user","uuid":"remote-1","isReplay":true,"message":{"role":"user","content":"ping from claude.ai"}}"#;

    #[test]
    fn candidate_with_foreign_text_is_a_remote_user_row() {
        let candidate = match ev(REMOTE_ECHO) {
            AgentEvent::Stream(event) => event,
            _ => unreachable!(),
        };
        assert_eq!(
            anchor_from_candidate(Some(candidate), |_| false),
            UnsolicitedAnchor::RemoteUser("ping from claude.ai".to_string())
        );
    }

    /// A steer or fold echo the arbiter did not know about is still local.
    #[test]
    fn candidate_with_a_local_uuid_is_the_marker() {
        let candidate = match ev(REMOTE_ECHO) {
            AgentEvent::Stream(event) => event,
            _ => unreachable!(),
        };
        assert_eq!(
            anchor_from_candidate(Some(candidate), |uuid| uuid == "remote-1"),
            UnsolicitedAnchor::Marker
        );
    }

    #[test]
    fn no_candidate_is_the_marker() {
        assert_eq!(
            anchor_from_candidate(None, |_| panic!()),
            UnsolicitedAnchor::Marker
        );
    }

    #[test]
    fn anchor_skips_system_events_and_stderr() {
        let init = ev(r#"{"type":"system","subtype":"init","session_id":"s1"}"#);
        assert_eq!(classify_unsolicited_anchor(&init, |_| panic!()), None);
        let stderr = AgentEvent::Stderr("warning".to_string());
        assert_eq!(classify_unsolicited_anchor(&stderr, |_| panic!()), None);
    }

    #[test]
    fn anchor_is_remote_user_row_for_echo_with_unknown_uuid() {
        let mut asked = None;
        let anchor = classify_unsolicited_anchor(&ev(REMOTE_ECHO), |uuid| {
            asked = Some(uuid.to_string());
            false
        });
        assert_eq!(
            anchor,
            Some(UnsolicitedAnchor::RemoteUser(
                "ping from claude.ai".to_string()
            ))
        );
        assert_eq!(asked.as_deref(), Some("remote-1"));
    }

    #[test]
    fn anchor_joins_text_blocks_of_remote_echo() {
        let echo = ev(
            r#"{"type":"user","uuid":"remote-2","message":{"role":"user","content":[{"type":"text","text":"one"},{"type":"text","text":"two"}]}}"#,
        );
        assert_eq!(
            classify_unsolicited_anchor(&echo, |_| false),
            Some(UnsolicitedAnchor::RemoteUser("one\ntwo".to_string()))
        );
    }

    #[test]
    fn anchor_is_marker_for_echo_of_a_local_uuid() {
        assert_eq!(
            classify_unsolicited_anchor(&ev(REMOTE_ECHO), |uuid| uuid == "remote-1"),
            Some(UnsolicitedAnchor::Marker)
        );
    }

    #[test]
    fn anchor_is_marker_without_a_user_message() {
        let assistant = ev(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"The build finished."}]}}"#,
        );
        assert_eq!(
            classify_unsolicited_anchor(&assistant, |_| panic!()),
            Some(UnsolicitedAnchor::Marker)
        );
        assert_eq!(
            classify_unsolicited_anchor(&AgentEvent::ProcessExited(Some(1)), |_| panic!()),
            Some(UnsolicitedAnchor::Marker)
        );
    }

    #[test]
    fn anchor_is_marker_for_synthetic_or_textless_user_events() {
        let synthetic = ev(
            r#"{"type":"user","uuid":"s-1","isSynthetic":true,"message":{"role":"user","content":"summary"}}"#,
        );
        assert_eq!(
            classify_unsolicited_anchor(&synthetic, |_| panic!()),
            Some(UnsolicitedAnchor::Marker)
        );
        let tool_result = ev(
            r#"{"type":"user","uuid":"t-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#,
        );
        assert_eq!(
            classify_unsolicited_anchor(&tool_result, |_| panic!()),
            Some(UnsolicitedAnchor::Marker)
        );
        let blank = ev(r#"{"type":"user","uuid":"b-1","message":{"role":"user","content":"  "}}"#);
        assert_eq!(
            classify_unsolicited_anchor(&blank, |_| panic!()),
            Some(UnsolicitedAnchor::Marker)
        );
    }
}
