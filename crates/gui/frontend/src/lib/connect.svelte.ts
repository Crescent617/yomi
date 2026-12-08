// `/channel connect` 的浮卡状态：单例（daemon 同时只跑一个连接流程），关闭即取消。

import {
  channelConnectBegin,
  channelConnectCancel,
  channelConnectPoll,
  errorMessage,
} from "./api";

export interface ConnectCardState {
  connectId: string;
  /** feishu | weixin——卡片按它选标题与扫码提示 */
  platform: string;
  url: string;
  /** waiting | need_verify_code | success | expired | failed | pending_apply | restarting */
  status: string;
  detail?: string;
  /** 成功后的账号身份（飞书 app_id / 微信 bot id） */
  account?: string;
}

export const connectState = $state<{ card: ConnectCardState | null }>({
  card: null,
});

let pollTimer: ReturnType<typeof setTimeout> | null = null;
// 一次只能有一个 poll 在途：两条链并行时一条带验证码一条不带，结果会打架。
let pollInFlight = false;
// startConnect 代际：begin 在途期间流程被重入取代时，迟到的 begin 结果
// 不得覆盖新卡片，其 daemon 会话要回收（与 TUI 的取消令牌同义）。
let connectGeneration = 0;

function stopPoll() {
  if (pollTimer !== null) {
    clearTimeout(pollTimer);
    pollTimer = null;
  }
}

export async function startConnect(platform: string): Promise<void> {
  stopPoll();
  const generation = ++connectGeneration;
  // 重入：取消上一轮 daemon 会话并立即撤下旧卡片——否则 begin 失败时
  // 旧卡片成僵尸（session 已取消、轮询已停，却永远显示 waiting）。
  const prev = connectState.card;
  connectState.card = null;
  if (prev) void channelConnectCancel(prev.connectId).catch(() => {});
  const begun = await channelConnectBegin(platform);
  if (generation !== connectGeneration) {
    // begin 在途期间已被新一轮取代——回收本轮会话后退出
    void channelConnectCancel(begun.connect_id).catch(() => {});
    return;
  }
  connectState.card = {
    connectId: begun.connect_id,
    platform: begun.platform || platform,
    url: begun.url,
    status: "waiting",
  };
  scheduleTick(begun.connect_id, Math.max(begun.poll_interval_ms, 1000));
}

/** 用户填了手机上的四位验证码：带着它继续轮询。 */
export async function submitConnectVerifyCode(code: string): Promise<void> {
  const card = connectState.card;
  const trimmed = code.trim();
  if (!card || !trimmed) return;
  // 先掐掉在排的那一次：验证码是提交那一趟才带上的，留着旧链会让两条
  // 轮询并行（一条带码一条不带），结果互相覆盖。
  stopPoll();
  await pollOnce(card.connectId, trimmed);
}

function scheduleTick(connectId: string, interval: number): void {
  // setTimeout 链而非 setInterval：拿到结果再排下一次，
  // 慢网络下不产生并发 poll（与 TUI 的串行轮询循环一致）。
  pollTimer = setTimeout(() => void pollOnce(connectId, undefined), interval);
}

async function pollOnce(
  connectId: string,
  verifyCode: string | undefined,
): Promise<void> {
  const card = connectState.card;
  if (!card || card.connectId !== connectId) return;
  // 一次只跑一条：提交验证码会掐掉在排的那次并立刻补一次，两条并行时
  // 一条带码一条不带，结果互相覆盖。
  if (pollInFlight) return;
  pollInFlight = true;
  let interval = Math.max(
    card.status === "need_verify_code" ? 1000 : 2000,
    1000,
  );
  try {
    const p = await channelConnectPoll(connectId, verifyCode);
    // await 期间流程可能已被取代/关闭——不得覆盖新流程的卡片。
    const current = connectState.card;
    if (!current || current.connectId !== connectId) return;
    current.status = p.status;
    current.detail = p.error ?? undefined;
    current.account = p.account_id ?? current.account;
    // 换码：服务端给了新链接就重画二维码。
    if (p.url) current.url = p.url;
    interval = Math.max(p.poll_interval_ms, 1000);
    // 需要验证码时停下等用户输入（再轮也不会变），其余终态停轮询；
    // pending_apply（凭据落盘失败重试中）继续轮。
    if (p.status === "need_verify_code") return;
    if (p.status !== "waiting" && p.status !== "pending_apply") return;
  } catch (e) {
    // Tauri IPC 拒绝值是 GuiError 对象而非 Error，消息提取统一走 errorMessage。
    // 三类错误：daemon 重启后旧会话不存在（终态，重试无意义）；连接中断
    // （连接成功触发的重启——视为「正在重启」）；其他瞬时错误（网络抖动）
    // 不终止轮询，把错误亮在卡片上。
    const msg = errorMessage(e);
    const current = connectState.card;
    if (!current || current.connectId !== connectId) return;
    if (msg.includes("unknown bind session")) {
      current.status = "failed";
      current.detail =
        "connect session lost (daemon restarted) — run /channel connect again";
      return;
    }
    if (
      msg.includes("connection_closed") ||
      msg.includes("Connection to kernel daemon")
    ) {
      current.status = "restarting";
      return;
    }
    current.detail = `poll error (retrying): ${msg}`;
  } finally {
    pollInFlight = false;
  }
  if (connectState.card?.connectId !== connectId) return;
  scheduleTick(connectId, interval);
}

export function closeConnectCard(): void {
  const card = connectState.card;
  stopPoll();
  connectState.card = null;
  // 任何状态下关闭都通知 daemon 丢弃会话（与 TUI 一致）——pending_apply
  // 时凭据还在 daemon 内存里，不取消要挂到 TTL 才被清理。
  if (card) void channelConnectCancel(card.connectId).catch(() => {});
}
