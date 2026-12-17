import * as api from "./api";
import type { PaginatedMessages, SessionMessage } from "./api";
import type { TaggedContentBlock } from "./types";
import { refreshMailbox } from "./mailbox.svelte";
import { closeBtwCard } from "./btw.svelte";
import {
  getSession,
  pinnedSessionMeta,
  refreshSubagents,
  requestActivePanel,
  sessionState,
  attentionItems,
  showNotification,
  streamingMessages,
  unreadSessions,
  type BotMessage,
  type Message,
  type SessionState,
} from "./state.svelte";
import { applySessionPhaseIfUnchanged } from "./session-phase";
import { guiPreferences } from "./settings.svelte";
import { sendNotification } from "@tauri-apps/plugin-notification";
import { getCurrentWindow } from "@tauri-apps/api/window";

const inFlightActivations = new Map<string, Promise<void>>();

// ── Helpers: content block utils ───────────────────────────────────────────

export function textFromBlocks(blocks: TaggedContentBlock[] | unknown): string {
  if (!Array.isArray(blocks)) return "";
  return blocks
    .filter(
      (b): b is TaggedContentBlock & { text: string } =>
        b.type === "text" && typeof b.text === "string",
    )
    .map((b) => b.text)
    .join("");
}

export function hasText(blocks: TaggedContentBlock[] | unknown): boolean {
  if (!Array.isArray(blocks)) return false;
  return blocks.some((b) => b.type === "text" && b.text && b.text.length > 0);
}

/** Extract image URLs from tool output blocks.
 *
 * Two wire shapes exist: live tool events carry `{ type: "image", url }`
 * (ToolOutputBlock), while persisted history carries
 * `{ type: "image_url", image_url: { url } }` (ContentBlock). */
export function imageUrlsFromBlocks(
  blocks: TaggedContentBlock[] | unknown,
): string[] {
  if (!Array.isArray(blocks)) return [];
  const urls: string[] = [];
  for (const b of blocks) {
    if (b.type === "image" && typeof b.url === "string") {
      urls.push(b.url);
    } else if (b.type === "image_url" && typeof b.image_url?.url === "string") {
      urls.push(b.image_url.url);
    }
  }
  return urls;
}

export function findThinking(
  blocks: TaggedContentBlock[] | unknown,
): { content: string; elapsed_ms: number } | null {
  if (!Array.isArray(blocks)) return null;
  const block = blocks.find((b) => b.type === "thinking" && b.thinking);
  if (!block || !block.thinking) return null;
  return { content: block.thinking, elapsed_ms: 0 };
}

// ── Browser helpers ──────────────────────────────────────────────────────

export function syncSessionStatus(
  session_id: string,
  info: { phase: string },
  revisionAtRequest: number,
) {
  const session = getSession(session_id);
  if (!session) return;
  applySessionPhaseIfUnchanged(session, info.phase, revisionAtRequest);
}

// ── Notifications ────────────────────────────────────────────────────────

export function sendDesktopNotification(
  title: string,
  body: string,
  session_id?: string,
) {
  if (typeof window === "undefined") return;
  // Include the session title so notifications from concurrent sessions
  // are distinguishable. Skip placeholders that carry no information.
  const alias = session_id ? getSession(session_id)?.alias : undefined;
  const fullTitle =
    alias && alias !== "Untitled" ? `${title} · ${alias}` : title;
  try {
    if (session_id && typeof Notification !== "undefined") {
      try {
        const n = new Notification(fullTitle, { body, tag: session_id });
        n.onclick = () => {
          getCurrentWindow()
            .setFocus()
            .catch(() => {});
          if (!requestActivePanel("chat")) return;
          if (getSession(session_id)) {
            setActiveSession(session_id);
          }
        };
        return;
      } catch (webErr) {
        console.warn(
          "Web Notification API failed, falling back to plugin:",
          webErr,
        );
      }
    }
    sendNotification({ title: fullTitle, body });
  } catch (e) {
    console.error("Failed to send desktop notification:", e);
  }
}

