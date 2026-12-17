import { beforeEach, describe, expect, test, vi } from "vitest";

const apiMocks = vi.hoisted(() => ({
  getMessages: vi.fn(),
  getSession: vi.fn(),
  getTodos: vi.fn(),
  listRunningSessions: vi.fn(),
  listSubagents: vi.fn(),
  subscribe: vi.fn(),
  unsubscribe: vi.fn(),
}));

vi.mock("./api", () => apiMocks);
vi.mock("@tauri-apps/plugin-notification", () => ({
  sendNotification: vi.fn(),
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: vi.fn(),
}));

import { sessionState, streamingMessages } from "./state.svelte";
import type { SessionMessage } from "./api";
import { guiPreferences } from "./settings.svelte";
import {
  createSessionState,
  loadLatestMessages,
  loadOlderMessages,
  loadSessionData,
  loadUntilMessageLoaded,
  MESSAGE_PAGE_SIZE,
  parseSessionMessages,
  replaceHistoryWindow,
} from "./session";

const created_at = "2026-12-01T00:00:00.000Z";

function sm(id: string, text = `text of ${id}`): SessionMessage {
  return {
    kind: "user",
    id,
    content: [{ type: "text", text }],
    created_at,
  };
}

function range(from: number, to: number): SessionMessage[] {
  const out: SessionMessage[] = [];
  for (let i = from; i <= to; i++) out.push(sm(`m${i}`));
  return out;
}

function parsedRange(from: number, to: number) {
  return parseSessionMessages(range(from, to));
}

function assistantSm(
  id: string,
  totalTokens: number,
  text = `reply ${id}`,
): SessionMessage {
  return {
    kind: "assistant",
    id,
    content: [{ type: "text", text }],
    token_usage: {
      prompt_tokens: totalTokens - 10,
      completion_tokens: 10,
      total_tokens: totalTokens,
    },
    response_id: null,
    model_id: null,
    finish_reason: null,
    created_at,
  };
}

function seedWindow(
  id: string,
  from: number,
  to: number,
  cursor: string | null,
) {
  const s = createSessionState({ id });
  s.messages = parsedRange(from, to);
  s.messages_loaded = true;
  s.history_cursor = cursor;
  s.history_paginated = guiPreferences.chat.paginateHistory;
  sessionState.sessions.push(s);
  return s;
}

const sessionInfo = {
  id: "s1",
  phase: "idle",
  title: "Test",
  parent_id: null,
  project_id: "p",
  working_dir: "/tmp",
  message_count: 160,
  created_at,
  updated_at: created_at,
  auto_approve_level: null,
  model_key: null,
};

