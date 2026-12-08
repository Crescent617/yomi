<script lang="ts">
  import { fly } from "svelte/transition";
  import { X, Copy, Check } from "lucide-svelte";
  import { renderSVG } from "uqr";
  import { showNotification } from "../../state.svelte";
  import { hasOpenModal } from "../../modal-stack";
  import {
    connectState,
    closeConnectCard,
    submitConnectVerifyCode,
  } from "../../connect.svelte";

  /**
   * `/channel connect` 浮卡：展示二维码、链接与轮询状态，关闭即取消连接。
   * 非模态、锚定对话区右上，与 BtwCard 同一定位与关闭约定。
   */
  let card = $derived(connectState.card);
  let copied = $state(false);
  /** 手机端要求验证码时的输入（微信风控偶发） */
  let verifyCode = $state("");
  let submitting = $state(false);

  const isWeixin = $derived(card?.platform === "weixin");
  const platformName = $derived(isWeixin ? "WeChat" : "Feishu");

  async function submitCode(e: SubmitEvent) {
    e.preventDefault();
    if (!verifyCode.trim() || submitting) return;
    submitting = true;
    try {
      await submitConnectVerifyCode(verifyCode);
      verifyCode = "";
    } finally {
      submitting = false;
    }
  }

  // 二维码只在等待扫码时展示：授权后（pending_apply/success）链接已用完，
  // 过期后扫码无意义。uqr 输出的 SVG 自带白色底与纯黑模块，深色主题下
  // 也能正常识别。
  let qrDataUrl = $derived(
    card && card.status === "waiting"
      ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(renderSVG(card.url, { ecc: "M", border: 2 }))}`
      : null,
  );

  const statusText: Record<string, string> = {
    waiting: "Waiting for the QR code to be scanned…",
    need_verify_code: "🔐 Enter the 4-digit code shown in the app",
    success: "✅ Connected. daemon restarting to apply config…",
    restarting:
      "🔄 daemon restarting (connect likely succeeded) — reconnect to verify",
    expired: "❌ QR code expired — run /channel connect again",
    pending_apply: "⏳ Authorized; writing credentials failed (retrying)",
    failed: "❌ Connect failed",
  };

  // waiting/pending_apply 状态下 detail 是补充信息（轮询错误等），其余状态
  // 由各自文案表达，不重复展示。
  let detailText = $derived(
    card &&
      (card.status === "failed" ||
        card.status === "pending_apply" ||
        card.status === "waiting")
      ? card.detail
      : undefined,
  );

  async function copyUrl() {
    if (!card) return;
    try {
      await navigator.clipboard.writeText(card.url);
      copied = true;
      setTimeout(() => (copied = false), 1500);
    } catch {
      showNotification("复制失败，请手动选择链接复制", "warning");
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === "Escape" && card && !hasOpenModal()) closeConnectCard();
  }

  // 用 $effect 注册/清理监听：SSR 不执行 user effect，而 onDestroy 回调
  // 在 SSR 收尾时会被调用（首页也会渲染本卡片），直接碰 window 会炸。
  $effect(() => {
    window.addEventListener("keydown", handleKeydown);
    return () => window.removeEventListener("keydown", handleKeydown);
  });
</script>

{#if card}
  <div
    class="absolute right-4 top-4 z-40 flex w-[400px] max-w-[calc(100%-2rem)] flex-col overflow-hidden rounded-lg border border-border bg-popover shadow-lg"
    transition:fly={{ y: -8, duration: 150 }}
    aria-label="连接通道"
  >
    <div class="flex items-center gap-2 px-3 pt-2.5">
      <span class="micro-label shrink-0 text-primary">CONNECT</span>
      <span class="min-w-0 flex-1 truncate text-xs text-muted-foreground">
        Connect {platformName} Channel
      </span>
      <button
        type="button"
        class="shrink-0 rounded-md p-1 text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground"
        onmousedown={(e) => e.preventDefault()}
        onclick={closeConnectCard}
        aria-label="关闭"
      >
        <X size={14} />
      </button>
    </div>

    <div class="px-3 pb-3 pt-2 text-sm">
      <p class="mb-2 text-muted-foreground">
        {#if isWeixin}
          Scan with WeChat on your phone (official iLink bot; direct messages
          only):
        {:else}
          Scan the QR code with the Feishu app to connect (bot auto-created):
        {/if}
      </p>
      {#if qrDataUrl}
        <div class="mb-2 flex justify-center rounded-md bg-white p-2">
          <img
            src={qrDataUrl}
            alt="绑定二维码"
            class="h-44 w-44"
            draggable="false"
          />
        </div>
      {/if}
      <div
        class="mb-2 flex items-center gap-2 rounded-md border border-subtle bg-secondary/40 px-2 py-1.5"
      >
        <span
          class="min-w-0 flex-1 truncate font-mono text-xs"
          title={card.url}
        >
          {card.url}
        </span>
        <button
          type="button"
          class="shrink-0 rounded p-1 text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground"
          onclick={copyUrl}
          aria-label="复制链接"
        >
          {#if copied}<Check size={14} />{:else}<Copy size={14} />{/if}
        </button>
      </div>
      {#if card.status === "need_verify_code"}
        <form class="mb-2 flex items-center gap-2" onsubmit={submitCode}>
          <input
            class="w-24 rounded-md border border-subtle bg-background px-2 py-1 font-mono text-sm tracking-widest"
            bind:value={verifyCode}
            inputmode="numeric"
            maxlength="6"
            placeholder="0000"
            aria-label="手机上显示的四位验证码"
          />
          <button
            type="submit"
            class="rounded-md bg-primary px-2 py-1 text-xs text-primary-foreground disabled:opacity-50"
            disabled={submitting || !verifyCode.trim()}>Submit</button
          >
        </form>
      {/if}
      <p class="text-xs text-muted-foreground">
        {statusText[card.status] ?? card.status}
        {#if card.account}
          <span class="ml-1 font-mono">{card.account}</span>
        {/if}
        {#if detailText}
          <span class={card.status === "failed" ? "text-destructive" : ""}
            >{detailText}</span
          >
        {/if}
      </p>
    </div>
  </div>
{/if}
