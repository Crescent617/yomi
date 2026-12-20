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
    owner_session_id: null,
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
  options: {
    view?: "cards" | "rows";
    tasks?: Record<string, unknown>[];
    sessions?: string[];
    running?: boolean;
    failStatusWith?: string;
  } = {},
) {
  const {
    view = "cards",
    tasks = null,
    sessions = null,
    running = false,
    failStatusWith = null,
  } = options;
  await page.addInitScript(
    ({
      view,
      tasks,
      sessions,
      running,
      failStatusWith,
    }: {
      view: string;
      tasks: Record<string, unknown>[] | null;
      sessions: string[] | null;
      running: boolean;
      failStatusWith: string | null;
    }) => {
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
        owner_session_id: null,
        template: null,
        project_id: null,
        working_dir: "/tmp",
        source: "cli",
        created_at: now,
        updated_at: now,
        closed_at: null,
        ...t,
      }));
      const rawTasks = (tasks ?? defaults).map(
        (task) => ({ ...task }) as Record<string, unknown>,
      );
      const sessionSet = new Set<string>(
        sessions ?? [
          "sess_creator",
          "sess_worker",
          "sess_owner",
          "sess_owner2",
          "sess_other",
        ],
      );
      if (!sessions) {
        for (const task of rawTasks) {
          for (const value of [
            task.session_id,
            task.creator_session_id,
            task.owner_session_id,
          ]) {
            if (typeof value === "string" && value) sessionSet.add(value);
          }
        }
      }
      const ownerFields = (task: Record<string, unknown>) => {
        const explicit =
          typeof task.owner_session_id === "string"
            ? task.owner_session_id
            : null;
        const creator =
          typeof task.creator_session_id === "string"
            ? task.creator_session_id
            : null;
        const ownerOk = explicit !== null && sessionSet.has(explicit);
        const fallbackOk =
          creator !== null &&
          creator !== task.session_id &&
          sessionSet.has(creator);
        return {
          owner_session_missing: explicit !== null && !ownerOk,
          resolved_owner_session_id: ownerOk
            ? explicit
            : explicit !== null
              ? fallbackOk
                ? creator
                : null
              : creator !== null && sessionSet.has(creator)
                ? creator
                : null,
        };
      };
      const summaries = rawTasks.map((task) => ({
        task,
        last: null,
        last_turn: null,
        running: typeof task.running === "boolean" ? task.running : running,
        running_since: null,
      }));

      localStorage.setItem("yomi-gui-tasks-view", view);
      let nextId = 1;
      const win = window as unknown as {
        __TAURI_INTERNALS__: unknown;
        __TAURI_EVENT_PLUGIN_INTERNALS__: unknown;
        __detailCalls?: number[];
        __taskWrites?: { cmd: string; args: Record<string, unknown> }[];
        __invokeLog?: { cmd: string; args: string }[];
      };
      win.__detailCalls = [];
      win.__taskWrites = [];
      win.__invokeLog = [];
      win.__TAURI_INTERNALS__ = {
        metadata: {
          currentWindow: { label: "main" },
          currentWebview: { label: "main" },
        },
        transformCallback: () => nextId++,
        invoke: async (
          cmd: string,
          args?: {
            active_only?: boolean;
            status?: string;
            id?: number;
            owner_session_id?: string | null;
            note?: string;
            content?: string;
            title?: string;
            body?: string;
            working_dir?: string;
            start?: boolean;
          },
        ) => {
          (win.__invokeLog as { cmd: string; args: string }[]).push({
            cmd,
            args: args ? JSON.stringify(args) : "",
          });
          if (cmd.startsWith("plugin:event|")) return 1;
          if (cmd.startsWith("plugin:")) return null;
          if (cmd === "list_tasks") {
            let list = summaries;
            if (args?.active_only) {
              list = list.filter(
                (s) =>
                  s.task.status !== "done" && s.task.status !== "cancelled",
              );
            }
            if (args?.status) {
              list = list.filter((s) => s.task.status === args.status);
            }
            return list.map((s) => ({ ...s, task: { ...s.task } }));
          }
          if (cmd === "task_counts") {
            const by = (status: string) =>
              summaries.filter((s) => s.task.status === status).length;
            return {
              open: by("open"),
              blocked: by("blocked"),
              review: by("review"),
              done: by("done"),
              cancelled: by("cancelled"),
            };
          }
          if (cmd === "task_detail") {
            const hit = summaries.find((s) => s.task.id === args?.id);
            if (!hit) return null;
            win.__detailCalls!.push(hit.task.id as number);
            return {
              task: { ...hit.task },
              log: [],
              children: [],
              running: hit.running ?? false,
              turns: 0,
              log_truncated: false,
              ...ownerFields(hit.task),
            };
          }
          if (cmd === "comment_task") {
            const hit = summaries.find((s) => s.task.id === args?.id);
            if (!hit) throw new Error("task not found");
            win.__taskWrites!.push({
              cmd,
              args: JSON.parse(JSON.stringify(args ?? {})),
            });
            if (hit.task.status === "blocked" || hit.task.status === "review") {
              hit.task.status = "open";
              hit.task.closed_at = null;
            }
            return { ...hit.task };
          }
          if (cmd === "set_task_status") {
            if (failStatusWith) throw new Error(failStatusWith);
            const hit = summaries.find((s) => s.task.id === args?.id);
            if (!hit) return null;
            const task = hit.task;
            if (
              args?.status === "open" &&
              task.status === "done" &&
              !args.note
            ) {
              throw new Error("reopening a done task requires a note");
            }
            win.__taskWrites!.push({
              cmd,
              args: JSON.parse(JSON.stringify(args ?? {})),
            });
            task.status = args?.status ?? task.status;
            task.closed_at =
              task.status === "done" || task.status === "cancelled"
                ? now
                : null;
            return { ...task };
          }
          if (cmd === "create_task") {
            const owner =
              typeof args?.owner_session_id === "string" &&
              args.owner_session_id.trim()
                ? args.owner_session_id.trim()
                : null;
            if (owner !== null && !sessionSet.has(owner)) {
              throw new Error("session " + owner + " does not exist");
            }
            const id =
              Math.max(0, ...summaries.map((s) => s.task.id as number)) + 1;
            const task = {
              id,
              title: args?.title ?? "",
              body: args?.body ?? "",
              status: "open",
              blocked_on: null,
              blocked_reason: null,
              blocked_at: null,
              parent_id: null,
              depth: 0,
              session_id: args?.session_id ?? null,
              creator_session_id: null,
              owner_session_id: owner,
              template: null,
              project_id: null,
              working_dir: args?.working_dir ?? "/tmp",
              source: "gui",
              created_at: now,
              updated_at: now,
              closed_at: null,
            };
            summaries.push({
              task,
              last: null,
              last_turn: null,
              running: false,
              running_since: null,
            });
            win.__taskWrites!.push({
              cmd,
              args: JSON.parse(JSON.stringify(args ?? {})),
            });
            return { ...task };
          }
          if (cmd === "set_task_owner") {
            const hit = summaries.find((s) => s.task.id === args?.id);
            if (!hit) return null;
            const task = hit.task;
            win.__taskWrites!.push({
              cmd,
              args: JSON.parse(JSON.stringify(args ?? {})),
            });
            const owner = args?.owner_session_id ?? null;
            if (owner !== null && !sessionSet.has(owner)) {
              throw new Error("session " + owner + " does not exist");
            }
            task.owner_session_id = owner;
            return { ...task };
          }
          return null;
        },
      };
      win.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
    },
    { view, tasks, sessions, running, failStatusWith },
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

