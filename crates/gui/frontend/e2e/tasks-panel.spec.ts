import { expect, test, type Page } from "@playwright/test";

/**
 * Tasks 面板卡片高度回归：
 * - 标题与阻塞原因里的换行、连续空白在渲染前压成单行；
 * - 卡片 button 必须是 display: block（WebKit 下 inline-block 会让 Grid item
 *   忽略内部 line-clamp 裁剪，按未截断全文撑高卡片）；
 * - 网格 items-start：卡片各自适应内容，短卡片不被同行高卡片拉伸留白。
 */

async function mountTasks(page: Page) {
  await page.addInitScript(() => {
    const now = new Date().toISOString();
    const mkTask = (id: number, over: Record<string, unknown>) => ({
      id,
      title: `任务 ${id}`,
      body: "",
      status: "open",
      blocked_on: null,
      blocked_reason: null,
      blocked_at: null,
      parent_id: null,
      depth: 0,
      session_id: null,
      creator_session_id: null,
      template: null,
      project_id: null,
      working_dir: "/tmp",
      source: "cli",
      created_at: now,
      updated_at: now,
      closed_at: null,
      ...over,
    });
    const summaries = [
      mkTask(1, {
        status: "blocked",
        blocked_on: "human",
        blocked_reason:
          "等待确认：\n\n" +
          "这是一段很长的阻塞原因，包含很多细节和日志输出。\n".repeat(70),
      }),
      mkTask(2, { title: "第一行标题\n" + "补充说明\n".repeat(40) }),
      mkTask(3, { title: "短任务" }),
    ].map((task) => ({
      task,
      last: null,
      last_turn: null,
      running: false,
      running_since: null,
    }));

    localStorage.setItem("yomi-gui-tasks-view", "cards");
    let nextId = 1;
    (
      window as unknown as {
        __TAURI_INTERNALS__: unknown;
        __TAURI_EVENT_PLUGIN_INTERNALS__: unknown;
      }
    ).__TAURI_INTERNALS__ = {
      metadata: {
        currentWindow: { label: "main" },
        currentWebview: { label: "main" },
      },
      transformCallback: () => nextId++,
      invoke: async (cmd: string) => {
        if (cmd.startsWith("plugin:event|")) return 1;
        if (cmd.startsWith("plugin:")) return null;
        if (cmd === "list_tasks") return summaries;
        if (cmd === "task_counts")
          return { open: 2, blocked: 1, done: 0, cancelled: 0 };
        return null;
      },
    };
    (
      window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__: unknown }
    ).__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
  });

  await page.goto("/e2e");
  await page.waitForFunction(() => window.__e2e);
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.evaluate(async () => {
    const { mount, tick } = window.__e2e.svelte;
    document.body.innerHTML =
      '<div id="tasks-probe" style="height:100vh"></div>';
    mount(window.__e2e.TasksPanel.default, {
      target: document.getElementById("tasks-probe")!,
    });
    await tick();
  });
}

test("task cards collapse newlines and size to their own content", async ({
  page,
}) => {
  await mountTasks(page);

  const cards = page.locator("#tasks-probe main .grid > div");
  await expect(cards).toHaveCount(3);

  // 1. 网格不拉伸同行卡片。
  const alignItems = await cards
    .first()
    .evaluate((el) => getComputedStyle(el.parentElement!).alignItems);
  expect(alignItems).toBe("flex-start");

  // 2. 所有截断文本不含换行，且卡片 button 为 block（防 WebKit 高度泄漏）。
  const clamps = await page
    .locator("#tasks-probe main .grid .line-clamp-2")
    .evaluateAll((els) =>
      els.map((el) => ({
        text: el.textContent ?? "",
        buttonDisplay: getComputedStyle(el.closest("button") as HTMLElement)
          .display,
      })),
    );
  expect(clamps.length).toBeGreaterThanOrEqual(3);
  for (const item of clamps) {
    expect(item.text).not.toMatch(/[\r\n]/);
    expect(item.buttonDisplay).toBe("block");
  }

  // 3. 超长阻塞原因（2000 字符带换行）的卡片高度仍在两行截断范围内，
  //    且短标题卡片比多行标题卡片矮（未被同行拉伸）。
  const heights = await cards.evaluateAll((els) =>
    els.map((el) => el.getBoundingClientRect().height),
  );
  for (const h of heights) {
    expect(h).toBeLessThan(180);
  }
  expect(heights[2]).toBeLessThan(heights[1]);
});
