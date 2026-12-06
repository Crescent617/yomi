/**
 * 用户消息的导航：标记、当前条与跳转。
 *
 * 同一件事有两种画法——窄窗口是消息区右缘的滑轨（`QueryNavigator`），右侧栏
 * 展开时是栏里的查询列表（`SessionRail`）。算法只在这里写一次，两边都读
 * [`queryNav`] 这份状态。
 *
 * 位置要拿消息区的两个节点来量，由 `MessageList` 挂载时注册（[`attachQueryNav`]）；
 * 跳转顺带通知它「这是主动翻页」，免得把位置钉死在底部。
 *
 * 这是一份模块单例：同一页面里只该有一个聊天列在跟踪（主窗口如此；伴侣窗是
 * 另一个 webview，各有自己的模块实例）。
 */
import { pickActiveQuery, type UserQueryMarker } from "./query-navigator";

export const queryNav = $state<{
  queries: UserQueryMarker[];
  activeId: string | null;
}>({ queries: [], activeId: null });

let anchors = new Map<string, HTMLElement>();
let measureFrame: number | null = null;
let updateFrame: number | null = null;
let scrollContainer: HTMLElement | null = null;
let messageContent: HTMLElement | null = null;
let onJump: (() => void) | null = null;

/** 换一份标记（换会话、消息变多）时调用。 */
export function setQueryNavQueries(queries: UserQueryMarker[]): void {
  queryNav.queries = queries;
  scheduleCollectAnchors();
}

function collectAnchors(): void {
  measureFrame = null;
  if (!messageContent) {
    anchors = new Map();
    queryNav.activeId = null;
    return;
  }
  const next = new Map<string, HTMLElement>();
  for (const anchor of messageContent.querySelectorAll<HTMLElement>(
    "[data-user-query-id]",
  )) {
    const id = anchor.dataset.userQueryId;
    if (id && !next.has(id)) next.set(id, anchor);
  }
  anchors = next;
  updateActiveQuery();
}

function scheduleCollectAnchors(): void {
  if (measureFrame !== null) return;
  measureFrame = requestAnimationFrame(collectAnchors);
}

/** 滚动事件比帧多：一帧最多量一次位置。 */
function scheduleUpdateActiveQuery(): void {
  if (updateFrame !== null) return;
  updateFrame = requestAnimationFrame(() => {
    updateFrame = null;
    updateActiveQuery();
  });
}

function updateActiveQuery(): void {
  if (!scrollContainer || anchors.size === 0) {
    queryNav.activeId = null;
    return;
  }
  const containerTop = scrollContainer.getBoundingClientRect().top;
  const tops = new Map<string, number>();
  for (const [id, element] of anchors) {
    tops.set(id, element.getBoundingClientRect().top - containerTop);
  }
  queryNav.activeId = pickActiveQuery(
    queryNav.queries,
    tops,
    scrollContainer.clientHeight * 0.2,
    Math.max(
      0,
      scrollContainer.scrollHeight -
        scrollContainer.scrollTop -
        scrollContainer.clientHeight,
    ),
  );
}

/** 滚到某条用户消息。锚点还没铺好时什么也不做（下一帧会跟上）。 */
export function jumpToQuery(id: string): void {
  const anchor = anchors.get(id);
  if (!scrollContainer || !anchor) return;
  const containerTop = scrollContainer.getBoundingClientRect().top;
  const offset =
    anchor.getBoundingClientRect().top -
    containerTop +
    scrollContainer.scrollTop;
  const reduceMotion = window.matchMedia(
    "(prefers-reduced-motion: reduce)",
  ).matches;
  onJump?.();
  scrollContainer.scrollTo({
    top: Math.max(0, offset - 16),
    behavior: reduceMotion ? "auto" : "smooth",
  });
  queryNav.activeId = id;
}

/**
 * 注册消息区节点并开始跟踪。返回解绑函数，由 `MessageList` 的 `$effect` 收尾。
 */
export function attachQueryNav(args: {
  scrollContainer: HTMLElement;
  messageContent: HTMLElement;
  onJump: () => void;
}): () => void {
  scrollContainer = args.scrollContainer;
  messageContent = args.messageContent;
  onJump = args.onJump;

  const resizeObserver = new ResizeObserver(scheduleCollectAnchors);
  resizeObserver.observe(args.messageContent);
  args.scrollContainer.addEventListener("scroll", scheduleUpdateActiveQuery, {
    passive: true,
  });
  scheduleCollectAnchors();

  return () => {
    resizeObserver.disconnect();
    args.scrollContainer.removeEventListener(
      "scroll",
      scheduleUpdateActiveQuery,
    );
    if (measureFrame !== null) cancelAnimationFrame(measureFrame);
    if (updateFrame !== null) cancelAnimationFrame(updateFrame);
    measureFrame = null;
    updateFrame = null;
    anchors = new Map();
    scrollContainer = null;
    messageContent = null;
    onJump = null;
    queryNav.activeId = null;
  };
}
