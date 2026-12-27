import { invoke } from "@tauri-apps/api/core";
import type { TaggedContentBlock } from "./types";

const DEFAULT_TIMEOUT = 30000; // 30s
const PING_TIMEOUT = 5000; // 5s

async function invokeCmd<T>(
  cmd: string,
  args?: Record<string, unknown>,
): Promise<T> {
  const promise: Promise<T> = args
    ? invoke(cmd, args as Record<string, unknown>)
    : invoke(cmd);
  return withTimeout(promise, DEFAULT_TIMEOUT, cmd);
}

async function withTimeout<T>(
  promise: Promise<T>,
  ms: number,
  label: string,
  signal?: AbortSignal,
): Promise<T> {
  let timeoutId: ReturnType<typeof setTimeout>;
  const timeout = new Promise<never>((_, reject) => {
    timeoutId = setTimeout(
      () => reject(new Error(`${label} timed out after ${ms}ms`)),
      ms,
    );
  });

  const result = signal
    ? await Promise.race([
        promise,
        timeout,
        new Promise<never>((_, reject) => {
          signal.addEventListener(
            "abort",
            () => reject(new Error(`${label} aborted`)),
            { once: true },
          );
        }),
      ])
    : await Promise.race([promise, timeout]);

  clearTimeout(timeoutId!);
  return result as T;
}

export function errorMessage(e: unknown): string {
  if (e instanceof Error) return e.message;
  if (typeof e === "string") return e;
  const recordE = e as Record<string, unknown>;
  if (typeof recordE?.message === "string") return recordE.message;
  try {
    return JSON.stringify(e);
  } catch {
    return String(e);
  }
}

/// daemon 的原话，去掉传输层包装：`RPC error [code]: Configuration error: …`
/// 只留最后那句可读的——界面里直接显示错误时用这个。
/// 唯一例外是老 daemon 不认识新方法：它回的是整个方法枚举，翻译成一句话。
export function daemonErrorMessage(e: unknown): string {
  const text = errorMessage(e);
  if (text.includes("unsupported_method")) {
    return "The daemon is older than this app and does not support this command; restart it to run the current build.";
  }
  return text
    .replace(/^RPC error \[[^\]]*\]:\s*/, "")
    .replace(/^(Configuration|Storage|Session|Agent) error:\s*/, "");
}

export interface DebugFileChunk {
  content: string;
  path: string;
  file_size: number;
  start_offset: number;
  end_offset: number;
  has_earlier: boolean;
}

export async function listGuiLogs(): Promise<string[]> {
  return invokeCmd<string[]>("list_gui_logs");
}

export async function readSessionJsonl(
  session_id: string,
  before_offset?: number,
  after_offset?: number,
): Promise<DebugFileChunk> {
  return invokeCmd<DebugFileChunk>("read_session_jsonl", {
    session_id,
    before_offset,
    after_offset,
  });
}

export async function readGuiLog(
  file_name: string,
  before_offset?: number,
  after_offset?: number,
): Promise<DebugFileChunk> {
  return invokeCmd<DebugFileChunk>("read_gui_log", {
    file_name,
    before_offset,
    after_offset,
  });
}

// ── Project API ──────────────────────────────────────────────────────────

export interface ProjectInfo {
  id: string;
  name: string;
  dir: string;
  instruction: string;
  created_at: string;
  updated_at: string;
}

export async function listProjects(): Promise<ProjectInfo[]> {
  return invokeCmd("list_projects");
}

// ── Remote fs（daemon 侧文件系统；local 模式等价于本机）───────────────────

export type FsEntryKind = "dir" | "file" | "symlink";

export interface FsDirEntry {
  name: string;
  kind: FsEntryKind;
  size: number;
  mtime_ms: number;
}

export interface FsDirListing {
  /** 规范化后的绝对路径（daemon 侧）。 */
  path: string;
  parent: string | null;
  /** daemon 侧路径分隔符——两端可能不同 OS，拼接靠它。 */
  sep: string;
  entries: FsDirEntry[];
  truncated: boolean;
}

export interface FsStat {
  exists: boolean;
  kind?: FsEntryKind;
  size: number;
  mtime_ms: number;
}

export interface FsFileBytes {
  data_base64: string;
  mime: string;
  file_size: number;
  start_offset: number;
  end_offset: number;
  mtime_ms: number;
}

export interface FsWriteOutcome {
  size: number;
  mtime_ms: number;
}

export async function fsListDir(path?: string): Promise<FsDirListing> {
  return invokeCmd("fs_list_dir", { path: path ?? null });
}

export async function fsStat(path: string): Promise<FsStat> {
  return invokeCmd("fs_stat", { path });
}

export async function fsReadFile(
  path: string,
  offset?: number,
  limit?: number,
): Promise<FsFileBytes> {
  return invokeCmd("fs_read_file", {
    path,
    offset: offset ?? null,
    limit: limit ?? null,
  });
}

export async function fsWriteFile(
  path: string,
  dataBase64: string,
  createDirs = false,
  /** 乐观并发校验（`fs_mtime_conflict`）——为编辑器远程保存预留，当前无 GUI 调用方。 */
  expectedMtimeMs?: number,
): Promise<FsWriteOutcome> {
  return invokeCmd("fs_write_file", {
    path,
    data_base64: dataBase64,
    create_dirs: createDirs,
    expected_mtime_ms: expectedMtimeMs ?? null,
  });
}

export async function fsCreateDir(
  path: string,
  recursive = false,
): Promise<string> {
  return invokeCmd("fs_create_dir", { path, recursive });
}

