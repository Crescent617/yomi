<script lang="ts">
  import { onMount, tick } from "svelte";
  import {
    AlertCircle,
    ChevronLeft,
    ChevronRight,
    FileCode,
    RefreshCw,
    RotateCcw,
    Save,
    Zap,
  } from "lucide-svelte";
  import type { EditorView } from "codemirror";
  import * as api from "../../api";
  import { createEditor } from "../../editor/cmSetup";
  import {
    errorLineField,
    jumpToLine,
    setErrorLine,
  } from "../../editor/error-line";
  import { appState, showNotification } from "../../state.svelte";
  import ConfirmDialog from "../ui/ConfirmDialog.svelte";

  type SaveDiagnostic = {
    message: string;
    line: number | null;
    column: number | null;
  };

  let content = $state("");
  let disk_content = $state("");
  let filePath = $state("");
  let loading = $state(true);
  let reloading = $state(false);
  let saving = $state(false);
  let saveError = $state<SaveDiagnostic | null>(null);
  let full_config = $state("");

  let restarting = $state(false);
  let restartConfirmOpen = $state(false);
  let applying = $state(false);
  let applyError = $state<string | null>(null);
  let effectiveCollapsed = $state(false);

  let container = $state<HTMLElement>();
  let editor: EditorView | undefined;

  const dirty = $derived(content !== disk_content);

  const restartMessage =
    "Restart the daemon?\n\nOnly needed for data_dir / log_dir / socket_auth_hash / [env] / skill folders / skill scan depth / max_checkpoints — everything else applies with Apply. All running sessions and tasks will be interrupted; chat history is preserved.";

  const daemonButtonTitle = $derived(
    dirty
      ? "Save config changes before restarting"
      : "Restart the daemon (only some fields need it)",
  );

  const saveStatus = $derived.by(() => {
    if (loading) return "Loading…";
    if (saving) return "Saving…";
    if (saveError) return "Save failed";
    if (dirty) return "Unsaved changes";
    if (appState.config_restart_required) {
      return "Saved · restart required";
    }
    if (appState.config_applied === true) return "Applied";
    if (appState.config_applied === null) return "Apply state unknown";
    return "Saved · not applied";
  });

  const saveStatusClass = $derived(
    saveError
      ? "text-error"
      : dirty || appState.config_restart_required
        ? "text-warning"
        : appState.config_applied === true
          ? "text-success"
          : "text-muted-foreground",
  );

  $effect(() => {
    appState.config_dirty = dirty;
  });

  function parseSaveDiagnostic(error: unknown): SaveDiagnostic {
    const message = api.errorMessage(error);
    const location = message.match(/line\s+(\d+)\s*,\s*column\s+(\d+)/i);
    return {
      message,
      line: location ? Number(location[1]) : null,
      column: location ? Number(location[2]) : null,
    };
  }

  function flagErrorLine(line: number | null) {
    editor?.dispatch({ effects: setErrorLine.of(line) });
  }

  function jumpToDiagnostic() {
    if (!editor) return;
    if (saveError?.line) {
      jumpToLine(editor, saveError.line, saveError.column ?? 1);
    } else {
      editor.focus();
    }
  }

  function handleBeforeUnload(event: BeforeUnloadEvent) {
    if (!dirty) return;
    event.preventDefault();
    event.returnValue = "";
  }

  async function doRestartDaemon() {
    restartConfirmOpen = false;
    if (restarting || dirty) return;
    restarting = true;
    try {
      await api.restartDaemon();
      appState.config_restart_required = false;
      appState.config_applied = true;
      showNotification("Configuration applied", "success");
      const toml = await api.getConfigToml().catch(() => null);
      if (toml) full_config = toml.full_config;
    } catch (e: unknown) {
      showNotification(
        `Failed to restart daemon: ${api.errorMessage(e)}`,
        "error",
      );
    } finally {
      restarting = false;
    }
  }

  /// 三态（未应用 / 已应用 / 需重启）只有 daemon 知道：盘与运行中差在哪
  /// 由 `yomi daemon config` 决定，界面不自己推断。放在这里是为了 Save / Revert /
  /// Apply 与挂载都走同一条判断。
  async function syncAppliedState() {
    const status = await api.getConfigStatus().catch(() => null);
    if (!status) {
      // 问不到（daemon 版本旧、连不上）：已应用与否是未知，不显示成「未应用」。
      appState.config_applied = null;
      appState.config_restart_required = false;
      return;
    }
    appState.config_applied = !status.drift;
    appState.config_restart_required =
      status.drift && status.restart_only.length > 0;
    if (status.invalid) applyError = status.invalid;
    else if (status.last_error) applyError = status.last_error;
  }

  async function loadFromDisk(initial = false): Promise<boolean> {
    if (initial) loading = true;
    else reloading = true;
    try {
      const toml = await api.getConfigToml();
      content = toml.content;
      disk_content = toml.content;
      filePath = toml.path;
      full_config = toml.full_config;
      saveError = null;
      if (editor && editor.state.doc.toString() !== toml.content) {
        // Hard reload: rebuild the editor so the discarded document and
        // its undo history are both gone — a plain dispatch would let
        // Cmd+Z resurrect edits the user explicitly discarded.
        editor.destroy();
        editor = await createConfigEditor(toml.content);
      }
      flagErrorLine(null);
      return true;
    } catch (e: unknown) {
      console.error("Failed to load config:", e);
      showNotification(
        `Failed to ${initial ? "load config" : "reload from daemon"}: ${api.errorMessage(e)}`,
        "error",
      );
      return false;
    } finally {
      if (initial) loading = false;
      else reloading = false;
    }
  }

  async function reload() {
    if (loading || reloading || saving) return;
    if (
      dirty &&
      !window.confirm(
        "Discard your unsaved changes and re-read the file from the daemon?",
      )
    ) {
      return;
    }
    if (await loadFromDisk()) {
      await syncAppliedState();
      showNotification("Reloaded from daemon", "success");
    }
  }

  async function save() {
    if (!dirty || saving || loading || reloading) return;
    const snapshot = content;
    saving = true;
    saveError = null;
    flagErrorLine(null);
    try {
      await api.saveConfigToml(snapshot);
      disk_content = snapshot;
      // 写完只是落盘：值类字段要 Apply 才生效，资源类字段才需要重启——
      // 到底是哪一种，问 daemon。
      applyError = null;
      await syncAppliedState();
      showNotification("Config saved to daemon", "success");
    } catch (e: unknown) {
      console.error("Failed to save config:", e);
      saveError = parseSaveDiagnostic(e);
      flagErrorLine(saveError.line);
      showNotification("Save failed", "error");
    } finally {
      saving = false;
    }
  }

  async function apply() {
    if (dirty || applying || saving || loading || reloading || restarting)
      return;
    applying = true;
    applyError = null;
    try {
      const result = await api.reloadConfig();
      await syncAppliedState();
      // 右侧「生效配置」面板跟的是运行中的值，Apply 之后要重取。
      const toml = await api.getConfigToml().catch(() => null);
      if (toml) full_config = toml.full_config;
      showNotification(
        result.changed && result.applied.length > 0
          ? `Applied: ${result.applied.join(", ")}`
          : "Config unchanged",
        "success",
      );
    } catch (e: unknown) {
      // daemon 拒绝（资源类字段 / 解析失败 / channel 起不来）时内存与磁盘
      // 都不动，原话就是最准的说明——原样显示，不加工。三态再问一次
      // daemon：「需重启」由 `daemon config` 的 restart_only 判定，不猜文案。
      applyError = api.daemonErrorMessage(e);
      await syncAppliedState();
      showNotification("Apply failed", "error");
    } finally {
      applying = false;
    }
  }

  async function createConfigEditor(doc: string): Promise<EditorView> {
    return createEditor(container!, {
      doc,
      filename: "config.toml",
      extensions: [errorLineField],
      onChange: (value) => {
        content = value;
        if (saveError) {
          saveError = null;
          flagErrorLine(null);
        }
      },
      onSave: () => void save(),
    });
  }

  onMount(() => {
    void (async () => {
      await loadFromDisk(true);
      // 盘上那份与运行中的差异（`yomi daemon config`）：有漂移就提示未应用，
      // 上次 reload 失败的原话也一并带出来。
      await syncAppliedState();
      await tick();
      if (!container) return;
      editor = await createConfigEditor(content);
      // A reload may have updated `content` while the async language
      // import was in flight; resync the fresh editor if they diverged.
      const created = editor.state.doc.toString();
      if (created !== content) {
        editor.dispatch({
          changes: { from: 0, to: created.length, insert: content },
        });
      }
    })();
    window.addEventListener("beforeunload", handleBeforeUnload);
    return () => {
      window.removeEventListener("beforeunload", handleBeforeUnload);
      appState.config_dirty = false;
      editor?.destroy();
    };
  });
