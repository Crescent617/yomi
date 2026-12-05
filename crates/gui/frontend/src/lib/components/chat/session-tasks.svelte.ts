import * as api from "../../api";
import { getActiveSession, taskRevision } from "../../state.svelte";

/**
 * 绑定在当前会话上、还没结案的任务。
 *
 * 会话标题旁的「任务」气泡和右侧栏都要这份数据：放在一处，谁先渲染都只有
 * 一次拉取；账本一变（评论、派发、收口）就重拉，120ms 内的多次通知合并成
 * 一次。
 */
export const sessionTasks = $state<{ list: api.TaskSummary[] }>({ list: [] });

let refreshTimer: ReturnType<typeof setTimeout> | null = null;
/** 上一次拉的是哪个会话：换了会话才清空，账本变更时保留旧内容免得闪。 */
let listSessionId: string | null = null;

async function load(sessionId: string): Promise<void> {
  try {
    const rows = await api.listTasks({
      session_id: sessionId,
      active_only: true,
      limit: 20,
    });
    // 回包时人可能已经切走：只认当前这个会话。
    if (getActiveSession()?.id !== sessionId) return;
    sessionTasks.list = rows;
  } catch {
    if (getActiveSession()?.id === sessionId) sessionTasks.list = [];
  }
}

$effect.root(() => {
  $effect(() => {
    const sessionId = getActiveSession()?.id;
    // 读一下修订号，让账本变更触发这次 effect。
    const revision = taskRevision.value;
    void revision;
    if (refreshTimer) {
      clearTimeout(refreshTimer);
      refreshTimer = null;
    }
    // 换了会话先清空：否则会先看到上一个会话的任务，等下一轮拉取才换。
    if (sessionId !== listSessionId) {
      sessionTasks.list = [];
      listSessionId = sessionId ?? null;
    }
    if (!sessionId) return;
    refreshTimer = setTimeout(() => {
      refreshTimer = null;
      void load(sessionId);
    }, 120);
    return () => {
      if (refreshTimer) {
        clearTimeout(refreshTimer);
        refreshTimer = null;
      }
    };
  });
});