export async function createProject(
  dir: string,
  name?: string,
  instruction?: string,
): Promise<ProjectInfo> {
  return invokeCmd("create_project", { dir, name, instruction });
}

export async function getProject(
  project_id: string,
): Promise<ProjectInfo | null> {
  return invokeCmd("get_project", { project_id: project_id });
}

export async function updateProject(
  project_id: string,
  patch: { name?: string; instruction?: string },
): Promise<void> {
  return invokeCmd("update_project", {
    project_id: project_id,
    name: patch.name ?? null,
    instruction: patch.instruction ?? null,
  });
}

export interface DeleteProjectResult {
  sessions_deleted: number;
  bytes_reclaimed: number;
}

/** Deletes the project AND all its sessions (incl. subagents) with their
 *  resources. Caller must confirm with the user first. */
export async function deleteProject(
  project_id: string,
): Promise<DeleteProjectResult> {
  return invokeCmd("delete_project", { project_id: project_id });
}

// ── Session API ──────────────────────────────────────────────────────────

export interface SessionInfo {
  id: string;
  project_path: string;
  created_at: string;
  updated_at?: string;
  title?: string;
  project_id?: string;
  auto_approve_level?: string;
  model_key?: string;
  parent_id?: string;
  message_count?: number;
  template?: string;
  origin?: SessionOrigin;
}

/** 会话出生来源（kernel `SessionOrigin` 的 wire 取值）。 */
export type SessionOrigin = "user" | "channel" | "cron" | "ext" | "subagent";

export interface BackgroundShellTask {
  task_id: string;
  session_id: string;
  pid: number;
  command: string;
  output_path: string;
  started_at: string;
}

export interface RunningSessionInfo {
  id: string;
  parent_id: string | null;
  title: string | null;
  project_id: string | null;
  phase: string;
  background_task_count: number;
  background_shells: BackgroundShellTask[];
}

export async function listRunningSessions(): Promise<RunningSessionInfo[]> {
  return invokeCmd<RunningSessionInfo[]>("list_running_sessions");
}

export interface SubagentInfo {
  id: string;
  parent_session_id: string;
  alias: string | null;
  phase: string;
  created_at: string;
  model_key: string | null;
  /** 最近活动时间（完成后即收尾时间）。 */
  updated_at: string;
  /** 会话累计消息数，作为活度读数。 */
  message_count: number;
}

export async function listSubagents(
  parent_session_id: string,
): Promise<SubagentInfo[]> {
  return invokeCmd<SubagentInfo[]>("list_subagents", {
    parent_session_id,
  });
}

export interface PinnedSessionDetail {
  session_id: string;
  title?: string;
  project_id?: string;
  updated_at: string;
  pinned_at: string;
}

export interface PaginatedSessions {
  sessions: SessionInfo[];
  next_cursor: string | null;
}

export async function listSessions(
  project_id?: string,
  scope: "all" | "assigned" = "all",
  before?: string,
  limit?: number,
  origins?: SessionOrigin[],
): Promise<PaginatedSessions> {
  const result = await invokeCmd<{
    sessions: unknown[];
    next_cursor: string | null;
  }>("list_sessions", {
    project_id: project_id,
    scope,
    before,
    limit,
    origins,
  });
  return {
    sessions: result.sessions.map((s: unknown) => {
      const session = s as Record<string, unknown>;
      return {
        id: String(session.id ?? ""),
        project_path: String(session.working_dir ?? ""),
        created_at: String(session.created_at ?? ""),
        updated_at: session.updated_at ? String(session.updated_at) : undefined,
        title: session.title ? String(session.title) : undefined,
        project_id: session.project_id ? String(session.project_id) : undefined,
        auto_approve_level: session.auto_approve_level
          ? String(session.auto_approve_level)
          : undefined,
        model_key: session.model_key ? String(session.model_key) : undefined,
        parent_id: session.parent_id ? String(session.parent_id) : undefined,
        message_count:
          typeof session.message_count === "number"
            ? session.message_count
            : undefined,
        template: session.template ? String(session.template) : undefined,
        origin: session.origin
          ? (String(session.origin) as SessionOrigin)
          : undefined,
      };
    }),
    next_cursor: result.next_cursor,
  };
}

export async function cancelSession(session_id: string): Promise<void> {
  return invokeCmd("cancel_session", { session_id: session_id });
}

export async function respondPermission(
  session_id: string,
  req_id: string,
  approved: boolean,
  remember: boolean = false,
): Promise<void> {
  return invokeCmd("respond_permission", {
    session_id: session_id,
    req_id: req_id,
    approved,
    remember,
  });
}

export async function respondAskUser(
  session_id: string,
  req_id: string,
  answers: [string, string][],
): Promise<void> {
  return invokeCmd("respond_ask_user", {
    session_id: session_id,
    req_id: req_id,
    answers,
  });
}

// ── Desktop pet API ───────────────────────────────────────────────────────

export interface PetPermissionRequest {
  kind: "permission";
  req_id: string;
  session_id: string;
  title: string;
}

export interface PetAskUserRequest {
  kind: "ask_user";
  req_id: string;
  session_id: string;
  title: string;
}

export type PetRequest = PetPermissionRequest | PetAskUserRequest;
export type PetNoticeKind =
  | "completed"
  | "cancelled"
  | "failed"
  | "max_iterations";

export interface PetNotice {
  event_id: string;
  session_id: string;
  title: string;
  kind: PetNoticeKind;
  message: string | null;
}

export type PetMood =
  | "idle"
  | "working"
  | "happy"
  | "curious"
  | "alert"
  | "worried"
  | "sleepy";