function readWrites(page: Page) {
  return page.evaluate(
    () =>
      (
        window as unknown as {
          __taskWrites?: { cmd: string; args: Record<string, unknown> }[];
        }
      ).__taskWrites ?? [],
  );
}

/**
 * review 态与 owner（验收流程）：
 * - Review 格独立列出待验收任务，卡片不挂 no outcome；
 * - 抽屉对 review 提供 Request changes / Done，Done 走确认弹窗后调 set_task_status(done)；
 * - owner 行显示跟随来源，内联保存调 set_task_owner（清空传 null 恢复跟随 creator），
 *   保存后刷新详情。
 */
test("review tab, done confirmation and inline owner editing", async ({
  page,
}) => {
  await mountTasks(page, {
    tasks: [
      rawTask(1, {
        title: "待验收任务",
        status: "review",
        session_id: "sess_worker",
        creator_session_id: "sess_creator",
      }),
      rawTask(2, { title: "在跑任务", status: "open" }),
    ],
  });

  const probe = page.locator("#tasks-probe");
  const writes = () => readWrites(page);

  // Active 包含 review，review 卡片不挂 no outcome。
  const cards = probe.locator('[data-testid="task-card"]');
  await expect(cards).toHaveCount(2);
  await expect(probe.getByText("no outcome")).toHaveCount(0);

  await probe.getByRole("button", { name: /^Review\b/ }).click();
  await expect(cards).toHaveCount(1);
  await expect(cards.first()).toContainText("待验收任务");

  await cards.first().click();
  const drawer = page.locator('[aria-label="Task #1: 待验收任务"]');
  await expect(drawer).toBeVisible();
  await expect(
    drawer.getByRole("button", { name: "Request changes", exact: true }),
  ).toBeVisible();
  await expect(
    drawer.getByRole("button", { name: "Reopen", exact: true }),
  ).toHaveCount(0);
  await expect(drawer.getByText("(follows creator)")).toBeVisible();

  await drawer.getByRole("button", { name: "Edit owner session" }).click();
  await drawer
    .getByPlaceholder("sess_… (blank = follows creator)")
    .fill("  sess_owner  ");
  await drawer.getByRole("button", { name: "Save", exact: true }).click();
  await expect(drawer.getByText("(explicit)")).toBeVisible();

  await drawer.getByRole("button", { name: "Edit owner session" }).click();
  await drawer.getByPlaceholder("sess_… (blank = follows creator)").fill("");
  await drawer.getByRole("button", { name: "Save", exact: true }).click();
  await expect(drawer.getByText("(follows creator)")).toBeVisible();

  const ownerValues = (await writes())
    .filter((w) => w.cmd === "set_task_owner")
    .map((w) => w.args.owner_session_id);
  expect(ownerValues).toEqual(["sess_owner", null]);

  await drawer.getByRole("button", { name: "Done", exact: true }).click();
  await page.getByLabel("Status note").fill("验收通过");
  await page.getByRole("button", { name: "Mark done", exact: true }).click();
  await expect
    .poll(async () =>
      (await writes())
        .filter((w) => w.cmd === "set_task_status")
        .map((w) => w.args),
    )
    .toMatchObject([{ id: 1, status: "done", note: "验收通过" }]);
});

