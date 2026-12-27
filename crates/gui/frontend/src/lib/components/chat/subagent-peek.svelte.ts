import type { SubagentInfo } from "../../api";

/**
 * QuickLook 弹窗的当前目标：点 AgentCard / Agents 行时设置，esc/✕/外部
 * 点击关闭。只读、不承载输入；要说话走 "Open as session" 进完整会话。
 */
export const subagentPeek = $state<{ target: SubagentInfo | null }>({
  target: null,
});

export function openSubagentPeek(target: SubagentInfo) {
  subagentPeek.target = target;
}

export function closeSubagentPeek() {
  subagentPeek.target = null;
}
