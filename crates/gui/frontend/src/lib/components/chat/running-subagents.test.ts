import { describe, expect, test } from "vitest";
import type { SubagentInfo } from "../../api";
import {
  formatSubagentPhase,
  orderedSubagents,
  partitionSubagents,
  runningSubagentsSummary,
  subagentDurationMs,
} from "./running-subagents";

function subagent(partial: Partial<SubagentInfo>): SubagentInfo {
  return {
    id: "subagent",
    parent_session_id: "parent",
    alias: null,
    phase: "streaming",
    created_at: "2026-07-12T00:00:00Z",
    model_key: null,
    updated_at: "2026-07-12T00:02:00Z",
    message_count: 10,
    ...partial,
  };
}

describe("running subagents", () => {
  test("summarizes one agent by description and multiple agents by count", () => {
    expect(runningSubagentsSummary([subagent({ alias: "Review tests" })])).toBe(
      "Review tests",
    );
    expect(
      runningSubagentsSummary([subagent({}), subagent({ id: "second" })]),
    ).toBe("2 agents");
  });

  test("formats snake_case phases for display", () => {
    expect(formatSubagentPhase("executing_tool")).toBe("executing tool");
  });

  test("orders active subagents first by creation, finished by recent activity", () => {
    const ordered = orderedSubagents([
      subagent({
        id: "old-done",
        phase: "idle",
        updated_at: "2026-07-12T00:01:00Z",
      }),
      subagent({ id: "second-run", created_at: "2026-07-12T00:05:00Z" }),
      subagent({
        id: "new-done",
        phase: "idle",
        updated_at: "2026-07-12T00:04:00Z",
      }),
      subagent({ id: "first-run", created_at: "2026-07-12T00:02:00Z" }),
    ]);
    expect(ordered.map((item) => item.id)).toEqual([
      "first-run",
      "second-run",
      "new-done",
      "old-done",
    ]);
  });

  test("partitions into running and finished with the shared ordering", () => {
    const { running, finished } = partitionSubagents([
      subagent({
        id: "old-done",
        phase: "idle",
        updated_at: "2026-07-12T00:01:00Z",
      }),
      subagent({ id: "second-run", created_at: "2026-07-12T00:05:00Z" }),
      subagent({
        id: "new-done",
        phase: "idle",
        updated_at: "2026-07-12T00:04:00Z",
      }),
      subagent({ id: "first-run", created_at: "2026-07-12T00:02:00Z" }),
    ]);
    expect(running.map((item) => item.id)).toEqual(["first-run", "second-run"]);
    expect(finished.map((item) => item.id)).toEqual(["new-done", "old-done"]);
  });

  test("partition keeps active phases in running, rest in finished", () => {
    const { running, finished } = partitionSubagents([
      subagent({ id: "active", phase: "executing_tool" }),
      subagent({ id: "error", phase: "error" }),
      subagent({ id: "closed", phase: "closed" }),
    ]);
    expect(running.map((item) => item.id)).toEqual(["active"]);
    expect(finished.map((item) => item.id)).toEqual(["error", "closed"]);
  });

  test("computes finished duration from created/updated timestamps", () => {
    expect(
      subagentDurationMs(
        subagent({
          phase: "idle",
          created_at: "2026-07-12T00:00:00Z",
          updated_at: "2026-07-12T00:02:14Z",
        }),
      ),
    ).toBe(134_000);
    expect(subagentDurationMs(subagent({ phase: "streaming" }))).toBeNull();
  });
});
