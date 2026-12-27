import { isActiveSessionPhase } from "../../session-phase";
import type { SubagentInfo } from "../../api";

export function subagentDescription(subagent: SubagentInfo): string {
  return subagent.alias?.trim() || "Agent";
}

export function runningSubagentsSummary(subagents: SubagentInfo[]): string {
  if (subagents.length === 1) return subagentDescription(subagents[0]);
  return `${subagents.length} agents`;
}

export function formatSubagentPhase(phase: string): string {
  return phase.replaceAll("_", " ");
}

/** 消息数标签：1 msg / N msgs。 */
export function msgCountLabel(count: number): string {
  return `${count} ${count === 1 ? "msg" : "msgs"}`;
}

export function isActiveSubagent(subagent: SubagentInfo): boolean {
  return isActiveSessionPhase(subagent.phase);
}

/**
 * 完成时长（updated_at - created_at），单位毫秒；仍在运行或
 * 时间戳不可解析时返回 null。
 */
export function subagentDurationMs(subagent: SubagentInfo): number | null {
  if (isActiveSubagent(subagent)) return null;
  const start = new Date(subagent.created_at).getTime();
  const end = new Date(subagent.updated_at).getTime();
  if (!Number.isFinite(start) || !Number.isFinite(end) || end < start) {
    return null;
  }
  return end - start;
}

/**
 * 展示排序：在跑的按创建先后（先派的先看），完成的按最近活动倒序。
 */
export function orderedSubagents(subagents: SubagentInfo[]): SubagentInfo[] {
  return [...subagents].sort((left, right) => {
    const leftActive = isActiveSubagent(left);
    const rightActive = isActiveSubagent(right);
    if (leftActive !== rightActive) return leftActive ? -1 : 1;
    if (leftActive) return left.created_at.localeCompare(right.created_at);
    return right.updated_at.localeCompare(left.updated_at);
  });
}

/**
 * 分组：Running 组在前，Finished 组按最近活动倒序在后；组内顺序与
 * orderedSubagents 一致。右栏、Agents 气泡、popover 三处共用，避免
 * 排序口径漂移。
 */
export function partitionSubagents(subagents: SubagentInfo[]): {
  running: SubagentInfo[];
  finished: SubagentInfo[];
} {
  const running: SubagentInfo[] = [];
  const finished: SubagentInfo[] = [];
  for (const subagent of orderedSubagents(subagents)) {
    (isActiveSubagent(subagent) ? running : finished).push(subagent);
  }
  return { running, finished };
}
