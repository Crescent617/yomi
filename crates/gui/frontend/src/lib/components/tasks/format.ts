// 任务面板的展示函数：卡片、列表、详情抽屉共用，只做纯计算。
import type { LogKind, Task, TaskLog, TaskSummary } from "../../api";

/**
 * 时间线气泡的底色：谁说的话，颜色跟着作者；评论与状态 note 共用一种语气。
 */
export function bubbleTone(author: TaskLog["author"]): string {
  return author === "human"
    ? "bg-primary/10 text-foreground"
    : "bg-secondary/60 text-foreground/90";
}

/** 时间线上那颗小点：轮次开始是信息色，结案成功色，阻塞警告色。 */
export function entryDot(kind: LogKind, reason: string | null): string {
  if (kind === "turn_started") return "bg-info";
  if (kind !== "status") return "bg-border";
  if (reason === "done") return "bg-success";
  if (reason === "review") return "bg-info";
  if (reason?.startsWith("blocked")) return "bg-warning";
  if (reason === "cancelled") return "bg-border";
  return "bg-primary";
}

/** 状态徽章的配色。 */
export function statusPill(task: Task): string {
  if (task.status === "blocked") {
    return task.blocked_on === "human"
      ? "bg-warning/10 text-warning"
      : "bg-info/10 text-info";
  }
  switch (task.status) {
    case "review":
      return "bg-info/10 text-info";
    case "done":
      return "bg-success/10 text-success";
    case "cancelled":
      return "bg-secondary text-muted-foreground";
    default:
      return "bg-primary/10 text-primary";
  }
}

/** 卡片左侧那条竖线的颜色。 */
export function accent(task: Task): string {
  if (task.status === "blocked") {
    return task.blocked_on === "human" ? "bg-warning" : "bg-info";
  }
  switch (task.status) {
    case "review":
      return "bg-info";
    case "done":
      return "bg-success";
    case "cancelled":
      return "bg-border";
    default:
      return "bg-primary/50";
  }
}

