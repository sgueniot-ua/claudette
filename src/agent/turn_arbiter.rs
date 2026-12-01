//! Classifies every turn of a persistent Claude CLI process as either started
//! by Claudette (a stdin send) or started by the CLI on its own (background
//! task completion, Remote Control, …).
//!
//! The stdout reader feeds [`TurnArbiter::observe`] with each event *before*
//! broadcasting it, and every stdin send registers itself under the same lock
//! *before* writing, so the classification follows stream order exactly.
//!
//! Observed CLI behavior (2.1.332) this relies on:
//! - every turn, local or automatic, opens with a top-level `system/init`;
//!   subagents never emit `init`, but they do stream events while the parent
//!   is idle, so "first event while idle" is not a usable start marker;
//! - a turn ends with a top-level `result`;
//! - with `--replay-user-messages` a stdin prompt is echoed back as a `user`
//!   event carrying the uuid Claudette wrote; `/compact` has no echo;
//! - a stdin prompt written while a turn runs is folded into that turn.

use serde::Serialize;

use super::process::AgentEvent;
use super::types::StreamEvent;
use super::workflow_progress::is_terminal_task_status;

/// Who started the turn currently in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOrigin {
    /// A stdin send from Claudette (user prompt, wake, `/compact`, …).
    Local,
    /// The CLI started the turn without a pending local send.
    Unsolicited,
}

/// A terminal top-level `task_notification` seen while no turn was running —
/// the likely reason the CLI started an unsolicited turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskNotificationTrigger {
    pub task_id: String,
    pub tool_use_id: Option<String>,
    pub status: String,
    pub summary: Option<String>,
    pub output_file: Option<String>,
}

/// A turn start detected by [`TurnArbiter::observe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStart {
    Local,
    Unsolicited {
        /// Terminal task notifications buffered since the previous turn.
        trigger: Vec<TaskNotificationTrigger>,
    },
}

/// Outcome of registering a local send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalSend {
    /// The send will start (or has been attributed to) a local turn.
    Started,
    /// The send was written while an unsolicited turn runs: the CLI folds it
    /// into that turn, so it gets no turn of its own.
    Folded,
}

#[derive(Debug)]
struct PendingLocal {
    uuid: String,
    seq: u64,
}

/// Pure per-process turn classifier. See the module docs.
#[derive(Debug, Default)]
pub struct TurnArbiter {
    in_turn: Option<TurnOrigin>,
    pending_local: Vec<PendingLocal>,
    next_seq: u64,
    turn_start_seq: u64,
    buffered_notifications: Vec<TaskNotificationTrigger>,
    unsolicited_turns_started: u64,
    /// Whether the unsolicited turn in progress was handed to a listener
    /// that consumes it. Only then may a send fold into it.
    unsolicited_handed: bool,
    /// First top-level user echo with a uuid Claudette did not write, seen
    /// while idle: Remote Control can relay its message before the `init` of
    /// the turn that answers it.
    idle_foreign_echo: Option<StreamEvent>,
    /// True while the anchor of the unsolicited turn in progress is still
    /// being looked for in its first events.
    anchor_scan: bool,
    /// Anchor decision not yet taken by [`Self::take_anchor_decision`].
    anchor_decision: Option<Option<StreamEvent>>,
}