// ── Session lifecycle ──────────────────────────────────────────────────

/** Build a SessionState with sane defaults; override any field via `partial`. */
export function createSessionState(
  partial: Partial<SessionState> & { id: string },
): SessionState {
  return {
    project_path: "",
    messages: [],
    message_rewrite_revision: 0,
    messages_loaded: false,
    history_cursor: null,
    history_loading_older: false,
    history_gen: 0,
    history_paginated: false,
    phase: "idle",
    phase_revision: 0,
    checkpoints: [],
    tabs: [{ id: "chat", type: "chat", label: "Chat", pinned: true }],
    active_tab_id: "chat",
    pending_permissions: [],
    pending_ask_users: [],
    updated_at: new Date().toISOString(),
    todos: [],
    subagents: [],
    ...partial,
  };
}

export function replaceSessionMessages(
  session: SessionState,
  messages: Message[],
): void {
  session.messages = messages;
  session.message_rewrite_revision += 1;
}

export function appendSessionMessages(
  session: SessionState,
  messages: Message[],
): void {
  if (messages.length === 0) return;
  session.messages.push(...messages);
}

export function setActiveSession(id: string | null) {
  const prevId = sessionState.activeSessionId;
  if (id === prevId) return;
  // 切会话即弃旁问：daemon 的旁问事件不进回放缓冲（见 kernel
  // forward_envelope），切走的卡永远等不到 Done——销毁而不是挂着。
  closeBtwCard();
  if (prevId && id !== prevId) {
    api.unsubscribe(prevId).catch(() => {});
    const prevSession = getSession(prevId);
    if (prevSession) {
      prevSession.streaming_tool_name = undefined;
    }
  }
  if (id) {
    streamingMessages[id] = [];
    api.subscribe(id, null).catch(() => {});
    void refreshMailbox(id);
    const nextSession = getSession(id);
    if (nextSession) {
      nextSession.streaming_tool_name = undefined;
    }
  }
  sessionState.activeSessionId = id;
  if (id) {
    delete unreadSessions[id];
    for (const item of attentionItems) {
      if (item.sessionId === id) item.read = true;
    }
  }
}

export function upsertSession(session: SessionState) {
  const idx = sessionState.sessions.findIndex((s) => s.id === session.id);
  if (idx >= 0) {
    sessionState.sessions[idx] = session;
  } else {
    sessionState.sessions.push(session);
  }
}

/** 初始首屏与手动翻一页的目标可见消息数：约 20 轮问答，能快速出首屏又留出几屏向上滚动余量。 */
export const MESSAGE_PAGE_SIZE = 40;
/** 收藏跳转时单批向前拉取的可见消息数（比手动翻页大，减少大跨度跳转的往返次数）。 */
const JUMP_PAGE_LIMIT = 120;

/** 分页开关关闭时 `limit` 传 `null`：后端按原行为返回全量历史，`next_cursor` 为 null。 */
export function initialPageLimit(): number | null {
  return guiPreferences.chat.paginateHistory ? MESSAGE_PAGE_SIZE : null;
}

/**
 * 用新拉到的尾页整体替换会话窗口（初次加载、compact/`MessageReplaced`、开关模式对齐、新建会话预拉）。
 * `paginated` 记录本次窗口是按分页尾页（true）还是全量（false）装载，供设置开关切换时判断是否对齐。
 * 推进 `history_gen`：凡在旧窗口上发出的在飞翻页请求，回来后都会被丢弃。
 * 消息解析与 `token_usage` 计算沿用 `loadSessionMessages` 的既有规则。
 */
export function replaceHistoryWindow(
  session: SessionState,
  page: PaginatedMessages,
  paginated: boolean,
): void {
  loadSessionMessages(session.id, page.messages);
  session.history_cursor = page.next_cursor;
  session.history_loading_older = false;
  session.history_paginated = paginated;
  session.history_gen += 1;
}