export interface PetSnapshot {
  revision: number;
  connection_status: "connected" | "disconnected";
  running_count: number;
  mood: PetMood;
  request: PetRequest | null;
  notice: PetNotice | null;
  active_session_id: string | null;
}

export interface PetPack {
  id: string;
  display_name: string;
  description: string;
  kind: string | null;
  sprite_version_number: 1 | 2;
}

export async function listPetPacks(): Promise<PetPack[]> {
  return invokeCmd("list_pet_packs");
}

export async function selectPetPack(pet_id: string | null): Promise<void> {
  return invokeCmd("select_pet_pack", { pet_id });
}

export async function getSelectedPetPack(): Promise<PetPack | null> {
  return invokeCmd("get_selected_pet_pack");
}

export async function readSelectedPetSpritesheet(
  pet_id: string,
  sprite_version_number: 1 | 2,
): Promise<Uint8Array<ArrayBuffer>> {
  const bytes = await invoke<ArrayBuffer | number[]>(
    "read_selected_pet_spritesheet",
    { pet_id, sprite_version_number },
  );
  return Array.isArray(bytes) ? new Uint8Array(bytes) : new Uint8Array(bytes);
}

export async function getPetScale(): Promise<number> {
  return invokeCmd("get_pet_scale");
}

export async function setPetScale(scale: number): Promise<void> {
  return invokeCmd("set_pet_scale", { scale });
}

export async function getPetState(): Promise<PetSnapshot> {
  return invokeCmd("get_pet_state");
}

export async function setPetEnabled(enabled: boolean): Promise<void> {
  return invokeCmd("set_pet_enabled", { enabled });
}

// ── Companion (floating chat) API ─────────────────────────────────────────

export interface CompanionState {
  enabled: boolean;
  open: boolean;
  pinned_session_id: string | null;
  hotkey: string | null;
}

export type CompanionPlacement = "above" | "below";

export interface CompanionOpenChanged {
  open: boolean;
  placement: CompanionPlacement | null;
  /** 转换后精灵的渲染缩放（展开时为配置值的 0.7 倍，收起时还原）。 */
  sprite_scale: number;
  /** 精灵中心在展开窗口内的逻辑 x 偏移；精灵按此锚点渲染（不随窗口居中），
   * 窗口被屏幕边夹紧时精灵不横跳。收起为 null。 */
  sprite_x: number | null;
}

export async function getCompanionState(): Promise<CompanionState> {
  return invokeCmd("get_companion_state");
}

export async function setCompanionEnabled(enabled: boolean): Promise<void> {
  return invokeCmd("set_companion_enabled", { enabled });
}

export async function setCompanionPinnedSession(
  session_id: string | null,
): Promise<void> {
  return invokeCmd("set_companion_pinned_session", { session_id });
}

export async function setCompanionOpen(open: boolean): Promise<void> {
  return invokeCmd("set_companion_open", { open });
}

/** 上报面板内容自然高度（前端测量，Rust 钳区间并重算窗口框架）。 */
export async function setCompanionPanelHeight(height: number): Promise<void> {
  return invokeCmd("set_companion_panel_height", { height });
}

export async function setCompanionHotkey(
  accelerator: string | null,
): Promise<void> {
  return invokeCmd("set_companion_hotkey", { accelerator });
}

/** Focus the main window and activate the given session there. */
export async function openSessionInMain(session_id: string): Promise<void> {
  return invokeCmd("open_session_in_main", { session_id });
}

export async function getKeepAwake(): Promise<boolean> {
  return invokeCmd("get_keep_awake");
}

/** Enable/disable the OS keep-awake assertion; returns the state in effect. */
export async function setKeepAwake(enabled: boolean): Promise<boolean> {
  return invokeCmd("set_keep_awake", { enabled });
}

export interface UpdateCapability {
  supported: boolean;
  method: "brew" | "dmg" | "msi" | null;
  reason: string | null;
}

export interface UpdateAsset {
  url: string;
  sha256: string;
  size: number;
}

export interface UpdateProgress {
  stage: "downloading" | "verifying" | "installing" | "staging" | "restarting";
  downloaded: number;
  total: number;
}

export interface UpdateOutcome {
  ok: boolean;
  in_progress: boolean;
  from_version: string;
  to_version: string;
  message: string;
}

export async function getUpdateCapability(): Promise<UpdateCapability> {
  return invokeCmd("get_update_capability");
}

export async function takeUpdateOutcome(): Promise<UpdateOutcome | null> {
  return invokeCmd("take_update_outcome");
}

/** Bypasses invokeCmd's 30s timeout: large downloads report via gui:update-progress. */
export async function installGuiUpdate(
  asset: UpdateAsset,
  to_version: string,
): Promise<void> {
  return invoke("install_gui_update", { asset, to_version });
}

/** 登录项当前状态。桌面三平台可用；命令缺失（mobile/旧后端）时抛异常，前端据此隐藏开关。 */
export async function getLoginItem(): Promise<boolean> {
  return invokeCmd("get_login_item");
}

/** 开关登录项，返回系统侧重新查询的状态（非请求值）。幂等。 */
export async function setLoginItem(enabled: boolean): Promise<boolean> {
  return invokeCmd("set_login_item", { enabled });
}

/** 系统剪贴板里复制的文件路径（mac Finder Cmd+C）。无文件/非 macOS 返回空数组。 */
export async function getClipboardFilePaths(): Promise<string[]> {
  return invokeCmd("get_clipboard_file_paths");
}

export async function getCwd(): Promise<string> {
  return invokeCmd("get_cwd");
}

export async function createSession(
  working_dir: string,
  level: string = "safe",
  project_id?: string,
  model_key?: string,
): Promise<string> {
  return invokeCmd("create_session", {
    project_id: project_id,
    working_dir: working_dir,
    auto_approve_level: level,
    model_key: model_key ?? null,
  });
}

