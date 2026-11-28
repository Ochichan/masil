/**
 * The phone's composer draft store. Every write checks the `(id, revision)`
 * the composer read, so two composers never overwrite each other's text.
 * Drafts stay until they are sent, emptied or discarded; nothing expires.
 *
 * Unlike the replica cache, failures here are reported to the caller: a
 * draft that was not saved must not look saved.
 */
import {
  isEmptyContent,
  sameOwner,
  type DamagedDraft,
  type DraftContent,
  type DraftList,
  type DraftOwner,
  type StoredDraft,
} from "./model";

export type SqlParam = string | number | null;

/** The part of a SQLite connection the store needs. */
export interface DraftSql {
  exec(sql: string): Promise<void>;
  run(sql: string, params: SqlParam[]): Promise<{ changes: number }>;
  all<T>(sql: string, params: SqlParam[]): Promise<T[]>;
}

export type DraftErrorCode =
  | "draft_conflict"
  | "draft_quota"
  | "draft_damaged"
  | "store_unavailable";

export class DraftError extends Error {
  constructor(
    readonly code: DraftErrorCode,
    message: string
  ) {
    super(`${code}: ${message}`);
  }
}

export const LIMITS = {
  bodyBytes: 128 * 1024,
  attachmentBytes: 4096,
  perHostDrafts: 64,
  perHostBytes: 2 * 1024 * 1024,
  totalDrafts: 256,
  totalBytes: 8 * 1024 * 1024,
};

export type DraftBase = { id: string; revision: number } | null;

export type SaveResult =
  | { kind: "kept"; id: string; revision: number }
  | { kind: "cleared" };

const SCHEMA = `
  CREATE TABLE IF NOT EXISTS composer_drafts (
    id TEXT PRIMARY KEY NOT NULL,
    host_id TEXT NOT NULL,
    server_socket TEXT NOT NULL,
    pane TEXT NOT NULL,
    run TEXT NOT NULL,
    body TEXT NOT NULL,
    attachment TEXT,
    revision INTEGER NOT NULL,
    send_unknown TEXT,
    updated_ms INTEGER NOT NULL,
    UNIQUE (host_id, server_socket, pane, run)
  );
`;

interface Row {
  id: unknown;
  host_id: unknown;
  server_socket: unknown;
  pane: unknown;
  run: unknown;
  body: unknown;
  attachment: unknown;
  revision: unknown;
  send_unknown: unknown;
  updated_ms: unknown;
}

const encoder = new TextEncoder();
const bytes = (text: string | null) => (text ? encoder.encode(text).length : 0);
const size = (content: DraftContent) =>
  bytes(content.body) + bytes(content.attachment);

function parse(row: Row): StoredDraft | DamagedDraft {
  const id = typeof row.id === "string" ? row.id : String(row.id);
  const text = (v: unknown) => typeof v === "string";
  if (
    !text(row.host_id) ||
    !text(row.server_socket) ||
    !text(row.pane) ||
    !text(row.run) ||
    !text(row.body)
  ) {
    return { id, reason: "a column is not text" };
  }
  if (row.attachment !== null && !text(row.attachment)) {
    return { id, reason: "the attachment is not text" };
  }
  if (row.send_unknown !== null && !text(row.send_unknown)) {
    return { id, reason: "the send mark is not text" };
  }
  if (
    typeof row.revision !== "number" ||
    !Number.isInteger(row.revision) ||
    row.revision < 1
  ) {
    return { id, reason: "the revision is not a positive integer" };
  }
  return {
    id,
    owner: {
      hostId: row.host_id as string,
      serverSocket: row.server_socket as string,
      pane: row.pane as string,
      run: row.run as string,
    },
    body: row.body as string,
    attachment: (row.attachment as string | null) ?? null,
    revision: row.revision,
    sendUnknown: (row.send_unknown as string | null) ?? null,
    updatedMs: typeof row.updated_ms === "number" ? row.updated_ms : 0,
  };
}