/** 发起一次尾页加载时的模式与请求参数（快照，避免在飞期间开关变化导致窗口内容与标记错位）。 */
function tailRequestArgs(): { paginated: boolean; limit: number | null } {
  const paginated = guiPreferences.chat.paginateHistory;
  return { paginated, limit: paginated ? MESSAGE_PAGE_SIZE : null };
}

const tailLoadSeqBySession = new Map<string, number>();

function beginTailLoad(sessionId: string): number {
  const seq = (tailLoadSeqBySession.get(sessionId) ?? 0) + 1;
  tailLoadSeqBySession.set(sessionId, seq);
  return seq;
}

function isLatestTailLoad(sessionId: string, seq: number): boolean {
  return tailLoadSeqBySession.get(sessionId) === seq;
}

async function hydrateSession(sessionId: string, session: SessionState) {
  const phaseRevisionAtRequest = session.phase_revision;
  const { paginated, limit } = tailRequestArgs();
  const tailSeq = beginTailLoad(sessionId);
  const [info, page, todos] = await Promise.all([
    api.getSession(sessionId),
    api.getMessages(sessionId, null, limit),
    api.getTodos(sessionId).catch(() => ({ todos: [] })),
    refreshSubagents(sessionId),
  ]);

  session.project_path = info.working_dir || session.project_path;
  session.project_id = info.project_id ?? session.project_id;
  session.alias = info.title ?? session.alias;
  session.parent_session_id = info.parent_id ?? undefined;
  session.origin = info.origin ?? session.origin;
  session.permission_level =
    info.auto_approve_level ?? session.permission_level;
  // 服务端返回 null = 未钉（跟随默认），必须清掉本地值而不是保留旧钉。
  session.model_key = info.model_key ?? undefined;
  session.updated_at = info.updated_at;
  session.todos = todos.todos;
  syncSessionStatus(sessionId, info, phaseRevisionAtRequest);
  // 在飞期间若已有更晚发起的尾页加载落地（compact/clear/loadLatestMessages），丢弃旧快照。
  if (isLatestTailLoad(sessionId, tailSeq)) {
    applyTailPage(session, page, paginated);
  }
}

/**
 * 把新拉到的最新尾页放进 `session`（`paginated` 为本次拉取时的模式快照）。
 * - 非分页拉取 / 首次加载：整窗替换并采用尾页游标。
 * - 分页开启的重访（窗口已加载，且 `tail[0]` 仍在旧窗口里）：保留 `tail[0]` 之前的前缀
 *   （剔除其中出现在新尾页里的 id 防止重叠重复），后接新尾页，游标保持原值——
 *   窗口仍是连到最新尾部的连续后缀，且已翻到顶的全量窗口（游标为 null）不会因重访缩回一页。
 *   若新尾页第一条不在旧窗口（中间错过太多或历史已改写），退回整窗替换，不挖洞。
 */
function applyTailPage(
  session: SessionState,
  page: PaginatedMessages,
  paginated: boolean,
): void {
  const tail = parseSessionMessages(page.messages);
  const canMerge =
    paginated &&
    session.messages_loaded &&
    tail.length > 0 &&
    session.messages.some((m) => m.id === tail[0].id);
  if (!canMerge) {
    replaceHistoryWindow(session, page, paginated);
    return;
  }

  const idx = session.messages.findIndex((m) => m.id === tail[0].id);
  const tailIds = new Set(tail.map((m) => m.id));
  const prefix = session.messages
    .slice(0, idx)
    .filter((m) => !tailIds.has(m.id));
  const merged = [...prefix, ...tail];
  const unchanged =
    merged.length === session.messages.length &&
    merged.every(
      (m, i) =>
        m.id === session.messages[i].id &&
        m.created_at === session.messages[i].created_at,
    );
  if (!unchanged) {
    session.messages = merged;
    session.message_rewrite_revision += 1;
  }
  session.history_paginated = true;
  // 与 loadSessionMessages 的补齐规则一致：仅在当前无 token_usage 时用尾页读数补，
  // 不在流式中拿旧持久化 usage 覆盖实时读数。
  let latestTokenUsage: SessionState["token_usage"];
  for (let i = tail.length - 1; i >= 0; i--) {
    const m = tail[i];
    if (m.type === "assistant" && m.token_usage) {
      latestTokenUsage = {
        ...m.token_usage,
        context_window: session.token_usage?.context_window,
      };
      break;
    }
  }
  // 只在当前无读数时补（与 loadSessionMessages 一致），不用旧的持久化 usage 覆盖实时流式读数。
  if (latestTokenUsage !== undefined && session.token_usage === undefined) {
    session.token_usage = latestTokenUsage;
  }
  session.messages_loaded = true;
}

