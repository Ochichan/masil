import { describe, expect, it } from "vitest";
import { NOT_SENT } from "../drafts/model";
import { failureKey, moveTarget, parseQueueView, queueFailure } from "./model";

const item = (over: Record<string, unknown>) => ({
  id: 1,
  run: "run-a",
  pane: "%1",
  position: 1,
  state: "staged",
  held: false,
  revision: 1,
  preview: "look at the tests",
  attachments: [],
  note: null,
  operation_key: null,
  actions: ["edit", "attach", "move", "remove", "send"],
  ...over,
});

describe("queue view", () => {
  it("keeps the host's actions and order for this run", () => {
    const view = parseQueueView(
      {
        run: "run-a",
        items: [item({ id: 4 }), item({ id: 2, position: 3 })],
        held: [],
      },
      "run-a",
      true
    );
    expect(view.runChanged).toBe(false);
    expect(view.items.map((i) => i.id)).toEqual([4, 2]);
    expect(view.items[0]?.actions).toEqual([
      "edit",
      "attach",
      "move",
      "remove",
      "send",
    ]);
  });

  it("never lets an earlier run's item send or change, whatever the host lists", () => {
    const view = parseQueueView(
      {
        run: "run-b",
        items: [],
        held: [
          item({ id: 7, run: "run-a", held: true, actions: ["send", "edit", "remove", "copy"] }),
        ],
      },
      "run-b",
      true
    );
    expect(view.held[0]?.actions).toEqual(["remove", "copy"]);
  });

  it("treats every row as held when the host lists another run than the screen", () => {
    const view = parseQueueView(
      { run: "run-b", items: [item({ id: 3, run: "run-b" })], held: [] },
      "run-a",
      true
    );
    expect(view.runChanged).toBe(true);
    expect(view.items).toEqual([]);
    expect(view.held.map((i) => [i.id, i.held, i.actions])).toEqual([
      [3, true, ["remove"]],
    ]);
  });

  it("offers only send and remove to a host without queue editing", () => {
    const view = parseQueueView(
      { run: "run-a", items: [item({ id: 1 })], held: [] },
      "run-a",
      false
    );
    expect(view.items[0]?.actions).toEqual(["remove", "send"]);
    const legacy = parseQueueView(
      {
        run: "run-a",
        items: [{ id: "5", run: "run-a", state: "staged", revision: 2, preview: "x" }],
        held: [],
      },
      "run-a",
      false
    );
    expect(legacy.items[0]).toMatchObject({ id: 5, revision: 2, actions: ["send", "remove"] });
    const states = parseQueueView(
      {
        run: "run-a",
        items: ["sending", "unknown", "sent", "not_sent"].map((state, i) => ({
          id: i + 1,
          run: "run-a",
          state,
          revision: 1,
        })),
        held: [],
      },
      "run-a",
      false
    );
    // The store refuses to remove a `sending` or `unknown` item of a live run.
    expect(states.items.map((i) => i.actions)).toEqual([[], [], ["remove"], ["remove"]]);
  });

  it("drops actions it does not know and rows without an id", () => {
    const view = parseQueueView(
      {
        run: "run-a",
        items: [item({ actions: ["send", "explode"] }), { preview: "no id" }],
        held: [],
      },
      "run-a",
      true
    );
    expect(view.items).toHaveLength(1);
    expect(view.items[0]?.actions).toEqual(["send"]);
  });

  it("shows a cleared body as null", () => {
    const view = parseQueueView(
      { run: "run-a", items: [item({ preview: null, state: "sent" })], held: [] },
      "run-a",
      true
    );
    expect(view.items[0]?.preview).toBeNull();
  });
});

describe("moves", () => {
  it("ask for the row's rank, not the stored position, across a gap", () => {
    const view = parseQueueView(
      {
        run: "run-a",
        items: [item({ id: 1, position: 1 }), item({ id: 2, position: 3 })],
        held: [],
      },
      "run-a",
      true
    );
    expect(moveTarget(view, 2, "up")).toBe(1);
    expect(moveTarget(view, 1, "down")).toBe(2);
    expect(moveTarget(view, 1, "up")).toBeNull();
    expect(moveTarget(view, 2, "down")).toBeNull();
    expect(moveTarget(view, 9, "up")).toBeNull();
  });
});

describe("queue failures", () => {
  const host = (outer: string, code: string) =>
    new Error(`[${outer}] masil-agent: error[${code}]: ${code}: detail`);

  it("reads the CLI's code inside the RPC error", () => {
    expect(queueFailure(host("queue_edit_failed", "queue_stale"))).toBe("stale");
    expect(queueFailure(host("queue_send_failed", "queue_sending"))).toBe("sending");
    expect(queueFailure(host("queue_send_failed", "queue_held"))).toBe("held");
    expect(queueFailure(host("queue_send_failed", "queue_not_staged"))).toBe(
      "not_staged"
    );
    expect(queueFailure(host("queue_send_failed", "outcome_unknown"))).toBe(
      "unknown"
    );
    expect(queueFailure(host("queue_send_failed", "prompt_not_idle"))).toBe(
      "other"
    );
  });

  it("treats every unknown-outcome code and an unsettled printed receipt as unknown", () => {
    expect(queueFailure(host("queue_send_failed", "observation_lost"))).toBe("unknown");
    expect(queueFailure(host("queue_send_failed", "literal_partial"))).toBe("unknown");
    const printed = new Error(
      '[queue_send_failed] {"stage":"outcome_unknown","operation_key":"run:r/prompt/q3"}'
    );
    expect(queueFailure(printed)).toBe("unknown");
    expect(failureKey(printed)).toBe("run:r/prompt/q3");
    expect(queueFailure(new Error('[queue_send_failed] {"stage":"not_delivered"}'))).toBe(
      "other"
    );
    expect(failureKey(new Error('[queue_send_failed] {"stage":"pending"}'))).toBeNull();
    expect(queueFailure(new Error("[queue_send_failed] {broken"))).toBe("unknown");
  });

  it("separates a request that never left from one that may have taken effect", () => {
    expect(queueFailure(new Error(NOT_SENT))).toBe("not_sent");
    expect(queueFailure(new Error("RPC timeout: agent.queue.send.request"))).toBe(
      "unknown"
    );
    expect(queueFailure(new Error("[invalid_argument] bad revision"))).toBe(
      "other"
    );
  });
});
