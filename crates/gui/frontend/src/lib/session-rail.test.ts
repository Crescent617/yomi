import { describe, expect, it } from "vitest";
import { railVisibleFor } from "./session-rail.svelte";

/**
 * 侧栏该不该出现只看两件事：用户选的三态 + 当前宽度够不够。
 * 这里把判定当纯函数测，组件里只剩调用。
 */
describe("railVisibleFor", () => {
  it("auto 跟着窗口宽度走", () => {
    expect(railVisibleFor("auto", true, true)).toBe(true);
    expect(railVisibleFor("auto", false, false)).toBe(false);
  });

  it("rail 在挤得下的宽度就常开", () => {
    expect(railVisibleFor("rail", false, true)).toBe(true);
  });

  it("rail 在太窄的窗口里退回气泡，别把聊天挤没", () => {
    expect(railVisibleFor("rail", false, false)).toBe(false);
  });

  it("bubbles 一律不用侧栏，宽度再宽也不出现", () => {
    expect(railVisibleFor("bubbles", true, true)).toBe(false);
  });
});
