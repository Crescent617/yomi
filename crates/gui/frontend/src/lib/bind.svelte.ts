// `/bind` 扫码绑定浮卡状态：单例（daemon 同时只跑一个绑定），关闭即取消。

import {
  channelBindBegin,
  channelBindCancel,
  channelBindPoll,
  errorMessage,
} from "./api";

export interface BindCardState {
  bindId: string;
  url: string;
  status: string; // waiting | success | expired | failed
  detail?: string;
}

export const bindState = $state<{ card: BindCardState | null }>({ card: null });

let pollTimer: ReturnType<typeof setTimeout> | null = null;
// startBind 代际：begin 在途期间流程被重入取代时，迟到的 begin 结果
// 不得覆盖新卡片，其 daemon 会话要回收（与 TUI 的取消令牌同义）。
let bindGeneration = 0;

function stopPoll() {
  if (pollTimer !== null) {
    clearTimeout(pollTimer);
    pollTimer = null;
  }
}

export async function startBind(platform: string): Promise<void> {
  stopPoll();
  const generation = ++bindGeneration;
  // 重入：取消上一轮 daemon 会话，避免旧会话挂到 TTL 才被清理
  const prev = bindState.card;
  if (prev) void channelBindCancel(prev.bindId).catch(() => {});
  const begun = await channelBindBegin(platform);
  if (generation !== bindGeneration) {
    // begin 在途期间已被新一轮 /bind 取代——回收本轮会话后退出
    void channelBindCancel(begun.bind_id).catch(() => {});
    return;
  }
  bindState.card = {
    bindId: begun.bind_id,
    url: begun.url,
    status: "waiting",
  };
  const interval = Math.max(begun.poll_interval_ms, 1000);
  // setTimeout 链而非 setInterval：拿到结果再排下一次，
  // 慢网络下不产生并发 poll（与 TUI 的串行轮询循环一致）。
  const tick = async (): Promise<void> => {
    const card = bindState.card;
    if (!card || card.bindId !== begun.bind_id) return;
    try {
      const p = await channelBindPoll(card.bindId);
      card.status = p.status;
      card.detail = p.error ?? p.app_id;
      // pending_apply（凭据落盘失败重试中）也继续轮询
      if (p.status !== "waiting" && p.status !== "pending_apply") return;
    } catch (e) {
      // Tauri IPC 拒绝值是 GuiError 对象而非 Error，消息提取统一走
      // errorMessage。三类错误：daemon 重启后旧会话不存在（终态，重试
      // 无意义）；连接中断（绑定成功触发的重启——视为「正在重启」）；
      // 其他瞬时错误（网络抖动）不终止轮询，把错误亮在卡片上。
      const msg = errorMessage(e);
      if (msg.includes("unknown bind session")) {
        card.status = "failed";
        card.detail = "bind session lost (daemon restarted) — run /bind again";
        return;
      }
      if (msg.toLowerCase().includes("connection")) {
        card.status = "restarting";
        return;
      }
      card.detail = `poll error (retrying): ${msg}`;
    }
    pollTimer = setTimeout(() => void tick(), interval);
  };
  pollTimer = setTimeout(() => void tick(), interval);
}

export function closeBindCard(): void {
  const card = bindState.card;
  stopPoll();
  bindState.card = null;
  if (card && card.status === "waiting") {
    void channelBindCancel(card.bindId).catch(() => {});
  }
}
