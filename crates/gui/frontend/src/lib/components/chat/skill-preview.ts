import { previewFile } from "../../file-preview.svelte";
import { getActiveSession } from "../../state.svelte";
import type { LoadedSkill } from "./loaded-skills";

/**
 * 打开某个技能的 SKILL.md。
 *
 * 与交付的文件走同一个预览浮层：SKILL.md 是 Markdown，按正文渲染。相对路径的
 * 技能（项目里的 `.agents/skills/…`）要靠当前会话的工作目录解析，所以带上
 * `base_dir`——和 `AttachmentChips` 取文件的口径一致。气泡与右侧栏都调这一个。
 */
export function previewSkill(skill: LoadedSkill): void {
  previewFile({
    name: `${skill.name}/SKILL.md`,
    sub: skill.path,
    markdown: true,
    source: {
      kind: "attachment",
      path: skill.path,
      base_dir: getActiveSession()?.project_path || null,
    },
  });
}
