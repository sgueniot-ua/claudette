import type { ChatMessage } from "../types/chat";

/**
 * A single compaction event reconstructed from the CLI's compact_boundary
 * emission (live) or from a persisted COMPACTION: sentinel system message
 * (on workspace reload).
 */
export interface CompactionEvent {
  timestamp: string;
  trigger: string;
  preTokens: number;
  postTokens: number;
  durationMs: number;
  afterMessageIndex: number;
}

const COMPACTION_PREFIX = "COMPACTION:";
const SYNTHETIC_PREFIX = "SYNTHETIC_SUMMARY:\n";

/** Build the sentinel string persisted in the chat_messages.content field
 *  when a compact_boundary event arrives. */
export function buildCompactionSentinel(input: {
  trigger: string;
  preTokens: number;
  postTokens: number;
  durationMs: number;
}): string {
  return `${COMPACTION_PREFIX}${input.trigger}:${input.preTokens}:${input.postTokens}:${input.durationMs}`;
}

/** Parse a COMPACTION:... sentinel string. Returns null for non-sentinel
 *  or malformed content (wrong field count, non-numeric token counts). */
export function parseCompactionSentinel(
  content: string,
): Omit<CompactionEvent, "timestamp" | "afterMessageIndex"> | null {
  if (!content.startsWith(COMPACTION_PREFIX)) return null;
  const rest = content.slice(COMPACTION_PREFIX.length);
  const parts = rest.split(":");
  if (parts.length !== 4) return null;
  const [trigger, preStr, postStr, durStr] = parts;
  if (!trigger) return null;
  const preTokens = Number(preStr);
  const postTokens = Number(postStr);
  const durationMs = Number(durStr);
  if (!Number.isFinite(preTokens)) return null;
  if (!Number.isFinite(postTokens)) return null;
  if (!Number.isFinite(durationMs)) return null;
  return { trigger, preTokens, postTokens, durationMs };
}

/** Build the sentinel for a synthetic pre-compaction summary. */
export function buildSyntheticSummarySentinel(body: string): string {
  return `${SYNTHETIC_PREFIX}${body}`;
}

/** Parse a SYNTHETIC_SUMMARY sentinel. Returns null if the content
 *  doesn't use the sentinel. */
export function parseSyntheticSummarySentinel(content: string): string | null {
  if (!content.startsWith(SYNTHETIC_PREFIX)) return null;
  return content.slice(SYNTHETIC_PREFIX.length);
}

const TASK_NOTIFICATION_PREFIX = "TASK_NOTIFICATION:";

export interface BackgroundTaskNotification {
  taskId: string | null;
  toolUseId: string | null;
  status: string | null;
  summary: string | null;
}

export type TaskNotificationSentinel =
  | { kind: "resumed" }
  | { kind: "task_notification"; tasks: BackgroundTaskNotification[] };

function stringOrNull(v: unknown): string | null {
  return typeof v === "string" && v.length > 0 ? v : null;
}

/** Parse a TASK_NOTIFICATION:{json} sentinel persisted for a turn the CLI
 *  started on its own (e.g. after a background task finished). Returns null
 *  for non-sentinel content or malformed JSON; unknown or missing fields are
 *  tolerated (an unrecognised payload degrades to `resumed`). */
export function parseTaskNotificationSentinel(
  content: string,
): TaskNotificationSentinel | null {
  if (!content.startsWith(TASK_NOTIFICATION_PREFIX)) return null;
  let data: unknown;
  try {
    data = JSON.parse(content.slice(TASK_NOTIFICATION_PREFIX.length));
  } catch {
    return null;
  }
  if (typeof data !== "object" || data === null) return null;
  const { kind, tasks } = data as { kind?: unknown; tasks?: unknown };
  if (kind !== "task_notification" || !Array.isArray(tasks)) {
    return { kind: "resumed" };
  }
  const parsed = tasks
    .filter((t): t is Record<string, unknown> => typeof t === "object" && t !== null)
    .map((t) => ({
      taskId: stringOrNull(t.task_id),
      toolUseId: stringOrNull(t.tool_use_id),
      status: stringOrNull(t.status),
      summary: stringOrNull(t.summary),
    }));
  if (parsed.length === 0) return { kind: "resumed" };
  return { kind: "task_notification", tasks: parsed };
}

/**
 * Scan a persisted chat-message list for COMPACTION: sentinels and
 * return the reconstructed CompactionEvent[] for the Zustand slice.
 * Called on workspace load to seed `compactionEvents[wsId]`.
 */
export function extractCompactionEvents(
  messages: ChatMessage[],
): CompactionEvent[] {
  const events: CompactionEvent[] = [];
  messages.forEach((m, i) => {
    if (m.role !== "System") return;
    const parsed = parseCompactionSentinel(m.content);
    if (!parsed) return;
    events.push({
      ...parsed,
      timestamp: m.created_at,
      afterMessageIndex: i,
    });
  });
  return events;
}
