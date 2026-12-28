<script lang="ts">
  import { getActiveSession, streamingMessages } from "../../state.svelte";
  import {
    scrollToMessageRequest,
    clearScrollToMessageRequest,
  } from "../../state.svelte";
  import { onMount, onDestroy, untrack } from "svelte";
  import { ArrowDown } from "lucide-svelte";
  import ActivityBubbles from "./ActivityBubbles.svelte";
  import { isActiveSessionPhase } from "../../session-phase";
  import StreamStatusLine from "./StreamStatusLine.svelte";
  import DisplayItemList from "./DisplayItemList.svelte";
  import { DisplayItemProjection } from "./display-items";
  import { guiPreferences } from "../../settings.svelte";
  import QueryNavigator from "./QueryNavigator.svelte";
  import { railVisible } from "../../session-rail.svelte";
  import MessageListSkeleton from "./MessageListSkeleton.svelte";
  import SearchBar from "./SearchBar.svelte";
  import { userQueryMarkers } from "./query-navigator";
  import {
    clampActiveIndex,
    findMatches,
    stepActiveIndex,
    type SearchMatch,
  } from "./message-search";
  import {
    clearSearchHighlight,
    highlightOccurrence,
  } from "./search-highlight";
  import { hasOpenModal } from "../../modal-stack";
  import { tick } from "svelte";
  import {
    loadLatestMessages,
    loadOlderMessages,
    loadUntilMessageLoaded,
  } from "../../session";
  import type { ActivityGroupOverride } from "./activity-expansion";

  const activeSession = $derived(getActiveSession());
  const displayItemProjection = new DisplayItemProjection();
  const displaySections = $derived.by(() => {
    if (!activeSession) {
      return { stableItems: [], dynamicItems: [], tailMessages: [] };
    }
    return displayItemProjection.update(
      activeSession.id,
      activeSession.messages,
      activeSession.message_rewrite_revision,
      streamingMessages[activeSession.id] ?? [],
      activeSession.phase === "streaming",
    );
  });
  const displayMessages = $derived(displaySections.tailMessages);
  let activityExpansionOverrides = $state<
    Record<string, ActivityGroupOverride>
  >({});
  const dynamicHasActivityGroup = $derived(
    displaySections.dynamicItems.some((item) => item.type === "action_group"),
  );
  const queryMarkers = $derived(
    userQueryMarkers(activeSession?.messages ?? []),
  );
  // Initial history not fetched yet: keep the chat column mounted but show
  // a skeleton instead of a blank pane.
  const messagesLoading = $derived(
    !!activeSession &&
      !activeSession.messages_loaded &&
      activeSession.messages.length === 0 &&
      (streamingMessages[activeSession.id]?.length ?? 0) === 0,
  );

  let scrollContainer = $state<HTMLDivElement | null>(null);
  let messageContent = $state<HTMLDivElement | null>(null);
  let isNearBottom = $state(true);

  // ── Bottom pinning ──────────────────────────────────────────────────
  // `pinned` is a geometric contract: while set, the ResizeObserver glues
  // the view to the bottom through ANY layout change — stream growth,
  // activity-group collapse, deferred rendering (code highlight, mermaid,
  // images, late history), sibling bars squeezing the scroller. The pin
  // has no timer and never expires on its own.
  //
  // The pin is released only by positive evidence of user intent:
  //   · input channel — wheel-up, a touch drag toward older messages,
  //     page-up keys. These fire before any movement and can never be
  //     produced by clamps or programmatic scrolls;
  //   · geometry-gated movement — the fallback for input the channel
  //     cannot see (scrollbar drags): scroll movement counts as intent
  //     ONLY while (scrollHeight, clientHeight) matches the last observed
  //     state. Browser clamps are *caused* by geometry changes, so
  //     movement measured across one is an echo, not intent.
  //
  // Scroll events alone never carry intent: they dispatch asynchronously
  // but read live geometry, so a clamp echo observed after a regrowth is
  // indistinguishable from a user scrolling up. Treating it as intent
  // kills the pin exactly when the layout is busiest (run-end collapse,
  // entry churn) — the failure this design replaces.
  //
  // Engagement: session entry (navigation — honored regardless of the
  // autoScroll preference), a sent user message, the jump button, and,
  // only with the preference on, scrolling back onto the bottom. With
  // the preference off an engagement holds through layout churn but
  // releases on genuinely new content (the live-tail signature below).
  let pinned = $state(true);
  // Geometry baseline of the intent classifier: the (scrollTop,
  // scrollHeight, clientHeight) triple at the last explained state.
  // Programmatic scrolls re-sync it up front so their echo events read as
  // no-movement; movement measured across a geometry change is a clamp
  // echo, not intent (see onScroll).
  const geomBaseline = { scrollTop: 0, scrollHeight: 0, clientHeight: 0 };
  function syncGeomBaseline() {
    if (!scrollContainer) return;
    geomBaseline.scrollTop = scrollContainer.scrollTop;
    geomBaseline.scrollHeight = scrollContainer.scrollHeight;
    geomBaseline.clientHeight = scrollContainer.clientHeight;
  }
  let releaseSignature: string | null = null;
  let releaseAfterLoad = false;
  let suppressReengageUntil = 0;
  const REENGAGE_SUPPRESS_MS = 800;

  // Last RO-observed geometry change; gates the intent classifier below.
  // A sub-frame height dip at the bottom can clamp scrollTop and recover
  // in the same layout cycle — invisible to the baseline triple — and its
  // late scroll echo would read as upward intent. The settle window keeps
  // such echoes inert; real input still releases via wheel/touch/keys.
  let lastGeometryChangeAt = 0;
  const GEOMETRY_SETTLE_MS = 150;
  function geometryRecentlyChanged() {
    return performance.now() - lastGeometryChangeAt < GEOMETRY_SETTLE_MS;
  }

  // Browser scroll measurements are expressed in CSS pixels. Keep these
  // named so layout styling can continue to use the Tailwind/rem scale.
  const NEAR_BOTTOM_THRESHOLD = 80;
  const LEAVE_BOTTOM_THRESHOLD = 120;

  function distanceFromBottom() {
    if (!scrollContainer) return 0;
    const { scrollTop, scrollHeight, clientHeight } = scrollContainer;
    return Math.max(0, scrollHeight - scrollTop - clientHeight);
  }

  // Identity of the genuinely-newest content: the live buffer's size plus
  // the tail message's identity, block count, and text volume. Layout
  // churn (highlight, mermaid, images) and history prepends never change
  // it; a new streamed chunk or message always does.
  const liveTailSignature = $derived.by(() => {
    const session = activeSession;
    if (!session) return "";
    const streaming = streamingMessages[session.id] ?? [];
    const last = streaming.at(-1) ?? session.messages.at(-1);
    if (!last) return `${streaming.length}:-`;
    let volume: string;
    switch (last.type) {
      case "tool":
        volume = `${last.arguments.length}:${blocksVolume(last.result)}`;
        break;
      case "error":
        volume = `1:${last.content.length}`;
        break;
      default:
        volume = blocksVolume(last.content);
    }
    return `${streaming.length}:${last.id}:${volume}`;
  });

  function blocksVolume(blocks: unknown): string {
    if (!Array.isArray(blocks)) return "0:0";
    let chars = 0;
    for (const block of blocks) {
      if (typeof block?.text === "string") chars += block.text.length;
      if (typeof block?.thinking === "string") chars += block.thinking.length;
    }
    return `${blocks.length}:${chars}`;
  }

  // With the follow preference off, an engaged pin holds through layout
  // churn but releases causally on genuinely new content — the only
  // automatic release. With the preference on there is no automatic
  // release at all: the pin ends only via user intent or an in-app jump.
  $effect(() => {
    // Toggling the preference on disarms a release captured while it was
    // off; toggling it off arms nothing until the next engagement.
    if (guiPreferences.chat.autoScroll) {
      releaseAfterLoad = false;
      releaseSignature = null;
      return;
    }
    const signature = liveTailSignature;
    if (releaseAfterLoad) {
      // Arm only once the history (and with it the tail) actually exists:
      // capturing earlier would release the moment the initial load
      // creates the tail, landing the entry at the top of the session.
      if (!activeSession?.messages_loaded) return;
      releaseAfterLoad = false;
      releaseSignature = signature;
      return;
    }
    if (releaseSignature === null || signature === releaseSignature) return;
    releasePin();
  });

  function engagePin() {
    pinned = true;
    // Untracked reads: engagePin runs inside effects (entry, sent-message)
    // that must not re-fire when the preference or load state changes —
    // re-firing would yank a user reading older messages to the bottom.
    const autoScroll = untrack(() => guiPreferences.chat.autoScroll);
    const historyLoaded = untrack(
      () => activeSession?.messages_loaded ?? false,
    );
    releaseSignature =
      autoScroll || !historyLoaded ? null : untrack(() => liveTailSignature);
    releaseAfterLoad = !autoScroll && !historyLoaded;
  }

  function releasePin() {
    pinned = false;
    releaseSignature = null;
    releaseAfterLoad = false;
  }

  // ── Paginated history (older pages above the loaded window) ──────────
  // 前插发生在列表上方：以当前视口顶部可见的 `[data-message-id]` 元素为锚点，
  // 前插完成后把该元素拉回原来的屏幕偏移（用 += 调整差值，加载期间用户自己滚过、
  // 或下方流式内容增长都不会把视口带偏）；锚点元素不在 DOM 时退回 scrollHeight 差值。
  const SEARCH_PAGE_LIMIT = 300;
  interface ScrollAnchor {
    id: string | null;
    offset: number;
    fallbackTop: number;
    fallbackHeight: number;
  }

  function captureScrollAnchor(): ScrollAnchor | null {
    const container = scrollContainer;
    const content = messageContent;
    if (!container || !content) return null;
    const containerRect = container.getBoundingClientRect();
    const fallbackTop = container.scrollTop;
    const fallbackHeight = container.scrollHeight;
    const nodes = content.querySelectorAll<HTMLElement>("[data-message-id]");
    for (const el of nodes) {
      const rect = el.getBoundingClientRect();
      if (rect.bottom > containerRect.top) {
        const id = el.getAttribute("data-message-id");
        if (id) {
          return {
            id,
            offset: rect.top - containerRect.top,
            fallbackTop,
            fallbackHeight,
          };
        }
      }
    }
    return { id: null, offset: 0, fallbackTop, fallbackHeight };
  }

  function restoreScrollAnchor(anchor: ScrollAnchor | null) {
    const container = scrollContainer;
    if (!container || !anchor) return;
    if (anchor.id) {
      const el = messageContent?.querySelector<HTMLElement>(
        `[data-message-id="${CSS.escape(anchor.id)}"]`,
      );
      if (el) {
        const newOffset =
          el.getBoundingClientRect().top -
          container.getBoundingClientRect().top;
        container.scrollTop += newOffset - anchor.offset;
        return;
      }
    }
    container.scrollTop =
      anchor.fallbackTop + (container.scrollHeight - anchor.fallbackHeight);
  }

  function maybeAutoLoadOlder() {
    const session = activeSession;
    if (
      !guiPreferences.chat.paginateHistory ||
      !scrollContainer ||
      !session ||
      messagesLoading ||
      !session.history_cursor ||
      session.history_loading_older ||
      hasOpenModal()
    ) {
      return;
    }
    // 两条路：1) 内容还没撑满一屏（例如折叠后很矮的工具组），先把上方历史补到铺满容器；
    // 2) 用户已离开底部跟随（!pinned）并滚到顶部附近（滚轮/拖滚动条/触摸/键盘均可落到此处）。
    const underfilled =
      scrollContainer.scrollHeight <= scrollContainer.clientHeight + 1;
    if (underfilled || (!pinned && scrollContainer.scrollTop < 200)) {
      void handleLoadOlder(underfilled && pinned);
    }
  }

  // keepPin 仅用于欠屏补高且原本就在底部跟随的场景；手动翻页/上滚翻页保持锚点不释放跟随。
  async function handleLoadOlder(keepPin = false) {
    const session = activeSession;
    if (
      !guiPreferences.chat.paginateHistory ||
      !session ||
      session.history_loading_older ||
      !session.history_cursor
    ) {
      return;
    }
    const sessionId = session.id;
    if (!keepPin) {
      releasePin();
      isNearBottom = false;
    }
    const anchor = captureScrollAnchor();
    try {
      await loadOlderMessages(sessionId);
    } catch (e) {
      console.error("Failed to load older messages:", e);
      return;
    }
    await tick();
    if (activeSession?.id === sessionId) {
      // 在飞期间用户若滚回底部重新建立了 pin，则直接吸底；否则按前插前元素锚点复原阅读位置。
      if (pinned) {
        glueToBottom();
      } else {
        restoreScrollAnchor(anchor);
        syncGeomBaseline();
      }
    }
  }

  // ── Find in chat (⌘F) ──────────────────────────────────────────────
  // Data-level match counting over the session's message text (cheap,
  // covers collapsed blocks); the active match is highlighted through
  // the CSS Custom Highlight API — a Range registry, not DOM mutation —
  // so streaming re-renders never fight wrapper elements. Navigation
  // jumps are explicit user intent, so they release the bottom pin.
  let searchOpen = $state(false);
  let searchQuery = $state("");
  let searchActiveIndex = $state(0);
  let searchFocusTick = $state(0);
  let searchRestoreFocus: HTMLElement | null = null;
  // 销毁后置位：tick 回调落地时不再碰高亮注册表（detached DOM 上的
  // range 不可见，但语义上属于泄漏）。
  let searchEffectsDead = false;
  onDestroy(() => {
    searchEffectsDead = true;
  });
  const searchMatches = $derived(
    findMatches(
      [
        ...(activeSession?.messages ?? []),
        // 流式中的最新消息在 stop 前不入 messages，但屏上可见——
        // 并入搜索，否则流式中最新回复计 0/0、run 结束计数突变。
        ...(activeSession ? (streamingMessages[activeSession.id] ?? []) : []),
      ],
      searchQuery,
    ),
  );
  const searchActiveClamped = $derived(
    clampActiveIndex(searchActiveIndex, searchMatches.length),
  );

  // ⌘F searches should cover the whole transcript, not just the loaded
  // window: once a non-empty query is open (and pagination is on), page
  // older history in behind the scenes until the cursor runs out or the
  // search closes/changes. Each batch restores the viewport anchor so
  // background prepends never shove the user's reading position around.
  $effect(() => {
    const open = searchOpen;
    const q = searchQuery.trim();
    const sessionId = activeSession?.id;
    const paginate = guiPreferences.chat.paginateHistory;
    if (!open || !q || !sessionId || !paginate) return;
    let cancelled = false;
    const timer = setTimeout(() => {
      const run = async () => {
        for (let batch = 0; batch < 2000 && !cancelled; batch++) {
          const hasCursor = untrack(() => {
            const s = getActiveSession();
            return !!s && s.id === sessionId && !!s.history_cursor;
          });
          if (!hasCursor) return;

          const anchor = captureScrollAnchor();
          const { prevCount, currentMatch } = untrack(() => {
            const list = searchMatches;
            const idx = clampActiveIndex(searchActiveIndex, list.length);
            return {
              prevCount: list.length,
              currentMatch: list.length > 0 ? list[idx] : null,
            };
          });
          let failed = false;
          try {
            await loadOlderMessages(sessionId, SEARCH_PAGE_LIMIT);
          } catch (e) {
            console.error("Failed to load older messages for search:", e);
            failed = true;
          }
          // `searchMatches` 是纯数据派生，session.messages 前插后此处已能读到新列表。
          const after = untrack(() => ({
            list: searchMatches,
            index: searchActiveIndex,
          }));
          if (!cancelled && currentMatch) {
            const nextIdx = after.list.findIndex(
              (m) =>
                m.message_id === currentMatch.message_id &&
                m.occurrence === currentMatch.occurrence,
            );
            if (nextIdx >= 0) searchActiveIndex = nextIdx;
          }
          const foundFirstFromEmpty =
            !cancelled && prevCount === 0 && after.list.length > 0;
          await tick();
          if (!cancelled && activeSession?.id === sessionId) {
            if (foundFirstFromEmpty && after.list.length > 0) {
              // 初始 0 匹配时 `searchActiveIndex` 本来就是 0（没变），跳转 effect 不会重跑；
              // 这里直接滚到新出现的第一批匹配中的当前项，并同步 lastJumpKey 防二次跳。
              const m =
                after.list[clampActiveIndex(after.index, after.list.length)];
              lastJumpKey = `${m.message_id}#${m.occurrence}`;
              scrollToMatch(m);
            } else {
              restoreScrollAnchor(anchor);
              syncGeomBaseline();
            }
          }
          if (failed) return;
        }
      };
      void run();
    }, 200);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  });

  function openSearch() {
    if (!activeSession) return;
    if (searchOpen) {
      searchFocusTick += 1;
      return;
    }
    searchRestoreFocus =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    searchActiveIndex = 0;
    lastJumpKey = "";
    searchOpen = true;
  }

  function closeSearch() {
    searchOpen = false;
    searchQuery = "";
    searchActiveIndex = 0;
    clearSearchHighlight();
    searchRestoreFocus?.focus();
    searchRestoreFocus = null;
  }

  /** 清-再-设：定位失败（折叠、markdown 重排、显示层剥掉的标记等
   *  使 DOM 与数据计数不齐）时保持「无高亮」，绝不留上一轮的残影。 */
  function paintActiveMatch(match: SearchMatch | undefined) {
    clearSearchHighlight();
    if (!match || !messageContent) return;
    const el = messageContent.querySelector<HTMLElement>(
      `[data-message-id="${match.message_id}"]`,
    );
    if (!el) return;
    // Raw query, not trimmed: counting (findMatches) and locating must agree.
    highlightOccurrence(el, searchQuery, match.occurrence);
  }

  function scrollToMatch(match: SearchMatch | undefined) {
    if (!match || !messageContent || !scrollContainer) {
      clearSearchHighlight();
      return;
    }
    const el = messageContent.querySelector<HTMLElement>(
      `[data-message-id="${match.message_id}"]`,
    );
    if (!el) {
      clearSearchHighlight();
      return;
    }
    handleQueryJump(); // a jump is deliberate navigation: release the pin
    const containerTop = scrollContainer.getBoundingClientRect().top;
    const offset =
      el.getBoundingClientRect().top - containerTop + scrollContainer.scrollTop;
    const reduceMotion = window.matchMedia(
      "(prefers-reduced-motion: reduce)",
    ).matches;
    scrollContainer.scrollTo({
      top: Math.max(0, offset - 96),
      behavior: reduceMotion ? "auto" : "smooth",
    });
    paintActiveMatch(match);
  }

  // Jump on query edits (reset to the first match) and on explicit
  // next/previous steps — but NOT on match-count churn from streaming or
  // background history prepends (the loop keeps `searchActiveIndex` on the
  // same match; `lastJumpKey` dedupes by match identity rather than index).
  let searchLastQuery = "";
  let lastJumpKey = "";
  $effect(() => {
    if (searchQuery !== searchLastQuery) {
      searchLastQuery = searchQuery;
      searchActiveIndex = 0;
      lastJumpKey = "";
    }
  });
  $effect(() => {
    if (!searchOpen) return;
    const query = searchQuery;
    const index = searchActiveIndex;
    const matches = untrack(() => searchMatches);
    if (!query.trim() || matches.length === 0) {
      lastJumpKey = "";
      clearSearchHighlight();
      return;
    }
    const match = matches[clampActiveIndex(index, matches.length)];
    const key = `${match.message_id}#${match.occurrence}`;
    if (key === lastJumpKey) return;
    lastJumpKey = key;
    void tick().then(() => {
      // 回调落地时搜索可能已关、查询可能已改——过期跳转一律作废，
      // 否则关闭/换词后又被旧回调重新画上高亮。
      if (searchEffectsDead || !searchOpen || searchQuery !== query) return;
      scrollToMatch(match);
    });
  });

  // 流式重渲染会替换活动 range 指向的 text node，旧 range 失锚（有的
  // 引擎直接丢弃、有的画出残缺/残影）。搜索开着时内容一变就把当前匹
  // 配的高亮重贴到活 DOM——只重贴不滚动，阅读位置不受流式刷新打扰。
  $effect(() => {
    if (!searchOpen) return;
    const query = searchQuery;
    const index = searchActiveIndex;
    const matches = searchMatches; // tracked：内容 churn 时重贴
    if (!query.trim() || matches.length === 0) {
      clearSearchHighlight();
      return;
    }
    const match = matches[clampActiveIndex(index, matches.length)];
    void tick().then(() => {
      if (searchEffectsDead || !searchOpen || searchQuery !== query) return;
      paintActiveMatch(match);
    });
  });

  // 纯 DOM 层的换树（代码块语法高亮异步完成、mermaid 渲染等）不改数
  // 据，上面两个数据驱动的 effect 都看不到。实测（WKWebView）：失锚的
  // range 被引擎收编成容器边界的空 range，高亮从代码块里消失；用户报
  // 告关闭搜索后高亮仍残留——疑为引擎对无效 range 的删除不做重绘失
  // 效（规范上 delete 应立即停画，此点未做像素级验证）。搜索开着时对
  // 正文子树挂 MutationObserver，DOM 一变就把活动匹配重贴回活节点
  // （每帧最多一次，只重贴不滚动），使关闭时的清除始终作用在有效
  // range 上。
  $effect(() => {
    if (!searchOpen || !messageContent) return;
    const root = messageContent;
    let frame: number | null = null;
    const observer = new MutationObserver(() => {
      if (frame !== null) return;
      frame = requestAnimationFrame(() => {
        frame = null;
        if (searchEffectsDead || !searchOpen) return;
        const query = untrack(() => searchQuery);
        const matches = untrack(() => searchMatches);
        if (!query.trim() || matches.length === 0) return;
        const match =
          matches[
            clampActiveIndex(
              untrack(() => searchActiveIndex),
              matches.length,
            )
          ];
        paintActiveMatch(match);
      });
    });
    observer.observe(root, { childList: true, subtree: true });
    return () => {
      observer.disconnect();
      if (frame !== null) cancelAnimationFrame(frame);
    };
  });

  function stepSearch(delta: 1 | -1) {
    searchActiveIndex = stepActiveIndex(
      searchActiveClamped,
      searchMatches.length,
      delta,
    );
  }

  // Switching sessions closes the find bar with the view it searched.
  let searchSessionId: string | null = null;
  $effect(() => {
    const id = activeSession?.id ?? null;
    if (id !== searchSessionId) {
      searchSessionId = id;
      if (searchOpen) closeSearch();
    }
  });

  function scrollToBottomNow(behavior: "instant" | "smooth" = "instant") {
    if (!scrollContainer) return;
    if (behavior === "instant") {
      scrollContainer.scrollTop = scrollContainer.scrollHeight;
    } else {
      scrollContainer.scrollTo({
        top: scrollContainer.scrollHeight,
        behavior,
      });
    }
    // Sync the intent baseline: the resulting scroll events then read as
    // no-movement against unchanged geometry — inert to the classifier.
    syncGeomBaseline();
    isNearBottom = true;
  }

  // Glue = assert the bottom, then verify. WKWebView can defer or clobber
  // a programmatic scrollTop assignment issued during resize churn (its
  // RO/scroll-event ordering differs from test engines), so one assignment
  // is not guaranteed to land. Re-assert on following frames until the
  // bottom actually holds — bounded by retry count, not time heuristics;
  // any further resize re-fires the RO glue and starts a fresh chain.
  const GLUE_MAX_RETRIES = 4;
  let glueRetryCount = 0;
  let glueVerifyFrame: number | null = null;
  function scheduleGlueVerify() {
    if (glueVerifyFrame !== null) cancelAnimationFrame(glueVerifyFrame);
    glueVerifyFrame = requestAnimationFrame(() => {
      glueVerifyFrame = null;
      if (!pinned || !scrollContainer) return;
      if (distanceFromBottom() <= 2) return;
      if (glueRetryCount >= GLUE_MAX_RETRIES) return;
      glueRetryCount += 1;
      scrollToBottomNow();
      scheduleGlueVerify();
    });
  }
  function glueToBottom() {
    scrollToBottomNow();
    glueRetryCount = 0;
    scheduleGlueVerify();
  }

  // Classify scroll movement as user intent ONLY against stable geometry:
  // movement measured across a geometry change or inside the settle window
  // is a clamp echo; movement with unchanged (scrollHeight, clientHeight)
  // can only be a real scroll.
  function onScroll() {
    if (!scrollContainer) return;
    const scrollTop = scrollContainer.scrollTop;
    const geomChanged =
      scrollContainer.scrollHeight !== geomBaseline.scrollHeight ||
      scrollContainer.clientHeight !== geomBaseline.clientHeight;
    const movedUp = scrollTop < geomBaseline.scrollTop - 1;
    const movedDown = scrollTop > geomBaseline.scrollTop + 1;
    const distance = distanceFromBottom();
    isNearBottom = distance <= NEAR_BOTTOM_THRESHOLD;
    // Pinned + moved up while the gate can't vouch for the movement = a
    // clamp echo: real input releases via wheel/touch/keys before its
    // scroll events arrive. No resize may follow to re-arm the glue, so
    // re-assert the bottom from the echo itself. Note the distance says
    // nothing here: a collapse-then-regrow echo can displace thousands
    // of px, indistinguishable from a scrollbar drag by geometry alone.
    const clampEchoRepair = pinned && movedUp && distance > 2;
    if (!geomChanged) {
      // An echo moving down lands on the bottom anyway — no window needed.
      if (movedDown && distance <= NEAR_BOTTOM_THRESHOLD && canReengage()) {
        engagePin();
      } else if (!geometryRecentlyChanged()) {
        if (movedUp && distance > LEAVE_BOTTOM_THRESHOLD) releasePin();
      } else if (clampEchoRepair) {
        glueToBottom();
      }
    } else if (clampEchoRepair) {
      glueToBottom();
    }
    syncGeomBaseline();
    maybeAutoLoadOlder();
  }

  // A return to the bottom counts as deliberate only with the follow
  // preference on and outside an in-app jump's suppression window.
  function canReengage() {
    return (
      !pinned &&
      guiPreferences.chat.autoScroll &&
      !scrollToMessageRequest.messageId &&
      Date.now() > suppressReengageUntil
    );
  }

  function isVerticallyScrollable(node: HTMLElement): boolean {
    const { overflowY } = getComputedStyle(node);
    return (
      (overflowY === "auto" || overflowY === "scroll") &&
      node.scrollHeight > node.clientHeight + 1
    );
  }

  // Would a nested vertical scroller (tool output, thinking block) consume
  // this wheel before the page? Then it is not leaving the bottom.
  function wheelConsumedByNested(event: WheelEvent, upward: boolean): boolean {
    for (const node of event.composedPath()) {
      if (node === scrollContainer) break;
      if (!(node instanceof HTMLElement)) continue;
      if (!isVerticallyScrollable(node)) continue;
      if (
        upward
          ? node.scrollTop > 1
          : node.scrollTop < node.scrollHeight - node.clientHeight - 1
      )
        return true;
    }
    return false;
  }

  // Input-channel intent: fires before any movement, and clamps or
  // programmatic scrolls can never produce it. Release eagerly here so the
  // user is never trapped while the geometry gate above skips a few frames
  // of classification during heavy layout churn.
  function onWheel(event: WheelEvent) {
    if (Math.abs(event.deltaX) >= Math.abs(event.deltaY)) return;
    if (event.deltaY < -2) {
      if (!pinned || wheelConsumedByNested(event, true)) return;
      releasePin();
      return;
    }
    // Pushing into the bottom is a deliberate return, even when there is
    // no movement left to classify (a collapse may have clamped the user
    // onto the bottom while unpinned).
    if (
      event.deltaY > 2 &&
      distanceFromBottom() <= NEAR_BOTTOM_THRESHOLD &&
      canReengage() &&
      !wheelConsumedByNested(event, false)
    )
      engagePin();
  }

  let touchStartY: number | null = null;
  let touchNestedScroller: HTMLElement | null = null;
  function onTouchStart(event: TouchEvent) {
    touchStartY = event.touches[0]?.clientY ?? null;
    touchNestedScroller = null;
    for (const node of event.composedPath()) {
      if (node === scrollContainer) break;
      if (!(node instanceof HTMLElement)) continue;
      if (isVerticallyScrollable(node)) {
        touchNestedScroller = node;
        break;
      }
    }
  }
  function onTouchMove(event: TouchEvent) {
    if (!pinned || touchStartY === null) return;
    const y = event.touches[0]?.clientY;
    if (y === undefined || y - touchStartY <= 12) return;
    // Finger travels down: the content reveals older messages above —
    // unless a nested scroller with upward room (tool output, thinking
    // block) is consuming the gesture instead of the page.
    if (touchNestedScroller && touchNestedScroller.scrollTop > 1) return;
    releasePin();
  }

  // Would the key scroll this list? Only when focus is on the page body
  // or inside the list itself — not when another scroller (popover,
  // panel) or an editable field owns the key.
  function keyTargetsList(event: KeyboardEvent): boolean {
    const target = event.target;
    if (target === document.body || target === document.documentElement)
      return true;
    if (!(target instanceof HTMLElement)) return false;
    if (target.closest("input, textarea, select, [contenteditable]"))
      return false;
    // The key scrolls the nearest scrollable ancestor of the focus.
    for (let el: HTMLElement | null = target; el; el = el.parentElement) {
      if (!isVerticallyScrollable(el)) continue;
      return el === scrollContainer;
    }
    return false;
  }

  function handleQueryJump() {
    releasePin();
    isNearBottom = false;
    // The jump's smooth glide may land near the bottom; it is not a
    // deliberate return.
    suppressReengageUntil = Date.now() + REENGAGE_SUPPRESS_MS;
  }

  export function scrollToBottom() {
    engagePin();
    // In a quiet layout this glides; while streaming, the RO glue's
    // instant asserts preempt it within a frame — the end state (bottom,
    // pinned) is identical either way.
    scrollToBottomNow("smooth");
  }

  // Session entry is explicit navigation: land on the latest message and
  // hold through deferred rendering, regardless of the autoScroll
  // preference. No timer — the hold ends on user intent, an in-app jump,
  // or (with the preference off) genuinely new content.
  $effect(() => {
    const id = activeSession?.id;
    if (!id || !scrollContainer) return;
    engagePin();
    glueToBottom();
  });

  // A sent user message is an explicit request to resume following the
  // latest output, even when the user was previously reading older
  // messages. Gate on the message id: `session.messages` also grows on
  // mid-run appends (retries, errors, the run-end flush), and those must
  // not re-pin — only a user scroll (or a new user message) does.
  let lastSeenUserMessageId: string | null = null;
  $effect(() => {
    if (guiPreferences.chat.paginateHistory) return;
    const session = activeSession;
    const latestUserMessage = session?.messages.findLast(
      (message) => message.type === "user",
    );
    if (!session || !latestUserMessage || !scrollContainer) return;
    if (latestUserMessage.id === lastSeenUserMessageId) return;
    lastSeenUserMessageId = latestUserMessage.id;
    engagePin();
    glueToBottom();
  });

  // A sent user message appended at the tail is an explicit request to resume
  // following the latest output. Watch only `messages.at(-1)` so prepending older
  // pages (which never changes the last element) can never re-engage the pin —
  // e.g. when the initial tail page was all assistant/tool rows and had zero
  // `type === "user"` items, later prepending a `user` must not pull to bottom.
  let lastTailMessageId: string | null = null;
  $effect(() => {
    if (!guiPreferences.chat.paginateHistory) return;
    const session = activeSession;
    const tail = session?.messages.at(-1);
    if (!session || !scrollContainer) return;
    const tailId = tail?.id ?? null;
    if (tailId === lastTailMessageId) return;
    lastTailMessageId = tailId;
    if (tail?.type === "user") {
      engagePin();
      glueToBottom();
    }
  });

  // 偏好开关模式与当前窗口模式不一致时，重拉对应模式的尾页/全量对齐（开关在互斥的设置页里改，
  // 切回 chat 重挂载时本 effect 立即生效，无需手动切会话）。初次未加载完交给 hydrateSession。
  // 失败有限重试两次，避免失败后一直停在错误模式的窗口上。
  $effect(() => {
    const enabled = guiPreferences.chat.paginateHistory;
    const s = activeSession;
    if (!s || !s.messages_loaded || s.history_paginated === enabled) return;
    const sessionId = s.id;
    let cancelled = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    const run = async (attempt: number) => {
      try {
        await loadLatestMessages(sessionId);
      } catch (e) {
        console.error(
          "Failed to align history window with pagination setting:",
          e,
        );
        if (!cancelled && attempt < 2) {
          retryTimer = setTimeout(() => void run(attempt + 1), 1000);
        }
      }
    };
    void run(0);
    return () => {
      cancelled = true;
      if (retryTimer !== undefined) clearTimeout(retryTimer);
    };
  });

  // Honor scroll-to-message requests (e.g. jumping from Favorites). The
  // request stays pending until the target renders (session switches load
  // messages asynchronously and event replays keep mutating the list), so
  // the actual scroll is debounced until the DOM settles; otherwise
  // bottom-pinning scrolls would cancel it. Expires after a few seconds.
  $effect(() => {
    if (guiPreferences.chat.paginateHistory) return;
    const id = scrollToMessageRequest.messageId;
    if (!id || !messageContent || !scrollContainer) return;
    // Re-run as rendered items change so late-arriving messages are found.
    void displaySections;
    if (Date.now() - scrollToMessageRequest.at > 8000) {
      clearScrollToMessageRequest();
      return;
    }
    const el = messageContent.querySelector(`[data-message-id="${id}"]`);
    if (!el) return;
    const container = scrollContainer;
    const timer = setTimeout(() => {
      if (scrollToMessageRequest.messageId !== id) return;
      clearScrollToMessageRequest();
      releasePin();
      isNearBottom = false;
      // The smooth glide below may pass near the bottom; it is not a
      // deliberate return.
      suppressReengageUntil = Date.now() + REENGAGE_SUPPRESS_MS;
      const containerTop = container.getBoundingClientRect().top;
      const offset =
        el.getBoundingClientRect().top - containerTop + container.scrollTop;
      const reduceMotion = window.matchMedia(
        "(prefers-reduced-motion: reduce)",
      ).matches;
      container.scrollTo({
        top: Math.max(0, offset - container.clientHeight / 3),
        behavior: reduceMotion ? "auto" : "smooth",
      });
      el.classList.add("message-flash");
      setTimeout(() => el.classList.remove("message-flash"), 1800);
    }, 400);
    return () => clearTimeout(timer);
  });

  // 只在开启分页时执行。请求绑定目标会话 `scrollToMessageRequest.sessionId`（或发起时当前会话）：
  // 当前激活会话不是目标会话时不往别的会话里翻历史；effect 追踪当前会话 id，切走即中止旧循环。
  $effect(() => {
    if (!guiPreferences.chat.paginateHistory) return;
    const id = scrollToMessageRequest.messageId;
    if (!id) return;
    void scrollToMessageRequest.at; // 重复点同一收藏也重启一次定位
    void scrollToMessageRequest.sessionId;
    const container = scrollContainer;
    const content = messageContent;
    if (!container || !content) return;
    const sessionId = activeSession?.id;
    if (!sessionId) return;
    const targetSessionId = scrollToMessageRequest.sessionId;
    if (targetSessionId && targetSessionId !== sessionId) {
      clearScrollToMessageRequest();
      return;
    }
    const ctrl = new AbortController();

    const run = async () => {
      try {
        const s = untrack(() => getActiveSession());
        if (s && s.id === sessionId && !s.messages.some((m) => m.id === id)) {
          const found = await loadUntilMessageLoaded(
            sessionId,
            id,
            ctrl.signal,
          );
          if (!found && !ctrl.signal.aborted) {
            if (scrollToMessageRequest.messageId === id) {
              clearScrollToMessageRequest();
            }
            return;
          }
        }
        if (ctrl.signal.aborted) return;

        const deadline = Date.now() + 5000;
        while (!ctrl.signal.aborted && Date.now() < deadline) {
          await tick();
          if (ctrl.signal.aborted) return;
          if (untrack(() => getActiveSession())?.id !== sessionId) {
            if (scrollToMessageRequest.messageId === id) {
              clearScrollToMessageRequest();
            }
            return;
          }
          const el = content.querySelector<HTMLElement>(
            `[data-message-id="${CSS.escape(id)}"]`,
          );
          if (el) {
            clearScrollToMessageRequest();
            releasePin();
            isNearBottom = false;
            // The smooth glide below may pass near the bottom; it is not a
            // deliberate return.
            suppressReengageUntil = Date.now() + REENGAGE_SUPPRESS_MS;
            const containerTop = container.getBoundingClientRect().top;
            const offset =
              el.getBoundingClientRect().top -
              containerTop +
              container.scrollTop;
            const reduceMotion = window.matchMedia(
              "(prefers-reduced-motion: reduce)",
            ).matches;
            container.scrollTo({
              top: Math.max(0, offset - container.clientHeight / 3),
              behavior: reduceMotion ? "auto" : "smooth",
            });
            el.classList.add("message-flash");
            setTimeout(() => el.classList.remove("message-flash"), 1800);
            return;
          }
          await new Promise((r) => setTimeout(r, 100));
        }
        if (!ctrl.signal.aborted) clearScrollToMessageRequest();
      } catch (e) {
        if (!ctrl.signal.aborted) {
          console.error("Failed to jump to message:", e);
          clearScrollToMessageRequest();
        }
      }
    };
    void run();
    return () => ctrl.abort();
  });

  onMount(() => {
    if (!messageContent || !scrollContainer) return;
    const container = scrollContainer;
    const resizeObserver = new ResizeObserver(() => {
      // Observe BOTH the content and the scroller: distance from bottom is a
      // function of (scrollHeight, clientHeight, scrollTop). Content changes
      // (stream chunks, group collapse) move scrollHeight, but sibling UI
      // below the list (permission/ask/queued bars appearing, window
      // resizes) moves clientHeight without touching the content — only
      // watching the content would leave those gaps un-pinned.
      //
      // While pinned, glue — through growth AND shrink, preference-
      // independent. While unpinned, only refresh the jump-button
      // visibility — and leave the classifier's geometry baseline alone,
      // so the clamp echo this resize queued still reads as "geometry
      // changed" when its scroll event runs.
      lastGeometryChangeAt = performance.now(); // feed the settle window
      if (pinned) glueToBottom();
      else isNearBottom = distanceFromBottom() <= NEAR_BOTTOM_THRESHOLD;
      maybeAutoLoadOlder();
    });
    resizeObserver.observe(messageContent);
    resizeObserver.observe(container);
    container.addEventListener("wheel", onWheel, { passive: true });
    container.addEventListener("touchstart", onTouchStart, { passive: true });
    container.addEventListener("touchmove", onTouchMove, { passive: true });
    function onWindowKeydown(event: KeyboardEvent) {
      // ⌘F / Ctrl+F: find in chat. Mirrors the palette's guards — never
      // open behind a modal, where the bar would be invisible yet still
      // capture typed text.
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
        if (!hasOpenModal() && activeSession) {
          event.preventDefault();
          openSearch();
        }
        return;
      }
      // Scroll keys toward older content are user intent too — when they
      // target this list.
      if (
        pinned &&
        (event.key === "PageUp" ||
          event.key === "Home" ||
          (event.key === " " && event.shiftKey)) &&
        keyTargetsList(event)
      )
        releasePin();
    }
    window.addEventListener("keydown", onWindowKeydown);
    return () => {
      resizeObserver.disconnect();
      container.removeEventListener("wheel", onWheel);
      container.removeEventListener("touchstart", onTouchStart);
      container.removeEventListener("touchmove", onTouchMove);
      window.removeEventListener("keydown", onWindowKeydown);
      clearSearchHighlight();
      if (glueVerifyFrame !== null) cancelAnimationFrame(glueVerifyFrame);
    };
  });
