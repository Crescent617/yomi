import { describe, expect, it } from "vitest";
import type { Task, TaskLog, TaskSummary } from "../../api";
import {
  blockedOnLabel,
  inlineText,
  lastLine,
  matchesTaskSearch,
  outcomeMissing,
  parseTaskIdQuery,
  preview,
  reasonLabel,
  turnNumber,
} from "./format";

function task(overrides: Partial<Task> = {}): Task {
  return {
    id: 1,
    title: "巡检",
    body: "",
    status: "open",
    blocked_on: null,
    blocked_reason: null,
    blocked_at: null,
    parent_id: null,
    depth: 0,
    session_id: null,
    creator_session_id: null,
    owner_session_id: null,
    template: null,
    project_id: null,
    working_dir: null,
    source: "cli",
    created_at: "2026-12-05T09:00:00Z",
    updated_at: "2026-12-05T09:00:00Z",
    closed_at: null,
    ...overrides,
  };
}

function log(kind: TaskLog["kind"], extra: Partial<TaskLog> = {}): TaskLog {
  return {
    task_id: 1,
    seq: 1,
    kind,
    author: "system",
    body: "",
    session_id: null,
    reason: null,
    created_at: "2026-12-05T09:10:00Z",
    ...extra,
  };
}

function summary(overrides: Partial<TaskSummary> = {}): TaskSummary {
  return {
    task: task(),
    last: null,
    last_turn: null,
    running: false,
    running_since: null,
    ...overrides,
  };
}

describe("outcomeMissing", () => {
  it("开着的任务，最后一轮以 turn_ended 收口，算「没声明结局」", () => {
    expect(
      outcomeMissing(
        summary({ last: log("turn_ended"), last_turn: "turn_ended" }),
      ),
    ).toBe(true);
  });

  it("轮次收口后 agent 又写了一条评论，仍算没声明结局", () => {
    // 这条是 `last` 与 `last_turn` 必须分开的原因：最后一条日志是评论，
    // 但最近一条轮次事件仍是 turn_ended。
    expect(
      outcomeMissing(
        summary({
          last: log("comment", { author: "agent" }),
          last_turn: "turn_ended",
        }),
      ),
    ).toBe(true);
  });

  it("正在跑、已结案、从没跑过都不算", () => {
    expect(
      outcomeMissing(summary({ running: true, last_turn: "turn_started" })),
    ).toBe(false);
    expect(
      outcomeMissing(
        summary({
          task: task({ status: "done" }),
          last: log("turn_ended"),
          last_turn: "turn_ended",
        }),
      ),
    ).toBe(false);
    expect(outcomeMissing(summary())).toBe(false);
  });
});

describe("lastLine", () => {
  it("每类日志压成一句话", () => {
    expect(
      lastLine(summary({ last: log("comment", { body: "改完了" }) })),
    ).toBe("改完了");
    expect(lastLine(summary({ last: log("turn_started") }))).toBeNull();
    expect(
      lastLine(summary({ last: log("turn_ended", { reason: "failed" }) })),
    ).toBe("turn ended · failed");
    expect(
      lastLine(
        summary({ last: log("status", { reason: "done", body: "三个文件" }) }),
      ),
    ).toBe("三个文件");
    expect(lastLine(summary({ last: log("assign") }))).toBe("session rebound");
  });
});

describe("turnNumber", () => {
  it("按正序时间线数 turn_started", () => {
    const timeline = [
      log("turn_started", { seq: 1 }),
      log("comment", { seq: 2 }),
      log("turn_ended", { seq: 3 }),
      log("turn_started", { seq: 4 }),
    ];
    expect(turnNumber(timeline, 0)).toBe(1);
    expect(turnNumber(timeline, 2)).toBe(1);
    expect(turnNumber(timeline, 3)).toBe(2);
  });
});

describe("reasonLabel", () => {
  it("把轮次结局与阻塞原因写成一句人话", () => {
    expect(reasonLabel("max_iterations")).toBe("hit the iteration limit");
    expect(reasonLabel("shutdown")).toBe("daemon restarted");
    expect(reasonLabel("blocked:human")).toBe("blocked · waiting on you");
    expect(reasonLabel("")).toBe("—");
    expect(reasonLabel(null)).toBe("—");
  });

  it("不认识的标记原样给出，别猜", () => {
    expect(reasonLabel("some_new_reason")).toBe("some_new_reason");
  });
});

describe("inlineText / preview", () => {
  it("inlineText 把换行与连续空白压成单个空格", () => {
    expect(inlineText("  第一行\n\n第二行\r\n  第三行\t")).toBe(
      "第一行 第二行 第三行",
    );
    expect(inlineText("没有换行")).toBe("没有换行");
    expect(inlineText(" \n\t ")).toBe("");
  });

  it("preview 去掉行首 markdown 标题记号并压成单行", () => {
    expect(preview("## 结论\n\n- 第一项\n- 第二项")).toBe(
      "结论 - 第一项 - 第二项",
    );
    expect(preview("修复 #123 的问题")).toBe("修复 #123 的问题");
  });
});

describe("blockedOnLabel", () => {
  it("三种等待对象都有对应的句子", () => {
    expect(blockedOnLabel(task({ blocked_on: "human" }))).toBe(
      "human — needs your input",
    );
    expect(blockedOnLabel(task({ blocked_on: "dependency" }))).toBe(
      "dependency — another task",
    );
    expect(blockedOnLabel(task({ blocked_on: "environment" }))).toBe(
      "environment — credentials, machine",
    );
  });
});

describe("parseTaskIdQuery", () => {
  it("只认 `#` 加纯数字", () => {
    expect(parseTaskIdQuery("#12")).toBe(12);
    expect(parseTaskIdQuery("  #7 ")).toBe(7);
    expect(parseTaskIdQuery("12")).toBeNull();
    expect(parseTaskIdQuery("#abc")).toBeNull();
    expect(parseTaskIdQuery("#")).toBeNull();
    expect(parseTaskIdQuery("")).toBeNull();
  });
});

describe("matchesTaskSearch", () => {
  const t12 = task({ id: 12, title: "普通任务", body: "写点什么" });
  const t112 = task({ id: 112, title: "另一个任务" });
  const mention = task({ id: 300, title: "回归 #12 那个问题" });

  it("空查询与空白查询全部命中", () => {
    expect(matchesTaskSearch(t12, "")).toBe(true);
    expect(matchesTaskSearch(t12, "  ")).toBe(true);
  });

  it("#编号只按编号精确匹配，不带出 112 或提到它的任务", () => {
    expect(matchesTaskSearch(t12, "#12")).toBe(true);
    expect(matchesTaskSearch(t112, "#12")).toBe(false);
    expect(matchesTaskSearch(mention, "#12")).toBe(false);
  });

  it("裸数字保持子串匹配，标题与正文子串也能搜到", () => {
    expect(matchesTaskSearch(t12, "12")).toBe(true);
    expect(matchesTaskSearch(t112, "12")).toBe(true);
    expect(matchesTaskSearch(mention, "12")).toBe(true);
    expect(matchesTaskSearch(t12, "普通")).toBe(true);
    expect(matchesTaskSearch(t12, "写点")).toBe(true);
    expect(matchesTaskSearch(t112, "不存在词")).toBe(false);
  });
});
