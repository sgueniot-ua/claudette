import { useState, type FocusEvent, type KeyboardEvent } from "react";
import { ChevronRight, GitFork } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useTaskTrackerWithHistory } from "../../hooks/useTaskTracker";
import { useAppStore } from "../../stores/useAppStore";
import { subagentStatusKey } from "../right-sidebar/SubagentDetails";
import styles from "./SubagentSummaryButton.module.css";

export function SubagentSummaryButton({ sessionId, workspaceId }: { sessionId: string; workspaceId: string }) {
  const { t } = useTranslation("sidebar");
  const { subagents, history } = useTaskTrackerWithHistory(sessionId);
  const [listOpen, setListOpen] = useState(false);
  const count = subagents.length + history.filter((run) => run.agent).length;
  if (!count) return null;
  const running = subagents.length;
  const awaiting = subagents.filter((run) => run.status === "needs_approval").length;
  const open = () => {
    const store = useAppStore.getState();
    store.setRightSidebarTabForWorkspace(workspaceId, "tasks");
    if (!store.rightSidebarVisible) store.toggleRightSidebar();
  };
  const reveal = (runId: string) => {
    useAppStore.getState().revealSubagentInTasks(workspaceId, sessionId, runId);
    setListOpen(false);
  };
  const closeOnBlur = (event: FocusEvent<HTMLDivElement>) => {
    if (!event.currentTarget.contains(event.relatedTarget)) setListOpen(false);
  };
  const closeOnEscape = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key === "Escape") setListOpen(false);
  };
  return (
    <div
      className={styles.wrapper}
      onMouseEnter={() => setListOpen(true)}
      onMouseLeave={() => setListOpen(false)}
      onFocus={() => setListOpen(true)}
      onBlur={closeOnBlur}
      onKeyDown={closeOnEscape}
    >
      <button type="button" className={styles.summary} onClick={open} title={t("agent_view_tasks")}>
        <GitFork size={14} aria-hidden="true" />
        <span>{t("agent_count", { count })}</span>
        {running > 0 && (
          <>
            <span aria-hidden="true">·</span>
            <span>{t("agent_running_count", { count: running })}</span>
          </>
        )}
        {awaiting > 0 && <span className={styles.attention}>{t("agent_approval_count", { count: awaiting })}</span>}
        <ChevronRight size={14} aria-hidden="true" />
      </button>
      {listOpen && running > 0 && (
        <div className={styles.popover} role="group" aria-label={t("agent_running_list_aria")}>
          <div className={styles.popoverTitle}>{t("agent_running_list_title")}</div>
          {subagents.map((run) => {
            const status = t(subagentStatusKey(run.agent?.status ?? run.status ?? ""));
            return (
              <button
                key={run.id}
                type="button"
                className={styles.row}
                aria-label={t("agent_running_row_aria", { label: run.label, status })}
                onClick={() => reveal(run.id)}
              >
                <span className={styles.rowLabel}>{run.label}</span>
                {run.agent?.subagentType && <span className={styles.rowType}>{run.agent.subagentType}</span>}
                <span className={styles.rowStatus}>{status}</span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}