describe("message pagination (frontend)", () => {
  beforeEach(() => {
    sessionState.sessions.splice(0, sessionState.sessions.length);
    sessionState.activeSessionId = null;
    for (const k of Object.keys(streamingMessages)) {
      delete streamingMessages[k];
    }
    guiPreferences.chat.paginateHistory = false;
    vi.clearAllMocks();
    apiMocks.getSession.mockResolvedValue(sessionInfo);
    apiMocks.getTodos.mockResolvedValue({ todos: [] });
    apiMocks.listRunningSessions.mockResolvedValue([]);
    apiMocks.listSubagents.mockResolvedValue([]);
    apiMocks.subscribe.mockResolvedValue(undefined);
    apiMocks.unsubscribe.mockResolvedValue(undefined);
  });

  test("开关关闭（默认）：hydrateSession 以 limit=null 拉全量，history_cursor 为 null，loadOlderMessages 不发请求", async () => {
    apiMocks.getMessages.mockResolvedValue({
      messages: range(1, 160),
      next_cursor: null,
    });
    const s = await loadSessionData("s1");

    expect(apiMocks.getMessages).toHaveBeenCalledTimes(1);
    expect(apiMocks.getMessages).toHaveBeenCalledWith("s1", null, null);
    expect(s.messages.length).toBe(160);
    expect(s.messages[0].id).toBe("m1");
    expect(s.messages.at(-1)?.id).toBe("m160");
    expect(s.history_cursor).toBeNull();
    expect(s.messages_loaded).toBe(true);

    const added = await loadOlderMessages("s1");
    expect(added).toBe(0);
    expect(apiMocks.getMessages).toHaveBeenCalledTimes(1);
  });

  test("开关开启：首屏只拉 40 条尾页；游标到顶后 history_cursor 为 null", async () => {
    guiPreferences.chat.paginateHistory = true;
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: range(121, 160),
      next_cursor: "120",
    });
    const s = await loadSessionData("s1");
    expect(apiMocks.getMessages).toHaveBeenCalledWith("s1", null, 40);
    expect(MESSAGE_PAGE_SIZE).toBe(40);
    expect(s.messages.length).toBe(40);
    expect(s.messages[0].id).toBe("m121");
    expect(s.history_cursor).toBe("120");

    // 用户已往上翻到顶（窗口 m1..m160 已是全量、游标为 null）：
    // 重访拉真实尾页（limit=40 只回末尾 40 条 m121..m160），合并后仍保留全量且游标保持 null。
    s.messages = parsedRange(1, 160);
    s.history_cursor = null;
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: range(121, 160),
      next_cursor: "120",
    });
    await loadSessionData("s1");
    expect(s.messages.map((m) => m.id)).toEqual(range(1, 160).map((m) => m.id));
    expect(s.history_cursor).toBeNull();
    expect(s.history_paginated).toBe(true);
  });

  test("开关开启的重访：新尾页接得上时保留已前插前缀且不挖洞，接不上时退回整窗替换", async () => {
    guiPreferences.chat.paginateHistory = true;
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: range(121, 160),
      next_cursor: "120",
    });
    const s = await loadSessionData("s1");
    const genAfterFirstLoad = s.history_gen;

    // 用户已往上翻到 m81..m120，游标在 m81 之前。
    s.messages = [...parsedRange(81, 120), ...s.messages];
    s.history_cursor = "80";

    // 新增 4 条到 m164，按 limit=40 真实尾页是末尾 40 条 m125..m164（m125 仍在旧窗口内，游标 m125 前的偏移）。
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: range(125, 164),
      next_cursor: "124",
    });
    await loadSessionData("s1");
    expect(s.messages.map((m) => m.id)).toEqual(
      range(81, 164).map((m) => m.id),
    );
    expect(s.history_cursor).toBe("80");
    expect(s.history_gen).toBe(genAfterFirstLoad); // 前插窗口没被整体替换

    // 又涌入很多新消息，新尾页第一条 m501 不在窗口里：不能拼旧前缀挖洞，整窗替换。
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: range(501, 540),
      next_cursor: "500",
    });
    await loadSessionData("s1");
    expect(s.messages.length).toBe(40);
    expect(s.messages[0].id).toBe("m501");
    expect(s.messages.at(-1)?.id).toBe("m540");
    expect(s.history_cursor).toBe("500");
    expect(s.history_gen).toBe(genAfterFirstLoad + 1);
  });

  test("loadOlderMessages 前插去重、刷新 message_rewrite_revision、不改 token_usage/history_gen，并发共享 Promise", async () => {
    guiPreferences.chat.paginateHistory = true;
    const s = seedWindow("s1", 61, 120, "byte-1000");
    s.history_gen = 5;
    s.token_usage = {
      prompt_tokens: 900,
      completion_tokens: 50,
      total_tokens: 950,
      context_window: 200_000,
    };
    const usageRef = s.token_usage;
    const revBefore = s.message_rewrite_revision;

    let release!: (value: {
      messages: SessionMessage[];
      next_cursor: string;
    }) => void;
    apiMocks.getMessages.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    const p1 = loadOlderMessages("s1");
    const p2 = loadOlderMessages("s1");
    expect(p1).toBe(p2);
    expect(apiMocks.getMessages).toHaveBeenCalledTimes(1);
    expect(apiMocks.getMessages).toHaveBeenCalledWith(
      "s1",
      "byte-1000",
      MESSAGE_PAGE_SIZE,
    );
    expect(s.history_loading_older).toBe(true);

    const toolMsg: SessionMessage = {
      kind: "tool",
      id: "t-old",
      tool_call_id: "call_old",
      name: "read_file",
      args: '{"path":"/a.txt"}',
      result: [{ type: "text", text: "ok" }],
      meta: {},
      created_at,
    };
    release({
      messages: [...range(45, 61), toolMsg, sm("m62")],
      next_cursor: "byte-500",
    });
    const added = await p1;
    expect(added).toBe(17); // m45..m60 (16) + t-old (1)；m61、m62 已在窗口内去重
    expect(s.messages[0].id).toBe("m45");
    expect(s.messages.at(-1)?.id).toBe("m120");
    const ids = s.messages.map((m) => m.id);
    expect(new Set(ids).size).toBe(ids.length);
    expect(ids.indexOf("t-old")).toBe(16);
    const toolParsed = s.messages[16];
    expect(toolParsed.type).toBe("tool");
    if (toolParsed.type === "tool") {
      expect(toolParsed.tool_name).toBe("read_file");
      expect(toolParsed.arguments).toBe('{"path":"/a.txt"}');
    }
    expect(s.history_cursor).toBe("byte-500");
    expect(s.history_loading_older).toBe(false);
    expect(s.message_rewrite_revision).toBe(revBefore + 1);
    expect(s.history_gen).toBe(5);
    expect(s.token_usage).toBe(usageRef); // 不被旧页的 token_usage 覆盖
  });

  test("用户关键 case：loadOlderMessages 在飞期间流式增长 + Stopped flush 往尾部追加，前插后流式缓冲与尾部新消息都不丢不重", async () => {
    guiPreferences.chat.paginateHistory = true;
    const s = seedWindow("s1", 81, 120, "c80");
    s.phase = "streaming";
    s.token_usage = {
      prompt_tokens: 500,
      completion_tokens: 20,
      total_tokens: 520,
      context_window: 200_000,
    };
    streamingMessages[s.id] = [
      {
        id: "stream-live",
        type: "assistant",
        content: [{ type: "text", text: "partial" }],
        created_at,
      },
    ];

    let release!: (value: {
      messages: SessionMessage[];
      next_cursor: string | null;
    }) => void;
    apiMocks.getMessages.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    const olderPromise = loadOlderMessages("s1");

    // 在飞期间：流式文本持续增长（整体替换消息对象，模拟 events.ts 的写法），
    // 同时发生尾部追加（steer 入流式缓冲、用户新消息与 Stopped 落盘进 messages）。
    for (let i = 0; i < 50; i++) {
      streamingMessages[s.id] = [
        {
          id: "stream-live",
          type: "assistant",
          content: [{ type: "text", text: `partial ${"word ".repeat(i)}` }],
          created_at,
        },
      ];
    }
    streamingMessages[s.id] = [
      ...streamingMessages[s.id],
      {
        id: "steer-live",
        type: "steer",
        content: [{ type: "text", text: "steer while loading" }],
        created_at,
      },
    ];
    s.messages.push({
      id: "u-mid-flight",
      type: "user",
      content: [{ type: "text", text: "user sent while loading" }],
      created_at,
    });
    s.messages.push({
      id: "a-flushed-at-stop",
      type: "assistant",
      content: [{ type: "text", text: "flushed at stop" }],
      created_at,
    });

    release({ messages: range(41, 80), next_cursor: "c40" });
    const added = await olderPromise;

    expect(added).toBe(40);
    const ids = s.messages.map((m) => m.id);
    expect(s.messages.length).toBe(40 + 40 + 2);
    expect(ids.slice(0, 40)).toEqual(range(41, 80).map((m) => m.id));
    expect(ids.slice(40, 80)).toEqual(range(81, 120).map((m) => m.id));
    expect(ids.at(-2)).toBe("u-mid-flight");
    expect(ids.at(-1)).toBe("a-flushed-at-stop");
    expect(new Set(ids).size).toBe(ids.length);

    // 流式缓冲区未被前插动过，文本还在增长后的最新状态。
    expect(streamingMessages[s.id]).toHaveLength(2);
    expect(streamingMessages[s.id][0].id).toBe("stream-live");
    expect(streamingMessages[s.id].map((m) => m.id)).not.toContainEqual(
      expect.stringMatching(/^m\d+$/),
    );
    expect(s.token_usage?.total_tokens).toBe(520);
    expect(s.history_cursor).toBe("c40");
  });

  test("在飞翻页期间发生整体替换（compact / MessageReplaced 的 loadLatestMessages 或 history_gen 变化）→ 晚到旧页整页丢弃、游标不被回写", async () => {
    guiPreferences.chat.paginateHistory = true;
    const s = seedWindow("s1", 81, 120, "c80");

    let releaseOld!: (value: {
      messages: SessionMessage[];
      next_cursor: string;
    }) => void;
    apiMocks.getMessages.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          releaseOld = resolve;
        }),
    );
    const stalePagePromise = loadOlderMessages("s1");
    expect(s.history_loading_older).toBe(true);

    const compacted = [sm("summary-new", "summary"), ...range(201, 239)];
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: compacted,
      next_cursor: "cCompact",
    });
    await loadLatestMessages("s1");
    expect(s.history_gen).toBe(1);
    expect(s.messages.length).toBe(40);
    expect(s.history_cursor).toBe("cCompact");

    // 请求换窗口后立即在新代次上再发翻页：不应被仍在飞的旧代次请求挡住。
    releaseOld({ messages: range(41, 80), next_cursor: "c40" });
    const added = await stalePagePromise;
    expect(added).toBe(0);
    expect(s.messages.length).toBe(40);
    expect(s.messages[0].id).toBe("summary-new");
    expect(s.history_cursor).toBe("cCompact");
    expect(s.history_loading_older).toBe(false);
  });

  test("loadLatestMessages 并发两次：晚到的旧响应不会覆盖后发起的新结果", async () => {
    guiPreferences.chat.paginateHistory = true;
    const s = seedWindow("s1", 50, 80, "c49");
    const resolvers: Array<
      (v: { messages: SessionMessage[]; next_cursor: string | null }) => void
    > = [];
    apiMocks.getMessages.mockImplementation(
      () =>
        new Promise((resolve) => {
          resolvers.push(resolve);
        }),
    );

    const p1 = loadLatestMessages("s1");
    const p2 = loadLatestMessages("s1");
    expect(resolvers.length).toBe(2);

    resolvers[1]({ messages: range(121, 160), next_cursor: "120" });
    await p2;
    resolvers[0]({ messages: range(1, 40), next_cursor: "0-old" });
    await p1;

    expect(s.messages.length).toBe(40);
    expect(s.messages[0].id).toBe("m121");
    expect(s.history_cursor).toBe("120");
  });

  test("开关关闭时 loadLatestMessages 用 limit=null 拉全量并清 history_cursor", async () => {
    const s = seedWindow("s1", 81, 120, "c80");
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: range(1, 160),
      next_cursor: null,
    });
    await loadLatestMessages("s1");
    expect(apiMocks.getMessages).toHaveBeenCalledWith("s1", null, null);
    expect(s.messages.length).toBe(160);
    expect(s.history_cursor).toBeNull();
  });

  test("loadUntilMessageLoaded：按大页往前连续拉直到目标入窗；目标不存在翻到顶返回 false", async () => {
    guiPreferences.chat.paginateHistory = true;
    const s = seedWindow("s1", 161, 200, "c160");
    apiMocks.getMessages.mockImplementation(
      (_id: string, before: string | null) => {
        if (before === "c160") {
          return Promise.resolve({
            messages: range(41, 160),
            next_cursor: "c40",
          });
        }
        if (before === "c40") {
          return Promise.resolve({
            messages: range(1, 40),
            next_cursor: null,
          });
        }
        throw new Error(`unexpected cursor ${before}`);
      },
    );

    const found = await loadUntilMessageLoaded("s1", "m50");
    expect(found).toBe(true);
    expect(apiMocks.getMessages).toHaveBeenCalledTimes(1);
    expect(apiMocks.getMessages).toHaveBeenCalledWith("s1", "c160", 120);
    expect(s.messages.map((m) => m.id)).toEqual(
      range(41, 200).map((m) => m.id),
    );
    expect(s.history_cursor).toBe("c40");

    const foundEarly = await loadUntilMessageLoaded("s1", "m1");
    expect(foundEarly).toBe(true);
    expect(s.messages.map((m) => m.id)).toEqual(range(1, 200).map((m) => m.id));
    expect(s.history_cursor).toBeNull();

    const missing = await loadUntilMessageLoaded("s1", "does-not-exist");
    expect(missing).toBe(false);
  });

  test("loadUntilMessageLoaded：signal 中止后不再发后续请求，也不回写旧游标", async () => {
    guiPreferences.chat.paginateHistory = true;
    const s = seedWindow("s1", 161, 200, "c160");
    const ctrl = new AbortController();
    apiMocks.getMessages.mockImplementationOnce(() =>
      Promise.resolve().then(() => {
        ctrl.abort();
        return { messages: range(101, 160), next_cursor: "c100" };
      }),
    );

    const found = await loadUntilMessageLoaded("s1", "m1", ctrl.signal);
    expect(found).toBe(false);
    // 已完成的这一批前插进窗口是正常连续历史；之后循环因 signal.aborted 立刻退出。
    expect(apiMocks.getMessages).toHaveBeenCalledTimes(1);
    expect(s.messages.length).toBe(40 + 60);
    expect(s.messages.some((m) => m.id === "m1")).toBe(false);
    expect(s.history_cursor).toBe("c100");
  });

  test("loadUntilMessageLoaded 在开关关闭时不拉历史，只看已加载窗口", async () => {
    const s = seedWindow("s1", 1, 40, null);
    expect(await loadUntilMessageLoaded("s1", "m5")).toBe(true);
    expect(await loadUntilMessageLoaded("s1", "m999")).toBe(false);
    expect(apiMocks.getMessages).not.toHaveBeenCalled();
    expect(s.messages.length).toBe(40);
  });

  test("旧代次翻页仍在飞时新代次立即发新请求（不共享旧 Promise）；旧页迟到后被丢弃且不干扰新页状态", async () => {
    guiPreferences.chat.paginateHistory = true;
    const s = seedWindow("s1", 81, 120, "c80");

    let releaseOld!: (value: {
      messages: SessionMessage[];
      next_cursor: string;
    }) => void;
    apiMocks.getMessages.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          releaseOld = resolve;
        }),
    );
    const pOld = loadOlderMessages("s1");
    expect(apiMocks.getMessages).toHaveBeenCalledTimes(1);

    replaceHistoryWindow(
      s,
      {
        messages: range(201, 240),
        next_cursor: "c200",
      },
      true,
    );
    expect(s.history_loading_older).toBe(false);
    expect(s.history_gen).toBe(1);
    s.token_usage = {
      prompt_tokens: 5,
      completion_tokens: 5,
      total_tokens: 10,
      context_window: 200_000,
    };

    apiMocks.getMessages.mockResolvedValueOnce({
      messages: [assistantSm("m161", 500), ...range(162, 200)],
      next_cursor: "c160",
    });
    const pNew = loadOlderMessages("s1");
    expect(pNew).not.toBe(pOld);
    const addedNew = await pNew;
    expect(addedNew).toBe(40);
    expect(apiMocks.getMessages).toHaveBeenLastCalledWith(
      "s1",
      "c200",
      MESSAGE_PAGE_SIZE,
    );
    expect(s.messages.length).toBe(80);
    expect(s.messages[0].id).toBe("m161");
    expect(s.messages.at(-1)?.id).toBe("m240");
    expect(s.history_cursor).toBe("c160");
    expect(s.history_loading_older).toBe(false);
    expect(s.token_usage?.total_tokens).toBe(10); // 前插的 a159 带 500 旧 usage，不得覆盖

    releaseOld({ messages: range(1, 80), next_cursor: "c1" });
    expect(await pOld).toBe(0);
    expect(s.messages.length).toBe(80);
    expect(s.history_cursor).toBe("c160");
    expect(s.history_loading_older).toBe(false);
  });
  test("尾页并发：hydrateSession 慢请求晚于 loadLatestMessages 返回时不覆盖新窗口/旧游标", async () => {
    guiPreferences.chat.paginateHistory = true;
    let releaseSlow!: (v: {
      messages: SessionMessage[];
      next_cursor: string | null;
    }) => void;
    apiMocks.getMessages.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          releaseSlow = resolve;
        }),
    );
    // hydrateSession 发起：先读到慢页（模拟 compact 前发出的请求）
    const slowHydrate = loadSessionData("s1");
    await Promise.resolve();

    // 期间 MessageReplaced 触发 loadLatestMessages 发起并先返回新尾页
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: range(151, 190),
      next_cursor: "150",
    });
    await loadLatestMessages("s1");
    const s = sessionState.sessions.find((x) => x.id === "s1")!;
    expect(s.messages[0].id).toBe("m151");
    expect(s.history_cursor).toBe("150");

    // 慢的 hydrateSession 此时才回来，且带的是旧窗口数据和旧游标——不得落地
    releaseSlow({ messages: range(1, 40), next_cursor: "stale" });
    await slowHydrate;
    expect(s.messages.length).toBe(40);
    expect(s.messages[0].id).toBe("m151");
    expect(s.messages.at(-1)?.id).toBe("m190");
    expect(s.history_cursor).toBe("150");
  });

  test("applyTailPage merge：前缀中与新尾页重叠/乱序的 id 只出现一次，且不覆盖已有 token_usage", async () => {
    guiPreferences.chat.paginateHistory = true;
    // 本地前缀里 m128、m129 因本地 push 顺序排在 m125（tail[0]）之前，模拟提前 push 导致的相对位置错位。
    const initial = [
      ...parsedRange(1, 123),
      ...parsedRange(128, 129),
      ...parsedRange(124, 127),
      ...parsedRange(130, 160),
    ];
    const s = createSessionState({ id: "s1" });
    s.messages = initial;
    s.messages_loaded = true;
    s.history_paginated = true;
    s.history_cursor = "c120";
    s.token_usage = {
      prompt_tokens: 990,
      completion_tokens: 19,
      total_tokens: 1009,
      context_window: 200_000,
    };
    sessionState.sessions.push(s);

    // 重访尾页 limit=40：m125..m163 共 39 条 + m164 assistant = 40 条
    const tailItems = [...range(125, 163), assistantSm("m164", 555)];
    expect(tailItems.length).toBe(40);
    apiMocks.getMessages.mockResolvedValueOnce({
      messages: tailItems,
      next_cursor: "124",
    });
    await loadSessionData("s1");

    const ids = s.messages.map((m) => m.id);
    expect(new Set(ids).size).toBe(ids.length);
    expect(ids).toEqual(range(1, 164).map((m) => m.id));
    expect(s.history_cursor).toBe("c120"); // merge 不重置用户已前翻到的游标
    expect(s.token_usage?.total_tokens).toBe(1009); // 不用尾页 555 的旧 usage 回退
  });
});