export async function restoreSession(session_id: string): Promise<void> {
  return invokeCmd("restore_session", { session_id: session_id });
}

export async function forkSession(
  parent_id: string,
  level: string = "safe",
): Promise<string> {
  return invokeCmd("fork_session", {
    parent_id: parent_id,
    auto_approve_level: level,
  });
}

export async function deleteSession(session_id: string): Promise<void> {
  return invokeCmd("delete_session", { session_id: session_id });
}

export async function clearSession(session_id: string): Promise<void> {
  return invokeCmd("clear_session", { session_id: session_id });
}

export async function shutdownSession(session_id: string): Promise<void> {
  return invokeCmd("shutdown_session", { session_id: session_id });
}

export async function sendMessage(
  session_id: string,
  content: string,
): Promise<void> {
  return invokeCmd("send_message", { session_id: session_id, content });
}

export async function sendMessageBlocks(
  session_id: string,
  blocks: TaggedContentBlock[],
): Promise<void> {
  return invokeCmd("send_message_blocks", { session_id: session_id, blocks });
}

export async function subscribe(
  session_id: string,
  after_event_id?: string | null,
): Promise<void> {
  return invokeCmd("subscribe", {
    session_id: session_id,
    after_event_id: after_event_id ?? null,
  });
}

export async function unsubscribe(session_id: string): Promise<void> {
  return invokeCmd("unsubscribe", { session_id: session_id });
}

// SessionMessage types from kernel::list_messages (tagged union via kind)
export interface SessionMessageUser {
  kind: "user";
  id: string;
  content: TaggedContentBlock[];
  created_at: string;
}

export interface SessionMessageSteer {
  kind: "steer";
  id: string;
  content: TaggedContentBlock[];
  created_at: string;
}

// 中断标记（kernel mark_interrupted）：渲染为分割线，不是用户气泡
export interface SessionMessageInterrupted {
  kind: "interrupted";
  id: string;
  content: TaggedContentBlock[];
  created_at: string;
}

export interface SessionMessageAssistant {
  kind: "assistant";
  id: string;
  content: TaggedContentBlock[];
  token_usage: {
    prompt_tokens: number;
    completion_tokens: number;
    total_tokens: number;
  } | null;
  response_id: string | null;
  model_id: string | null;
  finish_reason: string | null;
  created_at: string;
}

export interface SessionMessageTool {
  kind: "tool";
  id: string;
  tool_call_id: string;
  name: string;
  args: string;
  result: TaggedContentBlock[];
  meta: Record<string, string>;
  created_at: string;
}

export type SessionMessage =
  | SessionMessageUser
  | SessionMessageSteer
  | SessionMessageInterrupted
  | SessionMessageAssistant
  | SessionMessageTool;

export interface PaginatedMessages {
  messages: SessionMessage[];
  next_cursor: string | null;
}

export async function getMessages(
  session_id: string,
  before?: string | null,
  limit?: number | null,
): Promise<PaginatedMessages> {
  return invokeCmd("get_messages", {
    session_id: session_id,
    before: before ?? null,
    limit: limit ?? null,
  });
}

export async function getSession(session_id: string): Promise<{
  id: string;
  phase: string;
  title: string | null;
  parent_id: string | null;
  project_id: string | null;
  working_dir: string | null;
  message_count: number;
  created_at: string;
  updated_at: string;
  auto_approve_level: string | null;
  model_key: string | null;
  template: string | null;
  origin: SessionOrigin;
}> {
  return invokeCmd("get_session", { session_id: session_id });
}

export interface SessionRules {
  /** Chat the channel rules belong to; null for local/GUI sessions. */
  chat_id: string | null;
  channel_rules: string | null;
  session_rules: string | null;
}

/**
 * Rules in effect for a session (channel + session layers) — the same
 * content the next spawn would inject into the system prompt.
 */
export async function getSessionRules(
  session_id: string,
): Promise<SessionRules> {
  return invokeCmd("get_session_rules", { session_id: session_id });
}

export interface Checkpoint {
  id: string;
  session_id: string;
  message_id: string;
  sequence: number;
  created_at: number;
  files_changed: number;
  summary: string;
}

export async function getCheckpoints(
  session_id: string,
): Promise<Checkpoint[]> {
  return invokeCmd("get_checkpoints", { session_id: session_id });
}

export async function rewind(
  session_id: string,
  message_id: string,
): Promise<void> {
  return invokeCmd("rewind", {
    session_id: session_id,
    message_id: message_id,
  });
}

export interface SkillInfo {
  name: string;
  description: string;
}

export type AgentTemplateSource = "builtin" | "global" | "workspace";
export type AgentTemplateScope = "global" | "workspace";

export interface AgentTemplateInfo {
  name: string;
  body: string;
  source: AgentTemplateSource;
}

export async function listAgentTemplates(
  session_id?: string,
): Promise<AgentTemplateInfo[]> {
  return invokeCmd<AgentTemplateInfo[]>("list_agent_templates", {
    session_id: session_id ?? null,
  });
}

export async function saveAgentTemplate(
  name: string,
  body: string,
  scope: AgentTemplateScope,
  session_id?: string,
): Promise<void> {
  return invokeCmd("save_agent_template", {
    session_id: session_id ?? null,
    scope,
    name,
    body,
  });
}

export async function deleteAgentTemplate(
  name: string,
  scope: AgentTemplateScope,
  session_id?: string,
): Promise<void> {
  return invokeCmd("delete_agent_template", {
    session_id: session_id ?? null,
    scope,
    name,
  });
}

