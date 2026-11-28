import { describe, expect, it } from "vitest";
import type { DraftOwner } from "./model";
import { DraftError, DraftStore, LIMITS } from "./store";
import { nodeSql } from "./test-sql";

const owner = (run = "r1", pane = "%1"): DraftOwner => ({
  hostId: "h1",
  serverSocket: "/tmp/s",
  pane,
  run,
});

function fresh() {
  const sql = nodeSql();
  let n = 0;
  const store = new DraftStore(async () => sql, () => `d${++n}`, () => 1000);
  return { sql, store };
}

const code = async (p: Promise<unknown>) => {
  try {
    await p;
  } catch (e) {
    return e instanceof DraftError ? e.code : String(e);
  }
  return "ok";
};

describe("DraftStore", () => {
  it("keeps a draft across reopening the store", async () => {
    const sql = nodeSql();
    const first = new DraftStore(async () => sql, () => "d1");
    await first.save(null, owner(), { body: "hello", attachment: "/a.txt" });
    const again = new DraftStore(async () => sql, () => "d2");
    const list = await again.list();
    expect(list.drafts).toHaveLength(1);
    expect(list.drafts[0]).toMatchObject({
      id: "d1",
      body: "hello",
      attachment: "/a.txt",
      revision: 1,
      sendUnknown: null,
    });
  });

  it("refuses a write over a revision another composer changed", async () => {
    const { store } = fresh();
    const a = await store.save(null, owner(), { body: "a", attachment: null });
    if (a.kind !== "kept") throw new Error("kept");
    const b = await store.save(a, owner(), { body: "ab", attachment: null });
    expect(b).toMatchObject({ kind: "kept", revision: 2 });
    // The first composer still holds revision 1.
    expect(await code(store.save(a, owner(), { body: "a!", attachment: null }))).toBe(
      "draft_conflict"
    );
    // A second first draft for the same run is a conflict too.
    expect(await code(store.save(null, owner(), { body: "x", attachment: null }))).toBe(
      "draft_conflict"
    );
    expect((await store.list()).drafts[0]?.body).toBe("ab");
  });

  it("removes a draft saved empty, and an already gone draft clears", async () => {
    const { store } = fresh();
    const a = await store.save(null, owner(), { body: "a", attachment: null });
    if (a.kind !== "kept") throw new Error("kept");
    expect(await store.save(a, owner(), { body: "  ", attachment: null })).toEqual({
      kind: "cleared",
    });
    expect((await store.list()).drafts).toHaveLength(0);
    expect(await store.save(a, owner(), { body: "", attachment: null })).toEqual({
      kind: "cleared",
    });
    await store.discard(a);
  });

  it("discards only the revision the caller read", async () => {
    const { store } = fresh();
    const a = await store.save(null, owner(), { body: "a", attachment: null });
    if (a.kind !== "kept") throw new Error("kept");
    const b = await store.save(a, owner(), { body: "ab", attachment: null });
    expect(await code(store.discard(a))).toBe("draft_conflict");
    if (b.kind !== "kept") throw new Error("kept");
    await store.discard(b);
    expect((await store.list()).drafts).toHaveLength(0);
  });

  it("keeps the send mark across edits and adoption, without a revision", async () => {
    const { store } = fresh();
    const a = await store.save(null, owner("r1"), { body: "a", attachment: null });
    if (a.kind !== "kept") throw new Error("kept");
    await store.mark(a.id, "run:r1/prompt/3");
    const b = await store.save(a, owner("r1"), { body: "ab", attachment: null });
    expect(b).toMatchObject({ revision: 2 });
    if (b.kind !== "kept") throw new Error("kept");
    const moved = await store.adopt(b, owner("r2"));
    expect(moved).toMatchObject({
      revision: 3,
      sendUnknown: "run:r1/prompt/3",
      owner: owner("r2"),
    });
  });

  it("adopts a held draft only into a run without one", async () => {
    const { store } = fresh();
    const old = await store.save(null, owner("r1"), { body: "old", attachment: null });
    await store.save(null, owner("r2"), { body: "new", attachment: null });
    if (old.kind !== "kept") throw new Error("kept");
    expect(await code(store.adopt(old, owner("r2")))).toBe("draft_conflict");
    expect(await code(store.adopt({ id: old.id, revision: 9 }, owner("r3")))).toBe(
      "draft_conflict"
    );
    await store.adopt(old, owner("r3"));
  });

  it("refuses a draft over the limits without pushing another out", async () => {
    const { store } = fresh();
    const big = "x".repeat(LIMITS.bodyBytes + 1);
    expect(await code(store.save(null, owner(), { body: big, attachment: null }))).toBe(
      "draft_quota"
    );
    for (let i = 0; i < LIMITS.perHostDrafts; i += 1) {
      await store.save(null, owner(`r${i}`), { body: "a", attachment: null });
    }
    expect(
      await code(store.save(null, owner("one-more"), { body: "a", attachment: null }))
    ).toBe("draft_quota");
    expect((await store.list()).drafts).toHaveLength(LIMITS.perHostDrafts);
  });

  it("reports a damaged row apart, refuses to write over it, lets it be discarded", async () => {
    const { sql, store } = fresh();
    await store.save(null, owner(), { body: "a", attachment: null });
    sql.raw.exec("UPDATE composer_drafts SET revision = 'x'");
    const list = await store.list();
    expect(list.drafts).toHaveLength(0);
    expect(list.damaged).toEqual([
      { id: "d1", reason: "the revision is not a positive integer" },
    ]);
    expect(
      await code(store.save({ id: "d1", revision: 1 }, owner(), { body: "b", attachment: null }))
    ).toBe("draft_damaged");
    await store.discard({ id: "d1", revision: 0 });
    expect((await store.list()).damaged).toHaveLength(0);
  });

  it("reports an unavailable store instead of an empty list", async () => {
    const store = new DraftStore(
      async () => {
        throw new Error("disk full");
      },
      () => "d1"
    );
    expect(await code(store.list())).toBe("store_unavailable");
  });
});
