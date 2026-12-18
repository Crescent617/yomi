<script lang="ts">
  import {
    ArrowUpRight,
    Ban,
    Check,
    CircleSlash,
    CornerUpLeft,
    Pencil,
    RefreshCw,
    RotateCcw,
    ShieldQuestion,
    Sparkles,
    X,
  } from "lucide-svelte";
  import type { Task, TaskDetail } from "../../api";
  import IconButton from "../ui/IconButton.svelte";
  import {
    authorLabel,
    blockedOnLabel,
    bubbleTone,
    entryDot,
    kindTone,
    reasonLabel,
    relative,
    shortId,
    statusPill,
    turnNumber,
    COMMENT_MAX,
    countChars,
  } from "./format";

  /** 快捷键提示按平台说，别在 Windows 上印 ⌘。 */
  const isMac = navigator.userAgent.includes("Mac");

  interface Props {
    detail: TaskDetail | null;
    error: string | null;
    /** 有写操作在跑：按钮置灰。 */
    busy: boolean;
    now: number;
    reply?: string;
    onclose: () => void;
    onretry: () => void;
    onopenchat: (sessionId: string) => void;
    oncopy: (value: string, label: string) => void;
    /** 写一条评论；失败时 reject（调用方负责提示）。 */
    oncomment: (text: string) => Promise<void>;
    onstatus: (
      task: Task,
      status: "open" | "done" | "cancelled",
      draft?: string,
    ) => void;
    onblock: () => void;
    /** 改标题 / 正文（弹窗由面板管）。 */
    onedit: (task: Task) => void;
    /** 改 owner 会话；失败时 reject（抽屉在控件旁显示原因）。 */
    onowner: (task: Task, ownerSessionId: string | null) => Promise<void>;
  }

  let {
    detail,
    error,
    busy,
    now,
    reply = $bindable(""),
    onclose,
    onretry,
    onopenchat,
    oncopy,
    oncomment,
    onstatus,
    onblock,
    onedit,
    onowner,
  }: Props = $props();

  let sending = $state(false);
  let ownerEditing = $state(false);
  let ownerValue = $state("");
  let ownerSaving = $state(false);
  let ownerError = $state<string | null>(null);
  let actionHint = $state<string | null>(null);
  /** 已经为哪个任务滚到过底部：切任务时滚，后来的新日志不打断阅读。 */
  let scrolledFor = $state<number | null>(null);
  let logEl = $state<HTMLElement | null>(null);
  let replyEl = $state<HTMLTextAreaElement | null>(null);
  /** 停在底部就一直跟着新日志走；往上翻过就不打扰。 */
  let pinnedToBottom = $state(true);

  /** 日志按时间正序（后端给的是新 → 旧）。 */
  const timeline = $derived([...(detail?.log ?? [])].reverse());
  const task = $derived(detail?.task ?? null);
  const effectiveOwner = $derived(
    task?.owner_session_id ?? task?.creator_session_id ?? null,
  );
  const openOwnerTarget = $derived(
    detail?.owner_session_missing
      ? (detail.resolved_owner_session_id ?? null)
      : effectiveOwner,
  );
  const closed = $derived(
    task?.status === "done" || task?.status === "cancelled",
  );

  // 打开一条任务时落到最新一条：最常看的就是「刚发生了什么」。之后有新日志
  // （自己刚发的评论、这一轮的进展）也跟到底——除非人已经往上翻了。
  $effect(() => {
    const id = detail?.task.id ?? null;
    // 依赖条数：条数变了才需要决定要不要滚。
    void detail?.log.length;
    if (!id || !logEl) return;
    if (scrolledFor !== id) {
      scrolledFor = id;
      pinnedToBottom = true;
      logEl.scrollTop = logEl.scrollHeight;
      return;
    }
    if (pinnedToBottom) logEl.scrollTop = logEl.scrollHeight;
  });

  function rememberScroll() {
    if (!logEl) return;
    const distance = logEl.scrollHeight - logEl.scrollTop - logEl.clientHeight;
    pinnedToBottom = distance < 40;
  }

  async function submit() {
    const text = reply.trim();
    // 超限时按钮是灰的，但 ⌘↵ 走同一条路：这里也挡一道，免得白跑一次 RPC。
    if (!text || sending || countChars(text) > COMMENT_MAX) return;
    sending = true;
    try {
      await oncomment(text);
      // 等待 RPC 期间新敲的内容不能一并抹掉。
      if (reply.trim() === text) reply = "";
      actionHint = null;
    } catch {
      // 失败提示由调用方给，草稿留着让人重发。
    } finally {
      sending = false;
    }
  }

  async function requestChanges() {
    if (!task || busy || sending) return;
    const text = reply.trim();
    if (!text || countChars(text) > COMMENT_MAX) {
      actionHint =
        "Write what needs to change first — it is sent to the assignee and reopens the task.";
      replyEl?.focus();
      return;
    }
    await submit();
  }

  function startOwnerEdit() {
    ownerValue = task?.owner_session_id ?? "";
    ownerError = null;
    ownerEditing = true;
  }

  async function saveOwner() {
    if (!task || ownerSaving) return;
    ownerSaving = true;
    ownerError = null;
    try {
      const raw = ownerValue.trim();
      await onowner(task, raw || null);
      ownerEditing = false;
    } catch (e) {
      ownerError = e instanceof Error ? e.message : String(e);
    } finally {
      ownerSaving = false;
    }
  }