impl TurnArbiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a local stdin send before it is written.
    ///
    /// With `allow_fold`, a send made while an unsolicited turn that was
    /// handed to a listener runs is not registered and returns
    /// [`LocalSend::Folded`]. Otherwise the send is registered: the caller
    /// attaches a per-turn receiver, which consumes the rest of a running
    /// unsolicited turn nobody else consumes.
    pub fn register_local(&mut self, uuid: &str, allow_fold: bool) -> LocalSend {
        if allow_fold && self.in_turn == Some(TurnOrigin::Unsolicited) && self.unsolicited_handed {
            return LocalSend::Folded;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.pending_local.push(PendingLocal {
            uuid: uuid.to_string(),
            seq,
        });
        LocalSend::Started
    }

    /// Forget a registration whose stdin write failed.
    pub fn unregister_local(&mut self, uuid: &str) {
        self.pending_local.retain(|pending| pending.uuid != uuid);
    }

    /// Feed one event, in stream order, before it is broadcast.
    ///
    /// `top_level` must be false when the raw line carries a non-null
    /// `parent_tool_use_id` (a subagent event). It is consulted for `init`,
    /// `result`, and the user / assistant / partial events that decide the
    /// anchor of an unsolicited turn.
    pub fn observe(&mut self, event: &AgentEvent, top_level: bool) -> Option<TurnStart> {
        let event = match event {
            AgentEvent::ProcessExited(_) => {
                let scanning = self.anchor_scan;
                *self = Self::default();
                if scanning {
                    self.anchor_decision = Some(None);
                }
                return None;
            }
            AgentEvent::Stderr(_) => return None,
            AgentEvent::Stream(event) => event,
        };
        if top_level {
            self.scan_for_anchor(event);
        }
        match event {
            StreamEvent::System { subtype, .. } if subtype == "init" => {
                if !top_level || self.in_turn.is_some() {
                    return None;
                }
                self.turn_start_seq = self.next_seq;
                self.unsolicited_handed = false;
                let idle_echo = self.idle_foreign_echo.take();
                if self.pending_local.is_empty() {
                    self.in_turn = Some(TurnOrigin::Unsolicited);
                    self.unsolicited_turns_started += 1;
                    // A message relayed before `init` anchors the turn at
                    // once; otherwise look for one in the turn's first events.
                    match idle_echo {
                        Some(echo) => self.anchor_decision = Some(Some(echo)),
                        None => self.anchor_scan = true,
                    }
                    Some(TurnStart::Unsolicited {
                        trigger: std::mem::take(&mut self.buffered_notifications),
                    })
                } else {
                    self.in_turn = Some(TurnOrigin::Local);
                    self.buffered_notifications.clear();
                    Some(TurnStart::Local)
                }
            }
            StreamEvent::System {
                subtype,
                task_id: Some(task_id),
                tool_use_id,
                status: Some(status),
                summary,
                output_file,
                ..
            } if subtype == "task_notification"
                && self.in_turn.is_none()
                && is_terminal_task_status(status) =>
            {
                self.buffered_notifications.push(TaskNotificationTrigger {
                    task_id: task_id.clone(),
                    tool_use_id: tool_use_id.clone(),
                    status: status.clone(),
                    summary: summary.clone(),
                    output_file: output_file.clone(),
                });
                None
            }
            StreamEvent::User {
                uuid: Some(uuid), ..
            } => {
                if self.is_foreign_echo(event, top_level) && self.in_turn.is_none() {
                    self.idle_foreign_echo.get_or_insert_with(|| event.clone());
                }
                self.unregister_local(uuid);
                None
            }
            StreamEvent::Result { .. } => {
                if self.in_turn.take().is_some() {
                    // Drop sends registered before this turn started: they
                    // were consumed by it (a `/compact` has no echo to
                    // remove it earlier). Later ones belong to the next turn.
                    let cutoff = self.turn_start_seq;
                    self.pending_local.retain(|pending| pending.seq >= cutoff);
                } else if top_level && !self.pending_local.is_empty() {
                    // The CLI answered a send without opening a turn: its
                    // receiver took this `result` and finished. Keeping the
                    // registration would misread the next CLI-started turn
                    // as local and leave it without a consumer.
                    self.pending_local.remove(0);
                }
                None
            }
            _ => None,
        }
    }

    /// A top-level, non-synthetic user event whose uuid is not a pending
    /// local send: a candidate Remote Control message. (Echoes of sends whose
    /// registration is gone, e.g. steers, are filtered out by the consumer.)
    fn is_foreign_echo(&self, event: &StreamEvent, top_level: bool) -> bool {
        match event {
            StreamEvent::User {
                uuid: Some(uuid),
                is_synthetic: false,
                ..
            } => top_level && !self.pending_local.iter().any(|p| &p.uuid == uuid),
            _ => false,
        }
    }

    /// While the anchor of an unsolicited turn is undecided, a foreign echo
    /// decides it; the first top-level output (assistant message, partial
    /// message, `result`) ends the scan without one. Only called for
    /// top-level events: subagent events never decide.
    fn scan_for_anchor(&mut self, event: &StreamEvent) {
        if !self.anchor_scan {
            return;
        }
        let decision = match event {
            StreamEvent::User { .. } if self.is_foreign_echo(event, true) => Some(event.clone()),
            StreamEvent::Assistant { .. }
            | StreamEvent::Stream { .. }
            | StreamEvent::Result { .. } => None,
            _ => return,
        };
        self.anchor_scan = false;
        self.anchor_decision = Some(decision);
    }

    /// The anchor decision for the unsolicited turn in progress, once made:
    /// `Some(Some(echo))` when a foreign user echo opens it, `Some(None)` when
    /// none does. Returned once.
    pub fn take_anchor_decision(&mut self) -> Option<Option<StreamEvent>> {
        self.anchor_decision.take()
    }

    /// Record that the unsolicited turn just started was handed to a
    /// listener. Call under the same lock as the [`Self::observe`] that
    /// started it, so no send can be classified in between.
    pub fn mark_unsolicited_handed(&mut self) {
        if self.in_turn == Some(TurnOrigin::Unsolicited) {
            self.unsolicited_handed = true;
        }
    }

    pub fn in_turn(&self) -> Option<TurnOrigin> {
        self.in_turn
    }

    /// Number of unsolicited turns started since the process spawned.
    pub fn unsolicited_turns_started(&self) -> u64 {
        self.unsolicited_turns_started
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::types::parse_stream_line;

    fn ev(line: &str) -> AgentEvent {
        if line == "exit" {
            return AgentEvent::ProcessExited(Some(0));
        }
        AgentEvent::Stream(parse_stream_line(line).expect("fixture line parses"))
    }

    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s1"}"#;
    const RESULT: &str = r#"{"type":"result","subtype":"success","result":"ok"}"#;
    const ASSISTANT: &str =
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;

    fn echo(uuid: &str) -> String {
        format!(
            r#"{{"type":"user","message":{{"role":"user","content":"prompt"}},"uuid":"{uuid}","isReplay":true}}"#
        )
    }

    fn task_notification(task_id: &str, status: &str, summary: &str) -> String {
        format!(
            r#"{{"type":"system","subtype":"task_notification","task_id":"{task_id}","tool_use_id":"toolu_{task_id}","status":"{status}","summary":"{summary}","output_file":"/tmp/{task_id}.out"}}"#
        )
    }

    /// Fixtures are compact JSON, so a quoted value means a subagent event.
    fn top_level(line: &str) -> bool {
        !line.contains(r#""parent_tool_use_id":""#)
    }

    /// Feed lines; return every turn start observed, in order.
    fn feed(arbiter: &mut TurnArbiter, lines: &[&str]) -> Vec<TurnStart> {
        lines
            .iter()
            .filter_map(|line| arbiter.observe(&ev(line), top_level(line)))
            .collect()
    }

    /// Feed lines; return the anchor decision of the unsolicited turn, as the
    /// uuid of the chosen echo, once it is made.
    fn anchor_after(arbiter: &mut TurnArbiter, lines: &[&str]) -> Option<Option<String>> {
        let mut decision = None;
        for line in lines {
            arbiter.observe(&ev(line), top_level(line));
            if let Some(made) = arbiter.take_anchor_decision() {
                assert!(decision.is_none(), "anchor decided twice");
                decision = Some(made.map(|event| match event {
                    StreamEvent::User { uuid, .. } => uuid.unwrap_or_default(),
                    other => panic!("anchor is not a user event: {other:?}"),
                }));
            }
        }
        decision
    }

    const SUBAGENT_ASSISTANT: &str = r#"{"type":"assistant","parent_tool_use_id":"toolu_a1","message":{"content":[{"type":"text","text":"working"}]}}"#;
    const SUBAGENT_USER: &str = r#"{"type":"user","parent_tool_use_id":"toolu_a1","uuid":"sub-1","message":{"role":"user","content":"sub prompt"}}"#;
    const PARTIAL: &str =
        r#"{"type":"stream_event","event":{"type":"message_start","message":{}}}"#;

    /// Run a complete local turn `uuid` (registered while idle).
    fn local_turn(arbiter: &mut TurnArbiter, uuid: &str) {
        assert_eq!(arbiter.register_local(uuid, true), LocalSend::Started);
        let echo = echo(uuid);
        assert_eq!(
            feed(arbiter, &[INIT, &echo, ASSISTANT, RESULT]),
            vec![TurnStart::Local]
        );
        assert_eq!(arbiter.in_turn(), None);
    }

    #[test]
    fn local_send_classifies_next_init_as_local() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
        assert_eq!(arbiter.in_turn(), Some(TurnOrigin::Local));
        assert_eq!(arbiter.observe(&ev(&echo("u1")), true), None);
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert_eq!(arbiter.in_turn(), None);
        assert_eq!(arbiter.unsolicited_turns_started(), 0);
    }

    /// Real run: background Bash completes after the turn that launched it.
    #[test]
    fn background_bash_completion_starts_an_unsolicited_turn() {
        let mut arbiter = TurnArbiter::new();
        local_turn(&mut arbiter, "u1");
        let notification = task_notification("b1", "completed", "Command finished");
        let starts = feed(
            &mut arbiter,
            &[
                r#"{"type":"system","subtype":"task_updated","task_id":"b1"}"#,
                &notification,
                r#"{"type":"system","subtype":"background_tasks_changed"}"#,
                INIT,
                ASSISTANT,
            ],
        );
        assert_eq!(
            starts,
            vec![TurnStart::Unsolicited {
                trigger: vec![TaskNotificationTrigger {
                    task_id: "b1".to_string(),
                    tool_use_id: Some("toolu_b1".to_string()),
                    status: "completed".to_string(),
                    summary: Some("Command finished".to_string()),
                    output_file: Some("/tmp/b1.out".to_string()),
                }],
            }]
        );
        assert_eq!(arbiter.in_turn(), Some(TurnOrigin::Unsolicited));
        assert_eq!(arbiter.unsolicited_turns_started(), 1);
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert_eq!(arbiter.in_turn(), None);
    }

    /// Real run: two background `Agent`s. Their subagent events stream while
    /// the parent is idle and must not start a turn; each completion is then
    /// answered by its own top-level `init`.
    #[test]
    fn background_agents_idle_subagent_events_do_not_start_turns() {
        let mut arbiter = TurnArbiter::new();
        local_turn(&mut arbiter, "u1");
        let subagent_assistant = r#"{"type":"assistant","parent_tool_use_id":"toolu_a1","message":{"content":[{"type":"text","text":"working"}]}}"#;
        let subagent_tool_result = r#"{"type":"user","parent_tool_use_id":"toolu_a1","uuid":"sub-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_x","content":"ok"}]}}"#;
        let a1_done = task_notification("a1", "completed", "Agent one done");
        let a2_done = task_notification("a2", "completed", "Agent two done");
        let starts = feed(
            &mut arbiter,
            &[
                subagent_assistant,
                subagent_tool_result,
                subagent_assistant,
                &a1_done,
                INIT,
                ASSISTANT,
                RESULT,
                subagent_assistant,
                &a2_done,
                INIT,
                ASSISTANT,
                RESULT,
            ],
        );
        assert_eq!(starts.len(), 2);
        assert!(
            matches!(&starts[0], TurnStart::Unsolicited { trigger } if trigger.len() == 1 && trigger[0].task_id == "a1")
        );
        assert!(
            matches!(&starts[1], TurnStart::Unsolicited { trigger } if trigger.len() == 1 && trigger[0].task_id == "a2")
        );
        assert_eq!(arbiter.unsolicited_turns_started(), 2);
        assert_eq!(arbiter.in_turn(), None);
    }

    #[test]
    fn init_carrying_parent_tool_use_id_never_starts_a_turn() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.observe(&ev(INIT), false), None);
        assert_eq!(arbiter.in_turn(), None);
        assert_eq!(arbiter.unsolicited_turns_started(), 0);
    }

    /// Real run: a stdin message sent mid-turn is folded into the running
    /// turn — one `init`, the echo, one `result`.
    #[test]
    fn send_during_unsolicited_turn_is_folded() {
        let mut arbiter = TurnArbiter::new();
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
        arbiter.mark_unsolicited_handed();
        assert_eq!(arbiter.register_local("u2", true), LocalSend::Folded);
        assert_eq!(
            feed(&mut arbiter, &[&echo("u2"), ASSISTANT, RESULT]),
            vec![]
        );
        assert_eq!(arbiter.in_turn(), None);
    }

    /// A fold that reaches the CLI after the unsolicited turn ended runs as
    /// its own turn. Nothing holds a local receiver for it, so it must be
    /// classified Unsolicited (and claimed by the listener), not Local.
    #[test]
    fn late_fold_runs_as_an_unsolicited_turn() {
        let mut arbiter = TurnArbiter::new();
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
        arbiter.mark_unsolicited_handed();
        assert_eq!(arbiter.register_local("u2", true), LocalSend::Folded);
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
    }

    /// Nobody consumes an unsolicited turn that was not handed to a listener:
    /// a send folded into it would vanish. It gets its own receiver instead,
    /// which consumes the rest of that turn.
    #[test]
    fn send_during_an_unhanded_unsolicited_turn_is_not_folded() {
        let mut arbiter = TurnArbiter::new();
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
        assert_eq!(arbiter.register_local("u2", true), LocalSend::Started);
    }

    /// Being handed is per turn: the next unsolicited turn starts unhanded.
    #[test]
    fn handed_flag_does_not_leak_into_the_next_turn() {
        let mut arbiter = TurnArbiter::new();
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
        arbiter.mark_unsolicited_handed();
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
        assert_eq!(arbiter.register_local("u3", true), LocalSend::Started);
    }

    #[test]
    fn send_without_fold_permission_registers_even_during_unsolicited_turn() {
        let mut arbiter = TurnArbiter::new();
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
        assert_eq!(arbiter.register_local("u2", false), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
    }

    /// Boundary race: result N is observed, Claudette registers a send, and
    /// the next init belongs to that send even though the turn-N consumer may
    /// not have cleared `active_pid` yet.
    #[test]
    fn send_registered_right_after_result_owns_the_next_init() {
        let mut arbiter = TurnArbiter::new();
        local_turn(&mut arbiter, "u1");
        assert_eq!(arbiter.register_local("u2", true), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
    }

    /// Registered while turn N is still streaming (the reader has not yet
    /// observed result N): the registration must survive result N.
    #[test]
    fn send_registered_during_local_turn_survives_its_result() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
        assert_eq!(arbiter.register_local("u2", true), LocalSend::Started);
        assert_eq!(feed(&mut arbiter, &[&echo("u1"), RESULT]), vec![]);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
    }

    /// `/compact` has no echo: its registration is dropped by the result of
    /// the turn it started, so a later CLI-started turn is still Unsolicited.
    #[test]
    fn compact_without_echo_does_not_leak_into_later_turns() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("compact", true), LocalSend::Started);
        let starts = feed(
            &mut arbiter,
            &[
                INIT,
                r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":10,"post_tokens":5,"duration_ms":1}}"#,
                RESULT,
                INIT,
            ],
        );
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0], TurnStart::Local);
        assert!(matches!(starts[1], TurnStart::Unsolicited { .. }));
    }

    #[test]
    fn process_exit_resets_all_state() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
        let notification = task_notification("b1", "completed", "x");
        arbiter.observe(&ev(&notification), true);
        assert_eq!(arbiter.register_local("u2", true), LocalSend::Started);
        assert_eq!(
            arbiter.observe(&AgentEvent::ProcessExited(Some(0)), true),
            None
        );
        assert_eq!(arbiter.in_turn(), None);
        assert_eq!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { trigger: vec![] })
        );
    }

    /// Remote Control-like turn: an init with no pending local send, then a
    /// replayed prompt whose uuid Claudette never wrote.
    #[test]
    fn remote_like_turn_with_unknown_echo_is_unsolicited() {
        let mut arbiter = TurnArbiter::new();
        let starts = feed(&mut arbiter, &[INIT, &echo("remote-uuid"), ASSISTANT]);
        assert_eq!(starts, vec![TurnStart::Unsolicited { trigger: vec![] }]);
        assert_eq!(arbiter.in_turn(), Some(TurnOrigin::Unsolicited));
    }

    /// Remote Control echo written while idle, before the CLI's `init`.
    #[test]
    fn remote_echo_before_init_anchors_the_turn() {
        let mut arbiter = TurnArbiter::new();
        let remote = echo("remote-1");
        assert_eq!(
            anchor_after(&mut arbiter, &[&remote, INIT, ASSISTANT]),
            Some(Some("remote-1".to_string()))
        );
    }

    /// Remote Control echo after `init` and after other events.
    #[test]
    fn remote_echo_after_init_and_system_events_anchors_the_turn() {
        let mut arbiter = TurnArbiter::new();
        let remote = echo("remote-1");
        assert_eq!(
            anchor_after(
                &mut arbiter,
                &[
                    INIT,
                    r#"{"type":"system","subtype":"status","status":"requesting"}"#,
                    &remote,
                    ASSISTANT,
                ],
            ),
            Some(Some("remote-1".to_string()))
        );
    }

    /// Subagent events never decide: not their echo-like user events, not
    /// their assistant events, before or after `init`.
    #[test]
    fn subagent_events_never_decide_the_anchor() {
        let mut arbiter = TurnArbiter::new();
        let remote = echo("remote-1");
        assert_eq!(
            anchor_after(
                &mut arbiter,
                &[
                    SUBAGENT_USER,
                    INIT,
                    SUBAGENT_ASSISTANT,
                    SUBAGENT_USER,
                    &remote,
                    ASSISTANT,
                ],
            ),
            Some(Some("remote-1".to_string()))
        );
    }

    /// No echo before the first top-level assistant output: the scan stops
    /// there with no anchor echo (the turn gets the marker row).
    #[test]
    fn anchor_scan_stops_at_the_first_top_level_output() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(anchor_after(&mut arbiter, &[INIT, PARTIAL]), Some(None));
        let mut arbiter = TurnArbiter::new();
        let late = echo("late");
        assert_eq!(
            anchor_after(&mut arbiter, &[INIT, ASSISTANT, &late, RESULT]),
            Some(None)
        );
        let mut arbiter = TurnArbiter::new();
        assert_eq!(anchor_after(&mut arbiter, &[INIT, RESULT]), Some(None));
        let mut arbiter = TurnArbiter::new();
        assert_eq!(
            anchor_after(&mut arbiter, &[INIT, "exit"]),
            Some(None),
            "process exit ends the scan"
        );
    }

    /// Echoes of Claudette's own sends are never anchor candidates.
    #[test]
    fn local_echo_is_not_an_anchor_candidate() {
        let mut arbiter = TurnArbiter::new();
        // A send registered without fold while an unsolicited turn runs.
        assert_eq!(anchor_after(&mut arbiter, &[INIT]), None);
        assert_eq!(arbiter.register_local("u1", false), LocalSend::Started);
        let local = echo("u1");
        assert_eq!(anchor_after(&mut arbiter, &[&local, ASSISTANT]), Some(None));
    }

    /// An idle echo is remembered only until the next turn: a local turn
    /// discards it, so it cannot anchor a later unsolicited turn.
    #[test]
    fn idle_echo_is_discarded_by_a_local_turn() {
        let mut arbiter = TurnArbiter::new();
        let remote = echo("remote-1");
        let local = echo("u1");
        assert_eq!(anchor_after(&mut arbiter, &[&remote]), None);
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(
            anchor_after(&mut arbiter, &[INIT, &local, ASSISTANT, RESULT]),
            None,
            "a local turn has no anchor decision"
        );
        assert_eq!(anchor_after(&mut arbiter, &[INIT, ASSISTANT]), Some(None));
    }

    #[test]
    fn unregister_after_failed_write_keeps_next_turn_unsolicited() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        arbiter.unregister_local("u1");
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
    }

    #[test]
    fn only_terminal_notifications_between_turns_are_buffered() {
        let mut arbiter = TurnArbiter::new();
        let running = task_notification("b1", "running", "still going");
        let in_turn_done = task_notification("b2", "completed", "inside a turn");
        let idle_done = task_notification("b3", "failed", "boom");
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        let starts = feed(
            &mut arbiter,
            &[INIT, &in_turn_done, RESULT, &running, &idle_done, INIT],
        );
        assert_eq!(starts.len(), 2);
        let TurnStart::Unsolicited { trigger } = &starts[1] else {
            panic!("second turn must be unsolicited");
        };
        assert_eq!(
            trigger
                .iter()
                .map(|t| t.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b3"]
        );
    }

    #[test]
    fn local_turn_start_discards_buffered_notifications() {
        let mut arbiter = TurnArbiter::new();
        let done = task_notification("b1", "completed", "x");
        arbiter.observe(&ev(&done), true);
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(feed(&mut arbiter, &[INIT, RESULT]), vec![TurnStart::Local]);
        assert_eq!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { trigger: vec![] })
        );
    }

    /// A send the CLI answered without an `init` (its per-turn receiver got
    /// that `result` and finished) is consumed: the oldest pending send is
    /// dropped, so the next CLI-started turn is not misread as local and left
    /// without a consumer.
    #[test]
    fn result_without_init_drops_the_oldest_pending_send() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
    }

    #[test]
    fn result_without_init_keeps_younger_pending_sends() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(arbiter.register_local("u2", true), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
        assert_eq!(arbiter.observe(&ev(&echo("u2")), true), None);
        assert_eq!(arbiter.observe(&ev(RESULT), true), None);
        assert!(matches!(
            arbiter.observe(&ev(INIT), true),
            Some(TurnStart::Unsolicited { .. })
        ));
    }

    #[test]
    fn subagent_result_without_init_keeps_pending_sends() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(arbiter.observe(&ev(RESULT), false), None);
        assert_eq!(arbiter.observe(&ev(INIT), true), Some(TurnStart::Local));
    }

    #[test]
    fn init_during_a_turn_is_ignored() {
        let mut arbiter = TurnArbiter::new();
        assert_eq!(arbiter.register_local("u1", true), LocalSend::Started);
        assert_eq!(
            feed(&mut arbiter, &[INIT, INIT, RESULT]),
            vec![TurnStart::Local]
        );
    }
}
