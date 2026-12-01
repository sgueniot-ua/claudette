import { beforeEach, describe, expect, it } from "vitest";
import { useAppStore } from "../stores/useAppStore";
import { applyAgentPermissionCancelled } from "./useAgentStream";

const question = (toolUseId: string) => ({
  sessionId: "s1",
  toolUseId,
  questions: [{ question: "Q?", options: [{ label: "A" }] }],
});

describe("applyAgentPermissionCancelled", () => {
  beforeEach(() => {
    useAppStore.setState({
      agentQuestions: {},
      planApprovals: {},
      agentApprovals: {},
    });
  });

  it("clears the question matching the cancelled tool_use_id", () => {
    useAppStore.getState().setAgentQuestion(question("tu1"));
    applyAgentPermissionCancelled({ chat_session_id: "s1", tool_use_id: "tu1" });
    expect(useAppStore.getState().agentQuestions["s1"]).toBeUndefined();
  });

  it("clears a matching plan approval", () => {
    useAppStore.getState().setPlanApproval({
      sessionId: "s1",
      toolUseId: "tu1",
      planFilePath: null,
      allowedPrompts: [],
    });
    applyAgentPermissionCancelled({ chat_session_id: "s1", tool_use_id: "tu1" });
    expect(useAppStore.getState().planApprovals["s1"]).toBeUndefined();
  });

  it("keeps a newer prompt with a different tool_use_id", () => {
    useAppStore.getState().setAgentQuestion(question("tu2"));
    applyAgentPermissionCancelled({ chat_session_id: "s1", tool_use_id: "tu1" });
    expect(useAppStore.getState().agentQuestions["s1"]?.toolUseId).toBe("tu2");
  });
});
