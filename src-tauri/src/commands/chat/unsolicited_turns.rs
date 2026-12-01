//! Claims the turns the Claude CLI starts on its own — typically after a
//! background task (Bash, `Agent`, `Workflow`) completes while the chat is
//! idle — and runs each one through the same bridge as a local turn, so it is
//! streamed, persisted, checkpointed and notified.
//!
//! Detection lives in `claudette::agent::turn_arbiter`; this module is the
//! session-level consumer of `AgentSession::take_unsolicited_turns`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};

use claudette::agent::{AgentSession, TaskNotificationTrigger, UnsolicitedTurn};
use claudette::db::Database;
use claudette::model::{ChatMessage, ChatRole};

use crate::state::{AgentSessionState, AppState};

use super::now_iso;
use super::send::{
    TurnBridgeCtx, apply_task_notification_status, run_turn_bridge, team_agent_session_tabs_enabled,
};

/// Prefix of the System row persisted as the anchor of a CLI-started turn.
/// The JSON payload is either `{"kind":"task_notification","tasks":[…]}` or
/// `{"kind":"resumed"}` when no top-level task explains the turn.
pub(crate) const TASK_NOTIFICATION_PREFIX: &str = "TASK_NOTIFICATION:";

/// Upper bound on how long a claim waits for the previous turn's consumer to
/// release `active_pid` (it clears it asynchronously after `result`).
const PREVIOUS_TURN_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const PREVIOUS_TURN_RELEASE_POLL: Duration = Duration::from_millis(50);

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UnsolicitedTurnStartedPayload<'a> {
    workspace_id: &'a str,
    chat_session_id: &'a str,
}

/// Whether CLI-started turns of process `pid` are claimed by this module's
/// listener (and so may absorb a folded local send).
pub(crate) fn listener_owns_unsolicited_turns(session: &AgentSessionState, pid: u32) -> bool {
    listener_owns(
        session.unsolicited_turn_listener_pid,
        session.claude_remote_control_monitor_pid,
        pid,
    )
}

fn listener_owns(
    listener_pid: Option<u32>,
    remote_control_monitor_pid: Option<u32>,
    pid: u32,
) -> bool {
    // TODO(next commit): the Remote Control monitor still claims remote-origin
    // turns on its own. Until it is generalized onto this listener, leave every
    // CLI-started turn of a monitored process to today's behavior so the two
    // never claim the same turn.
    listener_pid == Some(pid) && remote_control_monitor_pid != Some(pid)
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
    let UnsolicitedTurn { handle, trigger } = turn;
    // Drop turns this listener must not claim right away (stale process,
    // Remote Control monitor) instead of after the release wait.
    if !claimable(app, chat_session_id, pid).await {
        return;
    }
    wait_for_previous_turn_release(app, chat_session_id, pid).await;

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
    persist_turn_anchor(
        app,
        db_path,
        workspace_id,
        chat_session_id,
        anchor_id.clone(),
        marker,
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
    run_turn_bridge(ctx, handle.event_rx).await;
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

/// The previous turn's consumer clears `active_pid` asynchronously after its
/// `result`; claiming before that would let it flip this turn to idle.
async fn wait_for_previous_turn_release(app: &AppHandle, chat_session_id: &str, pid: u32) {
    let deadline = tokio::time::Instant::now() + PREVIOUS_TURN_RELEASE_TIMEOUT;
    loop {
        let busy = {
            let app_state = app.state::<AppState>();
            let agents = app_state.agents.read().await;
            agents
                .get(chat_session_id)
                .is_some_and(|session| session.active_pid == Some(pid))
        };
        if !busy || tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(PREVIOUS_TURN_RELEASE_POLL).await;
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

/// Persist the System row that anchors an automatic turn (there is no user
/// message to anchor it) and push it to the frontend.
pub(crate) fn persist_turn_anchor(
    app: &AppHandle,
    db_path: &Path,
    workspace_id: &str,
    chat_session_id: &str,
    anchor_id: String,
    marker: String,
) {
    let msg = ChatMessage {
        id: anchor_id,
        workspace_id: workspace_id.to_string(),
        chat_session_id: chat_session_id.to_string(),
        role: ChatRole::System,
        content: marker,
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
    fn listener_owns_only_its_process_without_remote_control_monitor() {
        assert!(listener_owns(Some(7), None, 7));
        assert!(listener_owns(Some(7), Some(3), 7));
        assert!(!listener_owns(Some(7), Some(7), 7));
        assert!(!listener_owns(Some(3), None, 7));
        assert!(!listener_owns(None, None, 7));
    }
}
