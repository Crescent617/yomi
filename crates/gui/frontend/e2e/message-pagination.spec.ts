import { expect, test } from "@playwright/test";

/**
 * 前端消息分页 e2e（GUI 开关 `guiPreferences.chat.paginateHistory`）：
 * - 开关关闭（默认）：拉全量（limit=null），无游标翻页，QueryNavigator 全量点，sessionPins 零额外请求。
 * - 开关开启：首屏只拉尾页 40 条；手动/向上滚翻页前插去重、锚点稳定、token_usage 不被旧页覆盖。
 * - Ctrl+F 补全更早历史且保持当前匹配不漂；收藏跳未加载消息补到连续后缀后定位。
 * - 用户点名场景：正在流式输出（底部文本持续增长）时往上滚动拉更早历史。
 */

const SESSION_ID = "pagination-e2e";
const created_at = "2026-12-01T00:00:00.000Z";

// 100 轮普通 user/assistant（共 200 条）：
// - u3 带独有 `needle-early-marker`（初始尾页之外，Ctrl+F 需补页才找到）；
// - u2、u50、u90 各带一次 `multi-mark`（初始尾页只含 u90 那 1 个，补完前插后共 3 个）；
// - a1 带附件标签，验证分页窗口只到 u81 时 sessionPins 仍能后台拿到最早一轮的附件。
const fixture = Array.from({ length: 100 }, (_, i) => {
  const turn = i + 1;
  const userExtra =
    (turn === 3 ? " needle-early-marker" : "") +
    (turn === 2 || turn === 50 || turn === 90 ? " multi-mark" : "");
  const block = (label: string, extra = "", tag = "") => ({
    kind: "text",
    type: "text",
    text:
      `${label} turn ${turn}${extra}\n` +
      `${label} detail line\n`.repeat(5) +
      tag,
  });
  return [
    {
      kind: "user" as const,
      id: `u${turn}`,
      content: [block("Question", userExtra)],
      created_at,
    },
    {
      kind: "assistant" as const,
      id: `a${turn}`,
      content: [
        block(
          "Answer",
          "",
          turn === 1
            ? "\n<yomi_attachments>\n/tmp/early-report.md\n</yomi_attachments>\n"
            : "",
        ),
      ],
      token_usage: {
        prompt_tokens: turn,
        completion_tokens: 10,
        total_tokens: turn + 10,
      },
      response_id: null,
      model_id: null,
      finish_reason: null,
      created_at,
    },
  ];
}).flat();

async function setupSessionWithMockedIpc(
  page: import("@playwright/test").Page,
  opts?: { delayMs?: number },
): Promise<string[]> {
  await page.goto("/e2e");
  await page.waitForFunction(() => window.__e2e);
  await page.setViewportSize({ width: 1280, height: 640 });
  // 所有 scrollTo 瞬移，避免平滑滚动动画与断言采样竞争。
  await page.emulateMedia({ reducedMotion: "reduce" });
  const pageErrors: string[] = [];
  page.on("pageerror", (e) => {
    const msg = e.stack || String(e);
    if (!msg.includes("at getCurrentWindow")) pageErrors.push(msg);
  });
  await page.evaluate(
    ({ fixture, sessionId, delayMs }) => {
      const calls: unknown[][] = [];
      (window as unknown as { __gmCalls: unknown[][] }).__gmCalls = calls;
      (
        window as unknown as { __TAURI_INTERNALS__: unknown }
      ).__TAURI_INTERNALS__ = {
        invoke: async (cmd: string, args?: Record<string, unknown>) => {
          if (cmd === "get_messages") {
            const before = (args?.before as string | null) ?? null;
            const limit = (args?.limit as number | null) ?? null;
            calls.push([args?.session_id ?? null, before, limit]);
            if (delayMs > 0 && before !== null) {
              await new Promise((r) => setTimeout(r, delayMs));
            }
            if (before === null && limit === null) {
              return { messages: fixture, next_cursor: null };
            }
            const end = Math.min(
              before != null ? Number(before) : fixture.length,
              fixture.length,
            );
            const pageSize = limit ?? fixture.length;
            const start = Math.max(0, end - pageSize);
            return {
              messages: fixture.slice(start, end),
              next_cursor: start > 0 ? String(start) : null,
            };
          }
          if (cmd === "get_session") {
            return {
              id: sessionId,
              phase: "idle",
              title: "Pagination E2E",
              parent_id: null,
              project_id: "p",
              working_dir: "/tmp",
              message_count: fixture.length,
              created_at: "2026-12-01T00:00:00.000Z",
              updated_at: "2026-12-01T00:00:00.000Z",
              auto_approve_level: null,
              model_key: null,
            };
          }
          if (cmd === "get_todos") return { todos: [] };
          if (cmd === "list_tasks") return [];
          if (cmd === "list_pet_packs") return [];
          if (cmd === "list_subagents") return [];
          if (cmd === "list_running_sessions") return [];
          if (cmd === "get_connection_info")
            return { connected: true, conn: "local" };
          return null;
        },
      };
    },
    { fixture, sessionId: SESSION_ID, delayMs: opts?.delayMs ?? 0 },
  );
  // 等应用壳层启动时的偏好加载落定（在裸 `/e2e` 下走 store 失败回退默认的 catch 分支）。
  await page.waitForTimeout(120);
  return pageErrors;
}

