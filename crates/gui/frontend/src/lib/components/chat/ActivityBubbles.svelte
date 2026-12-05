<script lang="ts">
  import {
    Bot,
    BookOpen,
    Check,
    CheckCircle2,
    Circle,
    Copy,
    ListChecks,
    Loader2,
    Paperclip,
    Terminal,
  } from "lucide-svelte";
  import { onDestroy, onMount } from "svelte";
  import { fly, scale } from "svelte/transition";
  import {
    getActiveSession,
    requestActivePanel,
    requestTaskFocus,
    runningSessions,
    showNotification,
    streamingMessages,
    taskRevision,
  } from "../../state.svelte";
  import * as api from "../../api";
  import { clock } from "../../clock.svelte";
  import { elapsedLabel } from "../layout/status-activity";
  import PopoverPanel from "../ui/PopoverPanel.svelte";
  import AttachmentChips from "./AttachmentChips.svelte";
  import RunningSubagents from "./RunningSubagents.svelte";
  import { loadedSkills } from "./loaded-skills";
  import { relative, statusPill } from "../tasks/format";
  import { sessionAttachments } from "./session-attachments";
  import {
    runningSubagents,
    runningSubagentsSummary,
  } from "./running-subagents";

  const activeSession = $derived(getActiveSession());
  const todoItems = $derived(activeSession?.todos ?? []);
  const activeSubagents = $derived(
    runningSubagents(activeSession?.subagents ?? []),
  );
  const activeShells = $derived(
    runningSessions.find((s) => s.id === activeSession?.id)
      ?.background_shells ?? [],
  );
  const loadedSkillList = $derived(
    loadedSkills([
      ...(activeSession?.messages ?? []),
      ...(streamingMessages[activeSession?.id ?? ""] ?? []),
    ]),
  );
  // Split so only the streaming buffer is re-parsed per chunk: the settled
  // history is re-scanned only when the message list itself changes
  // (DESIGN "streaming costs O(delta)").
  const settledAttachmentPaths = $derived(
    sessionAttachments(activeSession?.messages ?? []),
  );
  const streamingAttachmentPaths = $derived(
    sessionAttachments(streamingMessages[activeSession?.id ?? ""] ?? []),
  );
  const sessionAttachmentPaths = $derived([
    ...new Set([...settledAttachmentPaths, ...streamingAttachmentPaths]),
  ]);
  // 绑定在当前会话上、还没结案的账本任务。
  let sessionTasks = $state<api.TaskSummary[]>([]);
  // 一轮任务会连写几条日志（评论、轮次）：合并成一次拉取，别每条都拉一遍。
  let tasksRefreshTimer: ReturnType<typeof setTimeout> | null = null;

  async function loadSessionTasks(sessionId: string) {
    try {
      const rows = await api.listTasks({
        session_id: sessionId,
        active_only: true,
        limit: 20,
      });
      // 回包时人可能已经切到别的会话：只认当前这个。
      if (activeSession?.id !== sessionId) return;
      sessionTasks = rows;
    } catch {
      if (activeSession?.id === sessionId) sessionTasks = [];
    }
  }

  $effect(() => {
    const sessionId = activeSession?.id;
    // 账本变更也走这条：评论、派发、收口都会让本会话的任务清单变。
    const revision = taskRevision.value;
    void revision;
    if (tasksRefreshTimer) {
      clearTimeout(tasksRefreshTimer);
      tasksRefreshTimer = null;
    }
    if (!sessionId) {
      sessionTasks = [];
      return;
    }
    tasksRefreshTimer = setTimeout(() => {
      tasksRefreshTimer = null;
      void loadSessionTasks(sessionId);
    }, 120);
    return () => {
      if (tasksRefreshTimer) {
        clearTimeout(tasksRefreshTimer);
        tasksRefreshTimer = null;
      }
    };
  });

  const totalCount = $derived(todoItems.length);
  const completedCount = $derived(
    todoItems.filter((item) => item.status === "completed").length,
  );
  const progressPct = $derived(
    totalCount > 0 ? Math.round((completedCount / totalCount) * 100) : 0,
  );

  // One bubble per concern, each visible only while it has something to say.
  const showTasks = $derived(sessionTasks.length > 0);
  const showTodos = $derived(totalCount > 0 && completedCount < totalCount);
  const showAgents = $derived(activeSubagents.length > 0);
  const showShells = $derived(activeShells.length > 0);
  const showSkills = $derived(loadedSkillList.length > 0);
  const showAttachments = $derived(sessionAttachmentPaths.length > 0);
  const showAny = $derived(
    showTasks ||
      showTodos ||
      showAgents ||
      showShells ||
      showSkills ||
      showAttachments,
  );

  type BubbleKind =
    | "tasks"
    | "todos"
    | "agents"
    | "shells"
    | "skills"
    | "attachments";
  let expanded = $state<BubbleKind | null>(null);

  // Progress ring geometry (r=6 in a 16×16 viewBox).
  const RING_C = 2 * Math.PI * 6;

  // Close a panel whose bubble lost its reason to exist (e.g. the last todo
  // completed while its list was open).
  $effect(() => {
    if (expanded === "tasks" && !showTasks) expanded = null;
    if (expanded === "todos" && !showTodos) expanded = null;
    if (expanded === "agents" && !showAgents) expanded = null;
    if (expanded === "shells" && !showShells) expanded = null;
    if (expanded === "skills" && !showSkills) expanded = null;
    if (expanded === "attachments" && !showAttachments) expanded = null;
  });

  /** 跳到任务面板并打开这条任务。 */
  function openTask(taskId: number) {
    if (!requestActivePanel("tasks")) return;
    requestTaskFocus(taskId);
    expanded = null;
  }

  function toggle(kind: BubbleKind) {
    expanded = expanded === kind ? null : kind;
  }

  // ── Panel chrome ───────────────────────────────────────────────────────
  let activeSessionId = $state<string | null>(null);
  let containerRef = $state<HTMLDivElement | null>(null);

  function closePanel(restoreFocus = false) {
    if (!expanded) return;
    const kind = expanded;
    expanded = null;
    if (restoreFocus) {
      containerRef
        ?.querySelector<HTMLButtonElement>(`button[data-bubble='${kind}']`)
        ?.focus();
    }
  }

  onMount(() => {
    function handlePointerDown(event: PointerEvent) {
      if (!expanded || !(event.target instanceof Node)) return;
      if (containerRef?.contains(event.target)) return;
      closePanel(false);
    }

    function handleKeyDown(event: KeyboardEvent) {
      if (expanded && event.key === "Escape") {
        event.preventDefault();
        closePanel(true);
      }
    }

    document.addEventListener("pointerdown", handlePointerDown);
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("pointerdown", handlePointerDown);
      document.removeEventListener("keydown", handleKeyDown);
    };
  });

  $effect(() => {
    const sessionId = activeSession?.id ?? null;
    if (sessionId === activeSessionId) return;
    activeSessionId = sessionId;
    expanded = null;
  });

  // ── Background shell log-path copy ──────────────────────────────────────
  let copiedShellPath = $state<string | null>(null);
  let copyResetTimer: ReturnType<typeof setTimeout> | undefined;

  onDestroy(() => {
    if (copyResetTimer) clearTimeout(copyResetTimer);
  });

  async function copyShellLogPath(outputPath: string) {
    try {
      await navigator.clipboard.writeText(outputPath);
      copiedShellPath = outputPath;
      if (copyResetTimer) clearTimeout(copyResetTimer);
      copyResetTimer = setTimeout(() => (copiedShellPath = null), 1500);
    } catch (error) {
      showNotification(
        `Failed to copy shell log path: ${api.errorMessage(error)}`,
        "error",
      );
    }
  }

  const bubbleClass =
    "group flex items-center rounded-l-full border border-r-0 border-border bg-background/95 py-1.5 pl-2.5 pr-2 shadow-md backdrop-blur transition-colors hover:bg-secondary/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring";
  const panelClass =
    "absolute right-full top-0 z-30 mr-2 w-80 max-w-[calc(100vw-4rem)] origin-top-right";
