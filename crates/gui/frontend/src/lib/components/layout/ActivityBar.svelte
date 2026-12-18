<script lang="ts">
  import {
    MessageSquare,
    BarChart3,
    Bug,
    Settings,
    Sun,
    Moon,
    Monitor,
    CalendarClock,
    ListChecks,
    Star,
    Bot,
    PanelLeftClose,
  } from "lucide-svelte";
  import {
    appState,
    requestActivePanel,
    taskRevision,
  } from "../../state.svelte";
  import { taskCounts } from "../../api";
  import {
    guiPreferences,
    scheduleGuiPreferencesSave,
    applyTheme,
  } from "../../settings.svelte";

  let {
    onClose,
    onNavigate,
  }: {
    /** Render a close button atop the rail (overlay drawer mode). */
    onClose?: () => void;
    /** Called after a tab was successfully activated. */
    onNavigate?: () => void;
  } = $props();

  const tabs = [
    { id: "chat", icon: MessageSquare, label: "Chat" },
    { id: "favorites", icon: Star, label: "Favorites" },
    { id: "automation", icon: CalendarClock, label: "Automation" },
    { id: "tasks", icon: ListChecks, label: "Tasks" },
    { id: "agents", icon: Bot, label: "Agents" },
    { id: "usage", icon: BarChart3, label: "Usage" },
    { id: "debug", icon: Bug, label: "Debug" },
    { id: "config", icon: Settings, label: "Config" },
  ] as const;

  let reviewCount = $state(0);
  let reviewRequest = 0;

  $effect(() => {
    void taskRevision.value;
    const request = ++reviewRequest;
    taskCounts()
      .then((c) => {
        if (request === reviewRequest) reviewCount = c.review;
      })
      .catch(() => {});
  });

  function tabTitle(tab: (typeof tabs)[number]): string {
    if (tab.id === "tasks" && reviewCount > 0) {
      return `Tasks (${reviewCount} to review)`;
    }
    return tab.label;
  }

  function toggleTheme() {
    const order = ["light", "dark", "system"] as const;
    const idx = order.indexOf(guiPreferences.appearance.theme);
    const nextTheme = order[(idx + 1) % 3];
    guiPreferences.appearance.theme = nextTheme;
    applyTheme(nextTheme);
    scheduleGuiPreferencesSave();
  }
</script>

<div
  class="shrink-0 w-12 border-r border-border bg-card flex flex-col items-center py-2 gap-1"
>
  {#if onClose}
    <button
      type="button"
      onclick={onClose}
      class="w-9 h-9 rounded-lg flex items-center justify-center transition-colors
             text-muted-foreground hover:text-foreground hover:bg-accent"
      title="Hide navigation"
      aria-label="Hide navigation"
    >
      <PanelLeftClose class="w-5 h-5" />
    </button>
    <div class="h-px w-6 bg-border" aria-hidden="true"></div>
  {/if}
  {#each tabs as tab (tab.id)}
    <button
      type="button"
      onclick={() => {
        if (requestActivePanel(tab.id)) onNavigate?.();
      }}
      class="relative w-9 h-9 rounded-lg flex items-center justify-center transition-colors
             {appState.activePanel === tab.id
        ? 'bg-primary/10 text-primary'
        : 'text-muted-foreground hover:text-foreground hover:bg-accent'}"
      title={tabTitle(tab)}
    >
      <tab.icon class="w-5 h-5" />
      {#if tab.id === "tasks" && reviewCount > 0}
        <span
          class="absolute -right-0.5 -top-0.5 flex h-4 min-w-4 items-center justify-center rounded-full bg-warning px-1 text-[10px] font-semibold text-warning-foreground"
          data-testid="tasks-review-badge"
          >{reviewCount > 99 ? "99+" : reviewCount}</span
        >
      {/if}
    </button>
  {/each}

  <div class="flex-1"></div>

  <!-- Theme toggle -->
  <button
    type="button"
    onclick={toggleTheme}
    class="w-9 h-9 rounded-lg flex items-center justify-center transition-colors
           text-muted-foreground hover:text-foreground hover:bg-accent"
    title="Toggle theme"
  >
    {#if guiPreferences.appearance.theme === "system"}
      <Monitor class="w-5 h-5" />
    {:else if guiPreferences.appearance.theme === "dark"}
      <Moon class="w-5 h-5" />
    {:else}
      <Sun class="w-5 h-5" />
    {/if}
  </button>
</div>
