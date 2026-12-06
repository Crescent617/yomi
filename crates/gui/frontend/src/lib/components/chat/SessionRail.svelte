<script lang="ts">
  import { BookOpen, Bot, CheckCircle2, Circle, Loader2 } from "lucide-svelte";
  import {
    getActiveSession,
    requestActivePanel,
    requestTaskFocus,
    runningSessions,
  } from "../../state.svelte";
  import { activateSession } from "../../session";
  import { clock } from "../../clock.svelte";
  import { elapsedLabel } from "../layout/status-activity";
  import AttachmentChips from "./AttachmentChips.svelte";
  import ShellLine from "./ShellLine.svelte";
  import TaskLine from "../tasks/TaskLine.svelte";
  import { jumpToQuery, queryNav } from "./query-nav.svelte";
  import { MIN_QUERY_MARKERS, type UserQueryMarker } from "./query-navigator";
  import { runningSubagents, subagentDescription } from "./running-subagents";
  import { sessionPins } from "./session-pins.svelte";
  import { previewSkill } from "./skill-preview";
  import { sessionTasks } from "./session-tasks.svelte";

  /**
   * 会话右侧的常驻栏：把这一轮会话上挂着的东西摊开——用户问过什么、任务、
   * 待办、正在跑的子代理与后台命令、加载过的技能与交付过的文件。
   *
   * 只在 `railVisible()` 为真时挂载（宽度规则见 `session-rail.svelte.ts`）；
   * 气泡整排在侧栏展开时不挂载，两边的名单共用 `session-tasks`、`session-pins`
   * 与 `query-nav` 这三份状态，各自只负责画。
   *
   * 每行能点的地方都指向它本来该去的地方：子代理进它自己的会话，查询跳到那条
   * 消息，任务打开任务面板，技能打开 SKILL.md，附件按类型预览或外部打开。
   */
  const activeSession = $derived(getActiveSession());
  const sessionId = $derived(activeSession?.id ?? "");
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
  const queries = $derived(queryNav.queries);
  const skills = $derived(sessionPins.skills);
  const attachments = $derived(sessionPins.attachments);

  /** 侧栏只列前几条：超出给「Show more」或完整面板，别把常驻栏撑成流水账。 */
  const TASK_LIMIT = 5;
  const TODO_LIMIT = 6;
  const QUERY_LIMIT = 5;
  const SKILL_LIMIT = 4;

  let allTodos = $state(false);
  let allQueries = $state(false);
  let allSkills = $state(false);

  const shownTasks = $derived(tasks.slice(0, TASK_LIMIT));
  const shownTodos = $derived(
    todos.slice(0, allTodos ? todos.length : TODO_LIMIT),
  );
  const shownQueries = $derived(
    queries.slice(0, allQueries ? queries.length : QUERY_LIMIT),
  );
  const activeQuery = $derived(
    queries.find((query) => query.id === queryNav.activeId) ?? null,
  );
  /** 当前这条被条数上限挡在外面时单独补一行：别让「读到哪了」断掉。 */
  const hiddenActiveQuery = $derived(
    activeQuery && !shownQueries.some((query) => query.id === activeQuery.id)
      ? activeQuery
      : null,
  );
  const shownSkills = $derived(
    skills.slice(0, allSkills ? skills.length : SKILL_LIMIT),
  );

  const empty = $derived(
    tasks.length === 0 &&
      todos.length === 0 &&
      subagents.length === 0 &&
      shells.length === 0 &&
      queries.length < MIN_QUERY_MARKERS &&
      skills.length === 0 &&
      attachments.length === 0,
  );

  function openTask(id: number) {
    if (!requestActivePanel("tasks")) return;
    requestTaskFocus(id);
  }
</script>

{#snippet sectionHeader(label: string, count: string)}
  <header class="flex items-baseline justify-between px-1.5 pb-1">
    <span class="micro-label">{label}</span>
    <span class="text-[10px] tabular-nums text-muted-foreground">{count}</span>
  </header>
{/snippet}

{#snippet queryRow(query: UserQueryMarker)}
  {@const active = query.id === queryNav.activeId}
  <button
    type="button"
    class="flex w-full items-start gap-1.5 rounded-md px-1.5 py-1 text-left text-[11px] leading-relaxed transition-colors hover:bg-secondary/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
    onclick={() => jumpToQuery(query.id)}
    aria-current={active ? "location" : undefined}
    title={query.label}
  >
    <span
      class="mt-1.5 h-1 shrink-0 rounded-full {active
        ? 'w-2 bg-primary'
        : 'w-1 bg-muted-foreground/40'}"
      aria-hidden="true"
    ></span>
    <span
      class="line-clamp-2 min-w-0 text-foreground/85 {active
        ? 'text-foreground'
        : ''}">{query.label}</span
    >
  </button>
{/snippet}