</script>

{#snippet progressSpinner()}
  <span
    class="relative flex size-5 shrink-0 items-center justify-center rounded-full bg-primary/10 ring-1 ring-primary/20"
    role="status"
    aria-label="In progress"
  >
    <Loader2 class="size-3.5 animate-spin text-primary" strokeWidth={2.5} />
  </span>
{/snippet}

{#if showAny}
  <!-- Right-edge activity bubbles: todos / agents / shells / skills,
       docked to the
       chat's right gutter so the message column keeps its full width.
       Top-anchored — the vertical center belongs to the query navigator. -->
  <div
    bind:this={containerRef}
    class="absolute right-2 top-3 z-20 flex flex-col items-end gap-2"
  >
    {#if showTasks}
      <div class="relative" transition:fly={{ x: 14, duration: 140 }}>
        <button
          type="button"
          class="{bubbleClass} gap-1"
          data-bubble="tasks"
          onclick={() => toggle("tasks")}
          aria-expanded={expanded === "tasks"}
          aria-label="Tasks on this session"
          title="{sessionTasks.length} task{sessionTasks.length > 1
            ? 's'
            : ''} on this session"
        >
          <ListChecks
            class="size-3.5 shrink-0 text-primary"
            aria-hidden="true"
          />
          <span class="text-[10px] tabular-nums text-muted-foreground">
            {sessionTasks.length}
          </span>
        </button>
        {#if expanded === "tasks"}
          <div
            class={panelClass}
            transition:scale={{ start: 0.9, duration: 130 }}
          >
            <PopoverPanel title="Tasks on this session">
              {#snippet headerActions()}
                <span class="text-[10px] tabular-nums text-muted-foreground">
                  {sessionTasks.length}
                </span>
              {/snippet}
              <div class="py-1">
                {#each sessionTasks as summary (summary.task.id)}
                  <button
                    type="button"
                    class="popover-list-item flex w-full items-start gap-2 px-3 py-2 text-left"
                    onclick={() => openTask(summary.task.id)}
                    title="Open in the Tasks panel"
                  >
                    <span class="min-w-0 flex-1">
                      <span class="block truncate text-sm"
                        >{summary.task.title}</span
                      >
                      <span
                        class="block truncate text-[10px] text-muted-foreground"
                      >
                        #{summary.task.id} · {summary.running
                          ? "running"
                          : relative(
                              summary.last?.created_at ??
                                summary.task.updated_at,
                              clock.now,
                            )}
                      </span>
                    </span>
                    <span
                      class="mt-0.5 shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium uppercase tracking-wide {statusPill(
                        summary.task,
                      )}">{summary.task.status}</span
                    >
                  </button>
                {/each}
              </div>
            </PopoverPanel>
          </div>
        {/if}
      </div>
    {/if}

    {#if showTodos}
      <div class="relative" transition:fly={{ x: 14, duration: 140 }}>
        <button
          type="button"
          class="{bubbleClass} gap-1.5"
          data-bubble="todos"
          onclick={() => toggle("todos")}
          aria-expanded={expanded === "todos"}
          aria-label="Task progress details"
          title="{completedCount} of {totalCount} tasks done"
        >
          <svg viewBox="0 0 16 16" class="size-4 shrink-0" aria-hidden="true">
            <circle
              cx="8"
              cy="8"
              r="6"
              fill="none"
              stroke-width="2.5"
              class="stroke-secondary"
            />
            <circle
              cx="8"
              cy="8"
              r="6"
              fill="none"
              stroke-width="2.5"
              stroke-linecap="round"
              stroke-dasharray={RING_C}
              stroke-dashoffset={RING_C * (1 - progressPct / 100)}
              transform="rotate(-90 8 8)"
              class="stroke-primary transition-[stroke-dashoffset] duration-300"
            />
          </svg>
          <span class="text-[11px] tabular-nums text-muted-foreground">
            {completedCount}/{totalCount}
          </span>
        </button>
        {#if expanded === "todos"}
          <div
            class={panelClass}
            transition:scale={{ start: 0.9, duration: 130 }}
          >
            <PopoverPanel title="Tasks">
              {#snippet headerActions()}
                <span
                  class="inline-flex items-center gap-1 text-[10px] tabular-nums text-muted-foreground"
                >
                  <ListChecks class="size-3" />
                  {completedCount}/{totalCount}
                </span>
              {/snippet}
              <div class="space-y-0.5 px-2 py-1.5">
                {#each todoItems as item (item.id)}
                  <div class="flex items-start gap-2.5 rounded-md px-1 py-1.5">
                    {#if item.status === "completed"}
                      <CheckCircle2
                        class="mt-0.5 size-4 shrink-0 text-success"
                      />
                    {:else if item.status === "in_progress"}
                      <span class="mt-0.5">
                        {@render progressSpinner()}
                      </span>
                    {:else}
                      <Circle
                        class="mt-0.5 size-4 shrink-0 text-muted-foreground"
                      />
                    {/if}
                    <span
                      class="text-sm leading-relaxed {item.status ===
                      'completed'
                        ? 'text-muted-foreground line-through'
                        : item.status === 'in_progress'
                          ? 'font-medium text-foreground'
                          : 'text-muted-foreground'}">{item.content}</span
                    >
                  </div>
                {/each}
              </div>
            </PopoverPanel>
          </div>
        {/if}
      </div>
    {/if}

    {#if showAgents}
      <div class="relative" transition:fly={{ x: 14, duration: 140 }}>
        <button
          type="button"
          class="{bubbleClass} gap-1"
          data-bubble="agents"
          onclick={() => toggle("agents")}
          aria-expanded={expanded === "agents"}
          aria-label="Running agents details"
          title={runningSubagentsSummary(activeSubagents)}
        >
          <Bot class="size-3.5 shrink-0 text-info" aria-hidden="true" />
          <span class="text-[10px] tabular-nums text-muted-foreground">
            {activeSubagents.length}
          </span>
        </button>
        {#if expanded === "agents"}
          <div
            class={panelClass}
            transition:scale={{ start: 0.9, duration: 130 }}
          >
            <PopoverPanel title="Running agents">
              {#snippet headerActions()}
                <span class="text-[10px] tabular-nums text-muted-foreground">
                  {activeSubagents.length}
                </span>
              {/snippet}
              <RunningSubagents subagents={activeSubagents} />
            </PopoverPanel>
          </div>
        {/if}
      </div>
    {/if}

    {#if showShells}
      <div class="relative" transition:fly={{ x: 14, duration: 140 }}>
        <button
          type="button"
          class="{bubbleClass} gap-1"
          data-bubble="shells"
          onclick={() => toggle("shells")}
          aria-expanded={expanded === "shells"}
          aria-label="Background shells details"
          title="{activeShells.length} background {activeShells.length > 1
            ? 'shells'
            : 'shell'} running"
        >
          <Terminal class="size-3.5 shrink-0 text-info" aria-hidden="true" />
          <span class="text-[10px] tabular-nums text-muted-foreground">
            {activeShells.length}
          </span>
        </button>
        {#if expanded === "shells"}
          <div
            class={panelClass}
            transition:scale={{ start: 0.9, duration: 130 }}
          >
            <PopoverPanel title="Background shells">
              {#snippet headerActions()}
                <span class="text-[10px] tabular-nums text-muted-foreground">
                  {activeShells.length}
                </span>
              {/snippet}
              <div class="py-1">
                {#each activeShells as shell (shell.task_id)}
                  <div
                    class="popover-list-item flex w-full items-start gap-2 px-3 py-2"
                  >
                    <Terminal class="mt-0.5 h-3.5 w-3.5 shrink-0 text-info" />
                    <span class="min-w-0 flex-1">
                      <span
                        class="block truncate font-mono text-xs font-medium"
                        title={shell.command}
                      >
                        {shell.command}
                      </span>
                      <span
                        class="block truncate text-[10px] text-muted-foreground"
                      >
                        PID {shell.pid} · {elapsedLabel(
                          shell.started_at,
                          clock.now,
                        )}
                      </span>
                    </span>
                    <button
                      type="button"
                      class="inline-flex h-6 shrink-0 items-center gap-1 rounded px-1.5 text-[10px] text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground"
                      onclick={() => void copyShellLogPath(shell.output_path)}
                      title={`Copy log path: ${shell.output_path}`}
                      aria-label={`Copy log path for ${shell.task_id}`}
                    >
                      {#if copiedShellPath === shell.output_path}
                        <Check class="h-3 w-3 text-success" />
                        <span>Copied</span>
                      {:else}
                        <Copy class="h-3 w-3" />
                        <span>Log</span>
                      {/if}
                    </button>
                    <span
                      class="mt-2 h-1.5 w-1.5 shrink-0 animate-pulse rounded-full bg-info"
                      aria-hidden="true"
                    ></span>
                  </div>
                {/each}
              </div>
            </PopoverPanel>
          </div>
        {/if}
      </div>
    {/if}

    {#if showSkills}
      <div class="relative" transition:fly={{ x: 14, duration: 140 }}>
        <button
          type="button"
          class="{bubbleClass} gap-1"
          data-bubble="skills"
          onclick={() => toggle("skills")}
          aria-expanded={expanded === "skills"}
          aria-label="Loaded skills details"
          title="{loadedSkillList.length} skill{loadedSkillList.length > 1
            ? 's'
            : ''} read this session (may have left the context since)"
        >
          <BookOpen class="size-3.5 shrink-0 text-info" aria-hidden="true" />
          <span class="text-[10px] tabular-nums text-muted-foreground">
            {loadedSkillList.length}
          </span>
        </button>
        {#if expanded === "skills"}
          <div
            class={panelClass}
            transition:scale={{ start: 0.9, duration: 130 }}
          >
            <PopoverPanel title="Skills loaded">
              {#snippet headerActions()}
                <span class="text-[10px] tabular-nums text-muted-foreground">
                  {loadedSkillList.length}
                </span>
              {/snippet}
              <div class="py-1">
                {#each loadedSkillList as skill (skill.name)}
                  <div
                    class="flex items-start gap-2 px-3 py-2"
                    title={skill.path}
                  >
                    <BookOpen class="mt-0.5 h-3.5 w-3.5 shrink-0 text-info" />
                    <span class="min-w-0 flex-1">
                      <span
                        class="block truncate font-mono text-xs font-medium"
                      >
                        {skill.name}
                      </span>
                      <span
                        class="block truncate text-[10px] text-muted-foreground"
                      >
                        {skill.path}
                      </span>
                    </span>
                  </div>
                {/each}
              </div>
            </PopoverPanel>
          </div>
        {/if}
      </div>
    {/if}

    {#if showAttachments}
      <div class="relative" transition:fly={{ x: 14, duration: 140 }}>
        <button
          type="button"
          class="{bubbleClass} gap-1"
          data-bubble="attachments"
          onclick={() => toggle("attachments")}
          aria-expanded={expanded === "attachments"}
          aria-label="Delivered attachments details"
          title="{sessionAttachmentPaths.length} attachment{sessionAttachmentPaths.length >
          1
            ? 's'
            : ''} delivered this session (may have left the context since)"
        >
          <Paperclip class="size-3.5 shrink-0 text-info" aria-hidden="true" />
          <span class="text-[10px] tabular-nums text-muted-foreground">
            {sessionAttachmentPaths.length}
          </span>
        </button>
        {#if expanded === "attachments"}
          <div
            class={panelClass}
            transition:scale={{ start: 0.9, duration: 130 }}
          >
            <PopoverPanel title="Attachments delivered">
              {#snippet headerActions()}
                <span class="text-[10px] tabular-nums text-muted-foreground">
                  {sessionAttachmentPaths.length}
                </span>
              {/snippet}
              <div class="px-3 pb-2.5 pt-1">
                <AttachmentChips
                  paths={sessionAttachmentPaths}
                  session_id={activeSession?.id ?? ""}
                />
              </div>
            </PopoverPanel>
          </div>
        {/if}
      </div>
    {/if}
  </div>
{/if}