test("paginateHistory 开启：首屏 40 条尾页，pins 后台取全量，按钮翻页保锚点与 token_usage 直到到顶", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);

  const initial = await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;
    const { sessionPins } = window.__e2e.sessionPins;

    settings.guiPreferences.chat.paginateHistory = true;
    settings.guiPreferences.chat.autoScroll = true;

    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);

    const session = sessionLib.createSessionState({ id: sessionId });
    state.sessionState.sessions.push(session);
    await sessionLib.loadSessionData(sessionId);
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();

    const deadline = Date.now() + 3000;
    while (
      !sessionPins.attachments.includes("/tmp/early-report.md") &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 20));
    }
    await new Promise(requestAnimationFrame);
    await new Promise((resolve) => setTimeout(resolve, 60));

    const s = state.getSession(sessionId)!;
    return {
      paginatePref: settings.guiPreferences.chat.paginateHistory,
      length: s.messages.length,
      firstId: s.messages[0].id,
      cursor: s.history_cursor,
      tokenPrompt: s.token_usage?.prompt_tokens,
      railButtons: target.querySelectorAll(
        ".query-navigator-strip button[data-nav-id]",
      ).length,
      tailRendered: !!target.querySelector('[data-message-id="a100"]'),
      pinsHasEarlyAttachment: sessionPins.attachments.includes(
        "/tmp/early-report.md",
      ),
      calls: (window as unknown as { __gmCalls: unknown[][] }).__gmCalls,
    };
  }, SESSION_ID);

  expect(initial.paginatePref).toBe(true);
  expect(initial.calls[0]).toEqual([SESSION_ID, null, 40]);
  expect(initial.calls).toContainEqual([SESSION_ID, null, null]); // sessionPins 后台全量底本
  expect(initial.length).toBe(40);
  expect(initial.firstId).toBe("u81"); // 第 81..100 轮（后 20 轮，共 40 条）
  expect(initial.cursor).toBe("160");
  expect(initial.tokenPrompt).toBe(100);
  expect(initial.tailRendered).toBe(true);
  expect(initial.pinsHasEarlyAttachment).toBe(true);
  expect(initial.railButtons).toBe(20); // 方案 A：滑轨只列当前窗口里的 20 个提问

  // history_gen 整体变化（compact/clear 底本失效）而窗口游标仍非空时，pins 重拉全量底本。
  const afterGenBump = await page.evaluate(async (sessionId) => {
    const { tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const { sessionPins } = window.__e2e.sessionPins;
    const s = state.getSession(sessionId)!;
    const gmCalls = (window as unknown as { __gmCalls: unknown[][] }).__gmCalls;
    const callsBefore = gmCalls.length;
    s.history_gen += 1;
    await tick();
    const deadline = Date.now() + 3000;
    while (gmCalls.length <= callsBefore && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 20));
    }
    const doneDeadline = Date.now() + 3000;
    while (
      !sessionPins.attachments.includes("/tmp/early-report.md") &&
      Date.now() < doneDeadline
    ) {
      await new Promise((r) => setTimeout(r, 20));
    }
    return {
      length: s.messages.length,
      hasEarly: sessionPins.attachments.includes("/tmp/early-report.md"),
    };
  }, SESSION_ID);
  expect(afterGenBump).toEqual({ length: 40, hasEarly: true });

  // 依次翻 4 页：40 -> 80 -> 120 -> 160 -> 200（到顶游标 null）。
  for (const expectedLen of [80, 120, 160, 200]) {
    const result = await page.evaluate(
      async ({ sessionId, expected }) => {
        const { tick } = window.__e2e.svelte;
        const state = window.__e2e.state;
        const s = state.getSession(sessionId)!;
        const scroller =
          document.querySelector<HTMLDivElement>(".overflow-y-auto")!;
        scroller.scrollTop = 60;
        await tick();

        // 记下视口顶部可见的第一条消息及其相对容器顶的位置。
        const containerTop = scroller.getBoundingClientRect().top;
        let anchorId = "";
        let anchorOffset = 0;
        for (const el of scroller.querySelectorAll<HTMLElement>(
          "[data-message-id]",
        )) {
          const rect = el.getBoundingClientRect();
          if (rect.bottom > containerTop) {
            anchorId = el.getAttribute("data-message-id")!;
            anchorOffset = rect.top - containerTop;
            break;
          }
        }

        const beforeH = scroller.scrollHeight;
        const btn = document.querySelector<HTMLButtonElement>(
          'button[aria-label="Load earlier messages"]',
        )!;
        btn.click();
        const deadline = Date.now() + 5000;
        while (
          (s.messages.length < expected || s.history_loading_older) &&
          Date.now() < deadline
        ) {
          await new Promise((r) => setTimeout(r, 20));
        }
        await tick();
        await new Promise((r) => setTimeout(r, 80));
        await tick();

        const anchorEl = document.querySelector<HTMLElement>(
          `[data-message-id="${CSS.escape(anchorId)}"]`,
        );
        return {
          length: s.messages.length,
          cursor: s.history_cursor,
          ids: s.messages.map((m) => m.id),
          tokenPrompt: s.token_usage?.prompt_tokens,
          anchorOffsetAfter: anchorEl
            ? anchorEl.getBoundingClientRect().top -
              scroller.getBoundingClientRect().top
            : null,
          anchorOffsetBefore: anchorOffset,
          heightDelta: scroller.scrollHeight - beforeH,
          buttonStillThere: !!document.querySelector(
            'button[aria-label="Load earlier messages"]',
          ),
        };
      },
      { sessionId: SESSION_ID, expected: expectedLen },
    );

    expect(result.length).toBe(expectedLen);
    expect(new Set(result.ids).size).toBe(result.ids.length);
    expect(result.tokenPrompt).toBe(100);
    expect(result.anchorOffsetAfter).not.toBeNull();
    expect(
      Math.abs(result.anchorOffsetAfter! - result.anchorOffsetBefore),
    ).toBeLessThan(60);
    if (expectedLen < 200) {
      expect(result.cursor).not.toBeNull();
      expect(result.buttonStillThere).toBe(true);
    } else {
      expect(result.cursor).toBeNull();
      expect(result.buttonStillThere).toBe(false);
    }
  }

  const endState = await page.evaluate((sessionId) => {
    const s = window.__e2e.state.getSession(sessionId)!;
    return { firstId: s.messages[0].id };
  }, SESSION_ID);
  expect(endState.firstId).toBe("u1");
  expect(pageErrors).toEqual([]);
});

