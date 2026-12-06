<script lang="ts">
  /**
   * 消息区右缘的查询滑轨：只画，不量。
   *
   * 标记、当前条、跳转都在 `query-nav.svelte.ts` 里；右侧栏的查询列表读同一份
   * 状态。这里只管「收起是一列刻度、展开是一张列表」这套外观与指针交互。
   */
  import { queryNav, jumpToQuery } from "./query-nav.svelte";
  import { MIN_QUERY_MARKERS } from "./query-navigator";

  let expanded = $state(false);
  let stripEl = $state<HTMLDivElement | null>(null);
  let listEl = $state<HTMLOListElement | null>(null);

  const queries = $derived(queryNav.queries);
  const activeId = $derived(queryNav.activeId);

  function scrollActiveIntoView(container: HTMLElement | null) {
    if (!container || !activeId) return;
    const item = container.querySelector<HTMLElement>(
      `[data-nav-id="${CSS.escape(activeId)}"]`,
    );
    if (!item) return;
    const containerRect = container.getBoundingClientRect();
    const itemRect = item.getBoundingClientRect();
    const delta =
      itemRect.top -
      containerRect.top -
      (container.clientHeight - itemRect.height) / 2;
    if (Math.abs(delta) < 1) return;
    container.scrollTo({ top: container.scrollTop + delta });
  }

  function closeWhenFocusLeaves(event: FocusEvent) {
    const next = event.relatedTarget;
    if (
      !(next instanceof Node) ||
      !(event.currentTarget as HTMLElement).contains(next)
    ) {
      expanded = false;
    }
  }

  $effect(() => {
    const id = activeId;
    const isExpanded = expanded;
    // Re-anchor when the query set itself shifts under a stable activeId.
    queries.map((query) => query.id).join("|");
    if (!id) return;
    scrollActiveIntoView(stripEl);
    if (isExpanded) scrollActiveIntoView(listEl);
  });
</script>

{#if queries.length >= MIN_QUERY_MARKERS}
  <nav
    class="group/query-nav absolute right-2 top-1/2 z-20 hidden -translate-y-1/2 md:block"
    class:pointer-events-none={expanded}
    aria-label="User query navigator"
    data-expanded={expanded}
    onmouseenter={() => (expanded = true)}
    onmouseleave={() => (expanded = false)}
    onfocusin={() => (expanded = true)}
    onfocusout={closeWhenFocusLeaves}
  >
    <div
      class="pointer-events-auto absolute right-0 top-1/2 flex w-80 max-h-[min(28rem,calc(100vh-6rem))] -translate-y-1/2 flex-col overflow-hidden rounded-xl border border-border/40 bg-background p-1.5 shadow-sm transition-transform duration-200 ease-out will-change-transform motion-reduce:transition-none {expanded
        ? 'translate-x-0'
        : 'translate-x-[calc(100%+0.5rem)]'}"
      class:pointer-events-auto={expanded}
      class:pointer-events-none={!expanded}
      aria-hidden={!expanded}
    >
      <ol
        bind:this={listEl}
        class="query-navigator-list min-h-0 space-y-0.5 overflow-y-auto"
      >
        {#each queries as query (query.id)}
          <li>
            <button
              type="button"
              data-nav-id={query.id}
              class="group/query relative flex w-full items-start overflow-hidden rounded-lg py-2 pl-5 pr-2.5 text-left text-xs leading-relaxed transition-[background-color,color] duration-200 ease-out hover:bg-secondary/70 focus-visible:bg-secondary/70 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring motion-reduce:transition-none {query.id ===
              activeId
                ? 'bg-secondary/45'
                : ''}"
              aria-current={query.id === activeId ? "location" : undefined}
              tabindex={expanded ? 0 : -1}
              onclick={() => jumpToQuery(query.id)}
            >
              <span
                class="absolute left-2 top-1/2 h-0.5 -translate-y-1/2 rounded-full transition-[width,background-color,opacity] duration-200 ease-out group-hover/query:w-2.5 group-hover/query:bg-primary group-hover/query:opacity-100 group-focus-visible/query:w-2.5 group-focus-visible/query:bg-primary group-focus-visible/query:opacity-100 motion-reduce:transition-none {query.id ===
                activeId
                  ? 'w-2 bg-primary opacity-100'
                  : 'w-1 bg-muted-foreground/40 opacity-60'}"
                aria-hidden="true"
              ></span>
              <span
                class="line-clamp-2 min-w-0 text-foreground/85 transition-colors duration-200 group-hover/query:text-foreground group-focus-visible/query:text-foreground motion-reduce:transition-none"
                >{query.label}</span
              >
            </button>
          </li>
        {/each}
      </ol>
    </div>

    <!-- Cap the compact strip at 30 ticks: 30*6px + 29*2px gaps + 8px padding = 246px. -->
    <div
      bind:this={stripEl}
      class="query-navigator-strip pointer-events-auto flex max-h-[min(15.375rem,calc(100vh-6rem))] min-h-9 min-w-6 cursor-default flex-col items-end gap-0.5 overflow-y-auto rounded-md px-1.5 py-1 transition-colors [justify-content:safe_center] hover:bg-secondary/70 motion-reduce:transition-none"
      aria-label={`Show all ${queries.length} user queries`}
    >
      {#each queries as query, index (query.id)}
        <button
          type="button"
          data-nav-id={query.id}
          class="flex h-1.5 min-w-3 shrink-0 items-center justify-end rounded-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          aria-label={`Jump to query: ${query.label}`}
          title={`Jump to query: ${query.label}`}
          tabindex={expanded ? -1 : 0}
          onclick={(event) => {
            event.stopPropagation();
            jumpToQuery(query.id);
          }}
        >
          <span
            class="rounded-full transition-[width,height,background-color] motion-reduce:transition-none {query.id ===
            activeId
              ? 'h-0.5 w-3 bg-primary'
              : (index + 1) % 10 === 0
                ? 'h-1 w-2 bg-muted-foreground/45'
                : 'h-0.5 w-2 bg-muted-foreground/45'}"
            aria-hidden="true"
          ></span>
        </button>
      {/each}
    </div>
  </nav>
{/if}

<style>
  .query-navigator-list,
  .query-navigator-strip {
    scrollbar-width: none;
  }

  .query-navigator-list::-webkit-scrollbar,
  .query-navigator-strip::-webkit-scrollbar {
    display: none;
  }
</style>
