import type { Page } from "@playwright/test";
import { expect, test } from "@playwright/test";

/**
 * 两种显示方式互斥：侧栏展开时消息区右缘那排气泡不挂载，内容搬进侧栏；
 * 查询滑轨不参与这套切换，两种方式下都在。
 */

const created_at = new Date().toISOString();

/** 六问六答（够滑轨出场），外加两次技能读取和一次附件交付。 */
const messages = [
  ...Array.from({ length: 6 }, (_, index) => [
    {
      id: `query-${index + 1}`,
      type: "user" as const,
      content: [
        { type: "text" as const, text: `Query ${index + 1}: inspect this` },
      ],
      created_at,
    },
    {
      id: `answer-${index + 1}`,
      type: "assistant" as const,
      content: [
        { type: "text" as const, text: "A detailed response. ".repeat(35) },
      ],
      created_at,
    },
  ]).flat(),
  {
    id: "skill-read",
    type: "tool" as const,
    tool_call_id: "call-1",
    tool_name: "read",
    status: "completed" as const,
    arguments: JSON.stringify({
      path: "/Users/x/.agents/skills/lit-search/SKILL.md",
    }),
    result: [{ type: "text" as const, text: "skill body" }],
    created_at,
  },
  {
    id: "delivery",
    type: "assistant" as const,
    content: [
      {
        type: "text" as const,
        text: "done\n<yomi_attachments>\n/tmp/report.md\n</yomi_attachments>",
      },
    ],
    created_at,
  },
];

const todos = [
  { id: 1, content: "列出版本清单", status: "completed" as const },
  { id: 2, content: "核对 tap 与 cask 的版本号", status: "pending" as const },
];

const subagent = {
  id: "sub-agent-1",
  parent_session_id: "session-rail-test",
  alias: "核查三个下载链接",
  phase: "streaming",
  model_key: "deepseek-flash",
  created_at,
};

/** 预览浮层要读文件正文；不桩的话它停在错误态，断言就看不出内容对不对。 */
async function stubFileReads(page: Page) {
  await page.addInitScript(() => {
    (
      window as unknown as { __TAURI_INTERNALS__: unknown }
    ).__TAURI_INTERNALS__ = {
      invoke: async (cmd: string) => {
        if (cmd === "read_attachment_text") return { text: "stub body text" };
        if (cmd === "get_connection_info")
          return { connected: true, conn: "local" };
        if (cmd === "get_session") {
          return {
            id: "sub-agent-1",
            title: "核查三个下载链接",
            working_dir: "/tmp",
            project_id: "yomi",
            parent_id: "session-rail-test",
            phase: "idle",
            todos: [],
            subagents: [],
          };
        }
        if (cmd === "get_messages") return { messages: [], next_cursor: null };
        if (cmd === "get_todos") return { todos: [] };
        if (cmd === "list_subagents") return [];
        return null;
      },
    };
  });
}

async function mountChat(
  page: Page,
  options: { messages?: unknown[]; withActivity?: boolean } = {},
) {
  const fixture = options.messages ?? messages;
  const withActivity = options.withActivity ?? true;
  await page.goto("/e2e");
  await page.waitForFunction(() => window.__e2e);
  await page.evaluate(
    async ({ fixture, withActivity, todos, subagent }) => {
      const { mount, tick } = window.__e2e.svelte;
      const state = window.__e2e.state;
      const sessionLib = window.__e2e.sessionLib;
      const { default: MessageList } = window.__e2e.MessageList;
      const { default: SessionRail } = window.__e2e.SessionRail;

      const session = sessionLib.createSessionState({
        id: "session-rail-test",
        messages: fixture as never,
        todos: withActivity ? (todos as never) : [],
        subagents: withActivity ? [subagent as never] : [],
      });
      state.sessionState.sessions.push(session);
      state.sessionState.activeSessionId = session.id;
      state.streamingMessages[session.id] = [];

      document.body.innerHTML = `
      <div style="display:flex;height:100vh">
        <main id="rail-chat" style="flex:1;min-width:0;position:relative"></main>
        <div id="rail-side"></div>
      </div>`;
      mount(MessageList, { target: document.getElementById("rail-chat")! });
      mount(SessionRail, { target: document.getElementById("rail-side")! });
      await tick();
    },
    { fixture, withActivity, todos, subagent },
  );
}