test("开关关闭（默认）：一次拉全量 limit=null，无游标无翻页按钮，滑轨全量点，sessionPins 零额外请求", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);

  const result = await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;

    // 保持默认（false），同时显式确认默认就是关闭。
    const defaultPref = settings.defaultGuiPreferences.chat.paginateHistory;
    const currentPref = settings.guiPreferences.chat.paginateHistory;

    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);

    const session = sessionLib.createSessionState({ id: sessionId });
    state.sessionState.sessions.push(session);
    await sessionLib.loadSessionData(sessionId);
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();
    await new Promise((r) => setTimeout(r, 150));
    await tick();

    const s = state.getSession(sessionId)!;
    return {
      defaultPref,
      currentPref,
      calls: (window as unknown as { __gmCalls: unknown[][] }).__gmCalls,
      length: s.messages.length,
      firstId: s.messages[0].id,
      lastId: s.messages.at(-1)!.id,
      cursor: s.history_cursor,
      buttonCount: document.querySelectorAll(
        'button[aria-label="Load earlier messages"]',
      ).length,
      railButtons: target.querySelectorAll(
        ".query-navigator-strip button[data-nav-id]",
      ).length,
    };
  }, SESSION_ID);

  expect(result.defaultPref).toBe(false);
  expect(result.currentPref).toBe(false);
  // 只有初次全量请求这一次 get_messages；sessionPins 因 history_cursor 为 null 不再额外拉全量。
  expect(result.calls).toEqual([[SESSION_ID, null, null]]);
  expect(result.length).toBe(200);
  expect(result.firstId).toBe("u1");
  expect(result.lastId).toBe("a100");
  expect(result.cursor).toBeNull();
  expect(result.buttonCount).toBe(0);
  expect(result.railButtons).toBe(100);
  expect(pageErrors).toEqual([]);
});

test("Ctrl+F 开启后自动补齐更早页直到找到只在 u3 的 needle 并高亮定位", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);
  await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;

    settings.guiPreferences.chat.paginateHistory = true;
    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);
    const session = sessionLib.createSessionState({ id: sessionId });
    state.sessionState.sessions.push(session);
    await sessionLib.loadSessionData(sessionId);
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();
  }, SESSION_ID);

  await page.keyboard.press("Control+f");
  const searchbar = page.getByRole("search", { name: "Search messages" });
  await expect(searchbar).toBeVisible();
  const input = searchbar.getByRole("textbox", { name: "Search messages" });
  await input.fill("needle-early-marker");

  // 补页跑完：游标耗尽、200 条全在窗口、计数为 1/1。
  await expect(searchbar.getByText(/^\d+\/\d+$/)).toHaveText("1/1", {
    timeout: 8000,
  });
  await page.waitForFunction((sessionId) => {
    const s = window.__e2e.state.getSession(sessionId);
    return (
      s?.history_cursor === null &&
      s.messages.length === 200 &&
      s.messages.some((m) => m.id === "u3")
    );
  }, SESSION_ID);

  // u3 已渲染且进入视口附近（不是只进了数据层）。
  await expect
    .poll(() =>
      page.evaluate((sessionId) => {
        const s = window.__e2e.state.getSession(sessionId)!;
        const scroller =
          document.querySelector<HTMLDivElement>(".overflow-y-auto")!;
        const el = document.querySelector<HTMLElement>(
          '[data-message-id="u3"]',
        );
        if (!el)
          return {
            inDom: false,
            visible: false,
            ids: s.messages.map((m) => m.id),
          };
        const r = el.getBoundingClientRect();
        const cr = scroller.getBoundingClientRect();
        return {
          inDom: true,
          visible: r.bottom > cr.top - 100 && r.top < cr.bottom + 100,
          ids: s.messages.map((m) => m.id),
        };
      }, SESSION_ID),
    )
    .toMatchObject({ inDom: true, visible: true });

  const ids = await page.evaluate(
    (sessionId) =>
      window.__e2e.state.getSession(sessionId)!.messages.map((m) => m.id),
    SESSION_ID,
  );
  expect(new Set(ids).size).toBe(ids.length);
  expect(pageErrors).toEqual([]);
});

