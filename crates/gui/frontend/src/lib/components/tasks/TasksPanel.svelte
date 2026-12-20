<script lang="ts">
  import { onMount } from "svelte";
  import {
    ClipboardList,
    LayoutGrid,
    ListChecks,
    Plus,
    RefreshCw,
    Rows3,
    Search,
  } from "lucide-svelte";
  import {
    commentTask,
    createTask,
    setTaskOwner,
    errorMessage,
    listTasks,
    setTaskStatus,
    taskCounts,
    updateTask,
    taskDetail,
    type BlockedOn,
    type Task,
    type TaskCounts,
    type TaskDetail,
    type TaskStatus,
    type TaskSummary,
  } from "../../api";
  import {
    clearTaskFocus,
    requestActivePanel,
    showNotification,
    taskFocusRequest,
    taskRevision,
  } from "../../state.svelte";
  import { activateSession } from "../../session";
  import { hasOpenModal } from "../../modal-stack";
  import IconButton from "../ui/IconButton.svelte";
  import Modal from "../ui/Modal.svelte";
  import PanelHeader from "../layout/PanelHeader.svelte";
  import TaskCard from "./TaskCard.svelte";
  import TaskDrawer from "./TaskDrawer.svelte";
  import TaskRow from "./TaskRow.svelte";
  import {
    BODY_MAX,
    TITLE_MAX,
    countChars,
    matchesTaskSearch,
    parseTaskIdQuery,
  } from "./format";

  interface Props {
    onToggleLeftPanel?: () => void;
  }

  let { onToggleLeftPanel }: Props = $props();

  /** 默认那一格只看没结案的（open + blocked + review）；Done / Cancelled 各自一格。 */
  type Filter = "active" | TaskStatus;
  type ViewMode = "cards" | "rows";
  type Pending = null | {
    kind: "done" | "cancelled" | "open-done";
    task: Task;
  };

  const VIEW_KEY = "yomi-gui-tasks-view";
  /** 一次取多少条。到顶时列表上给「Load more」，把上限加一页重取。 */
  const PAGE_LIMIT = 200;

  const filters: { id: Filter; label: string }[] = [
    { id: "active", label: "Active" },
    { id: "open", label: "Open" },
    { id: "blocked", label: "Blocked" },
    { id: "review", label: "Review" },
    { id: "done", label: "Done" },
    { id: "cancelled", label: "Cancelled" },
  ];

  function readView(): ViewMode {
    try {
      return localStorage.getItem(VIEW_KEY) === "rows" ? "rows" : "cards";
    } catch {
      return "cards";
    }
  }

  let tasks = $state<TaskSummary[]>([]);
  let counts = $state<TaskCounts | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let filter = $state<Filter>("active");
  /** 这一格当前取多少条；点「Load more」加一页，重取（顺序在后端，稳定）。 */
  let pageLimit = $state(PAGE_LIMIT);
  let search = $state("");
  let view = $state<ViewMode>(readView());
  let clock = $state(Date.now());

  let selectedId = $state<number | null>(null);
  let detail = $state<TaskDetail | null>(null);
  let detailError = $state<string | null>(null);
  let busy = $state(false);

  let createOpen = $state(false);
  let newTitle = $state("");
  let newBody = $state("");
  let newDir = $state("");
  let newOwner = $state("");
  let newStart = $state(false);
  let createError = $state<string | null>(null);

  let editOpen = $state(false);
  let editTitle = $state("");
  let editBody = $state("");
  let editError = $state<string | null>(null);
  let blockOpen = $state(false);
  let blockOn = $state<BlockedOn>("human");
  let blockReason = $state("");

  let pending = $state<Pending>(null);
  let pendingNote = $state("");
  let drawerReply = $state("");

  // ── derived ──────────────────────────────────────────────────────────

  const total = $derived(
    counts
      ? counts.open +
          counts.blocked +
          counts.review +
          counts.done +
          counts.cancelled
      : 0,
  );

  /** 每个 tab 的条数；`active` 是 open + blocked + review，不是独立状态。 */
  const tabCounts = $derived<Record<Filter, number>>({
    active: counts ? counts.open + counts.blocked + counts.review : 0,
    open: counts?.open ?? 0,
    blocked: counts?.blocked ?? 0,
    review: counts?.review ?? 0,
    done: counts?.done ?? 0,
    cancelled: counts?.cancelled ?? 0,
  });

  /**
   * 某一格要的查询：tab 交给后端筛（结案的任务不再占列表条数），搜索在前端
   * 做——它只作用在当前这一格的已有结果上。
   */
  function query(f: Filter, limit: number) {
    switch (f) {
      case "active":
        return listTasks({ active_only: true, limit });
      default:
        return listTasks({ status: f, limit });
    }
  }

  /** 顺序照后端：按最近一条非轮次日志的时间新 → 旧（同刻按编号倒序），这里不再重排。 */
  const visible = $derived.by(() => {
    if (!search.trim()) return tasks;
    return tasks.filter(({ task }) => matchesTaskSearch(task, search));
  });

  /** `#12` 这种纯编号查询：不在当前页也能按 id 直接打开。 */
  const idQuery = $derived(parseTaskIdQuery(search));

  const truncated = $derived(tasks.length >= pageLimit);

  function emptyTitle(): string {
    if (idQuery !== null) return `Task #${idQuery} isn't in this view`;
    if (search.trim()) return "No match";
    if (total === 0) return "Nothing here yet";
    return "Nothing in this filter";
  }

  function emptyHint(): string {
    if (idQuery !== null) {
      return "Open it directly, or switch to the status tab where it lives.";
    }
    if (search.trim()) {
      // 搜索只覆盖已加载的那一页：被截断时说清去哪儿找更早的。
      return truncated
        ? `Only the latest ${pageLimit} are loaded — Load more to search further back.`
        : "Try another keyword.";
    }
    if (total === 0) {
      return "A task is one thing to get done. Comment on it and the agent picks it up; its progress and outcome land here.";
    }
    if (filter === "active") {
      return "Nothing in flight. Closed tasks sit under Done and Cancelled.";
    }
    return "Switch to Active to see what is in flight.";
  }

  // ── data ─────────────────────────────────────────────────────────────

  let refreshTimer: ReturnType<typeof setTimeout> | null = null;
  let loadGeneration = 0;

  async function load() {
    // 切格、翻页、刷新可能交错：只认最后发出的那一次，别让旧响应盖掉新格。
    const generation = ++loadGeneration;
    loading = true;
    error = null;
    try {
      const [rows, nextCounts] = await Promise.all([
        query(filter, pageLimit),
        // 计数只影响 tab 上的数字：它失败不该把已经拿到的列表也丢掉。
        taskCounts().catch(() => null),
      ]);
      if (generation !== loadGeneration) return;
      tasks = rows;
      if (nextCounts) counts = nextCounts;
    } catch (e) {
      if (generation !== loadGeneration) return;
      error = errorMessage(e);
    } finally {
      if (generation === loadGeneration) loading = false;
    }
    // 抽屉开着时详情跟着刷新：刚写的评论、这一轮的进展都在时间线上。
    if (selectedId) await loadDetail(selectedId);
  }

  /** 账本变了：把短时间内的多次通知并成一次拉取。 */
  function scheduleRefresh() {
    if (refreshTimer) return;
    refreshTimer = setTimeout(() => {
      refreshTimer = null;
      void load();
    }, 120);
  }

  /** 自己刚写完的那一次：取消待发的合并刷新，立刻拉最新的。 */
  async function refreshNow() {
    if (refreshTimer) {
      clearTimeout(refreshTimer);
      refreshTimer = null;
    }
    // 这次拉取已经覆盖到当前计数：把账本变更标记为已处理，免得同一次
    // 变更再触发一遍计划刷新。
    seenRevision = taskRevision.value;
    await load();
  }

  /**
   * 拉详情；失败时把原因放 `detailError`，返回 null。
   *
   * 回包时人可能已经点了另一条：只认仍然选中的那条，否则抽屉显示 A、操作
   * 打到 B（评论就投错任务了）。
   */
  async function loadDetail(id: number): Promise<TaskDetail | null> {
    detailError = null;
    try {
      const loaded = await taskDetail(id);
      if (selectedId !== id) return null;
      detail = loaded;
      return loaded;
    } catch (e) {
      if (selectedId === id) detailError = errorMessage(e);
      return null;
    }
  }

  function select(id: number) {
    if (selectedId === id) {
      closeDrawer();
      return;
    }
    drawerReply = "";
    selectedId = id;
    detail = null;
    detailError = null;
    void loadDetail(id);
  }

  /** 从别处跳进来：清掉搜索、打开详情，再把这件任务所在的那一格切过来。 */
  async function openTask(id: number) {
    search = "";
    drawerReply = "";
    selectedId = id;
    detail = null;
    detailError = null;
    const loaded = await loadDetail(id);
    if (!loaded) return;
    const status = loaded.task.status;
    const target: Filter =
      status === "done" || status === "cancelled" ? status : "active";
    if (filter !== target) filter = target;
  }

  function closeDrawer() {
    drawerReply = "";
    selectedId = null;
    detail = null;
    detailError = null;
  }

  // ── actions ──────────────────────────────────────────────────────────

  /** 返回是否成功：弹窗类调用方据此决定要不要关窗并清草稿。 */
  async function act(
    fn: () => Promise<unknown>,
    toast: string,
  ): Promise<boolean> {
    if (busy) return false;
    busy = true;
    try {
      await fn();
      showNotification(toast, "success");
      await refreshNow();
      return true;
    } catch (e) {
      showNotification(errorMessage(e), "error");
      return false;
    } finally {
      busy = false;
    }
  }

  /** 抽屉里写的评论：失败时抛出，让抽屉留住草稿、面板给提示。 */
  async function sendComment(text: string) {
    if (!selectedId) return;
    try {
      const task = await commentTask(selectedId, text);
      showNotification(
        task.status === "done" || task.status === "cancelled"
          ? "Comment saved"
          : "Comment sent — the agent picks it up",
        "success",
      );
      await refreshNow();
    } catch (e) {
      showNotification(errorMessage(e), "error");
      throw e;
    }
  }

  /** 抽屉上的状态按钮：结案与重开 done 先确认，其余直接改。 */
  function changeStatus(
    task: Task,
    status: "open" | "done" | "cancelled",
    draft?: string,
  ) {
    if (status === "open") {
      if (task.status === "done") {
        pending = { kind: "open-done", task };
        pendingNote = draft ?? "";
      } else {
        void act(() => setTaskStatus(task.id, "open"), "Reopened").then(
          (ok) => {
            if (ok) drawerReply = "";
          },
        );
      }
      return;
    }
    pending = { kind: status, task };
    pendingNote = draft ?? "";
  }

  /** 抽屉里改 owner：失败时抛回抽屉，让它在控件旁显示原因。 */
  async function saveOwner(task: Task, ownerSessionId: string | null) {
    await setTaskOwner(task.id, ownerSessionId);
    await refreshNow();
  }

  async function openChat(sessionId: string) {
    if (!requestActivePanel("chat")) return;
    try {
      await activateSession(sessionId);
    } catch (e) {
      showNotification(errorMessage(e), "error");
    }
  }

  async function copy(value: string, label: string) {
    try {
      await navigator.clipboard.writeText(value);
      showNotification(`${label} copied`, "info");
    } catch {
      showNotification("Copy failed", "error");
    }
  }

  /** 打开编辑弹窗，草稿从当前详情取。 */
  function openEdit(task: Task) {
    editTitle = task.title;
    editBody = task.body;
    editError = null;
    editOpen = true;
  }

  async function submitEdit() {
    if (!selectedId) return;
    if (!editTitle.trim()) {
      editError = "Title is required";
      return;
    }
    const current = detail?.task;
    if (
      current &&
      editTitle.trim() === current.title &&
      editBody === current.body
    ) {
      editOpen = false;
      return;
    }
    if (busy) return;
    busy = true;
    editError = null;
    try {
      await updateTask(selectedId, { title: editTitle, body: editBody });
      editOpen = false;
      showNotification("Saved", "success");
      await refreshNow();
    } catch (e) {
      editError = errorMessage(e);
    } finally {
      busy = false;
    }
  }

  function openCreate() {
    createError = null;
    createOpen = true;
  }

  async function submitCreate() {
    if (!newTitle.trim()) {
      createError = "Title is required";
      return;
    }
    if (busy) return;
    busy = true;
    createError = null;
    try {
      const task = await createTask({
        title: newTitle.trim(),
        body: newBody,
        working_dir: newDir.trim() || undefined,
        owner_session_id: newOwner.trim() || undefined,
        start: newStart,
      });
      createOpen = false;
      newTitle = "";
      newBody = "";
      newDir = "";
      newOwner = "";
      newStart = false;
      await refreshNow();
      select(task.id);
    } catch (e) {
      createError = errorMessage(e);
    } finally {
      busy = false;
    }
  }

  async function submitBlock() {
    if (!selectedId) return;
    const reason = blockReason.trim();
    if (!reason) return;
    const ok = await act(
      () => setTaskStatus(selectedId!, "blocked", { on: blockOn, reason }),
      "Marked blocked",
    );
    if (ok) {
      blockOpen = false;
      blockReason = "";
    }
  }

  async function confirmPending() {
    const target = pending;
    if (!target || busy) return;
    if (target.kind === "open-done" && !pendingNote.trim()) return;
    const status = target.kind === "open-done" ? "open" : target.kind;
    const note = pendingNote.trim() || undefined;
    const ok = await act(
      () => setTaskStatus(target.task.id, status, note ? { note } : {}),
      target.kind === "done"
        ? "Closed"
        : target.kind === "cancelled"
          ? "Cancelled"
          : "Reopened",
    );
    if (ok) {
      pending = null;
      drawerReply = "";
      pendingNote = "";
    }
  }

  function pickView(next: ViewMode) {
    view = next;
    try {
      localStorage.setItem(VIEW_KEY, next);
    } catch {
      // 私密窗口里 localStorage 可能不可写；视图不落盘不影响使用。
    }
  }

  // 切 tab 就重拉（每格由后端筛，列表条数不被结案的任务占掉），并回到第一页。
  $effect(() => {
    void filter;
    pageLimit = PAGE_LIMIT;
    scheduleRefresh();
  });

  /** 往下翻：把上限加一页重取。顺序在后端，重取不会错位。 */
  function loadMore() {
    pageLimit += PAGE_LIMIT;
    void load();
  }

  // 账本变更由中央监听器计数（`taskRevision`）：这里只负责合并刷新。
  let seenRevision = $state(0);
  $effect(() => {
    const revision = taskRevision.value;
    if (revision === seenRevision) return;
    seenRevision = revision;
    scheduleRefresh();
  });

  // 别处（会话里的任务气泡、命令面板）点名要打开哪条任务。
  let seenFocusAt = $state(0);
  $effect(() => {
    const request = taskFocusRequest;
    if (!request.taskId || request.at === seenFocusAt) return;
    seenFocusAt = request.at;
    void openTask(request.taskId).finally(clearTaskFocus);
  });

  onMount(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || !selectedId || hasOpenModal()) return;
      // 正在写评论时先退出输入框，别把草稿连抽屉一起关掉。
      const target = event.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === "TEXTAREA" ||
          target.tagName === "INPUT" ||
          target.isContentEditable)
      ) {
        target.blur();
        return;
      }
      closeDrawer();
    };
    window.addEventListener("keydown", onKey);
    // 只为了让「刚发/跑了多久」跟着走：账本本身靠 task_changed 推。
    const tick = setInterval(() => (clock = Date.now()), 30_000);
    return () => {
      window.removeEventListener("keydown", onKey);
      clearInterval(tick);
      if (refreshTimer) clearTimeout(refreshTimer);
    };
  });
