// @vitest-environment happy-dom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import "../../i18n";
import { useAppStore, type CompletedTurn, type ToolActivity } from "../../stores/useAppStore";
import { SubagentSummaryButton } from "./SubagentSummaryButton";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean })
  .IS_REACT_ACT_ENVIRONMENT = true;

const SESSION = "s1";
const WORKSPACE = "w1";

let root: Root;
let container: HTMLElement;

function agent(id: string, over: Partial<ToolActivity> = {}): ToolActivity {
  return {
    toolName: "Agent", toolUseId: id, collapsed: true, resultText: "", summary: "",
    inputJson: JSON.stringify({ subagent_type: "Explore" }), agentDescription: `Job ${id}`,
    agentTaskId: `task-${id}`, agentStatus: "running", ...over,
  };
}

function seed(activities: ToolActivity[], completed: ToolActivity[] = []) {
  const turn: CompletedTurn = {
    id: "turn-1", activities: completed, messageCount: 0, collapsed: true, afterMessageIndex: 0,
  };
  useAppStore.setState({
    toolActivities: { [SESSION]: activities },
    completedTurns: { [SESSION]: completed.length ? [turn] : [] },
    rightSidebarVisible: false,
    rightSidebarTabByWorkspace: {},
    focusedSubagentBySession: {},
  });
}

async function mount() {
  await act(async () => root.render(<SubagentSummaryButton workspaceId={WORKSPACE} sessionId={SESSION} />));
}

const summary = () => container.querySelector<HTMLButtonElement>("button")!;
const popover = () => container.querySelector("[role='group']");
const rows = () => [...container.querySelectorAll<HTMLButtonElement>("[role='group'] button")];

async function hover() {
  await act(async () => {
    container.firstElementChild!.dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
    container.firstElementChild!.dispatchEvent(new MouseEvent("mouseenter", { bubbles: false }));
  });
}

beforeEach(() => {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
});

describe("SubagentSummaryButton", () => {
  it("shows the total and the running count", async () => {
    seed([agent("a"), agent("b")], [agent("c", { agentStatus: "completed", agentResultText: "ok" })]);
    await mount();
    expect(summary().textContent).toContain("3 agents");
    expect(summary().textContent).toContain("2 running");
  });

  it("omits the running count and the popover when nothing is running", async () => {
    seed([], [agent("c", { agentStatus: "completed", agentResultText: "ok" })]);
    await mount();
    expect(summary().textContent).toContain("1 agent");
    expect(summary().textContent).not.toContain("running");
    await hover();
    expect(popover()).toBeNull();
  });

  it("lists only running agents with their type and status on hover and on focus", async () => {
    seed([agent("a"), agent("b", { agentStatus: "needs_approval" })],
      [agent("c", { agentStatus: "completed", agentResultText: "ok" })]);
    await mount();
    expect(popover()).toBeNull();
    await hover();
    expect(rows()).toHaveLength(2);
    expect(rows()[0].textContent).toContain("Job a");
    expect(rows()[0].textContent).toContain("Explore");
    expect(rows()[0].textContent).toContain("Running");
    expect(rows()[1].textContent).toContain("Needs approval");
    expect(container.textContent).not.toContain("Job c");

    await act(async () => container.firstElementChild!.dispatchEvent(new MouseEvent("mouseout", { bubbles: true })));
    expect(popover()).toBeNull();
    await act(async () => summary().dispatchEvent(new FocusEvent("focusin", { bubbles: true })));
    expect(popover()).not.toBeNull();
  });

  it("opens Tasks, focuses the agent and closes the list when a row is clicked", async () => {
    seed([agent("a"), agent("b")]);
    await mount();
    await hover();
    await act(async () => rows()[1].click());
    const state = useAppStore.getState();
    expect(state.rightSidebarTabByWorkspace[WORKSPACE]).toBe("tasks");
    expect(state.rightSidebarVisible).toBe(true);
    expect(state.focusedSubagentBySession[SESSION]).toBe("b");
    expect(popover()).toBeNull();
  });

  it("still only opens the Tasks tab when the button itself is clicked", async () => {
    seed([agent("a")]);
    await mount();
    await act(async () => summary().click());
    const state = useAppStore.getState();
    expect(state.rightSidebarTabByWorkspace[WORKSPACE]).toBe("tasks");
    expect(state.rightSidebarVisible).toBe(true);
    expect(state.focusedSubagentBySession).toEqual({});
  });
});
