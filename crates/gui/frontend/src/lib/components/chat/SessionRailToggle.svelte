<script lang="ts">
  import { Check, PanelRight } from "lucide-svelte";
  import {
    RAIL_FORCE_MIN_VIEWPORT,
    railMode,
    railVisible,
    setRailMode,
    viewportWide,
    type SessionRailMode,
  } from "../../session-rail.svelte";
  import PopoverPanel from "../ui/PopoverPanel.svelte";

  /**
   * 会话右侧栏的开关。
   *
   * 三态循环的按钮有两个毛病：点一下的去向不可预期，窄屏下连点两次界面都
   * 不动（`rail` 挤不下会退回气泡，`bubbles` 本来就是气泡）。所以按钮只管
   * 开合菜单，三态摆在菜单里写明，当前项打勾。
   */
  let open = $state(false);
  let buttonRef = $state<HTMLButtonElement>();
  let panelRef = $state<HTMLDivElement>();

  const shown = $derived(railVisible());
  const mode = $derived(railMode());
  const options = $derived<
    { mode: SessionRailMode; label: string; hint: string; enabled: boolean }[]
  >([
    {
      mode: "auto",
      label: "Auto",
      hint: `follows the window — now ${shown ? "rail" : "bubbles"}`,
      enabled: true,
    },
    {
      mode: "rail",
      label: "Always show",
      hint: viewportWide.forceable
        ? "keep the rail open"
        : `needs a window at least ${RAIL_FORCE_MIN_VIEWPORT}px wide`,
      enabled: viewportWide.forceable,
    },
    {
      mode: "bubbles",
      label: "Bubbles only",
      hint: "keep it to the small bubbles",
      enabled: true,
    },
  ]);

  function choose(next: SessionRailMode) {
    setRailMode(next);
    close();
  }

  function close(returnFocus = false) {
    open = false;
    if (returnFocus) buttonRef?.focus();
  }

  /** 菜单的键盘操作：Esc 收起、上下键在可选项之间走。 */
  function onKeydown(event: KeyboardEvent) {
    if (!open) return;
    if (event.key === "Escape") {
      event.stopPropagation();
      close(true);
      return;
    }
    const items = [
      ...(panelRef?.querySelectorAll<HTMLButtonElement>(
        '[role="menuitemradio"]:not([disabled])',
      ) ?? []),
    ];
    if (items.length === 0) return;
    const current = items.indexOf(document.activeElement as HTMLButtonElement);
    const target =
      event.key === "ArrowDown"
        ? (current + 1) % items.length
        : event.key === "ArrowUp"
          ? (current - 1 + items.length) % items.length
          : event.key === "Home"
            ? 0
            : event.key === "End"
              ? items.length - 1
              : -1;
    if (target < 0) return;
    event.preventDefault();
    items[target]?.focus();
  }

  // 点别处把菜单收起来（与「Session information」同一套做法）。
  $effect(() => {
    if (!open) return;
    function onDocClick(event: MouseEvent) {
      const target = event.target as Node;
      if (!buttonRef?.contains(target) && !panelRef?.contains(target)) {
        open = false;
      }
    }
    document.addEventListener("click", onDocClick);
    return () => document.removeEventListener("click", onDocClick);
  });

  // 打开后焦点落到当前那项：键盘用户不用先 Tab 一遍猜选中的是哪个。
  $effect(() => {
    if (!open) return;
    panelRef?.querySelector<HTMLElement>('[aria-checked="true"]')?.focus();
  });
</script>

<div class="relative flex h-full items-center">
  <button
    bind:this={buttonRef}
    type="button"
    onclick={() => (open = !open)}
    onkeydown={onKeydown}
    class="inline-flex h-7 w-7 items-center justify-center rounded-md transition-colors {open ||
    shown
      ? 'bg-secondary text-foreground'
      : 'text-muted-foreground hover:bg-secondary/80 hover:text-foreground'}"
    title="Session panel"
    aria-label="Session panel: {mode}"
    aria-haspopup="menu"
    aria-expanded={open}
  >
    <PanelRight size={15} />
  </button>

  {#if open}
    <PopoverPanel
      bind:ref={panelRef}
      title="Session panel"
      role="menu"
      onkeydown={onKeydown}
      class="absolute right-0 top-full z-50 mt-1.5 w-64"
      bodyClass="py-1"
    >
      {#each options as option (option.mode)}
        <button
          type="button"
          role="menuitemradio"
          aria-checked={mode === option.mode}
          disabled={!option.enabled}
          onclick={() => choose(option.mode)}
          class="flex w-full items-start gap-2 px-3 py-1.5 text-left transition-colors hover:bg-secondary/60 disabled:cursor-not-allowed disabled:opacity-45 disabled:hover:bg-transparent"
        >
          <span
            class="mt-0.5 flex size-3.5 shrink-0 items-center justify-center"
          >
            {#if mode === option.mode}
              <Check size={12} class="text-primary" />
            {/if}
          </span>
          <span class="min-w-0 flex-1">
            <span class="block text-xs font-medium">{option.label}</span>
            <span class="block text-[10px] leading-snug text-muted-foreground"
              >{option.hint}</span
            >
          </span>
        </button>
      {/each}
    </PopoverPanel>
  {/if}
</div>