/**
 * 重拉最新一页并整窗替换（用于 `MessageReplaced`：compact 改写、/undo、/clear、checkpoint 回滚，
 * 以及偏好开关切换后的窗口模式对齐）。旧窗口前缀可能已被截断/改写，绝不拼回旧前缀；
 * 与 `hydrateSession` 共享尾页序号，保证只有最后发起的尾页请求落地。
 */
export async function loadLatestMessages(sessionId: string): Promise<void> {
  const seq = beginTailLoad(sessionId);
  const { paginated, limit } = tailRequestArgs();
  const page = await api.getMessages(sessionId, null, limit);
  if (!isLatestTailLoad(sessionId, seq)) return;
  const session = getSession(sessionId);
  if (!session) return;
  replaceHistoryWindow(session, page, paginated);
}

/** 把更早一页解析出的消息去重后前插进当前窗口；代次不符直接丢弃。 */
function prependWindow(
  sessionId: string,
  expectedGen: number,
  expectedCursor: string,
  rawOlder: SessionMessage[],
  nextCursor: string | null,
): number {
  const cur = getSession(sessionId);
  if (!cur || cur.history_gen !== expectedGen) return 0;
  const existingIds = new Set(cur.messages.map((m) => m.id));
  const seen = new Set<string>();
  const fresh = parseSessionMessages(rawOlder).filter((m) => {
    if (existingIds.has(m.id) || seen.has(m.id)) return false;
    seen.add(m.id);
    return true;
  });
  if (fresh.length > 0) {
    // 只往头部前插，绝不动尾部：在飞期间 `Stopped` flush、用户新消息或流式追加
    // 可能已往 `session.messages` 尾部写过新条目，直接 `slice` 拼接尾部会丢它们。
    cur.messages = [...fresh, ...cur.messages];
    // DisplayItemProjection 只往后增量消费，prepend 必须触发整体重投影（跨页 action_group 合并）。
    cur.message_rewrite_revision += 1;
  }
  // 游标推进或确认仍在原游标位置才回写；next_cursor 原样不动时视为读到底，防死循环。
  if (fresh.length > 0 || cur.history_cursor === expectedCursor) {
    cur.history_cursor =
      nextCursor === expectedCursor && fresh.length === 0 ? null : nextCursor;
  }
  // 不更新 token_usage：它描述当前上下文尾部占用，不能被更早一页的旧值覆盖。
  return fresh.length;
}

const inflightOlderPages = new Map<
  string,
  { gen: number; promise: Promise<number> }
>();

/**
 * 向前拉一页更早历史并前插进 `session.messages`。同一时刻每会话同一代次只有一次请求在飞，
 * 并发调用共享同一个 Promise；代次已变的旧请求不占新代次的单飞位。
 * 返回本次实际新增的解析后消息条数。分页开关关闭或 `history_cursor` 为 null 时立即返回 0。
 */