export async function listSessionSkills(
  session_id: string,
): Promise<SkillInfo[]> {
  return invokeCmd<SkillInfo[]>("list_session_skills", {
    session_id: session_id,
  });
}

export async function compactSession(session_id: string): Promise<void> {
  return invokeCmd("compact_session", { session_id: session_id });
}

export async function setPermissionLevel(
  session_id: string,
  level: string,
): Promise<void> {
  return invokeCmd("set_permission_level", { session_id: session_id, level });
}

export async function sendSteer(
  session_id: string,
  blocks: TaggedContentBlock[],
): Promise<void> {
  return invokeCmd("send_steer", { session_id: session_id, blocks });
}

/** `/btw` 旁问：返回答案的 request_id（对应 `"btw"` 事件流）。 */
export async function btw(
  session_id: string,
  question: string,
  request_id?: string,
): Promise<string> {
  return invokeCmd("btw", {
    session_id: session_id,
    question,
    request_id: request_id ?? null,
  });
}

// ── 扫码连接通道（/channel connect） ──

export interface ConnectBegin {
  connect_id: string;
  /** feishu | weixin——卡片按它选标题与提示 */
  platform: string;
  url: string;
  expires_in_secs: number;
  poll_interval_ms: number;
}

export interface ConnectPoll {
  /** waiting | need_verify_code | success | expired | failed | pending_apply */
  status: string;
  /** 账号身份（飞书 app_id / 微信 bot id） */
  account_id?: string;
  /** 连接者身份（飞书 open_id / 微信 user id） */
  owner_id?: string;
  /** 换码时带回的新链接 */
  url?: string;
  error?: string;
  poll_interval_ms: number;
}

export async function channelConnectBegin(
  platform: string,
  domain?: string,
): Promise<ConnectBegin> {
  return invokeCmd("channel_connect_begin", {
    platform,
    domain: domain ?? null,
  });
}

export async function channelConnectPoll(
  connect_id: string,
  verify_code?: string,
): Promise<ConnectPoll> {
  return invokeCmd("channel_connect_poll", {
    connect_id,
    verify_code: verify_code ?? null,
  });
}

export async function channelConnectCancel(connect_id: string): Promise<void> {
  return invokeCmd("channel_connect_cancel", { connect_id });
}

// ── Mailbox（pending 消息管理面） ──

export interface MailboxItem {
  id: string;
  kind: "steer" | "queue";
  /** 展示用预览（拍平截断） */
  preview: string;
  /** 首个文本块全文（编辑重发用），非文本消息为 null */
  text: string | null;
  /** 是否含图片等附件 */
  has_image: boolean;
  blocks_len: number;
  enqueued_at: string;
}

export interface MailboxSnapshot {
  steer: MailboxItem[];
  queue: MailboxItem[];
}

export async function mailboxSnapshot(
  session_id: string,
): Promise<MailboxSnapshot> {
  return invokeCmd("mailbox_snapshot", { session_id: session_id });
}

export async function removeMailboxItem(
  session_id: string,
  item_id: string,
): Promise<boolean> {
  return invokeCmd("remove_mailbox_item", {
    session_id: session_id,
    item_id: item_id,
  });
}

/** 把排队消息提升为 steer（服务端原子移动，内容不经客户端往返） */
export async function steerMailboxItem(
  session_id: string,
  item_id: string,
): Promise<boolean> {
  return invokeCmd("steer_mailbox_item", {
    session_id: session_id,
    item_id: item_id,
  });
}

export async function continueSession(session_id: string): Promise<void> {
  return invokeCmd("continue_session", { session_id: session_id });
}

export async function getConfigToml(): Promise<{
  content: string;
  path: string;
  full_config: string;
}> {
  return invokeCmd("get_config_toml");
}

/**
 * 写盘（服务端同 reload 抢同一把写盘锁，一次 reload 在飞时要排队）。
 * 默认 30s 会在排队时误报 "Save failed"，而 daemon 随后照样落盘——
 * 预算跟 reload 对齐。
 */
export async function saveConfigToml(content: string): Promise<void> {
  const promise = invoke<void>("save_config_toml", { content });
  return withTimeout(promise, 240_000, "save_config_toml");
}

/** 盘上配置与运行中的差异（同 `yomi daemon config`）。 */
export interface ConfigStatus {
  path: string;
  drift: boolean;
  /** 盘上 reload 即可生效的段 */
  hot: string[];
  /** 盘上必须重启才生效的段 */
  restart_only: string[];
  /** 盘上那份解析失败的原因 */
  invalid?: string;
  /** 最近一次 reload 失败的原因 */
  last_error?: string;
}

export async function getConfigStatus(): Promise<ConfigStatus> {
  return invokeCmd("config_status");
}

/**
 * 让 daemon 从磁盘重读配置（不整机重启）；同 `yomi daemon reload`。
 *
 * channel 蓝绿重建（探活 + 关旧实例，服务端上界 3 分钟）会撑爆默认 30s，
 * 所以这里跟 `yomi daemon reload` 的客户端预算对齐。
 */
export async function reloadConfig(): Promise<{
  changed: boolean;
  applied: string[];
}> {
  const promise = invoke<{ changed: boolean; applied: string[] }>(
    "reload_config",
  );
  return withTimeout(promise, 240_000, "reload_config");
}

export async function getConfig(): Promise<{
  model: string;
  context_window: number;
  provider: string;
  auto_approve: string;
  full_config: string;
}> {
  return invokeCmd("get_config");
}

export async function getDaemonStatus(): Promise<{ managed: boolean }> {
  return invokeCmd("get_daemon_status");
}

