import { describe, expect, it } from "vitest";
import {
  formatProjectInstruction,
  parseProjectInstruction,
} from "./project-instruction";

describe("project-instruction", () => {
  it("handles empty and plain-text instructions", () => {
    expect(parseProjectInstruction("")).toEqual({ paths: [], notes: "" });
    expect(parseProjectInstruction(null)).toEqual({ paths: [], notes: "" });
    expect(formatProjectInstruction([], "  ")).toBe("");

    const plain = "提交前必须跑 just ci";
    expect(parseProjectInstruction(plain)).toEqual({
      paths: [],
      notes: plain,
    });
    expect(formatProjectInstruction([], plain)).toBe(plain);
  });

  it("round-trips associated paths and notes", () => {
    const paths = [
      { path: "/repos/shared-ui", note: "共享组件库" },
      { path: "/repos/api", note: "" },
    ];
    const notes = "跨仓库改动先读 API 契约";
    const formatted = formatProjectInstruction(paths, notes);

    expect(formatted).toContain("## Associated Paths");
    expect(formatted).toContain("- `/repos/shared-ui` — 共享组件库");
    expect(formatted).toContain("- `/repos/api`\n");
    expect(formatted).toContain(notes);
    expect(parseProjectInstruction(formatted)).toEqual({ paths, notes });
  });

  it("sanitizes empty paths, multiline notes and backticks", () => {
    const formatted = formatProjectInstruction(
      [
        { path: "  ", note: "忽略我" },
        { path: "/tmp/a`b\n", note: "第一行\n第二行" },
      ],
      "",
    );
    expect(formatted).toContain("- `` /tmp/a`b `` — 第一行 第二行");
    expect(formatted).not.toContain("忽略我");
    expect(parseProjectInstruction(formatted).paths).toEqual([
      { path: "/tmp/a`b", note: "第一行 第二行" },
    ]);
  });

  it("falls back to raw notes when metadata JSON is broken", () => {
    const broken = "规则\n\n<!-- yomi:project-paths\n[{bad\n-->";
    expect(parseProjectInstruction(broken)).toEqual({
      paths: [],
      notes: broken,
    });
  });

  it("preserves user-written headings and markers inside notes across saves", () => {
    const notes =
      "说明里提到 <!-- yomi:project-paths\n不是元数据\n-->\n\n## Associated Paths\n- 用户手写段落\n- 第二条\n\n## Associated Paths\n- 第三个手写段";
    const paths = [{ path: "/tmp/gen", note: "生成项" }];
    const once = formatProjectInstruction(paths, notes);
    const parsed = parseProjectInstruction(once);
    expect(parsed).toEqual({ paths, notes });
    expect(formatProjectInstruction(parsed.paths, parsed.notes)).toBe(once);
  });

  it("handles notes starting with the marker and CRLF metadata blocks", () => {
    const paths = [{ path: "/tmp/gen", note: "生成项" }];
    const leadingNotes =
      '<!-- yomi:project-paths\n[{"path":"/notes/own"}]\n-->\n\n正文';
    const formatted = formatProjectInstruction(paths, leadingNotes);
    expect(parseProjectInstruction(formatted)).toEqual({
      paths,
      notes: leadingNotes,
    });

    const crlf =
      '规则\r\n\r\n## Associated Paths\r\n- `/tmp/win` — 说明\r\n\r\n<!-- yomi:project-paths\r\n[{"path":"/tmp/win","note":"说明"}]\r\n-->';
    expect(parseProjectInstruction(crlf)).toEqual({
      paths: [{ path: "/tmp/win", note: "说明" }],
      notes: "规则",
    });
  });

  it("rejects non-array or malformed-entry JSON without throwing", () => {
    for (const bad of ["{}", "null", '[{"path": 1}]']) {
      const raw = `正文\n\n<!-- yomi:project-paths\n${bad}\n-->`;
      expect(parseProjectInstruction(raw)).toEqual({ paths: [], notes: raw });
    }
  });

  it("uses a longer backtick fence when the path contains double backticks", () => {
    const formatted = formatProjectInstruction(
      [{ path: "/tmp/a``b", note: "" }],
      "",
    );
    expect(formatted).toContain("- ``` /tmp/a``b ```");
    expect(parseProjectInstruction(formatted).paths).toEqual([
      { path: "/tmp/a``b", note: "" },
    ]);
  });
});
