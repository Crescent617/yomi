import { describe, expect, it } from "vitest";
import type { Task, TaskLog, TaskSummary } from "../../api";
import {
  blockedOnLabel,
  lastLine,
  outcomeMissing,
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