const isDamaged = (d: StoredDraft | DamagedDraft): d is DamagedDraft =>
  "reason" in d;

export class DraftStore {
  private ready: Promise<void> | null = null;
  private chain: Promise<unknown> = Promise.resolve();

  constructor(
    private readonly open: () => Promise<DraftSql>,
    private readonly newId: () => string,
    private readonly now: () => number = Date.now
  ) {}

  private db: DraftSql | null = null;

  /** Runs one operation at a time, inside a transaction. */
  private serial<T>(op: (db: DraftSql) => Promise<T>): Promise<T> {
    const next = this.chain.then(async () => {
      const db = await this.connect();
      await db.exec("BEGIN IMMEDIATE");
      try {
        const value = await op(db);
        await db.exec("COMMIT");
        return value;
      } catch (error) {
        await db.exec("ROLLBACK").catch(() => undefined);
        throw error;
      }
    });
    this.chain = next.catch(() => undefined);
    return next;
  }

  private async connect(): Promise<DraftSql> {
    if (!this.ready) {
      this.ready = (async () => {
        const db = await this.open();
        await db.exec(SCHEMA);
        this.db = db;
      })();
      this.ready.catch(() => {
        this.ready = null;
      });
    }
    try {
      await this.ready;
    } catch (error) {
      throw new DraftError("store_unavailable", describe(error));
    }
    return this.db!;
  }

  private async rows(db: DraftSql): Promise<Array<StoredDraft | DamagedDraft>> {
    try {
      const rows = await db.all<Row>("SELECT * FROM composer_drafts", []);
      return rows.map(parse);
    } catch (error) {
      throw new DraftError("store_unavailable", describe(error));
    }
  }

  /** Every draft, and every row that could not be read. */
  list(): Promise<DraftList> {
    return this.serial(async (db) => {
      const all = await this.rows(db);
      return {
        drafts: all.filter((d): d is StoredDraft => !isDamaged(d)),
        damaged: all.filter(isDamaged),
      };
    });
  }

  /**
   * Saves `content` over the draft the composer read (`base`), or as the
   * owner's first draft when `base` is null. Empty content removes it.
   */
  save(
    base: DraftBase,
    owner: DraftOwner,
    content: DraftContent
  ): Promise<SaveResult> {
    return this.serial(async (db) => {
      const all = await this.rows(db);
      const current = base ? all.find((d) => d.id === base.id) : undefined;
      const theirs = all.find(
        (d): d is StoredDraft => !isDamaged(d) && sameOwner(d.owner, owner)
      );
      if (isEmptyContent(content)) {
        if (!base) {
          if (theirs) throw conflict();
          return { kind: "cleared" };
        }
        if (!current) return { kind: "cleared" };
        if (isDamaged(current)) throw damaged(current);
        if (current.revision !== base.revision) throw conflict();
        await db.run("DELETE FROM composer_drafts WHERE id = ?", [base.id]);
        return { kind: "cleared" };
      }
      checkContent(content);
      if (!base) {
        if (theirs) throw conflict();
        checkQuota(all, owner.hostId, null, content);
        const id = this.newId();
        await db.run(
          `INSERT INTO composer_drafts
             (id, host_id, server_socket, pane, run, body, attachment, revision, send_unknown, updated_ms)
           VALUES (?, ?, ?, ?, ?, ?, ?, 1, NULL, ?)`,
          [
            id,
            owner.hostId,
            owner.serverSocket,
            owner.pane,
            owner.run,
            content.body,
            content.attachment,
            this.now(),
          ]
        );
        return { kind: "kept", id, revision: 1 };
      }
      if (!current) throw conflict();
      if (isDamaged(current)) throw damaged(current);
      if (current.revision !== base.revision || !sameOwner(current.owner, owner)) {
        throw conflict();
      }
      checkQuota(all, owner.hostId, current.id, content);
      const revision = current.revision + 1;
      await db.run(
        `UPDATE composer_drafts SET body = ?, attachment = ?, revision = ?, updated_ms = ?
         WHERE id = ?`,
        [content.body, content.attachment, revision, this.now(), current.id]
      );
      return { kind: "kept", id: current.id, revision };
    });
  }