test("Ctrl+F 后台前插了更靠前的匹配时，当前匹配仍停在原消息（index 同步后移）且视口不乱跳", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page, { delayMs: 80 });
  await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;

    settings.guiPreferences.chat.paginateHistory = true;
    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);
    const session = sessionLib.createSessionState({ id: sessionId });
    state.sessionState.sessions.push(session);
    await sessionLib.loadSessionData(sessionId);
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();
  }, SESSION_ID);

  await page.keyboard.press("Control+f");
  const searchbar = page.getByRole("search", { name: "Search messages" });
  await expect(searchbar).toBeVisible();
  const input = searchbar.getByRole("textbox", { name: "Search messages" });
  await input.fill("multi-mark");

  // 初始窗口只有 u90 一个匹配（1/1）；后台补上 u1..u80 后出现 u2、u50 两个更早匹配。
  // 期望计数变 3/3（activeIndex=2），即仍然停在 u90 而不是跳到 u2（1/3）。
  await expect(searchbar.getByText(/^\d+\/\d+$/)).toHaveText("3/3", {
    timeout: 8000,
  });
  await page.waitForTimeout(200); // 等可能被误触发的平滑/跳转变现（已设 reduceMotion 仍留余量）

  const pos = await page.evaluate((sessionId) => {
    const s = window.__e2e.state.getSession(sessionId)!;
    const scroller =
      document.querySelector<HTMLDivElement>(".overflow-y-auto")!;
    const u90 = document.querySelector<HTMLElement>('[data-message-id="u90"]');
    const cr = scroller.getBoundingClientRect();
    const r = u90?.getBoundingClientRect();
    return {
      historyCursor: s.history_cursor,
      len: s.messages.length,
      u90InViewport: !!r && r.bottom > cr.top && r.top < cr.bottom,
    };
  }, SESSION_ID);
  expect(pos.historyCursor).toBeNull();
  expect(pos.len).toBe(200);
  expect(pos.u90InViewport).toBe(true);
  expect(pageErrors).toEqual([]);
});

