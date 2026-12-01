//! Per-turn bridge: consumes one turn's `AgentEvent` stream, forwards it to the
//! frontend as `agent-stream` events, and performs the persistence, checkpoint,
//! notification, metrics and Remote Control side effects tied to the turn.

use tauri::{AppHandle, Emitter, Manager};

use super::*;

/// Everything the bridge loop needs besides the event receiver.
pub(crate) struct TurnBridgeCtx {
    pub(crate) app: AppHandle,
    pub(crate) db_path: std::path::PathBuf,
    pub(crate) ws_id: String,
    pub(crate) chat_session_id_for_stream: String,
    pub(crate) wt_path: String,
    pub(crate) user_msg_id: String,
    pub(crate) repo_id_for_mcp: String,
    pub(crate) spawned_pid: u32,
    pub(crate) team_agent_tabs_enabled: bool,
    pub(crate) remote_control_reenable_after_result: Option<(Arc<AgentSession>, String)>,
}

pub(crate) async fn run_turn_bridge(
    ctx: TurnBridgeCtx,
    mut rx: tokio::sync::mpsc::Receiver<AgentEvent>,
) {
    let TurnBridgeCtx {
        app,
        db_path,
        ws_id,
        chat_session_id_for_stream,
        wt_path,
        user_msg_id,
        repo_id_for_mcp,
        spawned_pid,
        team_agent_tabs_enabled,
        mut remote_control_reenable_after_result,
    } = ctx;
    // Held until this function returns, whatever the exit path: the
    // unsolicited-turn listener waits for it before claiming the next turn.
    let _in_flight = app
        .state::<AppState>()
        .enter_turn_bridge(&chat_session_id_for_stream);
    let mut got_init = false;
    // MCP monitoring: map tool_use_id → tool_name for MCP error detection.
    let mut mcp_tool_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut background_task_inputs = BackgroundTaskInputTracker::default();
    let mut team_agent_inputs = TeamAgentInputTracker::default();
    // Track the last assistant message inserted in THIS turn. Falls back
    // to the user message ID for tool-only turns (AskUserQuestion, plan
    // approval) so that checkpoint creation isn't skipped entirely.
    let mut last_assistant_msg_id: Option<String> = None;
    // Accumulate thinking from thinking-only assistant events so it can
    // be attached to the next text-bearing assistant message. The CLI
    // may fire a thinking-only event followed by a text-only event.
    let mut pending_thinking: Option<String> = None;
    // Tracks the most recent per-message usage observed on a MessageDelta
    // event. Written into the next persisted assistant ChatMessage and reset
    // to None after each persistence so per-message counts stay distinct
    // across multi-message turns.
    let mut latest_usage: Option<claudette::agent::TokenUsage> = None;
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut notified_via_result = false;
    let mut assistant_auth_failure_seen = false;
    // Whether the turn ended with its `result` or the process exit. When the
    // receiver closes without either (broadcast lag dropped the `result`, or
    // the wake's inactivity guard gave up), the session is released below.
    let mut saw_turn_end = false;
    while let Some(event) = rx.recv().await {
        if matches!(
            &event,
            AgentEvent::Stream(StreamEvent::Result { .. }) | AgentEvent::ProcessExited(_)
        ) {
            saw_turn_end = true;
        }
        if let AgentEvent::Stderr(line) = &event {
            stderr_lines.push(line.clone());
        }

        // Track whether the CLI initialized successfully.
        if let AgentEvent::Stream(StreamEvent::System {
            subtype,
            session_id,
            ..
        }) = &event
            && subtype == "init"
        {
            got_init = true;
            if let Some(canonical_sid) = session_id.as_deref().map(str::trim)
                && !canonical_sid.is_empty()
            {
                let app_state = app.state::<AppState>();
                let turn_count = {
                    let mut agents = app_state.agents.write().await;
                    if let Some(session) = agents.get_mut(&chat_session_id_for_stream) {
                        if session
                            .persistent_session
                            .as_ref()
                            .is_some_and(|ps| ps.pid() == spawned_pid)
                            || session.active_pid == Some(spawned_pid)
                        {
                            if session.session_id != canonical_sid {
                                session.session_id = canonical_sid.to_string();
                            }
                            session.turn_count
                        } else {
                            0
                        }
                    } else {
                        0
                    }
                };
                if turn_count > 0
                    && let Ok(db) = Database::open(&db_path)
                {
                    let _ = db.save_chat_session_state(
                        &chat_session_id_for_stream,
                        canonical_sid,
                        turn_count,
                    );
                    let _ = db.insert_agent_session(canonical_sid, &ws_id, &repo_id_for_mcp);
                    let _ = db.reopen_agent_session(canonical_sid);
                    let _ = db.update_agent_session_turn(canonical_sid, turn_count);
                }
            }
        }

        // Claude Code emits a structured SDK event for terminal
        // task-notifications before feeding the XML notification back to
        // the model. Use it to keep read-only agent task tabs accurate
        // even when the corresponding user-role XML is collapsed or delayed.
        if let AgentEvent::Stream(StreamEvent::System {
            subtype,
            task_id: Some(task_id),
            tool_use_id,
            output_file,
            summary,
            status: Some(status),
            ..
        }) = &event
            && subtype == "task_notification"
        {
            apply_task_notification_status(
                &app,
                &db_path,
                &ws_id,
                &chat_session_id_for_stream,
                task_id,
                tool_use_id.as_deref(),
                status,
                summary.as_deref(),
                output_file.as_deref(),
            )
            .await;
            if status == "running" && tool_use_id.as_deref() == Some(task_id.as_str()) {
                background_task_inputs.mark_bash_tool_started(task_id);
            }
            if is_final_terminal_task_status(status)
                && tool_use_id.as_deref() == Some(task_id.as_str())
            {
                background_task_inputs.finish_bash_tool_result(task_id);
            }
            // Arm the wake for ANY background task the CLI reports — not
            // just Bash. A non-terminal (`running`/`starting`) notification
            // means the task is still in flight, so track it in
            // `running_background_tasks`; the `Result`-event gate below then
            // schedules `schedule_background_task_wake`, which catches the
            // eventual terminal notification and re-invokes the model. This
            // is the trusted System-event path, so the Workflow tool and
            // backgrounded `Agent` subagents get the same auto-report-back
            // that background Bash already had. Terminal statuses are
            // removed by `apply_task_notification_status` above.
            if !is_final_terminal_task_status(status) {
                arm_background_task_from_system_notification(
                    &app,
                    &chat_session_id_for_stream,
                    task_id,
                    output_file.as_deref(),
                )
                .await;
            }
        }

        background_task_inputs.observe_bash_input_delta(&event);
        team_agent_inputs.observe_event(&event, team_agent_tabs_enabled, &app, &ws_id);
        background_task_inputs
            .observe_bash_input_stop(&event, &app, &db_path, &ws_id, &chat_session_id_for_stream)
            .await;

        // Compaction boundary event: the CLI emits this after context
        // compaction completes. Persist a structured sentinel system
        // message so the timeline renders a divider on live + reload,
        // and set the sentinel's cache_read_tokens to post_tokens so
        // Phase 2.5's extractLatestCallUsage picks up the new meter
        // baseline on workspace reload.
        if let AgentEvent::Stream(StreamEvent::System {
            subtype,
            compact_metadata: Some(meta),
            ..
        }) = &event
            && subtype == "compact_boundary"
            && let Ok(db) = Database::open(&db_path)
        {
            let msg =
                build_compaction_sentinel(&ws_id, &chat_session_id_for_stream, meta, now_iso());
            let _ = db.insert_chat_message(&msg);
        }

        // Handle control_request: can_use_tool from the CLI's stdio
        // permission prompt protocol. Three branches:
        //   1. AskUserQuestion / ExitPlanMode — stash a pending record and
        //      emit `agent-permission-prompt` so the UI card renders only
        //      after the Rust side is ready to receive the answer.
        //      Needed even in bypass mode: the agent wants the user's
        //      *answer*, not just permission.
        //   2. Session spawned in bypass mode + plan mode OFF — auto-allow.
        //      The CLI still routes some tools (MCP, Skills, certain
        //      edge-path built-ins) through `--permission-prompt-tool
        //      stdio` even under `--permission-mode bypassPermissions`, so
        //      without this branch "full" users see spurious denials.
        //   3. Otherwise — deny with a message that names the escalation
        //      path (the model paraphrases this to the user).
        route_turn_control_request(&app, &ws_id, &chat_session_id_for_stream, &event).await;

        // Detect tool calls that require user input (question, plan approval).
        // The tray state flip happens here (on ContentBlockStart) so the
        // icon/menu update is immediate. The *notification* itself fires
        // later, from the ControlRequest branch, once the frontend has the
        // data it needs to render the question/plan card.
        if let AgentEvent::Stream(StreamEvent::Stream {
            event:
                InnerStreamEvent::ContentBlockStart {
                    content_block: Some(StartContentBlock::ToolUse { name, .. }),
                    ..
                },
        }) = &event
            && matches!(name.as_str(), "AskUserQuestion" | "ExitPlanMode")
        {
            let kind = if name == "AskUserQuestion" {
                crate::state::AttentionKind::Ask
            } else {
                crate::state::AttentionKind::Plan
            };
            let app_state = app.state::<AppState>();
            let mut agents = app_state.agents.write().await;
            if let Some(session) = agents.get_mut(&chat_session_id_for_stream) {
                session.needs_attention = true;
                session.attention_kind = Some(kind);
                // Observed ExitPlanMode — the plan phase is ending. Mark
                // so the next turn forces a subprocess teardown even if
                // the frontend fails to flip `plan_mode=false`.
                if name == "ExitPlanMode" {
                    session.session_exited_plan = true;
                }
            }
        }

        // MCP monitoring: track tool_use_id → tool_name for all MCP tool calls.
        if let AgentEvent::Stream(StreamEvent::Stream {
            event:
                InnerStreamEvent::ContentBlockStart {
                    content_block: Some(StartContentBlock::ToolUse { id, name, .. }),
                    ..
                },
        }) = &event
            && claudette::mcp_supervisor::extract_mcp_server_name(name).is_some()
        {
            mcp_tool_names.insert(id.clone(), name.clone());
        }

        // Synthetic user messages (post-compaction continuation). The
        // CLI sets isSynthetic: true at the top level of the user
        // event (sibling of `message`, not inside it). Persist as a
        // system-role message with a SYNTHETIC_SUMMARY sentinel so
        // the frontend can render a collapsed-by-default summary
        // block instead of a spurious user bubble.
        if let AgentEvent::Stream(StreamEvent::User {
            message,
            is_synthetic: true,
            ..
        }) = &event
            && let claudette::agent::UserMessageContent::Text(body) = &message.content
            && let Ok(db) = Database::open(&db_path)
        {
            let sentinel = format!("SYNTHETIC_SUMMARY:\n{body}");
            let msg = ChatMessage {
                id: uuid::Uuid::new_v4().to_string(),
                workspace_id: ws_id.clone(),
                chat_session_id: chat_session_id_for_stream.clone(),
                role: ChatRole::System,
                content: sentinel,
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
            let _ = db.insert_chat_message(&msg);
        }

        if let AgentEvent::Stream(StreamEvent::User {
            message, is_replay, ..
        }) = &event
        {
            // On replay (CLI's `--replay-user-messages` echo of stdin and
            // anything the CLI re-emits from a resumed transcript) every
            // ToolResult that already landed on disk would be re-appended
            // to the workspace `terminal.output` and trigger another
            // mirror spawn for any background-task binding. That is the
            // O(n²) growth path documented in issue #937 — the
            // workspace's terminal.output file reached 15.6 GB and the
            // process held ~46 GB RSS before the OOM. Skip the side
            // effects on replay; the original event already produced
            // them and the persisted file already has the content.
            let is_replay = *is_replay;
            match &message.content {
                claudette::agent::UserMessageContent::Blocks(blocks) => {
                    for block in blocks {
                        match block {
                            claudette::agent::UserContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                ..
                            } => {
                                let text = tool_result_content_text(content);
                                // Workflow tool launched in the background:
                                // arm the wake from its trusted launch
                                // announcement (`Workflow launched in
                                // background. Task ID: …`). This during-turn
                                // signal is guaranteed to arrive — the
                                // belt-and-suspenders companion to the
                                // System-event arming — so a Workflow reports
                                // back on completion just like background
                                // Bash. Only trusted because the tool-use was
                                // observed as a `Workflow` invocation.
                                if !is_replay
                                    && background_task_inputs.is_workflow_tool_result(tool_use_id)
                                    && let Some(task_id) = parse_workflow_task_binding(&text)
                                {
                                    {
                                        let app_state = app.state::<AppState>();
                                        let mut agents = app_state.agents.write().await;
                                        if let Some(session) =
                                            agents.get_mut(&chat_session_id_for_stream)
                                        {
                                            session.running_background_tasks.insert(task_id);
                                        }
                                    }
                                    background_task_inputs.finish_workflow_tool_result(tool_use_id);
                                }
                                let background_binding = parse_background_task_binding(&text);
                                let is_known_bash_tool_result =
                                    background_task_inputs.is_bash_tool_result(tool_use_id);
                                let is_active_bash_tool_result =
                                    background_task_inputs.is_bash_tool_active(tool_use_id);
                                let is_trusted_background_binding = if background_binding.is_some()
                                {
                                    let app_state = app.state::<AppState>();
                                    let agents = app_state.agents.read().await;
                                    agents
                                        .get(&chat_session_id_for_stream)
                                        .is_some_and(|session| {
                                            session.running_background_tasks.contains(tool_use_id)
                                        })
                                } else {
                                    false
                                };
                                if let Some(binding) = background_binding
                                    && is_trusted_background_binding
                                    && !is_replay
                                {
                                    {
                                        let app_state = app.state::<AppState>();
                                        let mut agents = app_state.agents.write().await;
                                        if let Some(session) =
                                            agents.get_mut(&chat_session_id_for_stream)
                                        {
                                            session.running_background_tasks.remove(tool_use_id);
                                            session
                                                .running_background_tasks
                                                .insert(binding.task_id.clone());
                                            session.background_task_output_paths.insert(
                                                binding.task_id.clone(),
                                                binding.output_path.clone(),
                                            );
                                            session.background_task_output_paths.insert(
                                                tool_use_id.clone(),
                                                binding.output_path.clone(),
                                            );
                                        }
                                    }
                                    background_task_inputs.finish_bash_tool_result(tool_use_id);
                                    let aggregate_path =
                                        claudette::agent::background::workspace_terminal_output_path(&ws_id);
                                    mirror_background_task_output(
                                        std::path::PathBuf::from(&binding.output_path),
                                        aggregate_path,
                                    );
                                    if let Ok(db) = Database::open(&db_path) {
                                        let _ = db.update_agent_shell_terminal_tab_status(
                                            &chat_session_id_for_stream,
                                            Some(&binding.task_id),
                                            "running",
                                            None,
                                        );
                                        if let Ok(Some(tab)) = db.get_agent_shell_terminal_tab(
                                            &chat_session_id_for_stream,
                                        ) {
                                            emit_agent_background_task_event(
                                                &app,
                                                AgentBackgroundTaskEventKind::Bound,
                                                &ws_id,
                                                &chat_session_id_for_stream,
                                                tab,
                                            );
                                        }
                                    }
                                } else if is_known_bash_tool_result && !is_replay {
                                    let path =
                                        claudette::agent::background::workspace_terminal_output_path(&ws_id);
                                    let mut bytes = terminal_text(&text).into_bytes();
                                    if !bytes.ends_with(b"\r\n") {
                                        bytes.extend_from_slice(b"\r\n");
                                    }
                                    if let Err(err) = append_agent_bash_output(path, bytes).await {
                                        tracing::warn!(
                                            target: "claudette::chat",
                                            error = %err,
                                            "failed to append agent bash output"
                                        );
                                    }
                                    if let Ok(db) = Database::open(&db_path) {
                                        let status = if is_active_bash_tool_result {
                                            "running"
                                        } else {
                                            "completed"
                                        };
                                        let summary = if is_active_bash_tool_result {
                                            None
                                        } else {
                                            Some(shell_result_summary(content))
                                        };
                                        let _ = get_or_create_agent_shell_terminal_tab(
                                            &db_path,
                                            &ws_id,
                                            &chat_session_id_for_stream,
                                        );
                                        let _ = db.update_agent_shell_terminal_tab_status(
                                            &chat_session_id_for_stream,
                                            None,
                                            status,
                                            summary,
                                        );
                                        if let Ok(Some(tab)) = db.get_agent_shell_terminal_tab(
                                            &chat_session_id_for_stream,
                                        ) {
                                            emit_agent_background_task_event(
                                                &app,
                                                AgentBackgroundTaskEventKind::Status,
                                                &ws_id,
                                                &chat_session_id_for_stream,
                                                tab,
                                            );
                                        }
                                    }
                                    if !is_active_bash_tool_result {
                                        background_task_inputs.finish_bash_tool_result(tool_use_id);
                                    }
                                }
                            }
                            claudette::agent::UserContentBlock::Text { text } => {
                                if let Some(notification) = parse_task_notification(text) {
                                    let status =
                                        notification.status.as_deref().unwrap_or("running");
                                    apply_task_notification_status(
                                        &app,
                                        &db_path,
                                        &ws_id,
                                        &chat_session_id_for_stream,
                                        &notification.task_id,
                                        notification.tool_use_id.as_deref(),
                                        status,
                                        notification.summary.as_deref(),
                                        notification.output_file.as_deref(),
                                    )
                                    .await;
                                }
                            }
                            claudette::agent::UserContentBlock::Unknown => {}
                        }
                    }
                }
                claudette::agent::UserMessageContent::Text(body) => {
                    if let Some(notification) = parse_task_notification(body) {
                        let status = notification.status.as_deref().unwrap_or("running");
                        apply_task_notification_status(
                            &app,
                            &db_path,
                            &ws_id,
                            &chat_session_id_for_stream,
                            &notification.task_id,
                            notification.tool_use_id.as_deref(),
                            status,
                            notification.summary.as_deref(),
                            notification.output_file.as_deref(),
                        )
                        .await;
                    }
                }
            }
        }

        // MCP monitoring: check tool results for connection failure patterns.
        // Text-content user events (local-command-stdout, synthetic
        // continuations) skip this block — they're handled by Task 4's
        // bridge logic and have no tool_result shape to monitor.
        if let AgentEvent::Stream(StreamEvent::User { message, .. }) = &event
            && let claudette::agent::UserMessageContent::Blocks(blocks) = &message.content
        {
            for block in blocks {
                if let claudette::agent::UserContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } = block
                    && let Some(tool_name) = mcp_tool_names.get(tool_use_id)
                {
                    let content_str = content.to_string();
                    if claudette::mcp_supervisor::is_terminal_mcp_error(&content_str)
                        && let Some(server_name) =
                            claudette::mcp_supervisor::extract_mcp_server_name(tool_name)
                    {
                        let sv = app.state::<Arc<McpSupervisor>>();
                        sv.report_tool_failure(&repo_id_for_mcp, server_name, &content_str)
                            .await;
                        if let Some(snapshot) = sv.get_status(&repo_id_for_mcp).await {
                            let _ = app.emit("mcp-status-changed", &snapshot);
                        }
                    }
                }
            }
        }

        // When a persistent turn completes (Result event), clear active_pid
        // so the workspace shows as idle. The persistent process stays alive
        // for the next turn — only active_pid is cleared, not persistent_session.
        if let AgentEvent::Stream(StreamEvent::Result { subtype, .. }) = &event {
            let app_state = app.state::<AppState>();
            let (session_id_for_capture, needs_attention) = {
                let mut agents = app_state.agents.write().await;
                if let Some(session) = agents.get_mut(&chat_session_id_for_stream)
                    && session.active_pid == Some(spawned_pid)
                    && session.persistent_session.is_some()
                {
                    session.active_pid = None;
                }
                let sid = agents
                    .get(&chat_session_id_for_stream)
                    .map(|s| s.session_id.clone())
                    .unwrap_or_default();
                let attn = agents
                    .get(&chat_session_id_for_stream)
                    .is_some_and(|s| s.needs_attention);
                (sid, attn)
            };
            // Rebuild tray so it reflects the idle state. Without this,
            // the tray stays stuck on "Running" because the persistent
            // process doesn't exit (only ProcessExited triggered rebuild).
            crate::tray::rebuild_tray(&app);
            // Clear any per-message usage that survived this turn without being
            // consumed (e.g. a thinking-only final message with no text to persist).
            // Ensures the next turn starts with a clean slate.
            let _ = latest_usage.take();
            // Metrics: persistent sessions never trigger ProcessExited
            // between turns, so per-session commit scraping must run on
            // every Result event. Idempotent on (workspace_id, commit_hash).
            claudette::metrics::capture_session_commits(
                &db_path,
                &ws_id,
                &session_id_for_capture,
                &repo_id_for_mcp,
                &wt_path,
            )
            .await;
            if !needs_attention {
                let event = if subtype == "success" {
                    crate::tray::NotificationEvent::Finished
                } else {
                    crate::tray::NotificationEvent::Error
                };
                fire_completion_notification(&db_path, &app_state.cesp_playback, event, &ws_id)
                    .await;
                notified_via_result = true;
            }

            let should_wake_background_tasks = {
                let agents = app_state.agents.read().await;
                agents
                    .get(&chat_session_id_for_stream)
                    .is_some_and(|s| !s.running_background_tasks.is_empty())
            };
            if should_wake_background_tasks {
                schedule_background_task_wake(
                    app.clone(),
                    db_path.clone(),
                    ws_id.clone(),
                    chat_session_id_for_stream.clone(),
                );
            }
            if assistant_auth_failure_seen {
                remote_control_reenable_after_result = None;
                reset_persistent_session_after_auth_failure(
                    &app,
                    &db_path,
                    &chat_session_id_for_stream,
                    spawned_pid,
                )
                .await;
                assistant_auth_failure_seen = false;
            }
            if let Some((ps, title)) = remote_control_reenable_after_result.take() {
                super::super::remote_control::reenable_remote_control_after_respawn(
                    app.clone(),
                    db_path.clone(),
                    ws_id.clone(),
                    chat_session_id_for_stream.clone(),
                    wt_path.clone(),
                    spawned_pid,
                    ps,
                    title,
                );
            }
        }

        // Track per-assistant-message cumulative usage as the CLI streams it.
        // The final MessageDelta before message_stop carries the authoritative
        // per-message total; we overwrite on every delta and consume it when the
        // assistant message is persisted below.
        if let AgentEvent::Stream(StreamEvent::Stream {
            event: InnerStreamEvent::MessageDelta { usage: Some(u) },
        }) = &event
        {
            latest_usage = Some(u.clone());
        }

        if let AgentEvent::ProcessExited(code) = &event {
            let exit_code = *code;
            let app_state = app.state::<AppState>();
            let mut agents = app_state.agents.write().await;
            // Snapshot session_id before any mutation so metrics hooks
            // below can reference the session we just finished.
            let ended_session_id: Option<String> = agents
                .get(&chat_session_id_for_stream)
                .map(|s| s.session_id.clone());
            // Track whether this exit actually belongs to the live session
            // in `agents` — if a newer turn has replaced `active_pid`, the
            // old exit is stale and we must not end the (now-new) session
            // row. Only set when we own the exit.
            let mut ended_own_session = false;
            if !got_init {
                // Failed to initialize — clear the per-session Claude
                // state so the next attempt starts fresh instead of
                // trying --resume. Must be per-session (not
                // workspace-scoped) because other tabs in this
                // workspace may still be live.
                agents.remove(&chat_session_id_for_stream);
                if let Ok(db) = Database::open(&db_path) {
                    let _ = db.clear_chat_session_state(&chat_session_id_for_stream);
                    if let Some(ref sid) = ended_session_id {
                        let _ = db.end_agent_session(sid, false);
                    }
                }
            } else if let Some(session) = agents.get_mut(&chat_session_id_for_stream)
                && session.active_pid == Some(spawned_pid)
            {
                // Only clear active_pid if it still matches the process that
                // exited. A new turn may have already replaced it.
                session.active_pid = None;
                // Process died — clear persistent session so the next turn
                // spawns a fresh one. Drop the agent-MCP bridge alongside
                // (RAII unlinks the socket file) so a subsequent spawn
                // gets a fresh socket + token rather than reusing a bridge
                // whose grandchild is gone.
                session.persistent_session = None;
                session.claude_remote_control = crate::state::ClaudeRemoteControlStatus::disabled();
                session.claude_remote_control_monitor_pid = None;
                session.mcp_bridge = None;
                // The process that owned any background tasks just died, so
                // their terminal notifications can never arrive. Drop the
                // tracking state instead of leaking phantom entries (which
                // would keep the session pinned `IdleWithBackground` and,
                // with the continue-on-timeout wake, spin a wake forever).
                // Also cleanly terminates any in-flight wake: its
                // `still_pending` check flips false on the next tick.
                session.running_background_tasks.clear();
                session.background_task_output_paths.clear();
                session.background_wake_active = false;
                ended_own_session = true;
            }
            // Close out the agent_sessions row for post-init exits too, so
            // `active_sessions` doesn't inflate and `success_rate_30d`
            // doesn't silently drop crashed sessions. Only done when our
            // PID still owned the session (stale exits are left alone).
            if got_init
                && ended_own_session
                && let Some(ref sid) = ended_session_id
                && !sid.is_empty()
                && let Ok(db) = Database::open(&db_path)
            {
                let completed_ok = exit_code == Some(0);
                let _ = db.end_agent_session(sid, completed_ok);
            }
            // Metrics: final commit scrape on process exit. This catches
            // anything that wasn't captured by the per-turn `Result`-event
            // capture below — e.g. when the process dies mid-turn before
            // emitting a `Result`. Persistent sessions normally capture
            // via the `Result` path, since their subprocess never exits
            // between turns.
            if got_init && let Some(sid) = ended_session_id.as_deref() {
                claudette::metrics::capture_session_commits(
                    &db_path,
                    &ws_id,
                    sid,
                    &repo_id_for_mcp,
                    &wt_path,
                )
                .await;
            }
            if exit_code != Some(0) && !notified_via_result {
                post_agent_auth_failure_message(
                    &app,
                    &db_path,
                    &ws_id,
                    &chat_session_id_for_stream,
                    &stderr_lines,
                );
            }
            let needs_attention_now = agents
                .get(&chat_session_id_for_stream)
                .is_some_and(|s| s.needs_attention);
            let app_state = app.state::<crate::state::AppState>();
            if !needs_attention_now && !notified_via_result {
                let event = if exit_code == Some(0) {
                    crate::tray::NotificationEvent::Finished
                } else {
                    crate::tray::NotificationEvent::Error
                };
                fire_completion_notification(&db_path, &app_state.cesp_playback, event, &ws_id)
                    .await;
            }

            drop(agents);
            crate::tray::rebuild_tray(&app);
        }
        // Persist assistant messages to DB on completion.
        // The CLI may fire multiple assistant events per turn: one with
        // thinking blocks only, then one with text. We accumulate thinking
        // and only save when we have text content to attach it to.
        if let AgentEvent::Stream(StreamEvent::Assistant { ref message }) = event {
            let full_text = extract_assistant_text(message);
            if auth_failure_message_from_assistant_text(&full_text).is_some() {
                assistant_auth_failure_seen = true;
            }

            // Accumulate thinking from this event.
            if let Some(t) = extract_event_thinking(message) {
                pending_thinking = Some(match pending_thinking.take() {
                    Some(mut existing) => {
                        existing.push_str(&t);
                        existing
                    }
                    None => t,
                });
            }

            // Only save when we have text content — attach accumulated thinking.
            if !full_text.trim().is_empty()
                && let Ok(db) = Database::open(&db_path)
            {
                let msg = build_assistant_chat_message(BuildAssistantArgs {
                    workspace_id: &ws_id,
                    chat_session_id: &chat_session_id_for_stream,
                    content: full_text,
                    thinking: pending_thinking.take(),
                    usage: latest_usage.take(),
                    created_at: now_iso(),
                });
                let msg_id = msg.id.clone();
                if db.insert_chat_message(&msg).is_ok() {
                    last_assistant_msg_id = Some(msg_id);
                }
            }
        }

        // Update cost/duration on result events, then create a checkpoint.
        if let AgentEvent::Stream(StreamEvent::Result {
            total_cost_usd,
            duration_ms,
            usage,
            ..
        }) = &event
        {
            if let Ok(db) = Database::open(&db_path)
                && let Some(ref msg_id) = last_assistant_msg_id
            {
                if let Some(usage) = usage {
                    let usage = assistant_usage_fields_from_result(usage);
                    let _ = db.update_chat_message_usage_if_missing(
                        msg_id,
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cache_read_input_tokens,
                        usage.cache_creation_input_tokens,
                    );
                }
                if let (Some(cost), Some(dur)) = (total_cost_usd, duration_ms) {
                    let _ = db.update_chat_message_cost(msg_id, *cost, *dur);
                }
            }

            let anchor_msg_id = last_assistant_msg_id.as_deref().unwrap_or(&user_msg_id);
            if let Some(cp) = create_turn_checkpoint(CheckpointArgs {
                db_path: &db_path,
                workspace_id: &ws_id,
                chat_session_id: &chat_session_id_for_stream,
                anchor_msg_id,
                worktree_path: &wt_path,
                created_at: now_iso(),
            })
            .await
            {
                let payload = serde_json::json!({
                    "workspace_id": &ws_id,
                    "chat_session_id": &chat_session_id_for_stream,
                    "checkpoint": &cp,
                });
                let _ = app.emit("checkpoint-created", &payload);
            }
        }

        let payload = AgentStreamPayload {
            workspace_id: ws_id.clone(),
            chat_session_id: chat_session_id_for_stream.clone(),
            event,
        };
        let _ = app.emit("agent-stream", &payload);
    }
    if !saw_turn_end {
        release_turn_without_result(&app, &ws_id, &chat_session_id_for_stream, spawned_pid).await;
    }
}

