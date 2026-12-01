import { useTranslation } from "react-i18next";
import { Zap } from "lucide-react";
import type { TaskNotificationSentinel } from "../../utils/compactionSentinel";
import styles from "./CompactionDivider.module.css";

interface BackgroundTaskDividerProps {
  notification: TaskNotificationSentinel;
}

/**
 * Timeline divider for a turn the CLI started on its own, e.g. after a
 * background Bash/Agent task finished. One line per finished task, or a
 * generic "resumed" line when no task details are known.
 */
export function BackgroundTaskDivider({ notification }: BackgroundTaskDividerProps) {
  const { t } = useTranslation("chat");
  const labels =
    notification.kind === "resumed"
      ? [
          t("background_task_resumed", {
            defaultValue: "Resumed after a background task",
          }),
        ]
      : notification.tasks.map((task) => {
          const status = task.status ?? "completed";
          const head =
            status === "completed"
              ? t("background_task_finished", {
                  defaultValue: "Background task finished",
                })
              : t("background_task_ended", {
                  status,
                  defaultValue: "Background task {{status}}",
                });
          return task.summary ? `${head} — ${task.summary}` : head;
        });

  return (
    <>
      {labels.map((label, i) => (
        <div className={styles.divider} title={label} key={i}>
          <span className={styles.line} aria-hidden="true" />
          <span className={styles.content}>
            <Zap size={14} aria-hidden="true" />
            <span>{label}</span>
          </span>
          <span className={styles.line} aria-hidden="true" />
        </div>
      ))}
    </>
  );
}