test("request changes sends draft comment and guards empty draft", async ({
  page,
}) => {
  await mountTasks(page, {
    tasks: [
      rawTask(1, {
        title: "待改任务",
        status: "review",
        session_id: "sess_worker",
        creator_session_id: "sess_creator",
      }),
    ],
  });

  const probe = page.locator("#tasks-probe");
  await probe.locator('[data-testid="task-card"]').first().click();
  const drawer = page.locator('[aria-label="Task #1: 待改任务"]');
  await expect(drawer).toBeVisible();

  const replyBox = drawer.locator("textarea");
  const requestButton = drawer.getByRole("button", {
    name: "Request changes",
    exact: true,
  });

  await requestButton.click();
  await expect(
    drawer.getByText(
      "Write what needs to change first — it is sent to the assignee and reopens the task.",
    ),
  ).toBeVisible();
  expect(await readWrites(page)).toEqual([]);

  await replyBox.fill("把边界条件补上");
  await expect(
    drawer.getByText("Write what needs to change first"),
  ).toHaveCount(0);
  await requestButton.click();

  await expect
    .poll(async () =>
      (await readWrites(page))
        .filter((w) => w.cmd === "comment_task")
        .map((w) => w.args),
    )
    .toEqual([{ id: 1, content: "把边界条件补上" }]);
  const bareReopens = (await readWrites(page)).filter(
    (w) => w.cmd === "set_task_status" && w.args.status === "open",
  );
  expect(bareReopens).toEqual([]);
  await expect(replyBox).toHaveValue("");
  await expect(drawer.locator("span.uppercase").first()).toHaveText("open");
});