{#snippet moreButton(label: string, onclick: () => void)}
  <button
    type="button"
    class="mx-1.5 rounded px-1.5 py-0.5 text-left text-[10px] text-muted-foreground transition-colors hover:bg-secondary/60 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
    {onclick}>{label}</button
  >
{/snippet}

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
        Nothing on this session yet. Queries, tasks, todos, running work and
        what the model loaded or delivered show up here.
      </p>
    {:else}
      <div class="flex flex-col gap-3 px-1.5 py-2">
        {#if queries.length >= MIN_QUERY_MARKERS}
          <section aria-label="Queries">
            {@render sectionHeader("Queries", `${queries.length}`)}
            <div class="flex flex-col">
              {#each shownQueries as query (query.id)}
                {@render queryRow(query)}
              {/each}
              {#if hiddenActiveQuery}
                <span
                  class="px-1.5 text-[10px] leading-tight text-muted-foreground"
                  aria-hidden="true">…</span
                >
                {@render queryRow(hiddenActiveQuery)}
              {/if}
              {#if queries.length > QUERY_LIMIT}
                {@render moreButton(
                  allQueries
                    ? "Show less"
                    : `Show ${queries.length - QUERY_LIMIT} more`,
                  () => (allQueries = !allQueries),
                )}
              {/if}
            </div>
          </section>
        {/if}

        {#if tasks.length > 0}
          <section class="border-t border-border/60 pt-2.5" aria-label="Tasks">
            {@render sectionHeader("Tasks", `${tasks.length}`)}
            <div class="flex flex-col">
              {#each shownTasks as summary (summary.task.id)}
                <TaskLine {summary} onselect={openTask} />
              {/each}
              {#if tasks.length > TASK_LIMIT}
                {@render moreButton(`All ${tasks.length} tasks →`, () =>
                  requestActivePanel("tasks"),
                )}
              {/if}
            </div>
          </section>
        {/if}

        {#if todos.length > 0}
          <section class="border-t border-border/60 pt-2.5" aria-label="Todo">
            {@render sectionHeader("Todo", `${doneCount}/${todos.length}`)}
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
                {@const doing = item.status === "in_progress"}
                <div class="flex items-start gap-1.5 px-1.5 py-0.5 text-[11px]">
                  {#if done}
                    <CheckCircle2 class="mt-0.5 size-3 shrink-0 text-success" />
                    <span class="text-muted-foreground line-through"
                      >{item.content}</span
                    >
                  {:else if doing}
                    <Loader2
                      class="mt-0.5 size-3 shrink-0 animate-spin text-primary"
                    />
                    <span class="min-w-0 flex-1 font-medium"
                      >{item.content}</span
                    >
                  {:else}
                    <Circle
                      class="mt-0.5 size-3 shrink-0 text-muted-foreground/70"
                    />
                    <span class="min-w-0 flex-1 text-muted-foreground"
                      >{item.content}</span
                    >
                  {/if}
                </div>
              {/each}
              {#if todos.length > TODO_LIMIT}
                {@render moreButton(
                  allTodos
                    ? "Show less"
                    : `Show ${todos.length - TODO_LIMIT} more`,
                  () => (allTodos = !allTodos),
                )}
              {/if}
            </div>
          </section>
        {/if}

        {#if subagents.length > 0 || shells.length > 0}
          <section
            class="border-t border-border/60 pt-2.5"
            aria-label="Running"
          >
            {@render sectionHeader(
              "Running",
              `${subagents.length + shells.length}`,
            )}
            <div class="flex flex-col gap-0.5">
              {#each subagents as sub (sub.id)}
                <button
                  type="button"
                  class="flex w-full items-center gap-1.5 rounded-md px-1.5 py-1 text-left text-[11px] transition-colors hover:bg-secondary/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  onclick={() => void activateSession(sub.id)}
                  title="Open this subagent's session"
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

        {#if skills.length > 0}
          <section class="border-t border-border/60 pt-2.5" aria-label="Skills">
            {@render sectionHeader("Skills", `${skills.length}`)}
            <div class="flex flex-col">
              {#each shownSkills as skill (skill.name)}
                <button
                  type="button"
                  class="flex w-full items-center gap-1.5 rounded-md px-1.5 py-1 text-left text-[11px] transition-colors hover:bg-secondary/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  onclick={() => previewSkill(skill)}
                  title={skill.path}
                >
                  <BookOpen class="size-3 shrink-0 text-info" />
                  <span class="min-w-0 flex-1 truncate font-mono"
                    >{skill.name}</span
                  >
                </button>
              {/each}
              {#if skills.length > SKILL_LIMIT}
                {@render moreButton(
                  allSkills
                    ? "Show less"
                    : `Show ${skills.length - SKILL_LIMIT} more`,
                  () => (allSkills = !allSkills),
                )}
              {/if}
            </div>
          </section>
        {/if}

        {#if attachments.length > 0}
          <section
            class="border-t border-border/60 pt-2.5"
            aria-label="Delivered"
          >
            {@render sectionHeader("Delivered", `${attachments.length}`)}
            <div class="px-1.5 pb-1">
              <AttachmentChips
                paths={attachments}
                session_id={sessionId}
                compact
              />
            </div>
          </section>
        {/if}
      </div>
    {/if}
  </div>
</aside>