export function loadOlderMessages(
  sessionId: string,
  limit: number = MESSAGE_PAGE_SIZE,
): Promise<number> {
  const session = getSession(sessionId);
  if (
    !session ||
    !session.history_cursor ||
    !guiPreferences.chat.paginateHistory
  ) {
    return Promise.resolve(0);
  }
  const gen = session.history_gen;
  const existing = inflightOlderPages.get(sessionId);
  if (existing && existing.gen === gen) return existing.promise;

  const cursor = session.history_cursor;
  session.history_loading_older = true;

  const run = (async () => {
    try {
      const page = await api.getMessages(sessionId, cursor, limit);
      return prependWindow(
        sessionId,
        gen,
        cursor,
        page.messages,
        page.next_cursor,
      );
    } finally {
      const curEntry = inflightOlderPages.get(sessionId);
      if (curEntry && curEntry.gen === gen) {
        inflightOlderPages.delete(sessionId);
        const cur = getSession(sessionId);
        if (cur) cur.history_loading_older = false;
      }
    }
  })();

  inflightOlderPages.set(sessionId, { gen, promise: run });
  return run;
}

/**
 * 为跳到指定消息（如收藏）逐批往前翻，直到 `messageId` 已在窗口内、翻到最早一条、
 * 游标不再前进或 `signal` 中止。复用 `loadOlderMessages` 的单飞与去重逻辑，
 * 因此每一步窗口都是连续后缀；中止只停止继续拉取，不回滚已前插的正常历史。
 */
export async function loadUntilMessageLoaded(
  sessionId: string,
  messageId: string,
  signal?: AbortSignal,
): Promise<boolean> {
  if (!guiPreferences.chat.paginateHistory) {
    return !!getSession(sessionId)?.messages.some((m) => m.id === messageId);
  }
  const seenCursors = new Set<string>();
  for (let i = 0; i < 2000; i++) {
    if (signal?.aborted) return false;
    const s = getSession(sessionId);
    if (!s || !guiPreferences.chat.paginateHistory) return false;
    if (s.messages.some((m) => m.id === messageId)) return true;
    const cursor = s.history_cursor;
    if (!cursor || seenCursors.has(cursor)) return false;
    seenCursors.add(cursor);
    await loadOlderMessages(sessionId, JUMP_PAGE_LIMIT);
  }
  return !!getSession(sessionId)?.messages.some((m) => m.id === messageId);
}

export async function loadSessionData(sessionId: string) {
  let session = getSession(sessionId);
  if (!session) {
    session = createSessionState({ id: sessionId });
    upsertSession(session);
  }
  await hydrateSession(sessionId, session);
  return session;
}

export async function forkSession(
  parentId: string,
  permissionLevel?: string,
): Promise<SessionState> {
  const parent = getSession(parentId);
  const newId = await api.forkSession(
    parentId,
    permissionLevel ?? parent?.permission_level ?? "safe",
  );

  try {
    return await loadSessionData(newId);
  } catch (error) {
    sessionState.sessions = sessionState.sessions.filter(
      (session) => session.id !== newId,
    );
    throw error;
  }
}

export async function activateSession(sessionId: string) {
  if (!sessionId) return;
  const existing = inFlightActivations.get(sessionId);
  if (existing) return existing;

  const previousId = sessionState.activeSessionId;
  const createdPlaceholder = !getSession(sessionId);
  if (createdPlaceholder) {
    upsertSession(createSessionState({ id: sessionId }));
  }
  setActiveSession(sessionId);

  const promise = (async () => {
    try {
      await loadSessionData(sessionId);
    } catch (error) {
      if (createdPlaceholder) {
        sessionState.sessions = sessionState.sessions.filter(
          (session) => session.id !== sessionId,
        );
      } else {
        // Stop the loading skeleton — the session stays open with whatever
        // (possibly empty) history it had; an error toast explains the rest.
        const session = getSession(sessionId);
        if (session) session.messages_loaded = true;
      }
      if (sessionState.activeSessionId === sessionId) {
        const rollbackId =
          previousId && getSession(previousId) ? previousId : null;
        setActiveSession(rollbackId);
      }
      showNotification(
        `Failed to open session: ${api.errorMessage(error)}`,
        "error",
      );
      throw error;
    } finally {
      inFlightActivations.delete(sessionId);
    }
  })();

  inFlightActivations.set(sessionId, promise);
  return promise;
}

