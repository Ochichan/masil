import { beforeEach, describe, expect, it, vi } from "vitest";
import type { DraftOwner } from "./model";
import { nodeSql } from "./test-sql";

// The app's store, on Node's SQLite instead of Expo's.
let sql = nodeSql();
let ids = 0;
vi.mock("expo-crypto", () => ({ randomUUID: () => `d${++ids}` }));
vi.mock("expo-sqlite", () => ({
  openDatabaseAsync: async () => ({
    execAsync: (q: string) => sql.exec(q),
    runAsync: (q: string, p: (string | number | null)[]) => sql.run(q, p),
    getAllAsync: (q: string, p: (string | number | null)[]) => sql.all(q, p),
  }),
}));

const owner = (run = "r1"): DraftOwner => ({
  hostId: "h1",
  serverSocket: "/tmp/s",
  pane: "%1",
  run,
});

beforeEach(() => {
  vi.resetModules();
  sql = nodeSql();
});

describe("draft sessions", () => {
  it("gives a composer mounted mid-send the same session, so its saves do not conflict", async () => {
    const { draftSession, mountDraftSession } = await import("./drafts");
    const first = draftSession(owner());
    const unmountFirst = mountDraftSession(first);
    await first.load();
    first.edit({ body: "ship it", attachment: null });
    const token = await first.beginSend();
    // The user opens the terminal tab while the request is out.
    unmountFirst();

    const second = draftSession(owner());
    expect(second).toBe(first);
    const unmountSecond = mountDraftSession(second);
    await first.finishSend(token, { kind: "delivered" });
    second.edit({ body: "next prompt", attachment: null });
    await second.flush();
    expect(second.current.notice).toBeNull();
    const { draftStore } = await import("./drafts");
    expect((await draftStore.list()).drafts.map((d) => d.body)).toEqual([
      "next prompt",
    ]);
    unmountSecond();
  });

  it("keeps the session while its send is out, even after time passes unmounted", async () => {
    const { draftSession, draftStore, mountDraftSession } = await import("./drafts");
    const first = draftSession(owner());
    const unmountFirst = mountDraftSession(first);
    await first.load();
    first.edit({ body: "long running", attachment: null });
    const token = await first.beginSend();
    unmountFirst();
    // The request is still out while the user is elsewhere.
    await new Promise((r) => setTimeout(r, 50));
    const second = draftSession(owner());
    expect(second).toBe(first);
    const unmountSecond = mountDraftSession(second);
    await first.finishSend(token, { kind: "delivered" });
    second.edit({ body: "after it", attachment: null });
    await second.flush();
    expect(second.current.notice).toBeNull();
    expect((await draftStore.list()).drafts.map((d) => d.body)).toEqual([
      "after it",
    ]);
    unmountSecond();
  });

  it("reports an arrival as lost when its unmounted session cannot save it", async () => {
    const { deliverToDraft, draftSession, draftStore } = await import("./drafts");
    const session = draftSession(owner());
    await session.load();
    draftStore.save = async () => {
      throw new Error("disk full");
    };
    expect(await deliverToDraft(owner(), { text: "late" })).toBe(false);
  });

  it("sends a late result to its own run's session, or to its stored draft", async () => {
    const { deliverToDraft, draftSession, draftStore, mountDraftSession } =
      await import("./drafts");
    const open = draftSession(owner("r1"));
    const unmount = mountDraftSession(open);
    await open.load();
    expect(await deliverToDraft(owner("r1"), { text: "spoken", join: "space" })).toBe(
      true
    );
    expect(open.current.content.body).toBe("spoken");
    // Another run that has no composer open gets it in its stored draft.
    expect(await deliverToDraft(owner("r2"), { attachment: "/repo/x.ts" })).toBe(true);
    const list = await draftStore.list();
    expect(list.drafts.find((d) => d.owner.run === "r2")?.attachment).toBe(
      "/repo/x.ts"
    );
    unmount();
  });

  it("drops an unmounted session once its saves are done", async () => {
    const { draftSession, mountDraftSession } = await import("./drafts");
    const first = draftSession(owner());
    const unmount = mountDraftSession(first);
    await first.load();
    first.edit({ body: "kept", attachment: null });
    unmount();
    await first.quiet();
    await new Promise((r) => setTimeout(r, 0));
    const next = draftSession(owner());
    expect(next).not.toBe(first);
    await next.load();
    expect(next.current.content.body).toBe("kept");
  });
});