// ── Connection (local / remote daemon) ───────────────────────────────────

export interface ConnectionInfo {
  /** Display label: loopback ws/wss folds into "local". */
  mode: "local" | "remote";
  /** Actual connection shape (data-path behavior follows this). */
  conn: "local" | "remote";
  addr: string;
  managed: boolean;
}

export async function getConnectionInfo(): Promise<ConnectionInfo> {
  return invokeCmd("get_connection_info");
}

export async function connectRemote(
  addr: string,
  auth_token?: string,
): Promise<ConnectionInfo> {
  return invokeCmd("connect_remote", { addr, auth_token: auth_token ?? null });
}

export async function disconnectRemote(): Promise<ConnectionInfo> {
  return invokeCmd("disconnect_remote");
}

export async function restartDaemon(): Promise<void> {
  return invokeCmd("restart_daemon");
}

export async function getUsageSummary(): Promise<{
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  request_count: number;
}> {
  return invokeCmd("get_usage_summary");
}

export async function getDailyUsage(days: number): Promise<
  {
    date: string;
    prompt_tokens: number;
    completion_tokens: number;
    cached_tokens: number;
    request_count: number;
    models: string[];
  }[]
> {
  return invokeCmd("get_daily_usage", { days });
}

export interface ModelUsage {
  model: string;
  provider: string;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  request_count: number;
}

export async function getModelUsage(days: number): Promise<ModelUsage[]> {
  return invokeCmd("get_model_usage", { days });
}

export async function getTodayModelUsage(): Promise<ModelUsage[]> {
  return invokeCmd("get_today_model_usage");
}

export interface UsageRecord {
  id: string;
  session_id: string;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  model: string;
  provider: string;
  usage_type: string;
  created_at: string;
}

export async function getUsageRecords(
  before_id?: string,
  limit?: number,
): Promise<UsageRecord[]> {
  return invokeCmd("get_usage_records", { before_id, limit });
}

export async function getTodos(session_id: string): Promise<{
  todos: { id: number; content: string; status: string }[];
}> {
  return invokeCmd("get_todos", { session_id: session_id });
}

export async function renameSession(
  session_id: string,
  title: string,
): Promise<void> {
  return invokeCmd("rename_session", { session_id: session_id, title });
}

export async function pinSession(session_id: string): Promise<void> {
  return invokeCmd("pin_session", {
    session_id: session_id,
    icon_emoji: null,
  });
}

export async function unpinSession(session_id: string): Promise<void> {
  return invokeCmd("unpin_session", { session_id: session_id });
}

export async function listPinnedSessions(): Promise<PinnedSessionDetail[]> {
  return invokeCmd<PinnedSessionDetail[]>("list_pinned_sessions");
}

// ── Favorites API ────────────────────────────────────────────────────────

export interface FavoriteAnswer {
  id: string;
  session_id: string;
  message_id: string;
  session_title?: string;
  content: string;
  note?: string;
  favorited_at: string;
  message_created_at?: string;
}

export async function addFavorite(
  session_id: string,
  message_id: string,
  content: string,
  session_title?: string,
  message_created_at?: string,
): Promise<FavoriteAnswer> {
  return invokeCmd<FavoriteAnswer>("add_favorite", {
    session_id,
    message_id,
    content,
    session_title: session_title ?? null,
    message_created_at: message_created_at ?? null,
  });
}

export async function removeFavorite(favorite_id: string): Promise<void> {
  return invokeCmd("remove_favorite", { favorite_id });
}

export async function removeFavoriteByMessage(
  session_id: string,
  message_id: string,
): Promise<void> {
  return invokeCmd("remove_favorite_by_message", { session_id, message_id });
}

export async function listFavorites(
  query?: string,
  limit?: number,
  offset?: number,
): Promise<FavoriteAnswer[]> {
  return invokeCmd<FavoriteAnswer[]>("list_favorites", {
    query: query ?? null,
    limit: limit ?? null,
    offset: offset ?? null,
  });
}

export async function updateFavoriteNote(
  favorite_id: string,
  note?: string,
): Promise<void> {
  return invokeCmd("update_favorite_note", {
    favorite_id,
    note: note ?? null,
  });
}

export async function ping(): Promise<boolean> {
  return withTimeout(invoke("ping"), PING_TIMEOUT, "ping");
}
export async function openDefault(target: string): Promise<void> {
  return invokeCmd("open_default", { target });
}

/**
 * Open a declared attachment file. Resolution happens on the daemon's
 * host against the session workspace (relative paths must stay inside
 * it). In remote mode the file is downloaded into a local content-keyed
 * cache and the cached copy is what opens.
 */
export async function openAttachment(
  base_dir: string | null,
  path: string,
): Promise<void> {
  return invokeCmd("open_attachment", { base_dir, path });
}

export interface AttachmentImage {
  data_base64: string;
  mime: string;
}

/**
 * Read an image attachment for inline display (same daemon-side
 * resolution rules as `openAttachment`, works in remote mode too;
 * rejects non-images and oversized files).
 */
export async function readAttachmentImage(
  base_dir: string | null,
  path: string,
): Promise<AttachmentImage> {
  return invokeCmd("read_attachment_image", { base_dir, path });
}

export interface AttachmentText {
  text: string;
}

/**
 * Read a text attachment for in-app preview (same daemon-side resolution
 * as `openAttachment`, works in remote mode too; rejects binary and
 * oversized files — callers fall back to external open).
 */
export async function readAttachmentText(
  base_dir: string | null,
  path: string,
): Promise<AttachmentText> {
  return invokeCmd("read_attachment_text", { base_dir, path });
}

