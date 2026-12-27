import type { SubagentInfo } from "../../api";
import { getActiveSession, getSession } from "../../state.svelte";

/**
 * Agent id 的展示名：先查当前会话的 subagents 名单，再查会话表，
 * 都没有退回短 id。steer 来源与 post_message 收信人共用。
 */
export function agentLabel(id: string): string {
  const subagent = resolveAgent(id);
  return (
    subagent?.alias?.trim() || getSession(id)?.alias?.trim() || shortId(id)
  );
}

/** 当前会话 subagents 名单里的 agent 信息；不在名单返回 null。 */
export function resolveAgent(id: string): SubagentInfo | null {
  return getActiveSession()?.subagents.find((item) => item.id === id) ?? null;
}

export function shortId(id: string): string {
  return `${id.slice(0, 8)}…`;
}