</script>

{#if activeSession}
  <div class="h-full flex flex-col">
    {#if searchOpen}
      <!-- 独立一行，不做浮层：浮层在顶居中会压 assistant 正文、在右
           上会压右对齐的用户气泡；占一行零遮挡。右侧 QueryNavigator
           滑轨在消息区垂直居中处，错开不冲突。 -->
      <div class="flex shrink-0 justify-end px-3 pt-2">
        <SearchBar
          bind:query={searchQuery}
          activeIndex={searchActiveClamped}
          total={searchMatches.length}
          focusTick={searchFocusTick}
          onNext={() => stepSearch(1)}
          onPrev={() => stepSearch(-1)}
          onClose={closeSearch}
        />
      </div>
    {/if}
    <div class="relative min-h-0 flex-1">
      <!-- Classic scrollbars (macOS w/ mouse, Windows) shrink the scroller's
           content box, so the centered message column sits half a scrollbar
           width off from the input column below. Symmetric gutters re-center
           it — only once the max-w-4xl (56rem) column actually binds; below
           that both columns are full-width and already aligned. -->
      <div
        bind:this={scrollContainer}
        onscroll={onScroll}
        class="h-full overflow-y-auto [overflow-anchor:none] @min-[56rem]:[scrollbar-gutter:stable_both-edges]"
      >
        <div
          bind:this={messageContent}
          class="mx-auto w-full max-w-4xl px-4 lg:px-6 pt-2 pb-4"
        >
          {#if messagesLoading}
            <MessageListSkeleton />
          {:else}
            <div class="flex flex-col gap-1.5">
              {#if guiPreferences.chat.paginateHistory && activeSession.history_cursor}
                <button
                  type="button"
                  class="self-center rounded-md border border-border bg-card px-3 py-1 text-xs text-muted-foreground shadow-sm transition-colors hover:bg-secondary hover:text-foreground disabled:opacity-60"
                  disabled={activeSession.history_loading_older}
                  aria-label="Load earlier messages"
                  onclick={() => void handleLoadOlder()}
                >
                  {activeSession.history_loading_older
                    ? "Loading earlier messages…"
                    : "Load earlier messages"}
                </button>
              {/if}
              <DisplayItemList
                items={displaySections.stableItems}
                session_id={activeSession.id}
                markLatest={!dynamicHasActivityGroup}
                expansionOverrides={activityExpansionOverrides}
              />
              <DisplayItemList
                items={displaySections.dynamicItems}
                session_id={activeSession.id}
                activityActive={isActiveSessionPhase(activeSession.phase)}
                expansionOverrides={activityExpansionOverrides}
              />
              {#if isActiveSessionPhase(activeSession.phase)}
                <StreamStatusLine
                  session={activeSession}
                  messages={displayMessages}
                />
              {/if}
            </div>
          {/if}
        </div>
      </div>
      <QueryNavigator
        {scrollContainer}
        {messageContent}
        queries={queryMarkers}
        onJump={handleQueryJump}
      />
      {#if !railVisible()}
        <ActivityBubbles />
      {/if}
      {#if !isNearBottom}
        <button
          type="button"
          onclick={scrollToBottom}
          class="absolute bottom-3 left-1/2 z-10 inline-flex h-8 w-8 -translate-x-1/2 items-center justify-center rounded-md border border-border bg-card text-muted-foreground shadow-md transition-colors hover:bg-secondary hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-1 focus-visible:ring-offset-background"
          aria-label="Jump to latest message"
          title="Jump to latest message"
        >
          <ArrowDown size={15} strokeWidth={2.25} />
        </button>
      {/if}
    </div>
  </div>
{:else}
  <div class="flex items-center justify-center h-full text-muted-foreground">
    No messages
  </div>
{/if}