export async function openInVscode(path: string): Promise<void> {
  return invokeCmd("open_in_vscode", { path });
}

export async function openInZed(path: string): Promise<void> {
  return invokeCmd("open_in_zed", { path });
}

export interface GitInfo {
  branch?: string | null;
  added_lines: number;
  deleted_lines: number;
  untracked: number;
  repo_root?: string;
}

export interface GitDiffFileSummary {
  path: string;
  status: string;
}

export async function getGitDiffSummary(
  path: string,
  staged: boolean,
): Promise<GitDiffFileSummary[] | null> {
  return invokeCmd<GitDiffFileSummary[] | null>("get_git_diff_summary", {
    path,
    staged,
  });
}

export async function getGitFileDiffRaw(
  path: string,
  file_path: string,
  staged: boolean,
): Promise<string | null> {
  return invokeCmd<string | null>("get_git_file_diff_raw", {
    path,
    file_path,
    staged,
  });
}

const inflightGit = new Map<string, Promise<GitInfo | null>>();

export async function getGitInfo(path: string): Promise<GitInfo | null> {
  const existing = inflightGit.get(path);
  if (existing) return existing;

  const promise = invokeCmd<GitInfo | null>("get_git_info", { path }).finally(
    () => inflightGit.delete(path),
  );

  inflightGit.set(path, promise);
  return promise;
}

// ─── Model API ──────────────────────────────────────────────────────

export interface ModelInfo {
  name: string;
  model_id: string;
  provider: string;
  context_window: number;
}

export async function getModels(): Promise<{ models: ModelInfo[] }> {
  return invokeCmd("get_models");
}

export async function getSessionModel(session_id: string): Promise<string> {
  return invokeCmd("get_session_model", { session_id });
}

export async function setSessionModel(
  session_id: string,
  key: string,
): Promise<string | null> {
  return invokeCmd("set_session_model", { session_id, key });
}

// ─── Session context window ─────────────────────────────

export interface ContextWindowInfo {
  effective: number;
  override: number | null;
  model_default: number;
  model_key: string;
}

export async function getSessionContextWindow(
  session_id: string,
): Promise<ContextWindowInfo> {
  return invokeCmd("get_session_context_window", { session_id });
}

/** `tokens = null` clears the override (follows the model default). */
export async function setSessionContextWindow(
  session_id: string,
  tokens: number | null,
): Promise<void> {
  return invokeCmd("set_session_context_window", { session_id, tokens });
}

// ─── Cron / Automation ──────────────────────────────────

export interface CronSessionTemplate {
  working_dir?: string;
  project_id?: string;
  auto_approve_level?: string;
}

export interface CronAction {
  type: string;
  session_id?: string | null;
  content?: string;
  session_template?: CronSessionTemplate | null;
  command?: string;
  working_dir?: string;
}

export interface CronJob {
  id: string;
  name: string;
  schedule: string;
  action: CronAction;
  status: "active" | "paused" | "completed" | "failed";
  created_at: string;
  updated_at: string;
  next_run_at: string | null;
  last_run_at: string | null;
  run_count: number;
  /** 0 = unlimited */
  max_runs: number;
  /** zero timestamp = never expires */
  expires_at: string;
  last_error: string | null;
  last_skipped_at?: string | null;
  last_skip_reason?: string | null;
}

/** Whether an `expires_at` value is the never-expires sentinel (zero time). */
export function isNeverExpires(iso: string | null | undefined): boolean {
  return !iso || new Date(iso).getTime() <= 0;
}

export async function listCronJobs(
  status?: string,
  limit = 100,
): Promise<CronJob[]> {
  return invokeCmd("list_cron_jobs", { status, limit });
}

export async function createCronJob(input: {
  name: string;
  schedule: string;
  action: string;
  max_runs?: number;
  expires_at?: string;
}): Promise<string> {
  return invokeCmd("create_cron_job", input);
}

export async function updateCronJob(
  job_id: string,
  input: {
    name?: string;
    schedule?: string;
    action?: string;
    status?: string;
    /** 0 = back to unlimited */
    max_runs?: number;
    /** zero timestamp = back to never expiring */
    expires_at?: string;
  },
): Promise<void> {
  return invokeCmd("update_cron_job", { job_id: job_id, ...input });
}

export async function deleteCronJob(job_id: string): Promise<void> {
  return invokeCmd("delete_cron_job", { job_id: job_id });
}

export async function triggerCronJob(job_id: string): Promise<void> {
  return invokeCmd("trigger_cron_job", { job_id: job_id });
}

// ─── Extensions (extension packages) ────────────────────

/** Health of an installed package (`yomi extension list`). */
export type ExtensionHealth =
  | "ok"
  | "modified"
  | "foreign"
  | "unreadable"
  | "oversized";

/** Resource manifest recorded at install time. */
export interface ConfiguredResources {
  cron: string[];
  hooks: string[];
  bins: string[];
  snippets: string[];
}

/**
 * One installed package. `source`/`rev`/`content_hash`/`installed_at`/
 * `resources` are absent for `foreign` (no registry entry).
 */
export interface ExtensionInfo {
  name: string;
  version: string;
  description: string;
  dir: string;
  health: ExtensionHealth;
  source?: string;
  rev?: string;
  content_hash?: string;
  installed_at?: string;
  resources?: ConfiguredResources;
}

export interface CronAdoptReport {
  name: string;
  status: "created" | "updated" | "untouched";
}

export interface MountReport {
  path: string;
  status: "linked" | "already";
}

export interface InitReport {
  path: string;
  output: string;
}

