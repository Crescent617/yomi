<script lang="ts">
  import { untrack } from "svelte";
  import { AlertCircle, FolderOpen, Loader2, Plus, X } from "lucide-svelte";
  import * as api from "../../api";
  import type { ProjectInfo } from "../../api";
  import { pickDirectory } from "../../fs/directoryPicker.svelte";
  import {
    formatProjectInstruction,
    parseProjectInstruction,
    type ProjectPathEntry,
  } from "../../project-instruction";
  import {
    projectState,
    showNotification,
    type ProjectState,
  } from "../../state.svelte";
  import Modal from "../ui/Modal.svelte";

  // 与 kernel `PROJECT_INSTRUCTION_MAX_BYTES` 对齐，避免保存后被静默截断。
  const MAX_INSTRUCTION_BYTES = 4096;

  interface Props {
    /** null = 创建模式；传入项目 = 编辑模式（父组件条件挂载，每次打开重新初始化）。 */
    project: ProjectState | null;
    onClose: () => void;
    onSaved: (project: ProjectInfo) => void;
  }

  let { project, onClose, onSaved }: Props = $props();

  // 父组件按打开条件挂载本组件，仅在挂载时取一次快照初始化表单。
  const initial = untrack(() => ({
    name: project?.name ?? "",
    dir: project?.dir ?? "",
    ...parseProjectInstruction(project?.instruction),
  }));
  let name = $state(initial.name);
  let dir = $state(initial.dir);
  let paths = $state<ProjectPathEntry[]>(initial.paths);
  let notes = $state(initial.notes);
  let attempted = $state(false);
  let submitting = $state(false);
  let error = $state("");

  const instruction = $derived(formatProjectInstruction(paths, notes));
  const byteLength = $derived(new TextEncoder().encode(instruction).length);
  const dirInvalid = $derived(attempted && !project && !dir.trim());
  const nameInvalid = $derived(attempted && Boolean(project) && !name.trim());
  const overLimit = $derived(byteLength > MAX_INSTRUCTION_BYTES);

  async function browseProjectDir() {
    try {
      const selected = await pickDirectory("选择项目目录");
      if (!selected) return;
      dir = selected;
      if (!name.trim()) {
        const trimmed = selected.replace(/[/\\]+$/, "");
        name = trimmed.split(/[/\\]/).pop() ?? "";
      }
    } catch (e) {
      console.error("Failed to open directory picker:", e);
    }
  }

  async function browsePath(entry: ProjectPathEntry) {
    try {
      const selected = await pickDirectory("选择关联路径");
      // await 期间行可能已被删除，仅当该行仍在列表中才回填。
      if (selected && paths.includes(entry)) {
        entry.path = selected;
      }
    } catch (e) {
      console.error("Failed to open directory picker:", e);
    }
  }

  async function save(e?: SubmitEvent) {
    e?.preventDefault();
    attempted = true;
    error = "";
    if ((!project && !dir.trim()) || (project && !name.trim()) || overLimit) {
      return;
    }

    submitting = true;
    try {
      if (project) {
        const trimmedName = name.trim();
        await api.updateProject(project.id, {
          name: trimmedName,
          instruction,
        });
        showNotification("Project updated", "success");
        onSaved({
          ...project,
          name: trimmedName,
          instruction,
          updated_at: new Date().toISOString(),
        });
      } else {
        const trimmedName = name.trim() || undefined;
        const alreadyListed = projectState.projects.some(
          (p) => p.dir === dir.trim(),
        );
        const saved = await api.createProject(
          dir.trim(),
          trimmedName,
          instruction,
        );
        if (
          alreadyListed ||
          projectState.projects.some((p) => p.id === saved.id) ||
          (trimmedName !== undefined && saved.name !== trimmedName) ||
          saved.instruction !== instruction
        ) {
          showNotification(
            "This directory already has a project; its existing settings were kept",
            "warning",
          );
        } else {
          showNotification("Project created", "success");
        }
        onSaved(saved);
      }
    } catch (err: unknown) {
      console.error("Failed to save project:", err);
      error = api.errorMessage(err);
    } finally {
      submitting = false;
    }
  }
</script>

<Modal
  open={true}
  size="lg"
  {onClose}
  title={project ? "Edit Project" : "New Project"}