test("正在输出中往上滚动拉历史：流式缓冲持续增长、中途尾部追加，前插不丢不重、不吸底、锚点稳", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page, { delayMs: 180 });

  const result = await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const phaseLib = window.__e2e.phaseLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;

    settings.guiPreferences.chat.paginateHistory = true;
    settings.guiPreferences.chat.autoScroll = true;

    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);

    state.sessionState.sessions.push(
      sessionLib.createSessionState({ id: sessionId }),
    );
    await sessionLib.loadSessionData(sessionId); // 尾页 40 条 u81..a100，游标 "160"
    const session = state.getSession(sessionId)!;
    phaseLib.setSessionPhase(session, "streaming");
    (session as unknown as { is_running: boolean }).is_running = true;

    const ts = new Date().toISOString();
    const baseText = Array.from(
      { length: 40 },
      (_, i) => `live line ${i}: streaming content flowing`,
    ).join("\n");
    state.streamingMessages[sessionId] = [
      {
        id: "live-stream",
        type: "assistant",
        content: [{ type: "text", text: baseText }],
        created_at: ts,
      },
    ];
    state.sessionState.activeSessionId = sessionId;
    mount(MessageList, { target });
    await tick();
    await new Promise(requestAnimationFrame);
    await new Promise((r) => setTimeout(r, 120));

    const scroller = target.querySelector<HTMLDivElement>(".overflow-y-auto")!;
    const distanceFromBottom = () =>
      Math.max(
        0,
        scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight,
      );
    const initiallyFollowing = distanceFromBottom() <= 80;

    // 真实手势顺序（同 scroll-follow.spec.ts）：先在底部向上滚轮释放 pin，
    // 再把位置挪到当前窗口顶部附近（scrollTop=120 < 200），随后发向上滚轮触发自动拉历史。
    scroller.dispatchEvent(
      new WheelEvent("wheel", { deltaY: -120, bubbles: true, composed: true }),
    );
    await tick();
    scroller.scrollTop = 120;
    scroller.dispatchEvent(new Event("scroll"));
    await tick();
    scroller.scrollTop = 120;

    const captureDomAnchor = () => {
      const cTop = scroller.getBoundingClientRect().top;
      for (const el of scroller.querySelectorAll<HTMLElement>(
        "[data-message-id]",
      )) {
        const r = el.getBoundingClientRect();
        if (r.bottom > cTop) {
          return {
            id: el.getAttribute("data-message-id")!,
            offset: r.top - cTop,
          };
        }
      }
      return null;
    };
    const domAnchor = captureDomAnchor();
    const genBefore = session.history_gen;

    scroller.dispatchEvent(
      new WheelEvent("wheel", {
        deltaY: -120,
        bubbles: true,
        composed: true,
      }),
    );
    const sawLoadingOlder = session.history_loading_older;

    // 在飞期间让流式文本大幅增长（底部不断长高，几千像素量级），中途再往尾部追加一条 assistant。
    let extraLines = 40;
    let appendedMidFlight = false;
    const interval = setInterval(() => {
      extraLines += 25;
      const text = Array.from(
        { length: extraLines },
        (_, i) => `live line ${i}: streaming content flowing longer and longer`,
      ).join("\n");
      state.streamingMessages[sessionId] = [
        {
          id: "live-stream",
          type: "assistant",
          content: [{ type: "text", text }],
          created_at: ts,
        },
      ];
      if (!appendedMidFlight) {
        appendedMidFlight = true;
        sessionLib.appendSessionMessages(session, [
          {
            id: "mid-flight-tail-append",
            type: "assistant",
            content: [
              { type: "text", text: "interim message appended to tail" },
            ],
            created_at: ts,
          },
        ]);
      }
    }, 15);

    const deadline = Date.now() + 4000;
    while (
      (session.history_loading_older || session.messages.length < 80) &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 15));
    }
    // 给前插后的 tick + 锚点恢复充足落地时间（流式增长期间也一直开着 interval）。
    await new Promise((r) => setTimeout(r, 80));
    clearInterval(interval);
    await tick();
    await new Promise(requestAnimationFrame);

    const anchorEl = domAnchor
      ? scroller.querySelector<HTMLElement>(
          `[data-message-id="${CSS.escape(domAnchor.id)}"]`,
        )
      : null;
    const anchorOffsetAfter = anchorEl
      ? anchorEl.getBoundingClientRect().top -
        scroller.getBoundingClientRect().top
      : null;
    const streamLenBefore =
      (
        state.streamingMessages[sessionId]?.[0]?.content?.[0] as
          | { text?: string }
          | undefined
      )?.text?.length ?? 0;

    // 再做一次猛的流式增长（额外 +200 行）：若底部 pin 被错误重新吸上，ResizeObserver 会把视口吸回底部。
    const distBeforeBurst = distanceFromBottom();
    const burstText = Array.from(
      { length: extraLines + 200 },
      (_, i) =>
        `burst line ${i}: even more streamed text arriving after prepend`,
    ).join("\n");
    state.streamingMessages[sessionId] = [
      {
        id: "live-stream",
        type: "assistant",
        content: [{ type: "text", text: burstText }],
        created_at: ts,
      },
    ];
    await tick();
    await new Promise(requestAnimationFrame);
    await new Promise((r) => setTimeout(r, 100));
    await new Promise(requestAnimationFrame);
    const distAfterBurst = distanceFromBottom();

    return {
      initiallyFollowing,
      sawLoadingOlder,
      genBefore,
      genAfter: session.history_gen,
      firstId: session.messages[0].id,
      len: session.messages.length,
      ids: session.messages.map((m) => m.id),
      cursor: session.history_cursor,
      lastId: session.messages.at(-1)?.id,
      containsLiveInStored: session.messages.some(
        (m) => m.id === "live-stream",
      ),
      streamBufferCount: state.streamingMessages[sessionId]?.length ?? -1,
      streamTextLenBeforeBurst: streamLenBefore,
      anchorBeforeOffset: domAnchor?.offset ?? null,
      anchorOffsetAfter,
      distBeforeBurst,
      distAfterBurst,
    };
  }, SESSION_ID);

  expect(result.initiallyFollowing).toBe(true);
  expect(result.sawLoadingOlder).toBe(true);
  expect(result.len).toBe(81); // 新前插 40 条（u61..a80）+ 原窗口 40 条 + 在飞追加的 1 条
  expect(result.ids[0]).toBe("u61");
  expect(result.ids[40]).toBe("u81");
  expect(result.lastId).toBe("mid-flight-tail-append");
  expect(new Set(result.ids).size).toBe(result.ids.length);
  expect(result.cursor).toBe("120");
  expect(result.genAfter).toBe(result.genBefore);
  expect(result.containsLiveInStored).toBe(false); // 流式消息仍在缓冲，没混进已持久化 messages
  expect(result.streamBufferCount).toBe(1);
  expect(result.streamTextLenBeforeBurst).toBeGreaterThan(2000); // 流式增长文本没丢
  expect(result.anchorBeforeOffset).not.toBeNull();
  expect(result.anchorOffsetAfter).not.toBeNull();
  expect(
    Math.abs(result.anchorOffsetAfter! - result.anchorBeforeOffset!),
  ).toBeLessThan(60);
  // 前插完成并继续流式增长 +200 行后，底部距离始终很大（没被吸回底部）。
  expect(result.distBeforeBurst).toBeGreaterThan(1000);
  expect(result.distAfterBurst).toBeGreaterThan(1000);
  expect(pageErrors).toEqual([]);
});

test("收藏跳到未加载的早期消息：按需连续补齐到窗口后定位并清除请求", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);
  await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;

    settings.guiPreferences.chat.paginateHistory = true;
    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);
    const session = sessionLib.createSessionState({ id: sessionId });
    state.sessionState.sessions.push(session);
    await sessionLib.loadSessionData(sessionId);
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();
    state.requestScrollToMessage("u5");
  }, SESSION_ID);

  await page.waitForFunction(
    (sessionId) => {
      const state = window.__e2e.state;
      const s = state.getSession(sessionId);
      return (
        state.scrollToMessageRequest.messageId === null &&
        !!s?.messages.some((m) => m.id === "u5")
      );
    },
    SESSION_ID,
    { timeout: 8000 },
  );

  await expect
    .poll(() =>
      page.evaluate(() => {
        const scroller =
          document.querySelector<HTMLDivElement>(".overflow-y-auto")!;
        const el = document.querySelector<HTMLElement>(
          '[data-message-id="u5"]',
        );
        if (!el) return false;
        const r = el.getBoundingClientRect();
        const cr = scroller.getBoundingClientRect();
        return r.bottom > cr.top && r.top < cr.bottom;
      }),
    )
    .toBe(true);

  const info = await page.evaluate((sessionId) => {
    const s = window.__e2e.state.getSession(sessionId)!;
    return {
      len: s.messages.length,
      firstId: s.messages[0].id,
      ids: s.messages.map((m) => m.id),
    };
  }, SESSION_ID);
  expect(info.len).toBe(200);
  expect(info.firstId).toBe("u1");
  expect(new Set(info.ids).size).toBe(info.ids.length);
  expect(pageErrors).toEqual([]);
});