test("human reopen of done requires a note in the modal", async ({ page }) => {
  await mountTasks(page, {
    tasks: [rawTask(5, { status: "done", title: "误关任务" })],
  });

  const probe = page.locator("#tasks-probe");
  await probe.locator('input[aria-label="Filter tasks"]').fill("#5");
  await probe.getByRole("button", { name: "Open #5", exact: true }).click();
  const drawer = page.locator('[aria-label="Task #5: 误关任务"]');
  await expect(drawer).toBeVisible();

  await drawer.getByRole("button", { name: "Reopen", exact: true }).click();
  const noteBox = page.getByLabel("Status note");
  await expect(noteBox).toBeVisible();
  const confirm = page.getByRole("button", {
    name: "Reopen task",
    exact: true,
  });
  await expect(confirm).toBeDisabled();

  await noteBox.fill("还差回归测试");
  await expect(confirm).toBeEnabled();
  await confirm.click();

  await expect
    .poll(async () =>
      (await readWrites(page))
        .filter((w) => w.cmd === "set_task_status")
        .map((w) => w.args),
    )
    .toMatchObject([{ id: 5, status: "open", note: "还差回归测试" }]);
});

test("owner session missing warning shows when explicit owner is gone", async ({
  page,
}) => {
  await mountTasks(page, {
    sessions: ["sess_creator", "sess_worker"],
    tasks: [
      rawTask(9, {
        title: "owner 失效",
        session_id: "sess_worker",
        creator_session_id: "sess_creator",
        owner_session_id: "sess_deleted",
      }),
    ],
  });

  const probe = page.locator("#tasks-probe");
  await probe.locator('[data-testid="task-card"]').first().click();
  const drawer = page.locator('[aria-label="Task #9: owner 失效"]');
  await expect(drawer).toBeVisible();

  await expect(
    drawer.getByText(/owner session missing — falls back to/),
  ).toBeVisible();
  await expect(drawer.getByText("(explicit)", { exact: true })).toHaveCount(0);
  await expect(drawer.getByTitle("Copy full owner session id")).toBeVisible();
  const openBtn = drawer.getByRole("button", {
    name: "Open owner session",
  });
  await expect(openBtn).toBeVisible();
  await expect(openBtn).toBeEnabled();
  await openBtn.click();
  await expect
    .poll(async () =>
      page.evaluate(() =>
        (
          window as unknown as { __invokeLog: { args: string }[] }
        ).__invokeLog.some((e) => e.args.includes("sess_creator")),
      ),
    )
    .toBe(true);
  const invokes = await page.evaluate(
    () =>
      (window as unknown as { __invokeLog: { args: string }[] }).__invokeLog,
  );
  expect(invokes.some((e) => e.args.includes("sess_deleted"))).toBe(false);
});

test("owner session missing without fallback disables open button and says not notified", async ({
  page,
}) => {
  await mountTasks(page, {
    sessions: ["sess_worker"],
    tasks: [
      rawTask(10, {
        title: "owner 无回退",
        session_id: "sess_worker",
        creator_session_id: "sess_creator_gone",
        owner_session_id: "sess_deleted",
      }),
    ],
  });

  await page.locator('[data-testid="task-card"]').first().click();
  const drawer = page.locator('[aria-label="Task #10: owner 无回退"]');
  await expect(drawer).toBeVisible();
  await expect(
    drawer.getByText(/owner session missing — not notified/),
  ).toBeVisible();
  await expect(
    drawer.getByRole("button", { name: "Open owner session" }),
  ).toBeDisabled();
});