>
  <form id="project-form" onsubmit={save} class="space-y-5">
    <p class="-mt-1 text-sm text-muted-foreground">
      Related paths and instructions are injected into the system prompt of
      every session in this project (including sub-agents).
    </p>

    {#if error}
      <div
        class="flex items-start gap-2 rounded-md border border-error/20 bg-error/10 px-3 py-2 text-sm text-error"
        role="alert"
      >
        <AlertCircle class="mt-0.5 size-4 shrink-0" />
        <span>{error}</span>
      </div>
    {/if}

    <div class="grid gap-4 sm:grid-cols-2">
      <div>
        <label for="project-name" class="mb-1.5 block text-sm font-medium">
          Name {#if project}<span class="text-error">*</span>{/if}
        </label>
        <input
          id="project-name"
          type="text"
          bind:value={name}
          placeholder="Defaults to directory name"
          aria-invalid={nameInvalid}
          class="h-9 w-full rounded-md border border-input bg-background px-3 text-sm outline-none transition-shadow placeholder:text-muted-foreground focus:ring-2 focus:ring-ring aria-[invalid=true]:border-error aria-[invalid=true]:ring-error/20"
        />
        {#if nameInvalid}
          <p class="mt-1 text-xs text-error">Project name is required</p>
        {/if}
      </div>

      <div>
        {#if project}
          <span class="mb-1.5 block text-sm font-medium">Project Directory</span
          >
          <div
            class="flex h-9 items-center truncate rounded-md border border-border bg-secondary/40 px-3 font-mono text-xs text-muted-foreground"
            title={project.dir}
          >
            {project.dir}
          </div>
        {:else}
          <label for="project-dir" class="mb-1.5 block text-sm font-medium">
            Project Directory <span class="text-error">*</span>
          </label>
          <div class="flex gap-2">
            <input
              id="project-dir"
              type="text"
              bind:value={dir}
              placeholder="/path/to/project"
              spellcheck={false}
              aria-invalid={dirInvalid}
              class="h-9 min-w-0 flex-1 rounded-md border border-input bg-background px-3 font-mono text-xs outline-none transition-shadow placeholder:text-muted-foreground focus:ring-2 focus:ring-ring aria-[invalid=true]:border-error aria-[invalid=true]:ring-error/20"
            />
            <button
              type="button"
              onclick={browseProjectDir}
              class="inline-flex h-9 shrink-0 items-center gap-1.5 rounded-md border border-input px-3 text-sm text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground"
            >
              <FolderOpen class="size-3.5" /> Browse
            </button>
          </div>
          {#if dirInvalid}
            <p class="mt-1 text-xs text-error">Project directory is required</p>
          {/if}
        {/if}
      </div>
    </div>

    <section class="border-t border-border pt-4">
      <div class="flex items-center justify-between">
        <h3 class="micro-label text-muted-foreground">Associated Paths</h3>
        <button
          type="button"
          onclick={() => paths.push({ path: "", note: "" })}
          class="inline-flex h-7 items-center gap-1 rounded-md border border-input px-2 text-xs text-foreground transition-colors hover:bg-secondary"
        >
          <Plus class="size-3" /> Add Path
        </button>
      </div>
      <p class="mt-1 text-xs text-muted-foreground">
        Other repositories or folders this project works with, and what they are
        for.
      </p>

      {#if paths.length > 0}
        <div class="mt-3 space-y-2">
          {#each paths as entry (entry)}
            <div class="flex items-center gap-2">
              <input
                type="text"
                bind:value={entry.path}
                placeholder="/path/to/related/repo"
                aria-label="Associated path"
                spellcheck={false}
                class="h-9 min-w-0 flex-[3] rounded-md border border-input bg-background px-3 font-mono text-xs outline-none transition-shadow placeholder:text-muted-foreground focus:ring-2 focus:ring-ring"
              />
              <button
                type="button"
                onclick={() => browsePath(entry)}
                aria-label="Browse associated directory"
                class="inline-flex h-9 w-9 shrink-0 items-center justify-center rounded-md border border-input text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground"
                title="Browse directory"
              >
                <FolderOpen class="size-3.5" />
              </button>
              <input
                type="text"
                bind:value={entry.note}
                placeholder="What is this path for?"
                aria-label="Path description"
                class="h-9 min-w-0 flex-[2] rounded-md border border-input bg-background px-3 text-sm outline-none transition-shadow placeholder:text-muted-foreground focus:ring-2 focus:ring-ring"
              />
              <button
                type="button"
                onclick={() => paths.splice(paths.indexOf(entry), 1)}
                aria-label="Remove associated path"
                class="inline-flex h-9 w-9 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-destructive/10 hover:text-destructive"
                title="Remove path"
              >
                <X class="size-3.5" />
              </button>
            </div>
          {/each}
        </div>
      {/if}
    </section>

    <section class="border-t border-border pt-4">
      <div class="mb-1.5 flex items-center justify-between">
        <label for="project-notes" class="block text-sm font-medium">
          Additional Instructions
          <span class="font-normal text-muted-foreground">optional</span>
        </label>
        <span
          class="micro-label {overLimit
            ? 'text-error'
            : 'text-muted-foreground'}"
        >
          {byteLength} / {MAX_INSTRUCTION_BYTES} bytes
        </span>
      </div>
      <textarea
        id="project-notes"
        bind:value={notes}
        placeholder="Extra conventions or rules for this project..."
        rows="4"
        aria-invalid={overLimit}
        class="w-full resize-y rounded-md border border-input bg-background px-3 py-2 text-sm outline-none transition-shadow placeholder:text-muted-foreground focus:ring-2 focus:ring-ring aria-[invalid=true]:border-error aria-[invalid=true]:ring-error/20"
      ></textarea>
      {#if overLimit}
        <p class="mt-1 text-xs text-error">
          Instruction exceeds {MAX_INSTRUCTION_BYTES} bytes; please shorten it before
          saving.
        </p>
      {/if}
    </section>
  </form>

  {#snippet footer()}
    <button
      type="button"
      onclick={onClose}
      disabled={submitting}
      class="h-9 rounded-md border border-input px-4 text-sm text-foreground transition-colors hover:bg-secondary disabled:opacity-50"
    >
      Cancel
    </button>
    <button
      type="submit"
      form="project-form"
      disabled={submitting || overLimit}
      class="inline-flex h-9 items-center gap-2 rounded-md bg-primary px-4 text-sm font-medium text-primary-foreground transition-colors hover:bg-primary/90 disabled:opacity-50"
    >
      {#if submitting}
        <Loader2 class="size-3.5 animate-spin" />
      {/if}
      {project ? "Save Changes" : "Create Project"}
    </button>
  {/snippet}
</Modal>
