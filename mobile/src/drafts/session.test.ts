import { describe, expect, it } from "vitest";
import type { AgentRow } from "../protocol/schemas";
import { heldDrafts, type DraftOwner } from "./model";
import { DraftSession, mergeIntoStoredDraft, type SessionState } from "./session";
import { DraftStore } from "./store";
import { nodeSql } from "./test-sql";

const owner = (run = "r1"): DraftOwner => ({
  hostId: "h1",
  serverSocket: "/tmp/s",
  pane: "%1",
  run,
});

function storeOn(sql = nodeSql()) {
  let n = 0;
  return new DraftStore(async () => sql, () => `d${++n}`);
}

function open(store: DraftStore, who = owner()) {
  const states: SessionState[] = [];
  const session = new DraftSession(store, who);
  session.subscribe((s) => states.push(s));
  return { session, states };
}

const text = (body: string) => ({ body, attachment: null });

describe("DraftSession", () => {
  it("restores the draft and attachment after the app restarts", async () => {
    const sql = nodeSql();
    const first = open(storeOn(sql)).session;
    await first.load();
    first.edit({ body: "half a thought", attachment: "/repo/a.rs" });
    await first.flush();

    const again = open(storeOn(sql)).session;
    await again.load();
    expect(again.current.content).toEqual({
      body: "half a thought",
      attachment: "/repo/a.rs",
    });
  });

  it("removes the draft only after delivery, and keeps text written during the send", async () => {
    const store = storeOn();
    const { session } = open(store);
    await session.load();
    session.edit(text("first"));
    const token = await session.beginSend();
    // Written while the request was out.
    session.edit(text("first and more"));
    await session.flush();
    await session.finishSend(token, { kind: "delivered" });
    await session.flush();
    expect(session.current.content.body).toBe("first and more");
    const list = await store.list();
    expect(list.drafts.map((d) => [d.body, d.sendUnknown])).toEqual([
      ["first and more", null],
    ]);

    const next = await session.beginSend();
    await session.finishSend(next, { kind: "delivered" });
    expect(session.current.content.body).toBe("");
    expect((await store.list()).drafts).toHaveLength(0);
  });

  it("marks the draft before it goes, so a send cut off by a crash still warns", async () => {
    const sql = nodeSql();
    const { session } = open(storeOn(sql));
    await session.load();
    session.edit(text("deploy now"));
    await session.beginSend();
    // The app dies here, before any receipt.
    const after = open(storeOn(sql)).session;
    await after.load();
    expect(after.current.sendUnknown).toBe("");
    expect(after.current.content.body).toBe("deploy now");
  });

  it("keeps an unknown outcome with its operation key across a restart", async () => {
    const sql = nodeSql();
    const { session } = open(storeOn(sql));
    await session.load();
    session.edit(text("run the tests"));
    const token = await session.beginSend();
    await session.finishSend(token, {
      kind: "unknown",
      operationKey: "run:r1/prompt/4",
    });
    expect(session.current.sendUnknown).toBe("run:r1/prompt/4");
    expect(session.current.content.body).toBe("run the tests");

    const after = open(storeOn(sql)).session;
    await after.load();
    expect(after.current.sendUnknown).toBe("run:r1/prompt/4");
  });

  it("keeps an earlier unknown mark when a confirmed resend is not delivered", async () => {
    const sql = nodeSql();
    const { session } = open(storeOn(sql));
    await session.load();
    session.edit(text("migrate"));
    const first = await session.beginSend();
    await session.finishSend(first, { kind: "unknown", operationKey: "run:r1/prompt/5" });
    // The user confirms a resend, which never leaves the phone.
    const again = await session.beginSend();
    await session.finishSend(again, { kind: "not_delivered" });
    expect(session.current.sendUnknown).toBe("run:r1/prompt/5");
    const after = open(storeOn(sql)).session;
    await after.load();
    expect(after.current.sendUnknown).toBe("run:r1/prompt/5");
  });

  it("loads once, so a second load does not drop text typed after the first", async () => {
    const { session } = open(storeOn());
    await session.load();
    session.edit(text("typed"));
    await session.load();
    expect(session.current.content.body).toBe("typed");
  });

  it("keeps the draft and drops the mark when the send was not delivered", async () => {
    const store = storeOn();
    const { session } = open(store);
    await session.load();
    session.edit(text("retry me"));
    const token = await session.beginSend();
    await session.finishSend(token, { kind: "not_delivered" });
    expect(session.current.content.body).toBe("retry me");
    expect((await store.list()).drafts[0]?.sendUnknown).toBeNull();
  });

  it("shows a conflict and stops saving when another composer changed the draft", async () => {
    const store = storeOn();
    const a = open(store).session;
    const b = open(store).session;
    await a.load();
    await b.load();
    a.edit(text("from the phone"));
    await a.flush();
    b.edit(text("from the tablet"));
    await b.flush();
    expect(b.current.notice).toEqual({ kind: "conflict" });
    b.edit(text("from the tablet, again"));
    await b.flush();
    expect((await store.list()).drafts.map((d) => d.body)).toEqual([
      "from the phone",
    ]);
  });

  it("reports a failed save and saves again on the next flush", async () => {
    const sql = nodeSql();
    const store = storeOn(sql);
    const { session } = open(store);
    await session.load();
    const save = store.save.bind(store);
    store.save = async () => {
      throw new Error("disk full");
    };
    session.edit(text("keep me"));
    await session.flush();
    expect(session.current.notice).toEqual({
      kind: "save_failed",
      error: "disk full",
    });
    store.save = save;
    await session.flush();
    expect(session.current.notice).toBeNull();
    expect((await store.list()).drafts[0]?.body).toBe("keep me");
  });

  it("holds a previous run's draft until the user adopts it", async () => {
    const store = storeOn();
    const old = open(store, owner("r1")).session;
    await old.load();
    old.edit(text("before the restart"));
    await old.flush();

    // The agent restarted in the same pane with a new run.
    const now = open(store, owner("r2")).session;
    await now.load();
    expect(now.current.content.body).toBe("");
    const listed = [{ server_socket: "/tmp/s", pane: "%1", run: "r2" }] as AgentRow[];
    const held = heldDrafts(now.current.list, "h1", listed);
    expect(held.map((d) => d.body)).toEqual(["before the restart"]);

    expect(await now.adopt(held[0]!)).toBe(true);
    expect(now.current.content.body).toBe("before the restart");
    expect(heldDrafts(now.current.list, "h1", listed)).toHaveLength(0);
  });

  it("refuses to adopt into a run that already holds text", async () => {
    const store = storeOn();
    const old = open(store, owner("r1")).session;
    await old.load();
    old.edit(text("old"));
    await old.flush();
    const now = open(store, owner("r2")).session;
    await now.load();
    now.edit(text("typing"));
    const held = now.current.list.drafts.find((d) => d.owner.run === "r1")!;
    expect(await now.adopt(held)).toBe(false);
    expect(now.current.notice).toEqual({ kind: "adopt_busy" });
    expect(now.current.content.body).toBe("typing");
  });

  it("applies a result that arrives while loading after the stored text", async () => {
    const store = storeOn();
    const first = open(store).session;
    await first.load();
    first.edit(text("stored"));
    await first.flush();

    const { session } = open(store);
    const loading = session.load();
    session.arrive({ text: "spoken", join: "space" });
    await loading;
    expect(session.current.content.body).toBe("stored spoken");
  });

  it("adds a late result to the stored draft of its own run when no composer is open", async () => {
    const store = storeOn();
    expect(
      await mergeIntoStoredDraft(store, owner("r1"), { attachment: "/repo/b.ts" })
    ).toBe(true);
    expect(
      await mergeIntoStoredDraft(store, owner("r1"), { text: "late words" })
    ).toBe(true);
    const list = await store.list();
    expect(list.drafts.map((d) => [d.owner.run, d.body, d.attachment])).toEqual([
      ["r1", "late words", "/repo/b.ts"],
    ]);
    // A run without an identity keeps nothing.
    expect(await mergeIntoStoredDraft(store, owner(""), { text: "x" })).toBe(false);
  });

  it("keeps nothing for a pane without a run, and says so", () => {
    const { session } = open(storeOn(), owner(""));
    expect(session.persist).toBe(false);
    expect(session.current.notice).toEqual({ kind: "no_identity" });
    expect(session.current.loaded).toBe(true);
  });
});
