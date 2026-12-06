/**
 * 本会话读过的技能、交付过的附件。
 *
 * 语义都是历史性的——压缩把消息移出上下文之后，两者仍然在名单里。气泡与右侧
 * 栏都要这两份名单，所以在这里算一次，两处只读。
 *
 * 成本：附件按「存量历史 + 流式缓冲区」分开算，后者每 chunk 重扫、前者只在
 * 消息数组本身变化时重扫（DESIGN「streaming costs O(delta)」）；技能与改动前
 * 一样整体重扫，技能数是个位数，不在热路径上。
 */
import { getActiveSession, streamingMessages } from "../../state.svelte";
import { loadedSkills, type LoadedSkill } from "./loaded-skills";
import { sessionAttachments } from "./session-attachments";

export const sessionPins = $state<{
  skills: LoadedSkill[];
  attachments: string[];
}>({ skills: [], attachments: [] });

$effect.root(() => {
  const settledAttachments = $derived(
    sessionAttachments(getActiveSession()?.messages ?? []),
  );
  const streamingAttachments = $derived(
    sessionAttachments(streamingMessages[getActiveSession()?.id ?? ""] ?? []),
  );
  const skills = $derived(
    loadedSkills([
      ...(getActiveSession()?.messages ?? []),
      ...(streamingMessages[getActiveSession()?.id ?? ""] ?? []),
    ]),
  );
  $effect(() => {
    sessionPins.skills = skills;
    sessionPins.attachments = [
      ...new Set([...settledAttachments, ...streamingAttachments]),
    ];
  });
});
