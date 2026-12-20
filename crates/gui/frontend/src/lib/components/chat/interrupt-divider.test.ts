import { describe, expect, test } from "vitest";
import { parseInterruptedText } from "./interrupt-divider";

describe("parseInterruptedText", () => {
  test("parses single-line interrupted markers without details", () => {
    for (const reason of ["cancelled", "user requested", "daemon shutdown"]) {
      expect(parseInterruptedText(`[interrupted: ${reason}]`)).toEqual({
        label: reason,
        details: "",
      });
    }
  });

  test("splits shutdown shell note into short label and per-task details", () => {
    const note =
      '[interrupted: daemon shutdown (2 background shell(s))]\ntask sh_1 (pid 4321, cmd "echo hi") log=/tmp/sh_1.log\ntask sh_2 (pid 4322, cmd "sleep 30")';
    expect(parseInterruptedText(note)).toEqual({
      label: "daemon shutdown (2 background shell(s))",
      details:
        'task sh_1 (pid 4321, cmd "echo hi") log=/tmp/sh_1.log\ntask sh_2 (pid 4322, cmd "sleep 30")',
    });
  });

  test("handles surrounding whitespace and CRLF line endings", () => {
    const note =
      '  [interrupted: daemon shutdown (1 background shell(s))]\r\ntask sh_1 (pid 1, cmd "true")  \n';
    const parsed = parseInterruptedText(note);
    expect(parsed.label).toBe("daemon shutdown (1 background shell(s))");
    expect(parsed.details).toBe('task sh_1 (pid 1, cmd "true")');
  });

  test("falls back to trimmed text when first line does not match", () => {
    const text = "plain text\nsecond line [interrupted: x]";
    expect(parseInterruptedText(text)).toEqual({
      label: text,
      details: "",
    });
  });
});