test("首屏窗口没有任何 type=user 消息时，前插带进 user 消息不会误触发吸底", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);

  const result = await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;

    settings.guiPreferences.chat.paginateHistory = true;
    settings.guiPreferences.chat.autoScroll = true;

    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);

    // 首屏窗口全是由 assistant 组成的可见存储行（模拟 40 条 limit 被工具/助手占满、
    // 没有任何普通 user 落在窗口里的情形）。
    const assistantOnlyTail = Array.from({ length: 50 }, (_, i) => ({
      kind: "assistant" as const,
      id: `only-asst-${i + 1}`,
      content: [
        {
          type: "text" as const,
          text: `only assistant row ${i + 1}\n` + `more text line\n`.repeat(6),
        },
      ],
      token_usage: null,
      response_id: null,
      model_id: null,
      finish_reason: null,
      created_at: "2026-12-01T00:00:00.000Z",
    }));
    state.sessionState.sessions.push(
      sessionLib.createSessionState({ id: sessionId }),
    );
    const s = state.getSession(sessionId)!;
    sessionLib.loadSessionMessages(sessionId, assistantOnlyTail);
    s.history_cursor = "40"; // 非空游标：上方还有更早历史可翻
    s.history_paginated = true; // 该 50 条窗口本身就是分页窗口
    const initialHadUser = s.messages.some((m) => m.type === "user");

    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();
    await new Promise(requestAnimationFrame);
    // 等过 GEOMETRY_SETTLE_MS（150ms）吸底稳定，模拟打开会话后往上拖滚动条。
    await new Promise((r) => setTimeout(r, 300));

    const scroller = target.querySelector<HTMLDivElement>(".overflow-y-auto")!;
    const distanceFromBottom = () =>
      Math.max(
        0,
        scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight,
      );
    // 分两步往上滚离开底部 pin 并落到顶部 200px 内（onScroll 自动触发加载更早页）。
    scroller.scrollTop = Math.max(0, scroller.scrollTop - 400);
    await new Promise((r) => setTimeout(r, 30));
    scroller.scrollTop = 100;
    scroller.dispatchEvent(new Event("scroll"));

    const cTop = scroller.getBoundingClientRect().top;
    let anchorId = "";
    let anchorOffsetBefore = 0;
    for (const el of scroller.querySelectorAll<HTMLElement>(
      "[data-message-id]",
    )) {
      const r = el.getBoundingClientRect();
      if (r.bottom > cTop) {
        anchorId = el.getAttribute("data-message-id")!;
        anchorOffsetBefore = r.top - cTop;
        break;
      }
    }
    const sawLoading = s.history_loading_older;
    const deadline = Date.now() + 5000;
    while (
      (s.history_loading_older || s.messages.length < 90) &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 20));
    }
    await new Promise((r) => setTimeout(r, 250)); // 覆盖 glueToBottom 的 rAF 重试链
    await tick();
    await new Promise(requestAnimationFrame);

    const anchorEl = document.querySelector<HTMLElement>(
      `[data-message-id="${CSS.escape(anchorId)}"]`,
    );
    const anchorOffsetAfter = anchorEl
      ? anchorEl.getBoundingClientRect().top -
        scroller.getBoundingClientRect().top
      : null;
    return {
      initialHadUser,
      sawLoading,
      len: s.messages.length,
      cursor: s.history_cursor,
      hasUserAfter: s.messages.some((m) => m.type === "user"),
      anchorOffsetBefore,
      anchorOffsetAfter,
      distFromBottom: distanceFromBottom(),
    };
  }, SESSION_ID);

  expect(result.initialHadUser).toBe(false);
  expect(result.sawLoading).toBe(true);
  expect(result.len).toBe(90);
  expect(result.cursor).toBeNull();
  expect(result.hasUserAfter).toBe(true);
  expect(result.anchorOffsetAfter).not.toBeNull();
  expect(
    Math.abs(result.anchorOffsetAfter! - result.anchorOffsetBefore),
  ).toBeLessThan(60);
  expect(result.distFromBottom).toBeGreaterThan(1000);
  expect(pageErrors).toEqual([]);
});

