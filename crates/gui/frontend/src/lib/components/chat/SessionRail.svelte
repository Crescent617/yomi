<script lang="ts">
  import { Bot, CheckCircle2, Circle } from "lucide-svelte";
  import {
    getActiveSession,
    requestActivePanel,
    requestTaskFocus,
    runningSessions,
  } from "../../state.svelte";
  import { clock } from "../../clock.svelte";
  import { elapsedLabel } from "../layout/status-activity";
  import ShellLine from "./ShellLine.svelte";
  import TaskLine from "../tasks/TaskLine.svelte";
  import { runningSubagents, subagentDescription } from "./running-subagents";
  import { sessionTasks } from "./session-tasks.svelte";

  /**
   * 会话右侧的常驻栏：把这一轮会话上挂着的事摊开——任务、待办、正在跑的
   * 子代理与后台命令。数据来自 `session-tasks` 与状态层，自己不拉取。
   *
   * 只在 `railVisible()` 为真时挂载（宽度规则见 `session-rail.svelte.ts`）；
   * 收起时不占任何宽度，标题旁的小气泡回来。
   */
  const activeSession = $derived(getActiveSession());
  const todos = $derived(activeSession?.todos ?? []);
  const doneCount = $derived(
    todos.filter((item) => item.status === "completed").length,
  );
  const subagents = $derived(runningSubagents(activeSession?.subagents ?? []));
  const shells = $derived(
    runningSessions.find((s) => s.id === activeSession?.id)
      ?.background_shells ?? [],
  );
  const tasks = $derived(sessionTasks.list);
  /** 侧栏只列前几条：绑了十几件事时，剩下的交给 Tasks 面板。 */
  const TASK_LIMIT = 5;
  const TODO_LIMIT = 6;
  /** 待办没有独立面板，所以「还有几条」得在这儿展开。 */
  let allTodos = $state(false);
  const shownTasks = $derived(tasks.slice(0, TASK_LIMIT));
  const shownTodos = $derived(
    todos.slice(0, allTodos ? todos.length : TODO_LIMIT),
  );

  const empty = $derived(
    tasks.length === 0 &&
      todos.length === 0 &&
      subagents.length === 0 &&
      shells.length === 0,
  );

  function openTask(id: number) {
    if (!requestActivePanel("tasks")) return;
    requestTaskFocus(id);
  }
</script>

<aside
  class="flex w-[272px] shrink-0 flex-col border-l border-border bg-card/30"
  aria-label="This session"
>
  <header class="flex h-9 shrink-0 items-center border-b border-border/70 px-3">
    <span class="micro-label text-muted-foreground">This session</span>
  </header>

  <div class="min-h-0 flex-1 overflow-y-auto">
    {#if empty}
      <p class="px-3 py-3 text-[11px] leading-relaxed text-muted-foreground">
        Nothing on this session yet. Tasks, todos and running work show up here.
      </p>
    {:else}
      <div class="flex flex-col gap-3 px-1.5 py-2">
        {#if tasks.length > 0}
          <section>
            <header class="flex items-baseline justify-between px-1.5 pb-1">
              <span class="micro-label">Tasks</span>
              <span class="text-[10px] tabular-nums text-muted-foreground"
                >{tasks.length}</span
              >
            </header>
            <div class="flex flex-col">
              {#each shownTasks as summary (summary.task.id)}
                <TaskLine {summary} onselect={openTask} />
              {/each}
              {#if tasks.length > TASK_LIMIT}
                <button
                  type="button"
                  class="mx-1.5 mt-0.5 rounded-md px-1.5 py-1 text-left text-[11px] text-muted-foreground transition-colors hover:bg-secondary/60 hover:text-foreground"
                  onclick={() => requestActivePanel("tasks")}
                  >All {tasks.length} tasks →</button
                >
              {/if}
            </div>
          </section>
        {/if}

        {#if todos.length > 0}
          <section class="border-t border-border/60 pt-2.5">
            <header class="flex items-baseline justify-between px-1.5 pb-1.5">
              <span class="micro-label">Todo</span>
              <span class="text-[10px] tabular-nums text-muted-foreground"
                >{doneCount}/{todos.length}</span
              >
            </header>
            <div
              class="mx-1.5 mb-2 h-[3px] overflow-hidden rounded-full bg-subtle"
            >
              <div
                class="h-full rounded-full bg-primary/70 transition-[width] duration-300"
                style="width: {Math.round((doneCount / todos.length) * 100)}%"
              ></div>
            </div>
            <div class="flex flex-col gap-0.5">
              {#each shownTodos as item (item.id)}
                {@const done = item.status === "completed"}
                <div class="flex items-start gap-1.5 px-1.5 py-0.5 text-[11px]">
                  {#if done}
                    <CheckCircle2 class="mt-0.5 size-3 shrink-0 text-success" />
                    <span class="text-muted-foreground line-through"
                      >{item.content}</span
                    >
                  {:else}
                    <Circle
                      class="mt-0.5 size-3 shrink-0 text-muted-foreground/70"
                    />
                    <span class="min-w-0 flex-1">{item.content}</span>
                  {/if}
                </div>
              {/each}
              {#if todos.length > TODO_LIMIT}
                <button
                  type="button"
                  class="mx-1.5 rounded px-1.5 text-left text-[10px] text-muted-foreground transition-colors hover:bg-secondary/60 hover:text-foreground"
                  onclick={() => (allTodos = !allTodos)}
                  >{allTodos
                    ? "Show less"
                    : `Show ${todos.length - TODO_LIMIT} more`}</button
                >
              {/if}
            </div>
          </section>
        {/if}

        {#if subagents.length > 0 || shells.length > 0}
          <section class="border-t border-border/60 pt-2.5">
            <header class="flex items-baseline justify-between px-1.5 pb-1">
              <span class="micro-label">Running</span>
            </header>
            <div class="flex flex-col gap-0.5">
              {#each subagents as sub (sub.id)}
                <button
                  type="button"
                  class="flex w-full items-center gap-1.5 rounded-md px-1.5 py-1 text-left text-[11px] transition-colors hover:bg-secondary/60"
                  onclick={() => requestActivePanel("agents")}
                  title="Open the agent list"
                >
                  <Bot class="size-3 shrink-0 text-info" />
                  <span class="min-w-0 flex-1 truncate"
                    >{subagentDescription(sub)}</span
                  >
                  <span class="shrink-0 tabular-nums text-muted-foreground"
                    >{elapsedLabel(sub.created_at, clock.now)}</span
                  >
                </button>
              {/each}
              {#each shells as shell (shell.task_id)}
                <ShellLine {shell} dense />
              {/each}
            </div>
          </section>
        {/if}
      </div>
    {/if}
  </div>
</aside>