/// The turn's receiver closed without a `result` or process exit: clear
/// `active_pid` if this turn still owns it and send the frontend the `result`
/// it goes Idle on, so the session does not stay Running.
async fn release_turn_without_result(
    app: &AppHandle,
    ws_id: &str,
    chat_session_id: &str,
    spawned_pid: u32,
) {
    let released = {
        let app_state = app.state::<AppState>();
        let mut agents = app_state.agents.write().await;
        match agents.get_mut(chat_session_id) {
            Some(session) if session.active_pid == Some(spawned_pid) => {
                session.active_pid = None;
                true
            }
            _ => false,
        }
    };
    tracing::warn!(
        target: "claudette::chat",
        chat_session_id = %chat_session_id,
        pid = spawned_pid,
        released,
        "turn stream ended without a result"
    );
    if !released {
        // Another turn owns the session now; an Idle signal would end it.
        return;
    }
    crate::tray::rebuild_tray(app);
    let payload = AgentStreamPayload {
        workspace_id: ws_id.to_string(),
        chat_session_id: chat_session_id.to_string(),
        event: lost_result_event(),
    };
    let _ = app.emit("agent-stream", &payload);
}

/// Stand-in for a `result` the bridge never received.
fn lost_result_event() -> AgentEvent {
    AgentEvent::Stream(StreamEvent::Result {
        subtype: "error_during_execution".to_string(),
        result: None,
        total_cost_usd: None,
        duration_ms: None,
        usage: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frontend (desktop and mobile) goes Idle on a forwarded `result`;
    /// the synthetic one sent when a turn's `result` was lost must serialize
    /// exactly like a real one.
    #[test]
    fn lost_result_event_serializes_as_a_stream_result() {
        let value = serde_json::to_value(lost_result_event()).unwrap();
        assert_eq!(value["Stream"]["type"], "result");
        assert_eq!(value["Stream"]["subtype"], "error_during_execution");
    }
}