// ── Data refresh ───────────────────────────────────────────────────────────

export function refreshCheckpoints(session_id: string) {
  api
    .getCheckpoints(session_id)
    .then((cps) => {
      const session = getSession(session_id);
      if (session) session.checkpoints = cps;
    })
    .catch((e: Error) => console.error("Failed to reload checkpoints:", e));
}

export function refreshSessions() {
  api
    .listSessions()
    .then((result) => {
      const existing = new Map(sessionState.sessions.map((s) => [s.id, s]));
      for (const s of result.sessions) {
        const current = existing.get(s.id);
        if (!current) {
          sessionState.sessions.push(
            createSessionState({
              id: s.id,
              project_path: s.project_path,
              project_id: s.project_id,
              alias: s.title,
              tabs: [],
              updated_at: s.created_at,
              permission_level: s.auto_approve_level,
              model_key: s.model_key,
              // 来源跟着落下来：侧栏主列表按它把自动任务挑出去。
              origin: s.origin,
            }),
          );
        } else {
          current.alias = s.title ?? current.alias;
          current.updated_at = s.created_at ?? current.updated_at;
          current.permission_level =
            s.auto_approve_level ?? current.permission_level;
          current.model_key = s.model_key ?? undefined;
          current.origin = s.origin ?? current.origin;
          current.todos ??= [];
        }
      }
    })
    .catch((e: Error) => console.error("Failed to refresh sessions:", e));
}

export function loadPinnedSessions() {
  api
    .listPinnedSessions()
    .then((pinned) => {
      for (const s of sessionState.sessions) {
        s.is_pinned = false;
      }
      for (const key of Object.keys(pinnedSessionMeta)) {
        delete pinnedSessionMeta[key];
      }

      for (const p of pinned) {
        pinnedSessionMeta[p.session_id] = {
          pinned_at: p.pinned_at,
        };

        let session = getSession(p.session_id);
        if (!session) {
          session = createSessionState({
            id: p.session_id,
            project_id: p.project_id,
            alias: p.title ?? "Untitled",
            updated_at: p.updated_at,
            is_pinned: true,
          });
          sessionState.sessions.push(session);
        } else {
          session.is_pinned = true;
          session.alias = p.title ?? session.alias ?? "Untitled";
          session.updated_at = p.updated_at ?? session.updated_at;
          session.project_id = p.project_id ?? session.project_id;
          session.todos ??= [];
        }
      }
    })
    .catch((e: Error) => console.error("Failed to load pinned sessions:", e));
}

// ── Tabs ─────────────────────────────────────────────────────────────────

export function openFileTab(
  session: SessionState,
  entry: {
    name: string;
    path: string;
    is_directory: boolean;
    is_file: boolean;
  },
  type: "preview" | "edit",
) {
  const existing = session.tabs.find(
    (t) => t.type === type && t.entry?.path === entry.path,
  );
  if (existing) {
    session.active_tab_id = existing.id;
    return;
  }
  const newTab = {
    id: crypto.randomUUID(),
    type,
    label: entry.name,
    entry,
  };
  session.tabs = [...session.tabs, newTab];
  session.active_tab_id = newTab.id;
}

export function closeTab(session: SessionState, tabId: string) {
  if (tabId === "chat") return;
  const idx = session.tabs.findIndex((t) => t.id === tabId);
  if (idx === -1) return;
  session.tabs = session.tabs.filter((t) => t.id !== tabId);
  if (session.active_tab_id === tabId) {
    session.active_tab_id =
      session.tabs[Math.min(idx, session.tabs.length - 1)]?.id ?? "chat";
  }
}