test("cancel modal pre-fills drawer draft and sends note on confirm", async ({
  page,
}) => {
  await mountTasks(page, {
    tasks: [rawTask(1, { title: "准备取消", status: "open" })],
  });

  await page.locator('[data-testid="task-card"]').first().click();
  const drawer = page.locator('[aria-label="Task #1: 准备取消"]');
  await expect(drawer).toBeVisible();

  const replyBox = drawer.locator("textarea");
  await replyBox.fill("方向变了不做");
  await drawer.getByRole("button", { name: "Cancel", exact: true }).click();

  const noteBox = page.getByLabel("Status note");
  await expect(noteBox).toBeVisible();
  await expect(noteBox).toHaveValue("方向变了不做");
  await page.getByRole("button", { name: "Cancel task", exact: true }).click();

  await expect
    .poll(async () =>
      (await readWrites(page))
        .filter((w) => w.cmd === "set_task_status")
        .map((w) => w.args),
    )
    .toMatchObject([{ id: 1, status: "cancelled", note: "方向变了不做" }]);
  await expect(replyBox).toHaveValue("");
});

test("blocked Reopen rejects over-limit draft without dropping it", async ({
  page,
}) => {
  await mountTasks(page, {
    tasks: [
      rawTask(1, {
        title: "超限草稿重开",
        status: "blocked",
        blocked_on: "human",
        blocked_reason: "等人拍板",
      }),
    ],
  });

  await page.locator('[data-testid="task-card"]').first().click();
  const drawer = page.locator('[aria-label="Task #1: 超限草稿重开"]');
  await expect(drawer).toBeVisible();

  const longText = "x".repeat(2001);
  const replyBox = drawer.locator("textarea");
  await replyBox.fill(longText);
  await drawer.getByRole("button", { name: "Reopen", exact: true }).click();

  await expect(drawer.getByText(/2001\/2000/)).toBeVisible();
  await expect(replyBox).toHaveValue(longText);
  const writes = await readWrites(page);
  expect(writes.filter((w) => w.cmd === "set_task_status")).toHaveLength(0);
  expect(writes.filter((w) => w.cmd === "comment_task")).toHaveLength(0);
});

test("done modal pre-fills drawer draft and clears it on confirm", async ({
  page,
}) => {
  await mountTasks(page, {
    tasks: [rawTask(1, { title: "待收尾", status: "open" })],
  });

  const probe = page.locator("#tasks-probe");
  await probe.locator('[data-testid="task-card"]').first().click();
  const drawer = page.locator('[aria-label="Task #1: 待收尾"]');
  await expect(drawer).toBeVisible();

  const replyBox = drawer.locator("textarea");
  await replyBox.fill("核对无误");
  await drawer.getByRole("button", { name: "Done", exact: true }).click();

  const noteBox = page.getByLabel("Status note");
  await expect(noteBox).toBeVisible();
  await expect(noteBox).toHaveValue("核对无误");
  await page.getByRole("button", { name: "Mark done", exact: true }).click();

  await expect
    .poll(async () =>
      (await readWrites(page))
        .filter((w) => w.cmd === "set_task_status")
        .map((w) => w.args),
    )
    .toMatchObject([{ id: 1, status: "done", note: "核对无误" }]);
  await expect(replyBox).toHaveValue("");
  await expect(noteBox).toHaveCount(0);
});

