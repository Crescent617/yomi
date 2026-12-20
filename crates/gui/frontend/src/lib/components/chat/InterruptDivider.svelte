<script lang="ts">
  import { parseInterruptedText } from "./interrupt-divider";

  // 视觉终点，而非又一条"用户消息"。
  let { text }: { text: string } = $props();

  const parsed = $derived(parseInterruptedText(text));
</script>

<div class="my-4">
  <div
    class="flex items-center gap-3"
    role="separator"
    aria-label="interrupted"
  >
    <div class="h-px flex-1 bg-subtle"></div>
    <span
      class="max-w-[70%] line-clamp-2 break-all text-[10px] uppercase leading-snug text-muted-foreground"
      title={parsed.label}>interrupted · {parsed.label}</span
    >
    <div class="h-px flex-1 bg-subtle"></div>
  </div>
  {#if parsed.details}
    <div
      class="mt-1 whitespace-pre-wrap break-all text-[11px] leading-snug text-muted-foreground"
    >
      {parsed.details}
    </div>
  {/if}
</div>