</script>

<div class="flex-1 flex flex-col min-w-0 overflow-hidden">
  <div
    class="shrink-0 flex flex-wrap items-center justify-between gap-2 px-4 py-2 border-b border-border bg-card"
  >
    <div class="flex items-center gap-2 min-w-0">
      <FileCode class="w-4 h-4 text-muted-foreground shrink-0" />
      <span class="text-sm font-medium shrink-0">Kernel</span>
      <span class="text-xs text-muted-foreground truncate max-w-[300px]"
        >{filePath}</span
      >
    </div>

    <div class="flex flex-wrap items-center justify-end gap-2">
      {#if saveStatus}
        <span class="text-xs {saveStatusClass}">{saveStatus}</span>
      {/if}
      <button
        type="button"
        onclick={reload}
        disabled={loading || reloading || saving}
        class="inline-flex items-center gap-1 rounded-md border border-border bg-secondary/40 px-2.5 py-1 text-xs text-foreground transition-colors hover:bg-secondary/80 disabled:opacity-50"
      >
        <RotateCcw class="w-3 h-3 {reloading ? 'animate-spin' : ''}" />
        Revert
      </button>
      <button
        type="button"
        onclick={save}
        disabled={!dirty || saving || loading || reloading}
        class="inline-flex items-center gap-1 rounded-md border border-primary/30 bg-primary/10 px-2.5 py-1 text-xs font-medium text-primary transition-colors hover:border-primary/40 hover:bg-primary/15 disabled:opacity-50"
      >
        <Save class="w-3 h-3" />
        Save
      </button>
      <button
        type="button"
        onclick={apply}
        disabled={dirty ||
          applying ||
          saving ||
          loading ||
          reloading ||
          restarting ||
          appState.config_restart_required}
        title={dirty
          ? "Save the config first"
          : appState.config_restart_required
            ? "Saved changes touch restart-only fields — use Restart"
            : "Apply the saved config to the running daemon (no restart)"}
        class="inline-flex items-center gap-1 rounded-md border border-success/30 bg-success/10 px-2.5 py-1 text-xs font-medium text-success transition-colors hover:border-success/40 hover:bg-success/15 disabled:pointer-events-none disabled:opacity-50"
      >
        <Zap class="w-3 h-3 {applying ? 'animate-pulse' : ''}" />
        {applying ? "Applying…" : "Apply"}
      </button>
      <div class="h-5 w-px bg-border"></div>
      <span title={daemonButtonTitle}>
        <button
          type="button"
          onclick={() => (restartConfirmOpen = true)}
          disabled={restarting || dirty || applying}
          class="inline-flex items-center gap-1 rounded-md border border-warning/30 bg-warning/10 px-2.5 py-1 text-xs font-medium text-warning transition-colors hover:border-warning/40 hover:bg-warning/15 disabled:pointer-events-none disabled:opacity-50"
        >
          <RefreshCw class="w-3 h-3 {restarting ? 'animate-spin' : ''}" />
          {restarting ? "Restarting…" : "Restart"}
        </button>
      </span>
    </div>
  </div>

  <div class="flex-1 flex flex-col md:flex-row min-h-0 overflow-hidden">
    <section
      class="order-1 flex-1 md:w-3/5 min-w-0 min-h-[18rem] flex flex-col"
      aria-label="Config editor"
    >
      {#if loading}
        <div class="flex items-center justify-center h-full">
          <div
            class="w-6 h-6 border-2 border-primary border-t-transparent rounded-full animate-spin"
          ></div>
        </div>
      {:else}
        <div
          class="relative flex-1 min-h-0 overflow-hidden bg-background focus-within:shadow-[inset_0_0_0_1px_var(--color-ring)]"
        >
          <div bind:this={container} class="absolute inset-0"></div>
        </div>

        {#if applyError && !saveError}
          <div
            class="flex w-full shrink-0 items-start gap-2 border-t border-warning/30 bg-warning/10 px-3 py-2 text-xs text-warning"
          >
            <AlertCircle class="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span class="whitespace-pre-wrap">{applyError}</span>
            <button
              type="button"
              class="ml-auto shrink-0 rounded p-0.5 hover:bg-warning/20"
              title="Dismiss"
              onclick={() => (applyError = null)}>✕</button
            >
          </div>
        {/if}
        {#if saveError}
          <button
            type="button"
            onfocus={jumpToDiagnostic}
            onclick={jumpToDiagnostic}
            class="flex w-full shrink-0 items-start gap-2 border-t border-error/30 bg-error/10 px-3 py-2 text-left text-xs text-error"
          >
            <AlertCircle class="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span>
              {#if saveError.line}
                <span class="font-medium"
                  >Line {saveError.line}, column {saveError.column ?? 1} ·
                </span>
              {/if}
              <span class="whitespace-pre-wrap">{saveError.message}</span>
            </span>
          </button>
        {/if}
      {/if}
    </section>

    <section
      class="order-2 shrink-0 min-w-0 border-t md:border-t-0 md:border-l border-border flex flex-col {effectiveCollapsed
        ? 'md:w-10'
        : 'md:w-2/5 h-1/3 md:h-auto'}"
      aria-label="Effective config"
    >
      <div
        class="shrink-0 flex items-center gap-2 px-3 py-2 border-b border-border bg-card"
      >
        {#if !effectiveCollapsed}
          <Zap class="w-4 h-4 text-muted-foreground shrink-0" />
          <span class="text-sm font-medium truncate">Effective Config</span>
        {/if}
        <button
          type="button"
          onclick={() => (effectiveCollapsed = !effectiveCollapsed)}
          class="ml-auto rounded p-1 text-muted-foreground hover:bg-secondary hover:text-foreground"
          title={effectiveCollapsed
            ? "Expand Effective Config"
            : "Collapse Effective Config"}
        >
          {#if effectiveCollapsed}
            <ChevronLeft class="w-4 h-4" />
          {:else}
            <ChevronRight class="w-4 h-4" />
          {/if}
        </button>
      </div>
      {#if !effectiveCollapsed}
        <div class="flex-1 min-h-0 overflow-auto p-3">
          {#if loading}
            <div class="flex items-center justify-center py-8">
              <div
                class="w-4 h-4 border-2 border-primary border-t-transparent rounded-full animate-spin"
              ></div>
            </div>
          {:else if full_config}
            <pre
              class="min-w-max whitespace-pre text-xs font-mono text-muted-foreground leading-relaxed">{full_config}</pre>
          {:else}
            <div class="text-sm text-muted-foreground">
              Failed to load effective config
            </div>
          {/if}
        </div>
      {/if}
    </section>
  </div>

  <ConfirmDialog
    open={restartConfirmOpen}
    title="Restart"
    message={restartMessage}
    confirmText="Restart"
    onConfirm={doRestartDaemon}
    onCancel={() => (restartConfirmOpen = false)}
  />
</div>