test("rail mode takes the bubbles off the message column, the query navigator stays", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  // 侧栏在（1600 ≥ auto 的 1440）：气泡让位，但查询滑轨不属于这两种显示
  // 方式——它照旧贴在消息区右缘。
  await expect(page.locator("aside[aria-label='This session']")).toBeVisible();
  await expect(page.locator("[data-bubble]")).toHaveCount(0);
  const navigator = page.getByRole("navigation", {
    name: "User query navigator",
  });
  await expect(navigator).toBeVisible();
  // 收起的展开面板会滑到滑轨右侧——侧栏在的时候那儿就是侧栏，不该露出来。
  const panel = navigator.locator(":scope > div").first();
  await expect(panel).toHaveCSS("opacity", "0");
  // 收起的面板不许越出消息列：越出去就是扫到侧栏上（以前它往右滑一整块，
  // 淡出的那 200ms 正好盖在侧栏上）。这条断言对「滑出去」和「裁边」都有效。
  const column = await page.evaluate(() => {
    const scroller = document.querySelector<HTMLElement>(
      "#rail-chat div.overflow-y-auto",
    );
    const wrapper = scroller?.parentElement;
    if (!wrapper) return null;
    const box = wrapper.getBoundingClientRect();
    return { left: Math.round(box.left), right: Math.round(box.right) };
  });
  expect(column).toBeTruthy();
  const closedBox = await panel.boundingBox();
  expect(closedBox).toBeTruthy();
  expect(Math.round(closedBox!.x + closedBox!.width)).toBeLessThanOrEqual(
    column!.right + 1,
  );

  await navigator.hover();
  await expect(panel).toHaveCSS("opacity", "1");
  // 展开的面板整块落在消息列里（左右都不越界）。
  const openBox = await panel.boundingBox();
  expect(openBox!.x).toBeGreaterThanOrEqual(column!.left);
  expect(Math.round(openBox!.x + openBox!.width)).toBeLessThanOrEqual(
    column!.right + 1,
  );

  // 侧栏开着时滑轨的跳转照旧生效：展开的列表里点第 3 条，消息被顶到顶部。
  // （悬停展开的面板盖住刻度本身，点列表项才是人真实的路径。）
  await navigator
    .getByRole("button", { name: "Query 3: inspect this", exact: true })
    .click();
  await expect
    .poll(() =>
      page
        .locator('[data-user-query-id="query-3"]')
        .evaluate((element) => Math.round(element.getBoundingClientRect().top)),
    )
    .toBe(16);

  // 收窄到气泡档：整排回来，滑轨原地不动。
  await page.setViewportSize({ width: 1200, height: 900 });
  await expect(page.locator("[data-bubble='skills']")).toBeVisible();
  await expect(page.locator("[data-bubble='attachments']")).toBeVisible();
  await expect(
    page.getByRole("navigation", { name: "User query navigator" }),
  ).toBeVisible();
});

test("the rail lists todo, skills and delivered files without a query list", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  const rail = page.locator("aside[aria-label='This session']");
  await expect(rail.getByText("Todo", { exact: true })).toBeVisible();
  await expect(rail.getByText("Skills", { exact: true })).toBeVisible();
  await expect(rail.getByText("Delivered", { exact: true })).toBeVisible();
  await expect(rail.getByText("lit-search", { exact: true })).toBeVisible();
  await expect(rail.getByText("report.md", { exact: true })).toBeVisible();
  // 查询归滑轨管，栏里不再重复一份。
  await expect(rail.getByText("Queries", { exact: true })).toHaveCount(0);
});

test("a running subagent in the rail opens its own session", async ({
  page,
}) => {
  await stubFileReads(page);
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  const rail = page.locator("aside[aria-label='This session']");
  await rail.getByRole("button", { name: /核查三个下载链接/ }).click();
  await expect
    .poll(() =>
      page.evaluate(() => window.__e2e.state.sessionState.activeSessionId),
    )
    .toBe("sub-agent-1");
});

test("a skill in the rail opens its SKILL.md in the preview overlay", async ({
  page,
}) => {
  await stubFileReads(page);
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  await page
    .locator("aside[aria-label='This session']")
    .getByRole("button", { name: /lit-search/ })
    .click();
  const dialog = page.getByRole("dialog", {
    name: "Preview lit-search/SKILL.md",
  });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByText("stub body text")).toBeVisible();
});

test("a delivered file in the rail opens in the preview overlay", async ({
  page,
}) => {
  await stubFileReads(page);
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  await page
    .locator("aside[aria-label='This session']")
    .getByRole("button", { name: /report\.md/ })
    .click();
  const dialog = page.getByRole("dialog", { name: "Preview report.md" });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByText("stub body text")).toBeVisible();
});

test("an idle session says so instead of drawing empty sections", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page, {
    messages: [
      {
        id: "only-user",
        type: "user",
        content: [{ type: "text", text: "只有一句话，没有别的" }],
        created_at,
      },
    ],
    withActivity: false,
  });

  const rail = page.locator("aside[aria-label='This session']");
  await expect(rail.getByText(/Nothing on this session yet/)).toBeVisible();
  await expect(rail.getByText("Queries", { exact: true })).toHaveCount(0);
});