  /** Removes the draft at the revision the caller read; a gone draft is fine. */
  discard(base: { id: string; revision: number }): Promise<void> {
    return this.serial(async (db) => {
      const current = (await this.rows(db)).find((d) => d.id === base.id);
      if (!current) return;
      if (!isDamaged(current) && current.revision !== base.revision) {
        throw conflict();
      }
      await db.run("DELETE FROM composer_drafts WHERE id = ?", [base.id]);
    });
  }

  /** Moves a held draft to `owner`, which must not have a draft yet. */
  adopt(
    base: { id: string; revision: number },
    owner: DraftOwner
  ): Promise<StoredDraft> {
    return this.serial(async (db) => {
      const all = await this.rows(db);
      const current = all.find((d) => d.id === base.id);
      if (!current) throw conflict();
      if (isDamaged(current)) throw damaged(current);
      if (current.revision !== base.revision) throw conflict();
      if (all.some((d) => !isDamaged(d) && sameOwner(d.owner, owner))) {
        throw conflict();
      }
      const revision = current.revision + 1;
      const updatedMs = this.now();
      await db.run(
        `UPDATE composer_drafts SET host_id = ?, server_socket = ?, pane = ?, run = ?,
           revision = ?, updated_ms = ? WHERE id = ?`,
        [
          owner.hostId,
          owner.serverSocket,
          owner.pane,
          owner.run,
          revision,
          updatedMs,
          current.id,
        ]
      );
      // The send mark moves with it: the earlier run may have received it.
      return { ...current, owner, revision, updatedMs };
    });
  }

  /**
   * Records whether the outcome of the draft's last send is unknown. The
   * mark is not text, so the revision stays.
   */
  mark(id: string, unknown: string | null): Promise<void> {
    return this.serial(async (db) => {
      await db.run("UPDATE composer_drafts SET send_unknown = ? WHERE id = ?", [
        unknown,
        id,
      ]);
    });
  }
}

function checkContent(content: DraftContent) {
  if (bytes(content.body) > LIMITS.bodyBytes) {
    throw new DraftError(
      "draft_quota",
      `a draft can hold at most ${LIMITS.bodyBytes / 1024} KiB of text`
    );
  }
  if (bytes(content.attachment) > LIMITS.attachmentBytes) {
    throw new DraftError(
      "draft_quota",
      `an attachment path can be at most ${LIMITS.attachmentBytes} bytes`
    );
  }
}

function checkQuota(
  all: Array<StoredDraft | DamagedDraft>,
  hostId: string,
  replacing: string | null,
  content: DraftContent
) {
  const others = all.filter(
    (d): d is StoredDraft => !isDamaged(d) && d.id !== replacing
  );
  const host = others.filter((d) => d.owner.hostId === hostId);
  const added = size(content);
  const sum = (list: StoredDraft[]) => list.reduce((n, d) => n + size(d), 0);
  if (host.length + 1 > LIMITS.perHostDrafts || sum(host) + added > LIMITS.perHostBytes) {
    throw new DraftError(
      "draft_quota",
      `this host already keeps ${host.length} drafts; send or discard one first`
    );
  }
  if (others.length + 1 > LIMITS.totalDrafts || sum(others) + added > LIMITS.totalBytes) {
    throw new DraftError(
      "draft_quota",
      `the phone already keeps ${others.length} drafts; send or discard one first`
    );
  }
}

const conflict = () =>
  new DraftError("draft_conflict", "another composer changed this draft");

const damaged = (d: DamagedDraft) =>
  new DraftError("draft_damaged", `the stored draft cannot be read (${d.reason})`);

function describe(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