export interface InstallReport {
  name: string;
  version: string;
  content_hash: string;
  cron: CronAdoptReport[];
  hooks: MountReport[];
  bins: MountReport[];
  init?: InitReport | null;
  snippets: string[];
  mcp_reload_warning?: string | null;
}

export interface RemoveReport {
  name: string;
  cron_removed: string[];
  mounts_left: string[];
  mounts_removed: string[];
  ext_dir_removed: boolean;
  mcp_reload_warning?: string | null;
}

export async function listExtensions(): Promise<ExtensionInfo[]> {
  return invokeCmd("list_extensions");
}

/**
 * Install or update a package. `source` is a GitHub shorthand/URL
 * (`owner/repo[/subdir][@ref]`) or a local directory path.
 * Timeout is owned by the Rust `RemoteKernel` (`EXTENSION_LIFECYCLE_TIMEOUT`,
 * 900s) so the UI never reports a premature failure while the daemon is still
 * installing or hot-reloading MCP.
 */
export async function installExtension(source: string): Promise<InstallReport> {
  return invoke("install_extension", { source });
}

export async function removeExtension(name: string): Promise<RemoveReport> {
  return invoke("remove_extension", { name });
}

// ── Tasks（任务账本；与 `yomi task` 同一份数据）──────────────────────────

export type TaskStatus = "open" | "blocked" | "review" | "done" | "cancelled";
export type BlockedOn = "human" | "dependency" | "environment";
export type LogKind =
  | "comment"
  | "turn_started"
  | "turn_ended"
  | "status"
  | "assign"
  /** 改了标题或正文（`reason` 是改了哪几项）。 */
  | "edit";
export type LogAuthor = "human" | "agent" | "system";

export interface TaskTemplate {
  working_dir: string | null;
  project_id: string | null;
  auto_approve_level: string | null;
  model_key: string | null;
}

export interface Task {
  /** 自增主键：账本里的编号，界面上写 #12。 */
  id: number;
  title: string;
  body: string;
  status: TaskStatus;
  blocked_on: BlockedOn | null;
  blocked_reason: string | null;
  blocked_at: string | null;
  parent_id: number | null;
  depth: number;
  session_id: string | null;
  creator_session_id: string | null;
  owner_session_id: string | null;
  template: TaskTemplate | null;
  project_id: string | null;
  working_dir: string | null;
  source: string;
  created_at: string;
  updated_at: string;
  closed_at: string | null;
}

/** 一条日志：评论、轮次开始/结束、状态变化。只追加。 */
export interface TaskLog {
  task_id: number;
  seq: number;
  kind: LogKind;
  author: LogAuthor;
  body: string;
  session_id: string | null;
  reason: string | null;
  created_at: string;
}

export interface TaskSummary {
  task: Task;
  /** 最近一条非轮次、非 system 评论日志，没有则为 `null`。 */
  last: TaskLog | null;
  /** 最近一条轮次开关日志类型；兼容保留字段，前端不据此判断任务状态。 */
  last_turn: LogKind | null;
  running: boolean;
  /** 这一轮的开始时间；running 为真时才有。 */
  running_since: string | null;
}

export interface TaskDetail {
  task: Task;
  log: TaskLog[];
  /** 挂在它下面的子任务。 */
  children: Task[];
  running: boolean;
  turns: number;
  /** 日志还有更早的没带回来（后端窗口之外的）。 */
  log_truncated: boolean;
  owner_session_missing?: boolean;
  resolved_owner_session_id?: string | null;
  running_sessions?: string[];
}

/** 各状态的条数：面板的 tab 计数与标题用。 */
export interface TaskCounts {
  open: number;
  blocked: number;
  review: number;
  done: number;
  cancelled: number;
}

/** `limit` 不设默认值：取多少条由调用方决定（面板一页 200、会话气泡 20）。 */
export async function listTasks(params: {
  status?: TaskStatus;
  /** 只看绑定在这个会话上的任务（会话里的任务气泡用它）。 */
  session_id?: string;
  /** 只看没结案的（open / blocked / review）。 */
  active_only?: boolean;
  limit: number;
}): Promise<TaskSummary[]> {
  return invokeCmd("list_tasks", {
    status: params.status,
    session_id: params.session_id,
    active_only: params.active_only,
    limit: params.limit,
  });
}

export async function taskCounts(): Promise<TaskCounts> {
  return invokeCmd("task_counts");
}

export async function taskDetail(id: number): Promise<TaskDetail> {
  return invokeCmd("task_detail", { id });
}

export async function createTask(input: {
  title: string;
  body?: string;
  working_dir?: string;
  session_id?: string;
  owner_session_id?: string;
  start?: boolean;
}): Promise<Task> {
  return invokeCmd("create_task", input);
}

/** 改标题 / 正文（不动状态、不投递）。 */
export async function updateTask(
  id: number,
  edit: { title?: string; body?: string },
): Promise<Task> {
  return invokeCmd("update_task", { id, title: edit.title, body: edit.body });
}

/** 写一条评论（人/creator 评论会 steer 执行方当前轮，空闲时唤醒起新轮）。 */
export async function commentTask(id: number, content: string): Promise<Task> {
  return invokeCmd("comment_task", { id, content });
}

export async function setTaskStatus(
  id: number,
  status: TaskStatus,
  extra: { note?: string; on?: BlockedOn; reason?: string } = {},
): Promise<Task> {
  return invokeCmd("set_task_status", {
    id,
    status,
    note: extra.note,
    on: extra.on,
    reason: extra.reason,
  });
}

export async function setTaskOwner(
  id: number,
  ownerSessionId: string | null,
): Promise<Task> {
  return invokeCmd("set_task_owner", {
    id,
    owner_session_id: ownerSessionId,
  });
}
