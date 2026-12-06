import type { Page } from "@playwright/test";
import { expect, test } from "@playwright/test";

/**
 * 两种显示方式互斥：侧栏展开时消息区右缘那排气泡与查询滑轨都不挂载，
 * 它们的内容出现在侧栏里。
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
        if (cmd === "get_messages") return [];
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

test("rail mode takes the bubbles and the query navigator off the message column", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  // 侧栏在（1600 ≥ auto 的 1440）：消息区右缘只剩消息本身。
  await expect(page.locator("aside[aria-label='This session']")).toBeVisible();
  await expect(page.locator("[data-bubble]")).toHaveCount(0);
  await expect(
    page.getByRole("navigation", { name: "User query navigator" }),
  ).toHaveCount(0);

  // 收窄到气泡档：整排回来，技能与附件也在其中。
  await page.setViewportSize({ width: 1200, height: 900 });
  await expect(page.locator("[data-bubble='skills']")).toBeVisible();
  await expect(page.locator("[data-bubble='attachments']")).toBeVisible();
  await expect(
    page.getByRole("navigation", { name: "User query navigator" }),
  ).toBeVisible();
});

test("the rail lists queries, todo, skills and delivered files, and jumps to a query", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  const rail = page.locator("aside[aria-label='This session']");
  await expect(rail.getByText("Queries", { exact: true })).toBeVisible();
  await expect(rail.getByText("Todo", { exact: true })).toBeVisible();
  await expect(rail.getByText("Skills", { exact: true })).toBeVisible();
  await expect(rail.getByText("Delivered", { exact: true })).toBeVisible();
  await expect(rail.getByText("lit-search", { exact: true })).toBeVisible();
  await expect(rail.getByText("report.md", { exact: true })).toBeVisible();

  // 滑轨不在了，但「当前这条」仍然跟着滚动走：点了第三条就换成它，
  // 再把消息区滚回顶部，第一条接手。
  const thirdQuery = rail.getByRole("button", {
    name: /Query 3: inspect this/,
  });
  await thirdQuery.click();
  await expect(thirdQuery).toHaveAttribute("aria-current", "location");
  await expect
    .poll(() =>
      page
        .locator('[data-user-query-id="query-3"]')
        .evaluate((element) => Math.round(element.getBoundingClientRect().top)),
    )
    .toBe(16);

  const firstQuery = rail.getByRole("button", {
    name: /Query 1: inspect this/,
  });
  await page.evaluate(() => {
    const scroller = document.querySelector("#rail-chat div.overflow-y-auto");
    if (scroller) scroller.scrollTop = 0;
  });
  await expect(firstQuery).toHaveAttribute("aria-current", "location");
});

test("the current query follows scrolling with the rail open", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  const rail = page.locator("aside[aria-label='This session']");
  const queryRow = (index: number) =>
    rail.getByRole("button", {
      name: new RegExp(`Query ${index}: inspect this`),
    });

  // 滚动位置会自己弹回底部：先在页面 body 上按 PageUp 释放「钉住」这个
  // 输入意图，之后再程序性滚动才留得住（与 scroll-follow.spec 同一手法）。
  await page.evaluate(() => {
    document.body.dispatchEvent(
      new KeyboardEvent("keydown", { key: "PageUp", bubbles: true }),
    );
  });

  const parkAboveReadingLine = async (index: number) => {
    await page.evaluate((index) => {
      const scroller = document.querySelector<HTMLElement>(
        "#rail-chat div.overflow-y-auto",
      );
      const anchor = document.querySelector<HTMLElement>(
        `[data-user-query-id="query-${index}"]`,
      );
      if (!scroller || !anchor) throw new Error("missing scroll target");
      const top = anchor.getBoundingClientRect().top;
      // 阅读线在视口高度的 20% 处；停在 10% 就是「刚读到这里」。
      const line =
        scroller.getBoundingClientRect().top + scroller.clientHeight * 0.1;
      scroller.scrollTop += top - line;
    }, index);
  };

  for (const index of [2, 4]) {
    await parkAboveReadingLine(index);
    await expect(queryRow(index)).toHaveAttribute("aria-current", "location");
    await expect(queryRow(index === 2 ? 4 : 2)).not.toHaveAttribute(
      "aria-current",
      "location",
    );
  }
});

test("the current query keeps its row even when it sits past the fold", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  await mountChat(page);

  const rail = page.locator("aside[aria-label='This session']");
  // 进来时钉在底部 → 当前是第 6 条，超出前 5 条的条数上限。
  await expect(
    rail.getByRole("button", { name: /Query 6: inspect this/ }),
  ).toHaveAttribute("aria-current", "location");
  // 折叠还在，其余行不被顶开。
  await expect(rail.getByRole("button", { name: /Show 1 more/ })).toBeVisible();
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
