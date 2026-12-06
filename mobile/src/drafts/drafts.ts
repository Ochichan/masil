/**
 * The app's draft store and the routing of text or an attachment that
 * arrives for a run (a voice transcript, a plugin or markup prefill, a file
 * picked in the explorer) after the user may have moved to another agent.
 * Each result goes to the run it was started for: its open composer if one
 * is mounted, otherwise the stored draft. It never lands in whichever
 * composer happens to be on screen.
 */
import * as SQLite from "expo-sqlite";
import * as ExpoCrypto from "expo-crypto";
import { ownerKey, type DraftOwner } from "./model";
import { DraftSession, mergeIntoStoredDraft, type Arrival } from "./session";
import { DraftStore, type DraftSql } from "./store";

async function openExpo(): Promise<DraftSql> {
  // Its own file, so a draft transaction never interleaves with cache writes.
  const db = await SQLite.openDatabaseAsync("masil-drafts.db");
  return {
    exec: (sql) => db.execAsync(sql),
    run: async (sql, params) => {
      const result = await db.runAsync(sql, params);
      return { changes: result.changes };
    },
    all: (sql, params) => db.getAllAsync(sql, params),
  };
}

export const draftStore = new DraftStore(openExpo, () =>
  ExpoCrypto.randomUUID()
);

/**
 * One session per run in this app, shared by every composer of that run.
 * A composer that unmounts mid-send (the terminal tab, another agent)
 * leaves the session here until its saves and the send's receipt are done,
 * so a composer mounted meanwhile sees the same draft and revision instead
 * of a stale copy.
 */
const sessions = new Map<string, { session: DraftSession; mounted: number }>();

/** The session for `owner`, created and loaded on first use. */
export function draftSession(owner: DraftOwner): DraftSession {
  const key = ownerKey(owner);
  let entry = sessions.get(key);
  if (!entry) {
    // Not released until a composer mounts and unmounts it: a session made
    // by a render that never mounts stays, and the next composer reuses it.
    entry = { session: new DraftSession(draftStore, owner), mounted: 0 };
    sessions.set(key, entry);
    void entry.session.load();
  }
  return entry.session;
}

/** Counts a mounted composer; the returned function uncounts it. */
export function mountDraftSession(session: DraftSession): () => void {
  const key = ownerKey(session.owner);
  let entry = sessions.get(key);
  if (!entry || entry.session !== session) {
    entry = { session, mounted: 0 };
    sessions.set(key, entry);
  }
  entry.mounted += 1;
  const counted = entry;
  return () => {
    counted.mounted -= 1;
    void session.flush();
    release(key, counted);
  };
}

/** Drops an unmounted session once no send is out and nothing is left to save. */
function release(key: string, entry: { session: DraftSession; mounted: number }) {
  void entry.session.quiet().then(() => {
    if (entry.mounted > 0 || sessions.get(key) !== entry) return;
    // Something started meanwhile (a late arrival): wait for it too.
    if (entry.session.busy) release(key, entry);
    else sessions.delete(key);
  });
}

/**
 * Delivers an arrival to `owner`'s draft. Resolves to false when it could
 * not be kept: the run cannot keep a draft and no composer has it open, or
 * the store refused it.
 */
export async function deliverToDraft(
  owner: DraftOwner,
  arrival: Arrival
): Promise<boolean> {
  const entry = sessions.get(ownerKey(owner));
  if (entry) {
    entry.session.arrive(arrival);
    if (entry.mounted > 0) return true;
    // No composer shows a failed save, so the caller has to.
    await entry.session.load();
    await entry.session.flush();
    return entry.session.kept;
  }
  return mergeIntoStoredDraft(draftStore, owner, arrival);
}
