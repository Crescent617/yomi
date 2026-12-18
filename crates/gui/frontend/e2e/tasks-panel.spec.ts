import { expect, test, type Page } from "@playwright/test";

/**
 * Tasks 面板卡片高度回归：
 * - 标题与阻塞原因里的换行、连续空白在渲染前压成单行；
 * - 卡片 button 必须是 display: block（WebKit 下 inline-block 会让 Grid item
 *   忽略内部 line-clamp 裁剪，按未截断全文撑高卡片）；
 * - 网格 items-start：卡片各自适应内容，短卡片不被同行高卡片拉伸留白。
 */

function rawTask(id: number, over: Record<string, unknown> = {}) {
  return {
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
    created_at: "2026-12-18T09:00:00Z",
    updated_at: "2026-12-18T09:00:00Z",
    closed_at: null,
    ...over,
  };
}

/**
 * 挂载 Tasks 面板：默认三张卡片（长阻塞原因 / 多行标题 / 短标题）验高度回归；
 * 传入 `tasks` 与 `view` 可换一套数据和视图（编号与搜索用例用）。
 */
async function mountTasks(
  page: Page,
  options: { view?: "cards" | "rows"; tasks?: Record<string, unknown>[] } = {},
) {
  const { view = "cards", tasks = null } = options;
  await page.addInitScript(
    ({ view, tasks }: { view: string; tasks: unknown[] | null }) => {
      const now = new Date().toISOString();
      const defaults = [
        {
          id: 1,
          title: "任务 1",
          status: "blocked",
          blocked_on: "human",
          blocked_reason:
            "等待确认：\n\n" +
            "这是一段很长的阻塞原因，包含很多细节和日志输出。\n".repeat(70),
        },
        { id: 2, title: "第一行标题\n" + "补充说明\n".repeat(40) },
        { id: 3, title: "短任务" },
      ].map((t) => ({
        body: "",
        status: "open",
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
        ...t,
      }));
      const summaries = (tasks ?? defaults).map((task) => ({
        task,
        last: null,
        last_turn: null,
        running: false,
        running_since: null,
      }));

      localStorage.setItem("yomi-gui-tasks-view", view);
      let nextId = 1;
      const win = window as unknown as {
        __TAURI_INTERNALS__: unknown;
        __TAURI_EVENT_PLUGIN_INTERNALS__: unknown;
        __detailCalls?: number[];
      };
      win.__detailCalls = [];
      win.__TAURI_INTERNALS__ = {
        metadata: {
          currentWindow: { label: "main" },
          currentWebview: { label: "main" },
        },
        transformCallback: () => nextId++,
        invoke: async (
          cmd: string,
          args?: { active_only?: boolean; status?: string; id?: number },
        ) => {
          if (cmd.startsWith("plugin:event|")) return 1;
          if (cmd.startsWith("plugin:")) return null;
          if (cmd === "list_tasks") {
            let list = summaries;
            if (args?.active_only) {
              list = list.filter(
                (s) => s.task.status === "open" || s.task.status === "blocked",
              );
            }
            if (args?.status) {
              list = list.filter((s) => s.task.status === args.status);
            }
            return list;
          }
          if (cmd === "task_counts") {
            const by = (status: string) =>
              summaries.filter((s) => s.task.status === status).length;
            return {
              open: by("open"),
              blocked: by("blocked"),
              done: by("done"),
              cancelled: by("cancelled"),
            };
          }
          if (cmd === "task_detail") {
            const hit = summaries.find((s) => s.task.id === args?.id);
            if (!hit) return null;
            win.__detailCalls!.push(hit.task.id);
            return {
              task: hit.task,
              log: [],
              children: [],
              running: false,
              turns: 0,
              log_truncated: false,
            };
          }
          return null;
        },
      };
      win.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
    },
    { view, tasks },
  );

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

  const cards = page.locator('#tasks-probe [data-testid="task-card"]');
  await expect(cards).toHaveCount(3);

  // 1. 网格不拉伸同行卡片。
  const alignItems = await cards
    .first()
    .evaluate((el) => getComputedStyle(el.parentElement!).alignItems);
  expect(alignItems).toBe("flex-start");

  // 2. 所有截断文本不含换行，且卡片 button 为 block（防 WebKit 高度泄漏）。
  const clamps = await page
    .locator('#tasks-probe [data-testid="task-card"] .line-clamp-2')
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

test("task numbers show in rows and cards and #id search can open a closed task", async ({
  page,
}) => {
  await mountTasks(page, {
    view: "rows",
    tasks: [
      rawTask(12, { title: "短标题" }),
      rawTask(112, { title: "长一点的任务标题甲" }),
      rawTask(1012, { title: "多行的另一个任务" }),
      rawTask(77, { title: "已完成任务", status: "done" }),
    ],
  });

  const probe = page.locator("#tasks-probe");
  const rows = probe.locator('[data-testid="task-row"]');
  const rowIds = rows.locator('[data-testid="task-id"]');
  await expect(rows).toHaveCount(3);
  expect(await rowIds.allTextContents()).toEqual(["#12", "#112", "#1012"]);

  // `#12` 精确到编号，不把 #112 / #1012 带出来。
  const search = probe.locator('input[aria-label="Filter tasks"]');
  await search.fill("#12");
  await expect(rows).toHaveCount(1);
  await expect(rows.first()).toContainText("短标题");

  // `#77` 已结案，不在默认的 Active 格里：空态给「直接打开」，不误导成 No match。
  await search.fill("#77");
  await expect(rows).toHaveCount(0);
  await expect(probe.getByText("Task #77 isn't in this view")).toBeVisible();
  await probe.getByRole("button", { name: "Open #77" }).click();

  const drawer = page.locator('[aria-label="Task #77: 已完成任务"]');
  await expect(drawer).toBeVisible();
  const detailCalls = await page.evaluate(
    () => (window as unknown as { __detailCalls?: number[] }).__detailCalls,
  );
  expect(detailCalls).toContain(77);

  // 抽屉关掉后落在 Done 格：卡片视图同样带编号。
  await probe.getByRole("button", { name: "Close detail" }).click();
  await expect(drawer).toHaveCount(0);
  await probe.locator('button[title="Card view"]').click();
  const cards = probe.locator('[data-testid="task-card"]');
  const cardIds = cards.locator('[data-testid="task-id"]');
  await expect(cards).toHaveCount(1);
  expect(await cardIds.allTextContents()).toEqual(["#77"]);
});