test("分页开启且窗口为部分尾页时关掉开关：立即补拉全量 limit=null、清游标且 pins 零额外请求", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);

  const result = await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;
    const { sessionPins } = window.__e2e.sessionPins;
    const gmCalls = (window as unknown as { __gmCalls: unknown[][] }).__gmCalls;

    settings.guiPreferences.chat.paginateHistory = true;
    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);
    state.sessionState.sessions.push(
      sessionLib.createSessionState({ id: sessionId }),
    );
    await sessionLib.loadSessionData(sessionId);
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();
    // 等初始 sessionPins 的后台全量底本请求完成，再开始统计切开关后的请求。
    const initDeadline = Date.now() + 3000;
    while (
      !sessionPins.attachments.includes("/tmp/early-report.md") &&
      Date.now() < initDeadline
    ) {
      await new Promise((r) => setTimeout(r, 20));
    }
    await new Promise((r) => setTimeout(r, 100));

    const s = state.getSession(sessionId)!;
    const lenBefore = s.messages.length;
    const cursorBefore = s.history_cursor;
    const callsBeforeToggle = gmCalls.length;

    settings.guiPreferences.chat.paginateHistory = false;
    const deadline = Date.now() + 5000;
    while (
      (s.messages.length !== 200 || s.history_cursor !== null) &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 20));
    }
    // 多等一会让可能存在的其它 $effect（如 session-pins）有机会发请求——期望它们不发。
    await new Promise((r) => setTimeout(r, 200));
    await tick();

    return {
      lenBefore,
      cursorBefore,
      lenAfter: s.messages.length,
      firstIdAfter: s.messages[0].id,
      cursorAfter: s.history_cursor,
      buttonCount: target.querySelectorAll(
        'button[aria-label="Load earlier messages"]',
      ).length,
      railButtons: target.querySelectorAll(
        ".query-navigator-strip button[data-nav-id]",
      ).length,
      callsAfterToggle: gmCalls.slice(callsBeforeToggle),
      pinsStillHasEarly: sessionPins.attachments.includes(
        "/tmp/early-report.md",
      ),
    };
  }, SESSION_ID);

  expect(result.lenBefore).toBe(40);
  expect(result.cursorBefore).toBe("160");
  expect(result.lenAfter).toBe(200);
  expect(result.firstIdAfter).toBe("u1");
  expect(result.cursorAfter).toBeNull();
  expect(result.buttonCount).toBe(0);
  expect(result.railButtons).toBe(100);
  expect(result.callsAfterToggle).toEqual([[SESSION_ID, null, null]]);
  expect(result.pinsStillHasEarly).toBe(true);
  expect(pageErrors).toEqual([]);
});

test("在设置面板（MessageList 卸载）关掉分页开关，回到会话挂载时自动补拉全量且清游标", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);

  const result = await page.evaluate(async (sessionId) => {
    const { mount, unmount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;
    const gmCalls = (window as unknown as { __gmCalls: unknown[][] }).__gmCalls;

    settings.guiPreferences.chat.paginateHistory = true;
    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);
    state.sessionState.sessions.push(
      sessionLib.createSessionState({ id: sessionId }),
    );
    await sessionLib.loadSessionData(sessionId);
    const s = state.getSession(sessionId)!;
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    const inst = mount(MessageList, { target });
    await tick();
    await new Promise((r) => setTimeout(r, 100));

    // 用户从 chat 切去设置页（Layout.svelte 互斥分支卸载了 MessageList）。
    await unmount(inst);

    // 在设置面板里关掉开关——此时 MessageList 不在 DOM/组件树里。
    const callsBeforeToggle = gmCalls.length;
    settings.guiPreferences.chat.paginateHistory = false;
    await new Promise((r) => setTimeout(r, 150));
    const lenWhileUnmounted = s.messages.length;
    const cursorWhileUnmounted = s.history_cursor;
    const callsWhileUnmounted = gmCalls.length - callsBeforeToggle;

    // 用户点回会话面板：重挂载 MessageList（开关早就是 false，不是 false->true->false 跳变）。
    mount(MessageList, { target });
    await tick();
    const deadline = Date.now() + 5000;
    while (
      (s.messages.length !== 200 || s.history_cursor !== null) &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 20));
    }
    await new Promise((r) => setTimeout(r, 200));
    await tick();

    return {
      lenWhileUnmounted,
      cursorWhileUnmounted,
      callsWhileUnmounted,
      lenAfter: s.messages.length,
      cursorAfter: s.history_cursor,
      callsSinceToggle: gmCalls.slice(callsBeforeToggle),
      buttonCount: target.querySelectorAll(
        'button[aria-label="Load earlier messages"]',
      ).length,
      railButtons: target.querySelectorAll(
        ".query-navigator-strip button[data-nav-id]",
      ).length,
    };
  }, SESSION_ID);

  expect(result.lenWhileUnmounted).toBe(40);
  expect(result.cursorWhileUnmounted).toBe("160");
  expect(result.callsWhileUnmounted).toBe(0); // 卸载期间没有任何组件发请求
  expect(result.lenAfter).toBe(200);
  expect(result.cursorAfter).toBeNull();
  // 回到会话后只发了一次全量重拉（limit=null），sessionPins 没有因分页关闭而多发全量请求。
  expect(result.callsSinceToggle).toEqual([[SESSION_ID, null, null]]);
  expect(result.buttonCount).toBe(0);
  expect(result.railButtons).toBe(100);
  expect(pageErrors).toEqual([]);
});