/** 一段时长的短写法：`<1m` / `12m` / `3h 20m` / `2d`。 */
export function span(ms: number): string {
  if (ms < 60_000) return "<1m";
  const minutes = Math.floor(ms / 60_000);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h${minutes % 60 ? ` ${minutes % 60}m` : ""}`;
  return `${Math.floor(hours / 24)}d`;
}

/** 正在跑的那一轮已经跑了多久；没在跑就是 `null`。 */
export function runningFor(summary: TaskSummary, now: number): string | null {
  if (!summary.running || !summary.running_since) return null;
  return span(Math.max(0, now - new Date(summary.running_since).getTime()));
}

/** 最近一次动静的时间：有日志看日志，没有才看任务本身的更新时间。 */
export function lastTouched(summary: TaskSummary): string {
  return summary.last?.created_at ?? summary.task.updated_at;
}

/** 相对时间。`now` 由面板的定时器喂进来，好让「刚刚」跟着走。 */
export function relative(iso: string | null, now: number): string {
  if (!iso) return "—";
  const diff = now - new Date(iso).getTime();
  if (diff < 60_000) return "just now";
  const minutes = Math.floor(diff / 60_000);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  const days = Math.floor(hours / 24);
  if (days < 30) return `${days}d ago`;
  return new Date(iso).toLocaleDateString([], {
    month: "short",
    day: "numeric",
  });
}

/** 会话编号取末六位：整串太长，列表里挤掉别的信息。 */
export function shortId(id: string): string {
  const tail = id.split("_").pop() ?? id;
  return tail.length > 6 ? `…${tail.slice(-6)}` : tail;
}

/** 压成单行：折叠换行与连续空白。 */
export function inlineText(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

/** 压成一行预览：去掉 markdown 标题记号与换行。 */
export function preview(text: string): string {
  return inlineText(text.replace(/^#+\s*/gm, ""));
}

/** 卡片/行上那句「最近发生了什么」。 */
export function lastLine(summary: TaskSummary): string | null {
  const last = summary.last;
  if (!last) return null;
  switch (last.kind) {
    case "comment":
      return last.body.trim();
    case "turn_started":
      return null;
    case "turn_ended":
      return `turn ended · ${last.reason ?? "unknown"}`;
    case "status":
      return last.body.trim() || `status → ${last.reason ?? ""}`;
    case "assign":
      return last.body.trim() || "session rebound";
    case "edit":
      return last.reason ? `edited ${last.reason}` : "edited";
  }
}

/**
 * 跑过但没结案：这一轮结束了、任务还开着、现在没人跑——agent 忘了声明结局，
 * 或者声明前就断了。看的是最近一条**轮次**事件（`last_turn`），不是最后一条
 * 日志：轮内 agent 还会写评论。
 */
export function outcomeMissing(summary: TaskSummary): boolean {
  if (summary.running) return false;
  return summary.task.status === "open" && summary.last_turn === "turn_ended";
}

/** 详情里第 `index` 条日志属于第几轮（按正序时间线数 `turn_started`）。 */
export function turnNumber(timeline: TaskLog[], index: number): number {
  return timeline
    .slice(0, index + 1)
    .filter((entry) => entry.kind === "turn_started").length;
}

/**
 * 阻塞在等谁：日志与徽章里印的是枚举值（`human` / `dependency` /
 * `environment`），界面上要写成一句人话。
 */
export function blockedOnLabel(task: Task): string {
  switch (task.blocked_on) {
    case "human":
      return "human — needs your input";
    case "dependency":
      return "dependency — another task";
    case "environment":
      return "environment — credentials, machine";
    default:
      return "unknown";
  }
}

/**
 * 日志里的内部标记写成一句人话：轮次结局（`completed` / `max_iterations` /
 * `shutdown` …）与状态变化的原因（`blocked:human`）。
 */
export function reasonLabel(reason: string | null): string {
  switch (reason) {
    case "completed":
      return "completed";
    case "cancelled":
      return "cancelled";
    case "failed":
      return "failed";
    case "max_iterations":
      return "hit the iteration limit";
    case "shutdown":
      return "daemon restarted";
    case "crashed":
      return "process died";
    case "blocked:human":
      return "blocked · waiting on you";
    case "blocked:dependency":
      return "blocked · waiting on another task";
    case "blocked:environment":
      return "blocked · waiting on the environment";
    case null:
    case "":
      return "—";
    default:
      return reason;
  }
}

export function authorLabel(author: TaskLog["author"]): string {
  switch (author) {
    case "human":
      return "You";
    case "agent":
      return "Agent";
    default:
      return "System";
  }
}

export function kindTone(kind: LogKind): string {
  switch (kind) {
    case "turn_started":
      return "text-info";
    default:
      return "text-muted-foreground";
  }
}

/**
 * 标题、正文、评论的字数上限，与内核 `tasks::service` 里的常量一致：账本里放
 * 指针、材料放文件。后端也会拒，前端提前把字数摆出来，省一次往返。
 */
export const TITLE_MAX = 60;
export const BODY_MAX = 800;
export const COMMENT_MAX = 2000;

/** 按字符数算（不是 UTF-16 长度），与后端的 `chars().count()` 对齐。 */
export function countChars(text: string): number {
  return [...text].length;
}

/** `#12` 这种纯编号查询取出 12；其它写法返回 null。 */
export function parseTaskIdQuery(search: string): number | null {
  const q = search.trim().toLowerCase();
  return /^#\d+$/.test(q) ? Number(q.slice(1)) : null;
}

/** `#12` 只按编号精确匹配；其余按标题/正文/id 子串。 */
export function matchesTaskSearch(task: Task, search: string): boolean {
  const q = search.trim().toLowerCase();
  if (!q) return true;
  const id = parseTaskIdQuery(q);
  if (id !== null) return task.id === id;
  return (
    task.title.toLowerCase().includes(q) ||
    task.body.toLowerCase().includes(q) ||
    String(task.id).includes(q)
  );
}
