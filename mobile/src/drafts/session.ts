/**
 * One composer's draft for one agent run, without React. It loads the
 * stored draft, saves a moment after the last edit and on flush, and
 * removes the draft only after a send is confirmed delivered, at the
 * revision that was sent. `useComposerDraft` wraps it.
 */
import {
  boundDraft,
  canPersist,
  isEmptyContent,
  sameContent,
  type DraftContent,
  type DraftList,
  type DraftOwner,
  type SendOutcome,
  type StoredDraft,
} from "./model";
import { DraftError, type DraftBase, type DraftStore } from "./store";

export const SAVE_DELAY_MS = 700;
const EMPTY: DraftContent = { body: "", attachment: null };

export interface Arrival {
  text?: string;
  /** How `text` joins text already there. */
  join?: "space" | "paragraph";
  attachment?: string;
}

export type DraftNotice =
  | { kind: "no_identity" }
  | { kind: "load_failed"; error: string }
  | { kind: "save_failed"; error: string }
  | { kind: "conflict" }
  | { kind: "adopt_busy" }
  | { kind: "action_failed"; error: string };

export interface SessionState {
  content: DraftContent;
  loaded: boolean;
  notice: DraftNotice | null;
  /** The operation key ("" when none) while the last send's outcome is unknown. */
  sendUnknown: string | null;
  list: DraftList;
}

export interface SendToken {
  content: DraftContent;
  /** The stored revision that holds exactly `content`, when there is one. */
  kept: { id: string; revision: number } | null;
  /** The unknown mark of an earlier send, which this send must not erase. */
  prior: string | null;
}

export function joinText(
  current: string,
  text: string,
  join: Arrival["join"] = "paragraph"
): string {
  if (!current.trim()) return text;
  return join === "space" ? `${current} ${text}` : `${current}\n\n${text}`;
}

export function applyArrival(
  content: DraftContent,
  arrival: Arrival
): DraftContent {
  return {
    body:
      arrival.text !== undefined
        ? joinText(content.body, arrival.text, arrival.join)
        : content.body,
    attachment: arrival.attachment ?? content.attachment,
  };
}

const message = (error: unknown) =>
  error instanceof Error ? error.message : String(error);

const isConflict = (error: unknown) =>
  error instanceof DraftError && error.code === "draft_conflict";

/**
 * Adds an arrival to `owner`'s stored draft when no composer of that run is
 * open. Resolves to false when the run cannot keep a draft or the store
 * refused it.
 */
export async function mergeIntoStoredDraft(
  store: DraftStore,
  owner: DraftOwner,
  arrival: Arrival
): Promise<boolean> {
  if (!canPersist(owner)) return false;
  // Read-modify-write; a concurrent change makes it read again.
  for (let attempt = 0; attempt < 3; attempt += 1) {
    try {
      const current = boundDraft(await store.list(), owner);
      const start = current
        ? { body: current.body, attachment: current.attachment }
        : EMPTY;
      await store.save(
        current ? { id: current.id, revision: current.revision } : null,
        owner,
        applyArrival(start, arrival)
      );
      return true;
    } catch (error) {
      if (!isConflict(error)) return false;
    }
  }
  return false;
}

type Listener = (state: SessionState) => void;

export class DraftSession {
  readonly persist: boolean;
  private listeners = new Set<Listener>();
  private loading: Promise<void> | null = null;
  private state: SessionState;
  private base: DraftBase = null;
  /** What the store holds at `base`. */
  private saved: DraftContent = EMPTY;
  private conflicted = false;
  private pending: Arrival[] = [];
  private chain: Promise<unknown> = Promise.resolve();
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(
    private readonly store: DraftStore,
    readonly owner: DraftOwner
  ) {
    this.persist = canPersist(owner);
    this.state = {
      content: EMPTY,
      loaded: !this.persist,
      notice: this.persist ? null : { kind: "no_identity" },
      sendUnknown: null,
      list: { drafts: [], damaged: [] },
    };
  }

  get current(): SessionState {
    return this.state;
  }

