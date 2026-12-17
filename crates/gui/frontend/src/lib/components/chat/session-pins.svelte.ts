/**
 * 本会话读过的技能、交付过的附件。
 *
 * 语义都是历史性的——压缩把消息移出上下文之后，两者仍然在名单里。气泡与右侧
 * 栏都要这两份名单，所以在这里算一次，两处只读。
 *
 * 分页开启之后 `session.messages` 可能只是已加载窗口：当 `paginateHistory` 开启且
 * `history_cursor` 非空（还有更早历史没加载进列表）时，后台额外全量拉一次
 * `api.getMessages(id, null, null)` 算出底本名单放进普通 Map 缓存（不进 `session.messages`，
 * 不触发消息区渲染），再与当前窗口和流式缓冲区的增量并集展示。`history_cursor` 为空或分页
 * 开关关闭说明窗口已经是全部历史，零额外请求。底本按 `history_gen` 失效（compact/clear
 * 等整体替换时自动重取）。
 */
import { untrack } from "svelte";
import {
  getActiveSession,
  getSession,
  streamingMessages,
} from "../../state.svelte";
import * as api from "../../api";
import { guiPreferences } from "../../settings.svelte";
import { parseSessionMessages } from "../../session";
import { loadedSkills, type LoadedSkill } from "./loaded-skills";
import { sessionAttachments } from "./session-attachments";

export const sessionPins = $state<{
  skills: LoadedSkill[];
  attachments: string[];
}>({ skills: [], attachments: [] });

const MAX_CACHED_SESSIONS = 20;
const fullPinsCache = new Map<
  string,
  { gen: number; skills: LoadedSkill[]; attachments: string[] }
>();
const inflightFullPins = new Map<string, Promise<void>>();
let cacheTick = $state(0);

function ensureFullPins(id: string, gen: number) {
  const existing = fullPinsCache.get(id);
  if (existing && existing.gen === gen) return;
  const key = `${id}:${gen}`;
  if (inflightFullPins.has(key)) return;
  const task = api
    .getMessages(id, null, null)
    .then((page) => {
      const cur = getSession(id);
      // 响应回来时历史已被 compact/clear 等整体替换（或会话已关闭）：
      // 丢弃旧底本，新 `history_gen` 自己的请求会负责填缓存。
      if (!cur || cur.history_gen !== gen) return;
      const parsed = parseSessionMessages(page.messages);
      fullPinsCache.delete(id);
      fullPinsCache.set(id, {
        gen,
        skills: loadedSkills(parsed),
        attachments: sessionAttachments(parsed),
      });
      while (fullPinsCache.size > MAX_CACHED_SESSIONS) {
        const oldest = fullPinsCache.keys().next().value;
        if (oldest === undefined) break;
        fullPinsCache.delete(oldest);
      }
      cacheTick += 1;
    })
    .catch((e) => {
      console.error("Failed to load full history for session pins:", e);
    })
    .finally(() => {
      inflightFullPins.delete(key);
    });
  inflightFullPins.set(key, task);
}

$effect.root(() => {
  const activeId = $derived(getActiveSession()?.id);
  const activeGen = $derived(getActiveSession()?.history_gen ?? 0);
  const hasOlder = $derived(
    guiPreferences.chat.paginateHistory && !!getActiveSession()?.history_cursor,
  );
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
  const cached = $derived.by(() => {
    void cacheTick;
    if (!activeId || !hasOlder) return null;
    const entry = fullPinsCache.get(activeId);
    return entry && entry.gen === activeGen ? entry : null;
  });
  $effect(() => {
    const id = activeId;
    const gen = activeGen;
    const older = hasOlder;
    if (id && older) {
      untrack(() => ensureFullPins(id, gen));
    }
  });
  $effect(() => {
    if (cached) {
      const seen = new Set(cached.skills.map((s) => s.name));
      sessionPins.skills = [
        ...cached.skills,
        ...skills.filter((s) => !seen.has(s.name)),
      ];
    } else {
      sessionPins.skills = skills;
    }
    sessionPins.attachments = [
      ...new Set([
        ...(cached?.attachments ?? []),
        ...settledAttachments,
        ...streamingAttachments,
      ]),
    ];
  });
});