test("分页开启：不滚轮不点按钮，拖动滚动位置到顶停手会自动拉一页并保持视口不跳", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);

  const result = await page.evaluate(async (sessionId) => {
    const { mount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;
    const gmCalls = (window as unknown as { __gmCalls: unknown[][] }).__gmCalls;

    settings.guiPreferences.chat.paginateHistory = true;
    settings.guiPreferences.chat.autoScroll = true;

    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);
    state.sessionState.sessions.push(
      sessionLib.createSessionState({ id: sessionId }),
    );
    await sessionLib.loadSessionData(sessionId); // 尾页 u81..a100，游标 "160"
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    mount(MessageList, { target });
    await tick();
    await new Promise((r) => requestAnimationFrame(r));
    // 等过 GEOMETRY_SETTLE_MS（150ms）吸底稳定。
    await new Promise((r) => setTimeout(r, 350));

    const s = state.getSession(sessionId)!;
    const scroller = target.querySelector<HTMLDivElement>(".overflow-y-auto")!;

    // 模拟拖滚动条：从底部往下滚离开 pin 并滑到顶部 200px 以内，只改 scrollTop（不发 wheel、不点按钮）。
    // 第一步大步离开底部 120px 阈值让分类器识别上滚释放 pin。
    scroller.scrollTop = Math.max(0, scroller.scrollTop - 500);
    await new Promise((r) => setTimeout(r, 40));
    scroller.scrollTop = 100;
    scroller.dispatchEvent(new Event("scroll"));

    // 同步记录当前视口顶部可见元素（前插异步发生在微任务之后，这里 DOM 还没变）。
    const cTop = scroller.getBoundingClientRect().top;
    let anchorId = "";
    let anchorOffsetBefore = 0;
    for (const el of scroller.querySelectorAll<HTMLElement>(
      "[data-message-id]",
    )) {
      const r = el.getBoundingClientRect();
      if (r.bottom > cTop) {
        anchorId = el.getAttribute("data-message-id")!;
        anchorOffsetBefore = r.top - cTop;
        break;
      }
    }

    // 之后完全停手，不再改 scrollTop，只等自动加载回来。
    const deadline = Date.now() + 4000;
    while (
      (s.history_loading_older || s.messages.length === 40) &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 25));
    }
    // 多等 300ms 确认不会连环自动拉第二页。
    await new Promise((r) => setTimeout(r, 300));
    await tick();

    const el = anchorId
      ? scroller.querySelector<HTMLElement>(
          `[data-message-id="${CSS.escape(anchorId)}"]`,
        )
      : null;
    return {
      anchorId,
      anchorOffsetBefore,
      anchorOffsetAfter: el ? el.getBoundingClientRect().top - cTop : null,
      length: s.messages.length,
      firstId: s.messages[0]?.id,
      lastId: s.messages.at(-1)?.id,
      cursorAfter: s.history_cursor,
      gmCalls,
    };
  }, SESSION_ID);

  expect(result.gmCalls[0]).toEqual([SESSION_ID, null, 40]);
  expect(result.gmCalls).toContainEqual([SESSION_ID, "160", 40]);
  expect(result.length).toBe(80); // 只自动翻了一页，不连环拉到底
  expect(result.firstId).toBe("u61");
  expect(result.lastId).toBe("a100");
  expect(result.cursorAfter).toBe("120");
  expect(result.anchorId).not.toBe("");
  expect(result.anchorOffsetAfter).not.toBeNull();
  expect(
    Math.abs((result.anchorOffsetAfter ?? 0) - result.anchorOffsetBefore),
  ).toBeLessThan(30);
  expect(pageErrors).toEqual([]);
});

test("默认全量打开会话后去设置勾开分页开关，回到会话重挂载即自动切成尾页", async ({
  page,
}) => {
  const pageErrors = await setupSessionWithMockedIpc(page);

  const result = await page.evaluate(async (sessionId) => {
    const { mount, unmount, tick } = window.__e2e.svelte;
    const state = window.__e2e.state;
    const sessionLib = window.__e2e.sessionLib;
    const settings = window.__e2e.settings;
    const { default: MessageList } = window.__e2e.MessageList;
    const gmCalls = (window as unknown as { __gmCalls: unknown[][] }).__gmCalls;

    settings.guiPreferences.chat.paginateHistory = false;
    const target = document.createElement("div");
    target.style.height = "600px";
    document.body.replaceChildren(target);
    state.sessionState.sessions.push(
      sessionLib.createSessionState({ id: sessionId }),
    );
    await sessionLib.loadSessionData(sessionId); // 全量 200 条
    const s = state.getSession(sessionId)!;
    state.sessionState.activeSessionId = sessionId;
    state.streamingMessages[sessionId] = [];
    const inst = mount(MessageList, { target });
    await tick();
    await new Promise((r) => setTimeout(r, 80));

    // 切去设置页卸载列表，勾选打开开关。
    await unmount(inst);
    const beforeToggle = gmCalls.length;
    settings.guiPreferences.chat.paginateHistory = true;
    await new Promise((r) => setTimeout(r, 120));
    const lenWhileUnmounted = s.messages.length;

    // 切回会话面板重挂载列表。
    mount(MessageList, { target });
    await tick();
    const deadline = Date.now() + 4000;
    while (
      (s.messages.length !== 40 || s.history_cursor !== "160") &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 20));
    }
    await new Promise((r) => setTimeout(r, 150));
    await tick();

    return {
      lenWhileUnmounted,
      callsWhileUnmounted:
        beforeToggle === gmCalls.length ? 0 : gmCalls.length - beforeToggle,
      lenAfter: s.messages.length,
      firstId: s.messages[0]?.id,
      cursorAfter: s.history_cursor,
      callsSinceToggle: gmCalls.slice(beforeToggle),
    };
  }, SESSION_ID);

  expect(result.lenWhileUnmounted).toBe(200);
  expect(result.lenAfter).toBe(40);
  expect(result.firstId).toBe("u81");
  expect(result.cursorAfter).toBe("160");
  // 只重拉了一次 40 条尾页（pins 在游标非空时会后台拉一次全量底本，允许包含一条 limit=null）。
  expect(result.callsSinceToggle).toContainEqual([SESSION_ID, null, 40]);
  expect(
    result.callsSinceToggle.filter((c) => c[1] === null && c[2] === 40),
  ).toHaveLength(1);
  expect(pageErrors).toEqual([]);
});