// ── Message loading ──────────────────────────────────────────────────────

export function parseSessionMessages(messages: SessionMessage[]): Message[] {
  const parsedMessages: Message[] = [];
  for (const m of messages) {
    switch (m.kind) {
      case "user": {
        parsedMessages.push({
          id: m.id,
          type: "user",
          content: m.content ?? [],
          created_at: m.created_at,
        });
        break;
      }
      case "steer": {
        parsedMessages.push({
          id: m.id,
          type: "steer",
          content: m.content ?? [],
          created_at: m.created_at,
        });
        break;
      }
      case "interrupted": {
        parsedMessages.push({
          id: m.id,
          type: "interrupted",
          content: m.content ?? [],
          created_at: m.created_at,
        });
        break;
      }
      case "assistant": {
        parsedMessages.push({
          id: m.id,
          type: "assistant",
          content: m.content ?? [],
          token_usage: m.token_usage
            ? {
                prompt_tokens: m.token_usage.prompt_tokens,
                completion_tokens: m.token_usage.completion_tokens,
                total_tokens: m.token_usage.total_tokens,
              }
            : undefined,
          created_at: m.created_at,
        });
        break;
      }
      case "tool": {
        parsedMessages.push({
          id: m.id,
          type: "tool",
          tool_call_id: m.tool_call_id,
          tool_name: m.name,
          status: "completed",
          arguments: m.args ?? "",
          result: m.result ?? [],
          created_at: m.created_at,
          subagent_session_id: m.meta?.subagent_session_id,
        });
        break;
      }
    }
  }
  return parsedMessages;
}

export function loadSessionMessages(
  session_id: string,
  messages: SessionMessage[],
) {
  const session = getSession(session_id);
  if (!session) return;

  const parsedMessages = parseSessionMessages(messages);

  // The reloaded history is authoritative: when no assistant message
  // carries token_usage (post-/clear the history is empty; post-/compact
  // the compactor stripped stale per-message usage), fall back to
  // "unknown" rather than preserving the pre-clear reading — otherwise
  // the context gauge keeps showing the old percentage until the next
  // turn's TokenUsage event lands.
  let latestTokenUsage: BotMessage["token_usage"] = undefined;
  for (let i = parsedMessages.length - 1; i >= 0; i--) {
    const msg = parsedMessages[i];
    if (msg.type === "assistant" && msg.token_usage) {
      latestTokenUsage = msg.token_usage;
      break;
    }
  }

  // Skip the wholesale replace when the fetched history is identical to what
  // we already render: replacing bumps the rewrite revision, which forces a
  // full re-projection and re-render of the whole list on every session
  // switch. Rewrites (compaction, message_replaced) mint new message ids, so
  // id + created_at per message detects them reliably.
  const unchanged =
    session.messages.length === parsedMessages.length &&
    session.messages.every(
      (existing, index) =>
        existing.id === parsedMessages[index].id &&
        existing.created_at === parsedMessages[index].created_at,
    );
  // Persisted usage rows carry no context_window — inherit it from the
  // live reading so adopting a reloaded value never hides the gauge.
  const reloadedUsage: SessionState["token_usage"] = latestTokenUsage
    ? {
        ...latestTokenUsage,
        context_window: session.token_usage?.context_window,
      }
    : undefined;
  if (!unchanged) {
    replaceSessionMessages(session, parsedMessages);
    // The reload is authoritative only when it replaces: /clear and
    // /compact both rewrite the history, so a missing usage reading
    // there clears the stale pre-clear percentage (#4).
    session.token_usage = reloadedUsage;
  } else if (reloadedUsage !== undefined && session.token_usage === undefined) {
    // Identical history fills an empty reading at most — never overwrite
    // a live streaming value with an older persisted one.
    session.token_usage = reloadedUsage;
  }
  session.messages_loaded = true;
}