</script>

<div class="flex h-full w-full flex-col bg-background">
  <PanelHeader title="Tasks" icon={ListChecks} {onToggleLeftPanel}>
    {#snippet meta()}
      <span class="hidden text-xs text-muted-foreground sm:inline">
        {total} tasks{truncated ? ` · showing the latest ${pageLimit}` : ""}
      </span>
    {/snippet}
    {#snippet actions()}
      <IconButton
        label="Refresh tasks"
        icon={RefreshCw}
        spinning={loading}
        disabled={loading}
        onclick={() => load()}
      />
      <button
        type="button"
        onclick={openCreate}
        class="inline-flex h-8 items-center gap-1.5 rounded-md border border-primary/30 bg-primary/10 px-3 text-xs font-medium text-primary transition-colors hover:border-primary/40 hover:bg-primary/15 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <Plus class="size-4" />
        New task
      </button>
    {/snippet}
  </PanelHeader>

  <div class="flex min-h-0 flex-1 overflow-hidden">
    <main class="flex min-w-0 flex-1 flex-col overflow-hidden">
      <div
        class="flex shrink-0 items-center gap-2 border-b border-border px-4 py-2.5 lg:px-6"
      >
        <!-- 抽屉展开时这一行会被挤窄：格子横向滚动，不折成两行。 -->
        <div
          class="scrollbar-hidden flex min-w-0 flex-1 items-center gap-1 overflow-x-auto"
        >
          {#each filters as f (f.id)}
            {@const count = tabCounts[f.id]}
            <button
              type="button"
              onclick={() => (filter = f.id)}
              aria-pressed={filter === f.id}
              title={f.id === "active"
                ? "All unfinished (open + blocked + review)"
                : undefined}
              class="inline-flex h-7 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-md px-1.5 text-xs transition-colors {filter ===
              f.id
                ? 'bg-secondary text-foreground'
                : 'text-muted-foreground hover:bg-secondary/50 hover:text-foreground'}"
            >
              {f.label}
              <span
                class="text-[10px] tabular-nums {f.id === 'review' && count > 0
                  ? 'text-warning font-medium'
                  : filter === f.id
                    ? 'text-muted-foreground'
                    : 'text-muted-foreground/70'}">{count}</span
              >
            </button>
          {/each}
        </div>
        <div class="relative w-36 shrink-0">
          <Search
            class="pointer-events-none absolute left-2 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground"
          />
          <input
            bind:value={search}
            aria-label="Filter tasks"
            placeholder="Filter or #id"
            class="h-7 w-full rounded-md border border-border bg-background pl-7 pr-2 text-xs outline-none transition-colors focus-visible:border-primary/40 focus-visible:ring-1 focus-visible:ring-ring"
          />
        </div>
        <div
          class="flex shrink-0 items-center gap-0.5 rounded-md border border-border p-0.5"
          role="group"
          aria-label="View mode"
        >
          <button
            type="button"
            onclick={() => pickView("cards")}
            title="Card view"
            aria-pressed={view === "cards"}
            class="inline-flex size-6 items-center justify-center rounded transition-colors {view ===
            'cards'
              ? 'bg-secondary text-foreground'
              : 'text-muted-foreground hover:text-foreground'}"
          >
            <LayoutGrid class="size-3.5" />
            <span class="sr-only">Card view</span>
          </button>
          <button
            type="button"
            onclick={() => pickView("rows")}
            title="List view"
            aria-pressed={view === "rows"}
            class="inline-flex size-6 items-center justify-center rounded transition-colors {view ===
            'rows'
              ? 'bg-secondary text-foreground'
              : 'text-muted-foreground hover:text-foreground'}"
          >
            <Rows3 class="size-3.5" />
            <span class="sr-only">List view</span>
          </button>
        </div>
      </div>

      {#if error}
        <p
          class="shrink-0 border-b border-border px-4 py-2 text-xs text-error lg:px-6"
        >
          {error}
        </p>
      {/if}

      <div class="min-h-0 flex-1 overflow-y-auto px-4 py-4 lg:px-6">
        {#if loading && tasks.length === 0}
          <div
            class="flex h-40 items-center justify-center gap-2 text-sm text-muted-foreground"
          >
            <RefreshCw class="size-4 animate-spin" />
            Loading tasks
          </div>
        {:else if visible.length === 0}
          <div
            class="flex flex-col items-center justify-center gap-3 py-24 text-center"
          >
            <div
              class="flex size-12 items-center justify-center rounded-full bg-secondary text-muted-foreground"
            >
              {#if search}
                <Search class="size-5" />
              {:else}
                <ClipboardList class="size-5" />
              {/if}
            </div>
            <div>
              <p class="text-sm font-medium">{emptyTitle()}</p>
              <p class="mt-1 max-w-80 text-xs text-muted-foreground">
                {emptyHint()}
              </p>
            </div>
            {#if idQuery !== null}
              <button
                type="button"
                onclick={() => idQuery !== null && void openTask(idQuery)}
                class="text-xs font-medium text-primary hover:underline"
              >
                Open #{idQuery}
              </button>
            {/if}
            {#if total === 0}
              <button
                type="button"
                onclick={openCreate}
                class="text-xs font-medium text-primary hover:underline"
              >
                Create your first task
              </button>
            {/if}
          </div>
        {:else if view === "rows"}
          <div
            class="overflow-hidden rounded-lg border border-border bg-card/40"
          >
            <div
              data-testid="task-list-header"
              class="grid grid-cols-[7.5rem_3.5rem_1fr_12rem] items-center gap-3 border-b border-l-2 border-border border-l-transparent bg-secondary/40 px-3 py-1.5 max-md:grid-cols-[7rem_3.5rem_1fr]"
            >
              <span class="micro-label">Status</span>
              <span class="micro-label">ID</span>
              <span class="micro-label">Task</span>
              <span class="micro-label text-right max-md:hidden">Activity</span>
            </div>
            {#each visible as summary (summary.task.id)}
              <TaskRow
                {summary}
                selected={selectedId === summary.task.id}
                now={clock}
                onselect={select}
              />
            {/each}
          </div>
        {:else}
          <div
            class="grid items-start gap-3 grid-cols-[repeat(auto-fill,minmax(17rem,1fr))]"
          >
            {#each visible as summary (summary.task.id)}
              <TaskCard
                {summary}
                selected={selectedId === summary.task.id}
                now={clock}
                onselect={select}
              />
            {/each}
          </div>
        {/if}

        {#if truncated}
          <div class="mt-4 flex justify-center">
            <button
              type="button"
              onclick={loadMore}
              disabled={loading}
              class="h-8 rounded-md border border-border bg-secondary px-3 text-xs text-muted-foreground transition-colors hover:text-foreground disabled:opacity-50"
            >
              {loading ? "Loading…" : "Load more"}
            </button>
          </div>
        {/if}
      </div>
    </main>

    {#if selectedId}
      <!-- 按任务 key：换任务时抽屉重挂，草稿和滚动位置都跟着换，
           免得把 A 的草稿发给 B。 -->
      {#key selectedId}
        <TaskDrawer
          {detail}
          error={detailError}
          {busy}
          now={clock}
          bind:reply={drawerReply}
          onclose={closeDrawer}
          onretry={() => selectedId && loadDetail(selectedId)}
          onopenchat={openChat}
          oncopy={copy}
          oncomment={sendComment}
          onstatus={changeStatus}
          onblock={() => (blockOpen = true)}
          onedit={openEdit}
          onowner={saveOwner}
        />
      {/key}
    {/if}
  </div>
</div>

<Modal
  open={createOpen}
  title="New task"
  size="md"
  onClose={() => (createOpen = false)}
  onSubmit={() => void submitCreate()}
>
  <form
    class="flex flex-col gap-3"
    onsubmit={(event) => {
      event.preventDefault();
      void submitCreate();
    }}
  >
    <label class="flex flex-col gap-1">
      <span class="flex items-baseline justify-between">
        <span class="micro-label">Title</span>
        <span
          class="text-[10px]"
          class:text-error={countChars(newTitle.trim()) > TITLE_MAX}
          class:text-muted-foreground={countChars(newTitle.trim()) <= TITLE_MAX}
          >{countChars(newTitle.trim())}/{TITLE_MAX}</span
        >
      </span>
      <input
        bind:value={newTitle}
        placeholder="What needs to get done"
        class="h-9 rounded-md border border-border bg-background px-2 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
      />
    </label>
    <label class="flex flex-col gap-1">
      <span class="flex items-baseline justify-between">
        <span class="micro-label">Body — goal, acceptance, constraints</span>
        <span
          class="text-[10px]"
          class:text-error={countChars(newBody) > BODY_MAX}
          class:text-muted-foreground={countChars(newBody) <= BODY_MAX}
          >{countChars(newBody)}/{BODY_MAX}</span
        >
      </span>
      <textarea
        bind:value={newBody}
        rows="5"
        class="rounded-md border border-border bg-background px-2 py-1.5 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
      ></textarea>
      <span class="text-[10px] text-muted-foreground"
        >Long material goes in a file — reference its path here.</span
      >
    </label>
    <label class="flex flex-col gap-1">
      <span class="micro-label">Working directory (optional)</span>
      <input
        bind:value={newDir}
        placeholder="/path/to/repo"
        class="h-9 rounded-md border border-border bg-background px-2 font-mono text-xs outline-none focus-visible:ring-2 focus-visible:ring-ring"
      />
    </label>
    <label class="flex flex-col gap-1">
      <span class="micro-label">Owner session (optional)</span>
      <input
        bind:value={newOwner}
        placeholder="sess_… (blank = panel Review only, not pushed to a session)"
        class="h-9 rounded-md border border-border bg-background px-2 font-mono text-xs outline-none focus-visible:ring-2 focus-visible:ring-ring"
      />
    </label>
    <label class="flex items-center gap-2 text-xs text-muted-foreground">
      <input
        type="checkbox"
        bind:checked={newStart}
        class="size-3.5 accent-[var(--color-primary)]"
      />
      Hand it to the agent now
    </label>
    {#if createError}
      <p class="text-xs text-error">{createError}</p>
    {/if}
    <div class="mt-1 flex justify-end gap-2">
      <button
        type="button"
        class="h-8 rounded-md border border-border bg-secondary px-3 text-xs"
        onclick={() => (createOpen = false)}
      >
        Cancel
      </button>
      <button
        type="submit"
        disabled={busy ||
          countChars(newTitle.trim()) > TITLE_MAX ||
          countChars(newBody) > BODY_MAX}
        class="h-8 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground disabled:opacity-50"
      >
        {busy ? "Creating…" : "Create"}
      </button>
    </div>
  </form>
</Modal>

<Modal
  open={editOpen}
  title="Edit task"
  size="md"
  onClose={() => (editOpen = false)}
  onSubmit={() => void submitEdit()}
>
  <form
    class="flex flex-col gap-3"
    onsubmit={(event) => {
      event.preventDefault();
      void submitEdit();
    }}
  >
    <label class="flex flex-col gap-1">
      <span class="flex items-baseline justify-between">
        <span class="micro-label">Title</span>
        <span
          class="text-[10px]"
          class:text-error={countChars(editTitle.trim()) > TITLE_MAX}
          class:text-muted-foreground={countChars(editTitle.trim()) <=
            TITLE_MAX}>{countChars(editTitle.trim())}/{TITLE_MAX}</span
        >
      </span>
      <input
        bind:value={editTitle}
        class="h-9 rounded-md border border-border bg-background px-2 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
      />
    </label>
    <label class="flex flex-col gap-1">
      <span class="flex items-baseline justify-between">
        <span class="micro-label">Body — goal, acceptance, constraints</span>
        <span
          class="text-[10px]"
          class:text-error={countChars(editBody) > BODY_MAX}
          class:text-muted-foreground={countChars(editBody) <= BODY_MAX}
          >{countChars(editBody)}/{BODY_MAX}</span
        >
      </span>
      <textarea
        bind:value={editBody}
        rows="6"
        class="rounded-md border border-border bg-background px-2 py-1.5 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
      ></textarea>
      <span class="text-[10px] text-muted-foreground"
        >Long material goes in a file — reference its path here.</span
      >
    </label>
    {#if editError}
      <p class="text-xs text-error">{editError}</p>
    {/if}
    <div class="mt-1 flex justify-end gap-2">
      <button
        type="button"
        class="h-8 rounded-md border border-border bg-secondary px-3 text-xs"
        onclick={() => (editOpen = false)}
      >
        Cancel
      </button>
      <button
        type="submit"
        disabled={busy ||
          countChars(editTitle.trim()) > TITLE_MAX ||
          countChars(editBody) > BODY_MAX}
        class="h-8 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground disabled:opacity-50"
      >
        {busy ? "Saving…" : "Save"}
      </button>
    </div>
  </form>
</Modal>

<Modal
  open={blockOpen}
  title="Mark blocked"
  size="sm"
  onClose={() => (blockOpen = false)}
  onSubmit={() => void submitBlock()}
>
  <div class="flex flex-col gap-3">
    <label class="flex flex-col gap-1">
      <span class="micro-label">Waiting on</span>
      <select
        bind:value={blockOn}
        class="h-9 rounded-md border border-border bg-background px-2 text-sm"
      >
        <option value="human">human — needs your input</option>
        <option value="dependency">dependency — another task</option>
        <option value="environment">environment — credentials, machine</option>
      </select>
    </label>
    <label class="flex flex-col gap-1">
      <span class="micro-label">Reason</span>
      <input
        bind:value={blockReason}
        placeholder="What you need to decide"
        class="h-9 rounded-md border border-border bg-background px-2 text-sm"
      />
    </label>
    <div class="mt-1 flex justify-end gap-2">
      <button
        type="button"
        class="h-8 rounded-md border border-border bg-secondary px-3 text-xs"
        onclick={() => (blockOpen = false)}
      >
        Cancel
      </button>
      <button
        type="button"
        disabled={!blockReason.trim()}
        class="h-8 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground disabled:opacity-50"
        onclick={() => void submitBlock()}
      >
        Mark blocked
      </button>
    </div>
  </div>
</Modal>

<Modal
  open={pending !== null}
  title={pending?.kind === "done"
    ? "Mark done"
    : pending?.kind === "cancelled"
      ? "Cancel task"
      : "Reopen done task"}
  size="sm"
  onClose={() => (pending = null)}
  onSubmit={() => void confirmPending()}
>
  <div class="flex flex-col gap-3">
    <p class="text-sm leading-relaxed text-muted-foreground">
      {pending?.kind === "done"
        ? "Done closes the task. Queued task inputs are withdrawn; a turn still finishing its review summary is left to finish normally."
        : pending?.kind === "cancelled"
          ? "Cancelled is irreversible — a running turn for this task is stopped and queued inputs withdrawn. Create a new task to redo it."
          : "Only a human can reopen a done task (cancelled stays closed). Log history is kept and your reason is sent to the assignee."}
    </p>
    <textarea
      bind:value={pendingNote}
      rows="3"
      aria-label="Status note"
      placeholder={pending?.kind === "open-done"
        ? "Reason for reopening (required)"
        : pending?.kind === "done"
          ? "Acceptance note (optional, saved in task log)"
          : "Optional note"}
      class="rounded-md border border-border bg-background px-2 py-1.5 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
    ></textarea>
    <div class="mt-1 flex justify-end gap-2">
      <button
        type="button"
        class="h-8 rounded-md border border-border bg-secondary px-3 text-xs"
        onclick={() => (pending = null)}
      >
        Cancel
      </button>
      <button
        type="button"
        disabled={busy ||
          (pending?.kind === "open-done" && !pendingNote.trim())}
        class="h-8 rounded-md px-3 text-xs font-medium disabled:opacity-50 {pending?.kind ===
        'cancelled'
          ? 'bg-destructive text-destructive-foreground'
          : 'bg-primary text-primary-foreground'}"
        onclick={() => void confirmPending()}
      >
        {pending?.kind === "done"
          ? "Mark done"
          : pending?.kind === "cancelled"
            ? "Cancel task"
            : "Reopen task"}
      </button>
    </div>
  </div>
</Modal>
