import { describe, expect, test } from "vitest";
import {
  extractTarget,
  extraMeta,
  humanizeToolName,
  parsePostMessageArgs,
  parseRunCodeArgs,
  postMessageSessionTarget,
  runCodeLineCount,
  runCodeSummary,
  toolLabel,
} from "./tool-utils";

const argumentsJson = JSON.stringify({
  agent_id: "sub_123",
  title: "Review complete",
  content: "Found two issues.",
});

describe("tool header summaries", () => {
  test.each([
    ["read_file", { path: "src/main.rs" }, "Read", "src/main.rs"],
    ["web_search", { query: "Svelte runes" }, "WebSearch", "Svelte runes"],
    [
      "ask_user",
      { questions: [{ question: "Continue?" }] },
      "AskUser",
      "Continue?",
    ],
    ["task_create", { subject: "Ship release" }, "TaskCreate", "Ship release"],
  ])("summarizes %s", (name, args, label, target) => {
    expect(toolLabel(name)).toBe(label);
    expect(extractTarget(name, JSON.stringify(args))).toBe(target);
  });

  test("shows useful secondary metadata", () => {
    expect(
      extraMeta(
        "shell",
        JSON.stringify({
          command: "cargo test",
          background: true,
          timeout: 120,
        }),
      ),
    ).toBe("async · timeout 120s");
    expect(extraMeta("ask_user", JSON.stringify({ questions: [{}, {}] }))).toBe(
      "2 questions",
    );
  });
});

describe("cron tool rendering", () => {
  test("uses the action as the compact target", () => {
    expect(toolLabel("cron")).toBe("Cron");
    expect(
      extractTarget(
        "cron",
        JSON.stringify({ action: "create", name: "daily-report" }),
      ),
    ).toBe("create");
  });

  test("summarizes create args", () => {
    expect(
      extraMeta(
        "cron",
        JSON.stringify({
          action: "create",
          name: "daily-report",
          schedule: "0 9 * * 1-5",
          type: "shell",
          command: "make report",
          max_runs: 5,
        }),
      ),
    ).toBe("daily-report · 0 9 * * 1-5 · shell · max 5");
  });

  test("summarizes update, delete and list args", () => {
    expect(
      extraMeta(
        "cron",
        JSON.stringify({ action: "update", id: "cron_1", status: "paused" }),
      ),
    ).toBe("cron_1 · → paused");
    expect(
      extraMeta(
        "cron",
        JSON.stringify({
          action: "update",
          id: "cron_1",
          schedule: "0 9 * * *",
        }),
      ),
    ).toBe("cron_1 · 0 9 * * *");
    expect(
      extraMeta("cron", JSON.stringify({ action: "delete", id: "cron_1" })),
    ).toBe("cron_1");
    expect(
      extraMeta("cron", JSON.stringify({ action: "trigger", id: "cron_1" })),
    ).toBe("cron_1");
    expect(
      extraMeta("cron", JSON.stringify({ action: "list", status: "active" })),
    ).toBe("active");
  });
});

describe("agent tool rendering", () => {
  test("shows template and sync metadata", () => {
    expect(
      extraMeta(
        "agent",
        JSON.stringify({
          description: "review code",
          template: "reviewer",
          wait_for_completion: true,
        }),
      ),
    ).toBe("reviewer · sync");
    expect(
      extraMeta(
        "agent",
        JSON.stringify({
          description: "review code",
          template: "reviewer",
          wait_for_completion: false,
        }),
      ),
    ).toBe("reviewer");
    expect(extraMeta("agent", JSON.stringify({ description: "do work" }))).toBe(
      "",
    );
  });
});

describe("post_message tool rendering", () => {
  test("uses the recipient as the compact target", () => {
    expect(extractTarget("post_message", argumentsJson)).toBe("sub_123");
  });

  test("parses the specialized message fields", () => {
    expect(parsePostMessageArgs(argumentsJson)).toEqual({
      agent_id: "sub_123",
      title: "Review complete",
      content: "Found two issues.",
    });
  });

  test("uses the post_message recipient as its session target", () => {
    expect(postMessageSessionTarget("post_message", argumentsJson)).toBe(
      "sub_123",
    );
    expect(postMessageSessionTarget("read", argumentsJson)).toBeNull();
    expect(postMessageSessionTarget("post_message", "{}")).toBeNull();
  });

  test("rejects incomplete arguments", () => {
    expect(parsePostMessageArgs('{"agent_id":"sub_123"}')).toBeNull();
  });
});

describe("run_code tool rendering", () => {
  const source = [
    "# probe the daemon",
    "",
    "import json",
    "result = yomi_tool_call('lark.cli', ['im', 'list'])",
    "print(json.dumps(result))",
  ].join("\n");
  const argumentsJson = JSON.stringify({
    source,
    background: true,
    timeout: 120,
  });

  test("summarizes the first code line", () => {
    expect(extractTarget("run_code", argumentsJson)).toBe("import json");
    expect(
      extractTarget(
        "run_code",
        JSON.stringify({
          source: ["# note", "yomi_tool_call('cron', ['list'])"].join("\n"),
        }),
      ),
    ).toBe("yomi_tool_call('cron', ['list'])");
  });

  test("skips comments and empty lines", () => {
    expect(runCodeSummary("# only a comment\n")).toBe("");
    expect(runCodeSummary("  \n# note\nprint(1)")).toBe("print(1)");
  });

  test("truncates long lines", () => {
    const long = "x = " + "1".repeat(200);
    const summary = runCodeSummary(long);
    expect(summary.length).toBe(101);
    expect(summary.endsWith("…")).toBe(true);
  });

  test("counts source lines", () => {
    expect(runCodeLineCount(source)).toBe(5);
    // 与 Rust lines() 同口径：trailing newline 不多计
    expect(runCodeLineCount(source + "\n")).toBe(5);
    expect(runCodeLineCount("")).toBe(0);
  });

  test("shows line count and async metadata", () => {
    expect(extraMeta("run_code", argumentsJson)).toBe("5 lines · async");
    expect(extraMeta("run_code", JSON.stringify({ source }))).toBe("5 lines");
  });

  test("parses the source", () => {
    expect(parseRunCodeArgs(argumentsJson)).toEqual({ source });
    expect(parseRunCodeArgs(JSON.stringify({ background: true }))).toBeNull();
    expect(parseRunCodeArgs("not json")).toBeNull();
  });
});

describe("humanizeToolName", () => {
  test.each([
    ["web_search", "WebSearch"],
    ["my_custom_tool", "MyCustomTool"],
    ["my-custom-tool", "MyCustomTool"],
    ["read", "Read"],
    ["webSearch", "WebSearch"],
    ["WebSearch", "WebSearch"],
    ["", ""],
  ])("humanizes %s to %s", (name, expected) => {
    expect(humanizeToolName(name)).toBe(expected);
  });

  test("toolLabel falls back to humanized name for unknown tools", () => {
    expect(toolLabel("my_custom_tool")).toBe("MyCustomTool");
    expect(toolLabel("")).toBe("Tool");
  });
});
