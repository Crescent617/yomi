<script lang="ts">
  import {
    ArrowUp,
    Folder,
    FolderPlus,
    House,
    RefreshCw,
    X,
  } from "lucide-svelte";
  import Modal from "./Modal.svelte";
  import * as api from "../../api";
  import { joinPath } from "../../fs/provider";
  import {
    directoryPickerState,
    settleDirectoryPicker,
  } from "../../fs/directoryPicker.svelte";

  // 远程目录浏览器：只在 remote 模式使用（local 走原生对话框，见
  // directoryPicker.svelte.ts）。直接调 fs_* RPC——选择器需要 listing
  // 级元数据（parent/sep/truncated/规范化路径），比 FileSystemProvider
  // 的 FileEntry[] 接口宽。

  // 一次列举的全部派生量收进一个对象——它们同生同灭，拆开只会
  // 多出需要手工保持一致的状态。
  interface Listing {
    path: string;
    parent: string | null;
    sep: string;
    dirs: api.FsDirEntry[];
    truncated: boolean;
  }

  let listing = $state<Listing | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let pathInput = $state("");
  let creating = $state(false);
  let newDirName = $state("");

  $effect(() => {
    // openSeq 依赖：重入（open 已为 true）也要重新从 home 开始。
    void directoryPickerState.openSeq;
    if (directoryPickerState.open) {
      // 每次打开从 home 重新开始（上次的浏览位置不留恋）。
      void navigate(undefined);
    }
  });

  // navigate 允许并发触发（目录项点击、路径框 Enter 都不挡），用序号
  // 丢弃乱序到达的旧响应，防止旧 listing 覆盖新位置。
  let navigateSeq = 0;

  async function navigate(path: string | undefined) {
    const seq = ++navigateSeq;
    loading = true;
    error = null;
    creating = false;
    try {
      const l = await api.fsListDir(path);
      if (seq !== navigateSeq) return;
      listing = {
        path: l.path,
        parent: l.parent,
        sep: l.sep,
        // 只列目录（symlink 可能指向目录，一并列出）；隐藏条目不进列表
        // ——选项目目录时它们是噪音，真要去 ~/.yomi 这类地方可以手输路径。
        dirs: l.entries.filter(
          (e) => e.kind !== "file" && !e.name.startsWith("."),
        ),
        truncated: l.truncated,
      };
      pathInput = l.path;
    } catch (e) {
      if (seq !== navigateSeq) return;
      error = e instanceof Error ? e.message : String(e);
      pathInput = listing?.path ?? "";
    } finally {
      if (seq === navigateSeq) loading = false;
    }
  }

  function join(name: string): string {
    return listing ? joinPath(listing.path, name, listing.sep) : name;
  }

  async function createDir() {
    const name = newDirName.trim();
    if (!name || !listing) return;
    loading = true;
    error = null;
    try {
      await api.fsCreateDir(join(name), true);
      newDirName = "";
      creating = false;
      await navigate(listing.path);
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      loading = false;
    }
  }

  function cancel() {
    settleDirectoryPicker(null);
  }
</script>

<Modal
  open={directoryPickerState.open}
  size="md"
  fitContent
  title={directoryPickerState.title}
  onClose={cancel}
  onSubmit={() => listing && settleDirectoryPicker(listing.path)}
>
  <div class="flex flex-col gap-2 min-h-[320px]">
    <!-- 路径栏：可手输（远程场景高频），Enter 跳转 -->
    <div class="flex items-center gap-1.5">
      <button
        type="button"
        title="上级目录"
        class="p-1.5 rounded hover:bg-secondary text-muted-foreground disabled:opacity-40"
        disabled={!listing?.parent || loading}
        onclick={() => listing?.parent && navigate(listing.parent)}
      >
        <ArrowUp class="w-4 h-4" />
      </button>
      <button
        type="button"
        title="Home"
        class="p-1.5 rounded hover:bg-secondary text-muted-foreground"
        disabled={loading}
        onclick={() => navigate(undefined)}
      >
        <House class="w-4 h-4" />
      </button>
      <input
        bind:value={pathInput}
        onkeydown={(e) => e.key === "Enter" && navigate(pathInput)}
        class="flex-1 px-2 py-1.5 rounded border border-input bg-transparent text-sm text-foreground font-mono"
        placeholder="输入路径后回车"
      />
      <button
        type="button"
        title="刷新"
        class="p-1.5 rounded hover:bg-secondary text-muted-foreground"
        disabled={loading || !listing}
        onclick={() => listing && navigate(listing.path)}
      >
        <RefreshCw class="w-4 h-4" />
      </button>
    </div>

    {#if error}
      <div
        class="px-2 py-1.5 rounded bg-destructive/10 text-destructive text-xs break-all"
      >
        {error}
      </div>
    {/if}

    <!-- 目录列表 -->
    <div
      class="flex-1 overflow-y-auto rounded border border-input min-h-[200px] max-h-[320px]"
    >
      {#if loading}
        <div class="p-4 text-sm text-muted-foreground">加载中…</div>
      {:else if !listing || listing.dirs.length === 0}
        <div class="p-4 text-sm text-muted-foreground">（无子目录）</div>
      {:else}
        {#each listing.dirs as d (d.name)}
          <button
            type="button"
            class="w-full flex items-center gap-2 px-3 py-1.5 text-sm text-foreground hover:bg-secondary text-left"
            onclick={() => navigate(join(d.name))}
          >
            <Folder class="w-4 h-4 text-muted-foreground shrink-0" />
            <span class="truncate">{d.name}</span>
          </button>
        {/each}
        {#if listing.truncated}
          <div class="px-3 py-1.5 text-xs text-muted-foreground">
            （条目过多已截断，可直接输入路径）
          </div>
        {/if}
      {/if}
    </div>

    <!-- 新建文件夹 -->
    {#if creating}
      <div class="flex items-center gap-1.5">
        <input
          bind:value={newDirName}
          onkeydown={(e) => e.key === "Enter" && createDir()}
          class="flex-1 px-2 py-1.5 rounded border border-input bg-transparent text-sm text-foreground"
          placeholder="新目录名"
        />
        <button
          type="button"
          class="px-3 py-1.5 rounded text-sm bg-primary text-primary-foreground disabled:opacity-50"
          disabled={!newDirName.trim() || loading}
          onclick={createDir}
        >
          创建
        </button>
        <button
          type="button"
          title="取消新建"
          class="p-1.5 rounded hover:bg-secondary text-muted-foreground"
          onclick={() => (creating = false)}
        >
          <X class="w-4 h-4" />
        </button>
      </div>
    {:else}
      <button
        type="button"
        class="self-start flex items-center gap-1.5 px-2 py-1 rounded text-xs text-muted-foreground hover:bg-secondary"
        onclick={() => (creating = true)}
      >
        <FolderPlus class="w-3.5 h-3.5" />
        新建文件夹
      </button>
    {/if}
  </div>

  {#snippet footer()}
    <button
      type="button"
      class="px-4 py-2 rounded-lg text-sm border border-input text-foreground hover:bg-secondary transition-colors"
      onclick={cancel}
    >
      取消
    </button>
    <button
      type="button"
      class="px-4 py-2 rounded-lg text-sm bg-primary text-primary-foreground hover:opacity-90 transition-opacity disabled:opacity-50"
      disabled={!listing || loading}
      onclick={() => listing && settleDirectoryPicker(listing.path)}
    >
      选择此目录
    </button>
  {/snippet}
</Modal>