  subscribe(listener: Listener): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  /** Whether an edit waits for its save, a store call runs, or a send is out. */
  get busy(): boolean {
    return this.timer !== null || this.running > 0 || this.sends > 0;
  }

  /**
   * Whether everything the composer holds is in the store: no failed or
   * refused save, and nothing waiting to be saved.
   */
  get kept(): boolean {
    return (
      this.persist &&
      !this.conflicted &&
      this.state.notice?.kind !== "save_failed" &&
      this.timer === null &&
      sameContent(this.state.content, this.saved)
    );
  }

  private running = 0;
  /** Sends between `beginSend` and the end of their `finishSend`. */
  private sends = 0;
  private sendWaiters: Array<() => void> = [];

  private sendEnded() {
    this.sends -= 1;
    if (this.sends > 0) return;
    const waiters = this.sendWaiters;
    this.sendWaiters = [];
    for (const wake of waiters) wake();
  }

  /**
   * Resolves once no send is out, no save waits and no store call runs.
   * It waits on those events; it never polls.
   */
  async quiet(): Promise<void> {
    for (;;) {
      await this.idle();
      if (this.sends > 0) {
        await new Promise<void>((wake) => this.sendWaiters.push(wake));
        continue;
      }
      if (this.timer !== null) {
        await this.flush();
        continue;
      }
      if (this.running === 0) return;
    }
  }

  private set(patch: Partial<SessionState>) {
    this.state = { ...this.state, ...patch };
    for (const listener of this.listeners) listener(this.state);
  }

  /** Store calls run one at a time, in the order the composer made them. */
  private enqueue<T>(op: () => Promise<T>): Promise<T> {
    this.running += 1;
    const next = this.chain.then(op).finally(() => {
      this.running -= 1;
    });
    this.chain = next.catch(() => undefined);
    return next;
  }

  /** Resolves once every store call made so far has finished. */
  idle(): Promise<void> {
    return this.chain.then(() => undefined);
  }

  /** Loads the stored draft once, then applies what arrived while loading. */
  load(): Promise<void> {
    if (!this.persist) return Promise.resolve();
    this.loading ??= this.enqueue(async () => {
      let start = EMPTY;
      try {
        const list = await this.store.list();
        this.set({ list });
        const draft = boundDraft(list, this.owner);
        if (draft) {
          start = { body: draft.body, attachment: draft.attachment };
          this.base = { id: draft.id, revision: draft.revision };
          this.saved = start;
          this.set({ sendUnknown: draft.sendUnknown });
        }
      } catch (error) {
        this.set({ notice: { kind: "load_failed", error: message(error) } });
      }
      const pending = this.pending;
      this.pending = [];
      this.set({ content: pending.reduce(applyArrival, start), loaded: true });
      if (pending.length) this.schedule();
    });
    return this.loading;
  }

  edit(content: DraftContent) {
    this.set({ content });
    this.schedule();
  }

  /** Text or an attachment started for this run elsewhere. */
  arrive(arrival: Arrival) {
    if (!this.state.loaded) {
      this.pending.push(arrival);
      return;
    }
    this.edit(applyArrival(this.state.content, arrival));
  }