test("failed status change keeps modal open and preserves draft and note", async ({
  page,
}) => {
  await mountTasks(page, {
    tasks: [rawTask(1, { title: "并发冲突", status: "open" })],
    failStatusWith:
      "task 1 changed concurrently (now review); reload it and retry",
  });

  const probe = page.locator("#tasks-probe");
  await probe.locator('[data-testid="task-card"]').first().click();
  const drawer = page.locator('[aria-label="Task #1: 并发冲突"]');
  await expect(drawer).toBeVisible();

  const replyBox = drawer.locator("textarea");
  await replyBox.fill("保留这段验收结论");
  await drawer.getByRole("button", { name: "Done", exact: true }).click();

  const noteBox = page.getByLabel("Status note");
  await expect(noteBox).toBeVisible();
  await page.getByRole("button", { name: "Mark done", exact: true }).click();

  await expect(noteBox).toBeVisible();
  await expect(noteBox).toHaveValue("保留这段验收结论");
  await expect(replyBox).toHaveValue("保留这段验收结论");
});

test("new task dialog sends explicit owner_session_id and omits blank owner", async ({
  page,
}) => {
  await mountTasks(page, { sessions: ["sess_owner", "sess_other"] });

  const probe = page.locator("#tasks-probe");
  await probe.getByRole("button", { name: "New task", exact: true }).click();
  const dialog = page
    .locator("form")
    .filter({ has: page.getByPlaceholder("What needs to get done") });
  await expect(dialog).toBeVisible();
  await dialog
    .getByPlaceholder("What needs to get done")
    .fill("带 owner 的任务");
  await dialog.locator('input[placeholder^="sess_"]').fill("  sess_owner  ");
  await dialog.getByRole("button", { name: "Create", exact: true }).click();

  await expect
    .poll(async () =>
      (await readWrites(page))
        .filter((w) => w.cmd === "create_task")
        .map((w) => w.args),
    )
    .toMatchObject([
      { title: "带 owner 的任务", owner_session_id: "sess_owner" },
    ]);

  await probe.getByRole("button", { name: "New task", exact: true }).click();
  await expect(dialog).toBeVisible();
  await dialog
    .getByPlaceholder("What needs to get done")
    .fill("不填 owner 的任务");
  await dialog.getByRole("button", { name: "Create", exact: true }).click();

  await expect
    .poll(async () =>
      (await readWrites(page))
        .filter((w) => w.cmd === "create_task")
        .map((w) => w.args),
    )
    .toHaveLength(2);
  const calls = (await readWrites(page))
    .filter((w) => w.cmd === "create_task")
    .map((w) => w.args);
  expect(calls[1]).not.toHaveProperty("owner_session_id");
});