</script>

<div
  class="fixed inset-y-0 right-0 z-30 flex w-full max-w-[480px] flex-col border-l border-border bg-background shadow-xl lg:static lg:z-auto lg:w-[480px] lg:shadow-none"
  role="region"
  aria-label={task ? `Task #${task.id}: ${task.title}` : "Task detail"}
>
  {#if error}
    <div
      class="flex flex-1 flex-col items-center justify-center gap-2 p-8 text-center"
    >
      <p class="text-sm text-error">{error}</p>
      <button
        type="button"
        class="text-xs text-muted-foreground hover:text-foreground"
        onclick={onretry}
      >
        Retry loading
      </button>
      <button
        type="button"
        class="text-xs text-muted-foreground hover:text-foreground"
        onclick={onclose}
      >
        Close
      </button>
    </div>
  {:else if !detail || !task}
    <div
      class="flex flex-1 items-center justify-center gap-2 text-sm text-muted-foreground"
    >
      <RefreshCw class="size-4 animate-spin" />
      Loading task
    </div>
  {:else}
    <div
      class="flex shrink-0 items-start gap-2 border-b border-border px-4 py-3"
    >
      <div class="min-w-0 flex-1">
        <div class="flex items-center gap-2">
          <span
            class="rounded px-1.5 py-0.5 text-[10px] font-medium uppercase tracking-wide {statusPill(
              task,
            )}">{task.status}</span
          >
          {#if detail.running}
            <span class="inline-flex items-center gap-1 text-[11px] text-info">
              <span class="size-1.5 animate-pulse rounded-full bg-info"></span>
              running
            </span>
          {:else if detail.turns > 0}
            <span class="text-[11px] text-muted-foreground"
              >{detail.turns} turn{detail.turns > 1 ? "s" : ""}</span
            >
          {/if}
          {#if task.session_id}
            <button
              type="button"
              onclick={() => task?.session_id && onopenchat(task.session_id)}
              class="inline-flex items-center gap-1 rounded border border-border px-1.5 py-0.5 text-[11px] text-muted-foreground transition-colors hover:border-primary/40 hover:text-foreground"
              title="Open this task's session"
            >
              <ArrowUpRight class="size-3" />
              session {shortId(task.session_id)}
            </button>
          {/if}
        </div>
        <div class="mt-1.5 flex flex-wrap items-center gap-1.5 text-[11px]">
          <span class="micro-label">Owner</span>
          {#if ownerEditing}
            <input
              bind:value={ownerValue}
              placeholder={task.creator_session_id
                ? "sess_… (blank = follows creator)"
                : "sess_… (blank = panel only)"}
              class="h-7 w-56 rounded border border-border bg-background px-1.5 font-mono text-[11px] outline-none focus-visible:ring-2 focus-visible:ring-ring"
            />
            <button
              type="button"
              disabled={ownerSaving}
              onclick={() => void saveOwner()}
              class="h-7 rounded border border-primary/30 bg-primary/10 px-2 text-[11px] font-medium text-primary disabled:opacity-50"
            >
              Save
            </button>
            <button
              type="button"
              disabled={ownerSaving}
              onclick={() => (ownerEditing = false)}
              class="h-7 rounded px-1.5 text-[11px] text-muted-foreground hover:text-foreground disabled:opacity-50"
            >
              Cancel
            </button>
          {:else}
            {#if effectiveOwner}
              <button
                type="button"
                onclick={() =>
                  effectiveOwner && oncopy(effectiveOwner, "Owner session id")}
                title="Copy full owner session id"
                class="font-mono text-muted-foreground hover:text-foreground"
              >
                {shortId(effectiveOwner)}
              </button>
              {#if detail.owner_session_missing}
                <span
                  class="text-warning"
                  title="Explicit owner session no longer exists"
                >
                  (owner session missing{detail.resolved_owner_session_id
                    ? ` — falls back to ${shortId(detail.resolved_owner_session_id)}`
                    : " — not notified"})
                </span>
              {:else}
                <span class="text-muted-foreground/70">
                  ({task.owner_session_id ? "explicit" : "follows creator"})
                </span>
              {/if}
              <button
                type="button"
                disabled={!openOwnerTarget}
                onclick={() => openOwnerTarget && onopenchat(openOwnerTarget)}
                title="Open owner session"
                aria-label="Open owner session"
                class="text-muted-foreground transition-colors hover:text-foreground"
              >
                <ArrowUpRight class="size-3"></ArrowUpRight>
              </button>
            {:else}
              <span
                class="font-mono text-muted-foreground"
                title="No owner session: review/blocked changes are not pushed to any session; handle them here in the panel"
                >human / panel</span
              >
            {/if}
            <button
              type="button"
              disabled={closed}
              onclick={startOwnerEdit}
              class="text-muted-foreground transition-colors hover:text-foreground disabled:opacity-40"
              title="Edit owner session"
              aria-label="Edit owner session"
            >
              <Pencil class="size-3"></Pencil>
            </button>
          {/if}
        </div>
        {#if ownerError}
          <p class="mt-1 text-[11px] text-error">{ownerError}</p>
        {/if}
        <div class="mt-1.5 flex items-start gap-1.5">
          <h2 class="text-sm font-semibold leading-snug">{task.title}</h2>
          <button
            type="button"
            onclick={() => task && onedit(task)}
            class="mt-0.5 shrink-0 text-muted-foreground transition-colors hover:text-foreground"
            title="Edit title and body"
            aria-label="Edit title and body"
          >
            <Pencil class="size-3"></Pencil>
          </button>
        </div>
        <button
          type="button"
          onclick={() => oncopy(`#${task?.id}`, "Task id")}
          class="mt-1 font-mono text-[11px] text-muted-foreground hover:text-foreground"
          title="Copy task id"
        >
          #{task.id}
        </button>
      </div>
      <IconButton label="Close detail" icon={X} onclick={onclose} />
    </div>

    <div
      bind:this={logEl}
      onscroll={rememberScroll}
      class="min-h-0 flex-1 overflow-y-auto px-4 py-3"
    >
      {#if task.status === "blocked" && task.blocked_reason}
        <div
          class="mb-3 rounded-md bg-warning/10 px-3 py-2 text-xs text-warning"
        >
          <p class="font-medium">Waiting on {blockedOnLabel(task)}</p>
          <p class="mt-0.5 text-foreground/80">{task.blocked_reason}</p>
        </div>
      {/if}

      {#if task.body.trim()}
        <div
          class="whitespace-pre-wrap rounded-md bg-secondary/30 px-3 py-2 text-xs leading-relaxed text-foreground/90"
        >
          {task.body.trim()}
        </div>
      {/if}

      {#if detail.children.length > 0}
        <div class="mt-3 flex flex-col gap-1">
          <p class="micro-label">Subtasks</p>
          {#each detail.children as child (child.id)}
            <div class="flex items-center gap-2 text-xs">
              <span class="font-mono text-[11px] text-muted-foreground"
                >#{child.id}</span
              >
              <span class="text-muted-foreground">{child.status}</span>
              <span class="truncate">{child.title}</span>
            </div>
          {/each}
        </div>
      {/if}

      {#if timeline.length === 0}
        <p class="mt-4 text-xs text-muted-foreground">
          Nothing has happened yet. The first comment hands it to the agent.
        </p>
      {:else}
        {#if detail.log_truncated}
          <p class="mt-3 text-[11px] text-muted-foreground">
            Showing the most recent {detail.log.length} entries.
          </p>
        {/if}
        <ol class="mt-3 flex flex-col gap-2">
          {#each timeline as entry, index (entry.seq)}
            {#if entry.kind === "comment"}
              <li class="max-w-[92%]">
                <div
                  class="mb-0.5 flex items-center gap-1.5 text-[10px] text-muted-foreground"
                >
                  <span
                    class="font-medium {entry.author === 'human'
                      ? 'text-primary'
                      : 'text-foreground/70'}">{authorLabel(entry.author)}</span
                  >
                  <span class="tabular-nums"
                    >{relative(entry.created_at, now)}</span
                  >
                </div>
                <div
                  class="w-fit whitespace-pre-wrap rounded-md px-2.5 py-1.5 text-xs leading-relaxed {bubbleTone(
                    entry.author,
                  )}"
                >
                  {entry.body.trim()}
                </div>
              </li>
            {:else}
              {@const note = entry.body.trim()}
              <li class="text-[11px] {kindTone(entry.kind)}">
                <div class="flex items-center gap-1.5">
                  <span
                    class="size-1.5 shrink-0 rounded-full {entryDot(
                      entry.kind,
                      entry.reason,
                    )}"
                  ></span>
                  <span class="truncate">
                    {#if entry.kind === "turn_started"}
                      turn {turnNumber(timeline, index)} started
                    {:else if entry.kind === "turn_ended"}
                      turn ended · {reasonLabel(entry.reason)}
                    {:else if entry.kind === "edit"}
                      edited{entry.reason ? ` ${entry.reason}` : ""}
                    {:else if entry.kind === "assign"}
                      assigned → {entry.session_id
                        ? shortId(entry.session_id)
                        : "?"}{note ? ` ${note}` : ""}
                    {:else}
                      status → {reasonLabel(entry.reason)}
                    {/if}
                  </span>
                  <span
                    class="ml-auto shrink-0 tabular-nums text-muted-foreground"
                    >{relative(entry.created_at, now)}</span
                  >
                </div>
                {#if entry.kind === "status" && note}
                  <div
                    class="ml-3 mt-1 w-fit max-w-[92%] whitespace-pre-wrap rounded-md px-2.5 py-1.5 text-xs leading-relaxed {bubbleTone(
                      entry.author,
                    )}"
                  >
                    {note}
                  </div>
                {/if}
              </li>
            {/if}
          {/each}
        </ol>
      {/if}
    </div>

    <div class="shrink-0 border-t border-border px-4 py-2.5">
      <div
        class="rounded-md border border-border bg-card/60 p-2 transition-colors focus-within:border-primary/40"
      >
        <textarea
          bind:this={replyEl}
          bind:value={reply}
          oninput={() => (actionHint = null)}
          rows="2"
          placeholder={closed
            ? "Add a note (closed tasks are not woken)"
            : "Comment — the agent picks it up…"}
          class="w-full resize-none bg-transparent px-1 py-0.5 text-xs leading-relaxed outline-none placeholder:text-muted-foreground"
          onkeydown={(event) => {
            if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
              event.preventDefault();
              void submit();
            }
          }}
        ></textarea>
        <div class="flex items-center justify-between px-1">
          <span
            class="text-[10px]"
            class:text-error={countChars(reply) > COMMENT_MAX}
            class:text-warning={countChars(reply) <= COMMENT_MAX &&
              actionHint !== null}
            class:text-muted-foreground={countChars(reply) <= COMMENT_MAX &&
              !actionHint}
          >
            {#if countChars(reply) > COMMENT_MAX}
              {countChars(reply)}/{COMMENT_MAX} — put long material in a file
            {:else if actionHint}
              {actionHint}
            {:else if task.status === "blocked" || task.status === "review"}
              answering also reopens the task
            {:else if detail.running}
              steers the running turn, or starts a new one if busy
            {:else}
              {isMac ? "⌘" : "Ctrl"}↵ to send
            {/if}
          </span>
          <button
            type="button"
            disabled={sending ||
              !reply.trim() ||
              countChars(reply.trim()) > COMMENT_MAX}
            onclick={() => void submit()}
            class="inline-flex h-6 items-center gap-1 rounded bg-primary/10 px-2 text-[11px] font-medium text-primary transition-colors hover:bg-primary/15 disabled:opacity-40"
          >
            <Sparkles class="size-3" />
            Comment
          </button>
        </div>
      </div>

      <div class="mt-2 flex flex-wrap items-center gap-1.5">
        {#if task.status === "review"}
          <button
            type="button"
            disabled={busy || sending}
            onclick={() => void requestChanges()}
            class="inline-flex h-7 items-center gap-1.5 rounded-md border border-warning/30 bg-warning/10 px-2.5 text-xs font-medium text-warning transition-colors hover:bg-warning/15 disabled:opacity-50"
          >
            <CornerUpLeft class="size-3.5" />
            Request changes
          </button>
          <button
            type="button"
            disabled={busy}
            onclick={() => onstatus(task, "done", reply.trim() || undefined)}
            class="inline-flex h-7 items-center gap-1.5 rounded-md border border-success/30 bg-success/10 px-2.5 text-xs font-medium text-success transition-colors hover:bg-success/15 disabled:opacity-50"
          >
            <Check class="size-3.5" />
            Done
          </button>
        {:else if task.status === "blocked"}
          <button
            type="button"
            disabled={busy || sending}
            onclick={() => {
              const text = reply.trim();
              if (!text) {
                onstatus(task, "open", undefined);
              } else if (countChars(text) > COMMENT_MAX) {
                actionHint =
                  "Shorten this note before reopening — it is too long to send as a comment.";
                replyEl?.focus();
              } else void submit();
            }}
            class="inline-flex h-7 items-center gap-1.5 rounded-md border border-primary/30 bg-primary/10 px-2.5 text-xs font-medium text-primary transition-colors hover:bg-primary/15 disabled:opacity-50"
          >
            <RotateCcw class="size-3.5" />
            Reopen
          </button>
          <button
            type="button"
            disabled={busy}
            onclick={() => onstatus(task, "done", reply.trim() || undefined)}
            class="inline-flex h-7 items-center gap-1.5 rounded-md border border-success/30 bg-success/10 px-2.5 text-xs font-medium text-success transition-colors hover:bg-success/15 disabled:opacity-50"
          >
            <Check class="size-3.5" />
            Done
          </button>
        {:else if task.status === "open"}
          <button
            type="button"
            disabled={busy}
            onclick={onblock}
            class="inline-flex h-7 items-center gap-1.5 rounded-md border border-warning/30 bg-warning/10 px-2.5 text-xs font-medium text-warning transition-colors hover:bg-warning/15 disabled:opacity-50"
          >
            <ShieldQuestion class="size-3.5" />
            Block
          </button>
          <button
            type="button"
            disabled={busy}
            onclick={() => onstatus(task, "done", reply.trim() || undefined)}
            class="inline-flex h-7 items-center gap-1.5 rounded-md border border-success/30 bg-success/10 px-2.5 text-xs font-medium text-success transition-colors hover:bg-success/15 disabled:opacity-50"
          >
            <Check class="size-3.5" />
            Done
          </button>
        {:else if task.status === "done"}
          <button
            type="button"
            disabled={busy}
            onclick={() => onstatus(task, "open", reply.trim() || undefined)}
            class="inline-flex h-7 items-center gap-1.5 rounded-md border border-border bg-secondary px-2.5 text-xs font-medium text-foreground transition-colors hover:bg-secondary/80 disabled:opacity-50"
          >
            <RotateCcw class="size-3.5" />
            Reopen
          </button>
        {/if}
        {#if closed}
          <span
            class="ml-auto inline-flex items-center gap-1 text-[11px] text-muted-foreground"
          >
            <CircleSlash class="size-3" />
            {task.status}{task.closed_at
              ? ` ${relative(task.closed_at, now)}`
              : ""}
          </span>
        {:else}
          <button
            type="button"
            disabled={busy}
            onclick={() =>
              onstatus(task, "cancelled", reply.trim() || undefined)}
            class="ml-auto inline-flex h-7 items-center gap-1.5 rounded-md px-2 text-xs text-muted-foreground transition-colors hover:text-error disabled:opacity-50"
          >
            <Ban class="size-3.5" />
            Cancel
          </button>
        {/if}
      </div>
    </div>
  {/if}
</div>