  private schedule() {
    if (this.timer) clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      this.timer = null;
      void this.save();
    }, SAVE_DELAY_MS);
  }

  /** Saves now what the composer holds. */
  flush(): Promise<void> {
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    return this.save();
  }

  private save(): Promise<void> {
    return this.enqueue(async () => {
      if (!this.persist || this.conflicted || !this.state.loaded) return;
      const snapshot = this.state.content;
      if (sameContent(snapshot, this.saved)) return;
      try {
        const result = await this.store.save(this.base, this.owner, snapshot);
        if (result.kind === "kept") {
          this.base = { id: result.id, revision: result.revision };
          this.saved = snapshot;
        } else {
          this.base = null;
          this.saved = EMPTY;
          this.set({ sendUnknown: null });
        }
        if (this.state.notice?.kind === "save_failed") this.set({ notice: null });
      } catch (error) {
        if (isConflict(error)) {
          this.conflicted = true;
          this.set({ notice: { kind: "conflict" } });
        } else {
          // Kept unsaved: the next edit or flush tries again.
          this.set({ notice: { kind: "save_failed", error: message(error) } });
        }
      }
    });
  }

  /**
   * Saves what is about to be sent and marks it unknown before it goes, so
   * an app killed mid-send still warns on its next start.
   */
  async beginSend(): Promise<SendToken> {
    // Counted until `finishSend` ends, so the session outlives its composer.
    this.sends += 1;
    try {
      await this.flush();
    } catch (error) {
      this.sendEnded();
      throw error;
    }
    return this.enqueue(async () => {
      const content = this.state.content;
      const prior = this.state.sendUnknown;
      const kept =
        this.persist &&
        !this.conflicted &&
        this.base &&
        sameContent(this.saved, content)
          ? this.base
          : null;
      if (kept && prior === null) {
        // The send goes ahead if this fails; only the restart warning is lost.
        await this.store.mark(kept.id, "").catch(() => undefined);
      }
      return { content, kept, prior };
    });
  }

  finishSend(token: SendToken, outcome: SendOutcome): Promise<void> {
    return this.enqueue(() => this.settle(token, outcome)).finally(() =>
      this.sendEnded()
    );
  }

  private async settle(token: SendToken, outcome: SendOutcome): Promise<void> {
    const { kept } = token;
    if (outcome.kind === "delivered") {
      if (kept) {
        try {
          await this.store.discard(kept);
          if (this.base?.id === kept.id) {
            this.base = null;
            this.saved = EMPTY;
          }
        } catch {
          // A newer revision, written during the send, stays unmarked.
          await this.store.mark(kept.id, null).catch(() => undefined);
        }
      }
      this.set({ sendUnknown: null });
      // Text written during the send stays.
      if (sameContent(this.state.content, token.content)) {
        this.set({ content: EMPTY });
      }
      if (!sameContent(this.state.content, this.saved)) this.schedule();
      return;
    }
    if (outcome.kind === "not_delivered") {
      // An earlier send whose outcome is unknown still may have arrived.
      if (kept) await this.store.mark(kept.id, token.prior).catch(() => undefined);
      this.set({ sendUnknown: token.prior });
      return;
    }
    // Unknown: the draft stays, marked, and nothing sends it again.
    const key = outcome.operationKey || token.prior || "";
    if (kept) {
      await this.store.mark(kept.id, key).catch(() => undefined);
    }
    this.set({ sendUnknown: key });
  }

  private async relist() {
    try {
      this.set({ list: await this.store.list() });
    } catch (error) {
      this.set({ notice: { kind: "load_failed", error: message(error) } });
    }
  }

  refreshList(): Promise<void> {
    if (!this.persist) return Promise.resolve();
    return this.enqueue(() => this.relist());
  }

  /** Moves a held draft to this run, which must not hold text yet. */
  adopt(draft: StoredDraft): Promise<boolean> {
    return this.enqueue(async () => {
      if (!this.persist) return false;
      if (this.base || !isEmptyContent(this.state.content)) {
        this.set({ notice: { kind: "adopt_busy" } });
        return false;
      }
      try {
        const moved = await this.store.adopt(
          { id: draft.id, revision: draft.revision },
          this.owner
        );
        const content = { body: moved.body, attachment: moved.attachment };
        this.base = { id: moved.id, revision: moved.revision };
        this.saved = content;
        this.conflicted = false;
        this.set({ content, sendUnknown: moved.sendUnknown, notice: null });
        return true;
      } catch (error) {
        this.set({ notice: { kind: "action_failed", error: message(error) } });
        return false;
      } finally {
        await this.relist();
      }
    });
  }

  discardHeld(draft: { id: string; revision: number }): Promise<void> {
    return this.enqueue(async () => {
      try {
        await this.store.discard(draft);
      } catch (error) {
        this.set({ notice: { kind: "action_failed", error: message(error) } });
      }
      await this.relist();
    });
  }
}