test("row view keeps Task header aligned with titles across tabs and id widths", async ({
  page,
}) => {
  await mountTasks(page, {
    view: "rows",
    tasks: [
      rawTask(7, { title: "小编号任务" }),
      rawTask(118, { title: "中编号任务" }),
      rawTask(123456789, { title: "超大编号也不挤偏标题" }),
      rawTask(5, { title: "已结案旧任务", status: "done" }),
      rawTask(10420, { title: "已结案五位数编号", status: "done" }),
    ],
  });

  const probe = page.locator("#tasks-probe");
  const headerCells = probe.locator('[data-testid="task-list-header"] > span');

  async function expectAligned(expectedHeaderLabels: string[]) {
    await expect(headerCells).toHaveText(expectedHeaderLabels);
    const taskIdx = expectedHeaderLabels.indexOf("Task");
    const metrics = await probe.evaluate((root, taskColIdx) => {
      const headerSpans = Array.from(
        root.querySelectorAll<HTMLElement>(
          '[data-testid="task-list-header"] > span',
        ),
      );
      const rows = Array.from(
        root.querySelectorAll<HTMLElement>('[data-testid="task-row"]'),
      );
      const colX = (el: HTMLElement) =>
        Math.round(el.getBoundingClientRect().left * 10) / 10;
      return rows.map((row) => {
        const statusCell = row.children[0] as HTMLElement;
        const idEl = row.querySelector<HTMLElement>('[data-testid="task-id"]')!;
        const titleEl = row.querySelector<HTMLElement>(
          '[data-testid="task-title"]',
        )!;
        return {
          headerStatusX: colX(headerSpans[0]),
          rowStatusX: colX(statusCell),
          headerTaskX: colX(headerSpans[taskColIdx]),
          titleX: colX(titleEl),
          headerIdX: headerSpans[1] ? colX(headerSpans[1]) : null,
          idX: colX(idEl),
        };
      });
    }, taskIdx);

    for (const m of metrics) {
      // Row left selection border must not shift cells away from header labels.
      expect(Math.abs(m.rowStatusX - m.headerStatusX)).toBeLessThanOrEqual(0.5);
      // ID label sits right at its column start (no right-aligned blank gap).
      if (m.headerIdX !== null) {
        expect(Math.abs(m.idX - m.headerIdX)).toBeLessThanOrEqual(0.5);
      }
      // Task title starts directly under the Task header label.
      expect(Math.abs(m.titleX - m.headerTaskX)).toBeLessThanOrEqual(0.5);
    }
    // Titles share one vertical line regardless of id digit width.
    const titleXs = metrics.map((m) => m.titleX);
    expect(Math.max(...titleXs) - Math.min(...titleXs)).toBeLessThanOrEqual(
      0.5,
    );
  }

  await expect(probe.locator('[data-testid="task-row"]')).toHaveCount(3);
  await expectAligned(["Status", "ID", "Task", "Activity"]);

  // Switching to Done (different id widths) keeps the exact same alignment.
  await probe.getByRole("button", { name: /^Done/ }).click();
  await expect(probe.locator('[data-testid="task-row"]')).toHaveCount(2);
  await expectAligned(["Status", "ID", "Task", "Activity"]);
});

test("row view stays aligned on narrow viewport and with drawer open", async ({
  page,
}) => {
  await mountTasks(page, {
    view: "rows",
    tasks: [
      rawTask(7, { title: "小编号任务标题" }),
      rawTask(10420, { title: "五位数编号任务标题" }),
    ],
  });

  const probe = page.locator("#tasks-probe");
  const rows = probe.locator('[data-testid="task-row"]');
  await expect(rows).toHaveCount(2);

  async function expectVisibleColumnsAligned(wantLabels: string[]) {
    const pairs = await probe.evaluate((root) => {
      const visible = (els: HTMLElement[]) =>
        els.filter((el) => getComputedStyle(el).display !== "none");
      const headerSpans = visible(
        Array.from(
          root.querySelectorAll<HTMLElement>(
            '[data-testid="task-list-header"] > span',
          ),
        ),
      );
      const row = root.querySelector<HTMLElement>('[data-testid="task-row"]')!;
      // Row cells: status, id, title block, activity (activity hidden on narrow).
      const rowCells = visible(Array.from(row.children) as HTMLElement[]);
      return headerSpans.map((h, i) => ({
        label: h.textContent?.trim(),
        dx:
          Math.round(
            (rowCells[i].getBoundingClientRect().left -
              h.getBoundingClientRect().left) *
              10,
          ) / 10,
      }));
    });
    expect(pairs.map((p) => p.label)).toEqual(wantLabels);
    for (const p of pairs) {
      expect(Math.abs(p.dx), `column ${p.label} dx`).toBeLessThanOrEqual(0.5);
    }
  }

  await expectVisibleColumnsAligned(["Status", "ID", "Task", "Activity"]);

  // Narrow viewport (< md) drops Activity and switches to 3 fixed tracks.
  await page.setViewportSize({ width: 700, height: 800 });
  await expectVisibleColumnsAligned(["Status", "ID", "Task"]);

  // Back to desktop with the detail drawer open (narrower main pane).
  await page.setViewportSize({ width: 1280, height: 800 });
  await rows.first().click();
  await expect(probe.locator('[aria-label^="Task #"]')).toBeVisible();
  await expectVisibleColumnsAligned(["Status", "ID", "Task", "Activity"]);
});
