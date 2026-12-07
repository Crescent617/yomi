/**
 * 会话右侧栏的显示方式与其宽度判定。
 *
 * - `auto`：宽屏出侧栏、窄屏留小气泡（默认）
 * - `rail`：强制侧栏（窗口窄到挤不下时仍退回气泡）
 * - `bubbles`：只用小气泡
 *
 * 两种显示方式互斥：气泡只在没有侧栏时挂载，展开时它的内容搬进侧栏
 * （`SessionRail`）。查询滑轨不参与这套切换，始终在消息区右缘。不展开时
 * 侧栏不占任何宽度。
 *
 * 三态存在 `guiPreferences.layout.session_rail` 里——选一次就记住，重启不再
 * 回到默认。
 */
import {
  guiPreferences,
  scheduleGuiPreferencesSave,
  type SessionRailMode,
} from "./settings.svelte";

export type { SessionRailMode };

/**
 * 自动模式的宽度门槛。
 *
 * 聊天列最宽 896px（`max-w-4xl`），窗口 1440 时扣掉会话列表和导航条，侧栏
 * 之后还剩约 870px，差不多就是这个列的宽度；再窄下去聊天列会被压扁，所以
 * 默认仍留小气泡。13–14 寸屏想让侧栏常开，选一次「Always show」即可。
 */
export const RAIL_MIN_VIEWPORT = 1440;
/** 强制侧栏时的下限：再窄聊天就没法看了，退回气泡。 */
export const RAIL_FORCE_MIN_VIEWPORT = 960;

const wideQuery =
  typeof window !== "undefined" && window.matchMedia
    ? window.matchMedia(`(min-width: ${RAIL_MIN_VIEWPORT}px)`)
    : null;
const forceableQuery =
  typeof window !== "undefined" && window.matchMedia
    ? window.matchMedia(`(min-width: ${RAIL_FORCE_MIN_VIEWPORT}px)`)
    : null;

export const viewportWide = $state({
  wide: wideQuery?.matches ?? false,
  forceable: forceableQuery?.matches ?? false,
});

wideQuery?.addEventListener("change", (event) => {
  viewportWide.wide = event.matches;
});
forceableQuery?.addEventListener("change", (event) => {
  viewportWide.forceable = event.matches;
});

/** 现在选的是哪一种显示方式。 */
export function railMode(): SessionRailMode {
  return guiPreferences.layout.session_rail;
}

/** 换一种显示方式，并记到设置里。 */
export function setRailMode(mode: SessionRailMode): void {
  guiPreferences.layout.session_rail = mode;
  scheduleGuiPreferencesSave();
}

/**
 * 「这个宽度下该不该出侧栏」。不读全局，方便直接测；组件里只调
 * [`railVisible`]。
 */
export function railVisibleFor(
  mode: SessionRailMode,
  wide: boolean,
  forceable: boolean,
): boolean {
  if (mode === "bubbles") return false;
  if (mode === "rail") return forceable;
  return wide;
}

/** 现在该不该出侧栏。 */
export function railVisible(): boolean {
  return railVisibleFor(railMode(), viewportWide.wide, viewportWide.forceable);
}
