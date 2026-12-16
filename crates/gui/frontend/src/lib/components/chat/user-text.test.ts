import { describe, expect, test } from "vitest";
import { parseUserText, userTextForHeight } from "./user-text";
import { parseSteerMessage } from "./steer-message";

describe("system reminder parser", () => {
  test("preserves text order around reminders", () => {
    expect(
      parseUserText(
        "before <system_reminder>keep this in mind</system_reminder> after",
      ),
    ).toEqual([
      { type: "text", content: "before " },
      { type: "system_reminder", content: "keep this in mind" },
      { type: "text", content: " after" },
    ]);
  });

  test("renders reminders inline across surrounding newlines", () => {
    expect(
      parseUserText(
        "before\n<system_reminder>remember</system_reminder>\nafter",
      ),
    ).toEqual([
      { type: "text", content: "before " },
      { type: "system_reminder", content: "remember" },
      { type: "text", content: " after" },
    ]);
  });

  test("excludes reminders from measured text", () => {
    expect(
      userTextForHeight(
        "short<system_reminder>very\nlong\nreminder</system_reminder>text",
      ),
    ).toBe("shorttext");
  });

  test("keeps an unmatched tag as text", () => {
    const text = "before <system_reminder>unfinished";
    expect(parseUserText(text)).toEqual([{ type: "text", content: text }]);
  });

  test("omits empty reminders", () => {
    expect(
      parseUserText("before<system_reminder> </system_reminder>after"),
    ).toEqual([
      { type: "text", content: "before" },
      { type: "text", content: "after" },
    ]);
  });

  test("hides channel context blocks and metadata header in bubbles", () => {
    const header =
      "[2026-12-07 12:39:22][from: 李华儒 (ou_1)][chat_id: oc_1][msg_id: om_1][platform: feishu]";
    const joined = `<recent_chat_history>\n别人的话\n</recent_chat_history><quoted_message>\n引用的内容\n</quoted_message>${header}\n看看 15 有没有必要 fix`;
    expect(userTextForHeight(joined)).toBe("看看 15 有没有必要 fix");
    expect(parseUserText(joined)).toEqual([
      { type: "text", content: "看看 15 有没有必要 fix" },
    ]);
  });

  test("keeps ordinary bracketed user lines without platform header tag", () => {
    const text = "[TODO][note]\n普通第一行";
    expect(parseUserText(text)).toEqual([{ type: "text", content: text }]);
  });

  test("hides comment thread history and single-line pure header", () => {
    const header =
      "[2026-12-07 12:39:22][from: 李华儒 (ou_1)][chat_id: oc_1][msg_id: om_1][platform: feishu][doc: docx:x]";
    const joined = `<comment_thread_history>\n早期评论\n</comment_thread_history>${header}\n评论正文`;
    expect(parseUserText(joined)).toEqual([
      { type: "text", content: "评论正文" },
    ]);
    expect(userTextForHeight(joined)).toBe("评论正文");

    // 纯图片普通消息的文本块只有一行身份头，正文为空。
    expect(parseUserText(header)).toEqual([]);
    expect(userTextForHeight(header)).toBe("");
    expect(
      userTextForHeight(
        `<recent_chat_history>\n闲聊\n</recent_chat_history>${header}`,
      ),
    ).toBe("");
  });

  test("parses steer blocks after parseSteerMessage in render order", () => {
    const header =
      "[2026-12-07 12:39:22][from: 李华儒 (ou_1)][chat_id: oc_1][msg_id: om_1][platform: feishu]";
    const raw = `[From User] <quoted_message>\n引用的内容\n</quoted_message>${header}\n插一句`;
    const parsed = parseSteerMessage(raw);
    expect(parsed.source).toEqual({ type: "user" });
    expect(parseUserText(parsed.content)).toEqual([
      { type: "text", content: "插一句" },
    ]);
    expect(userTextForHeight(parsed.content)).toBe("插一句");
  });
});
