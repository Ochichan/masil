/**
 * The prompt queue of one agent as the host lists it (docs/prompt-queue.md).
 * The host decides what each item allows (`actions`); the app shows only
 * that, and the host's store refuses anything else anyway.
 */
import {
  NOT_SENT,
  UNKNOWN_CODES,
  detailCode,
  operationKeyIn,
  outcomeOfReceipt,
} from "../drafts/model";

export type QueueAction =
  | "edit"
  | "attach"
  | "move"
  | "remove"
  | "send"
  | "settle"
  | "copy"
  | "resolve";

const ACTIONS: ReadonlySet<string> = new Set<QueueAction>([
  "edit",
  "attach",
  "move",
  "remove",
  "send",
  "settle",
  "copy",
  "resolve",
]);

/** What a host without `queue_editing` takes: send and remove by id. */
const LEGACY_ACTIONS: ReadonlySet<QueueAction> = new Set<QueueAction>([
  "send",
  "remove",
]);

export interface QueueItem {
  id: number;
  run: string;
  /** The stored position; it has gaps, so a move uses the row instead. */
  position: number;
  state: string;
  /** Queued for an earlier run: it is never sent, only removed or copied. */
  held: boolean;
  revision: number;
  /** Null once the host cleared the body of a sent prompt. */
  preview: string | null;
  attachments: number;
  note: string | null;
  operationKey: string | null;
  actions: QueueAction[];
}

export interface QueueView {
  /** The run the host listed the queue for. */
  run: string;
  /** This run's items, in the host's order. */
  items: QueueItem[];
  held: QueueItem[];
  /**
   * The host listed another run than the agent row the screen shows: the
   * agent restarted, so every item counts as held until the row catches up.
   */
  runChanged: boolean;
}

export const EMPTY_QUEUE: QueueView = {
  run: "",
  items: [],
  held: [],
  runChanged: false,
};

function num(value: unknown, fallback = 0): number {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && /^\d+$/.test(value)) return Number(value);
  return fallback;
}

function str(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

/** The actions an item allows on this client. */
function actionsOf(
  raw: Record<string, unknown>,
  held: boolean,
  editing: boolean
): QueueAction[] {
  if (held) {
    // Whatever the host says, an earlier run's item is not sent from here.
    const listed = Array.isArray(raw.actions) ? raw.actions : null;
    if (!listed) return ["remove"];
    return listed.filter(
      (a): a is QueueAction =>
        typeof a === "string" && (a === "remove" || (a === "copy" && editing))
    );
  }
  if (!Array.isArray(raw.actions)) {
    // A host from before `actions`: what it took, for a staged item.
    // The store refuses to remove a `sending` or `unknown` item of a live run.
    if (raw.state === "staged" || raw.state === undefined) return ["send", "remove"];
    return raw.state === "sent" || raw.state === "not_sent" ? ["remove"] : [];
  }
  return raw.actions.filter(
    (a): a is QueueAction =>
      typeof a === "string" &&
      ACTIONS.has(a) &&
      (editing || LEGACY_ACTIONS.has(a as QueueAction))
  );
}

function itemOf(
  raw: unknown,
  held: boolean,
  editing: boolean
): QueueItem | null {
  if (!raw || typeof raw !== "object") return null;
  const record = raw as Record<string, unknown>;
  const id = num(record.id, NaN);
  if (!Number.isInteger(id)) return null;
  const attachments = Array.isArray(record.attachments)
    ? record.attachments.length
    : 0;
  return {
    id,
    run: str(record.run) ?? "",
    position: num(record.position),
    state: str(record.state) ?? "staged",
    held,
    revision: num(record.revision),
    preview: str(record.preview) ?? str(record.body) ?? str(record.text),
    attachments,
    note: str(record.note),
    operationKey: str(record.operation_key),
    actions: actionsOf(record, held, editing),
  };
}

/**
 * The host's `{run, items, held}` for the agent row `agentRun`. `editing`
 * says whether the host takes edit, move, show and copy.
 */
export function parseQueueView(
  value: unknown,
  agentRun: string,
  editing: boolean
): QueueView {
  const record = (value ?? {}) as Record<string, unknown>;
  const run = str(record.run) ?? "";
  const runChanged = run !== "" && agentRun !== "" && run !== agentRun;
  const list = (raw: unknown, held: boolean) =>
    (Array.isArray(raw) ? raw : [])
      .map((item) => itemOf(item, held, editing))
      .filter((item): item is QueueItem => item !== null);
  const items = list(record.items ?? record.prompts ?? record.queue, runChanged);
  const held = list(record.held, true);
  return runChanged
    ? { run, items: [], held: [...items, ...held], runChanged }
    : { run, items, held, runChanged };
}

/**
 * The position a move asks for: the host places by rank among the run's
 * items, so it is the row's index in `items` (never filtered), plus one.
 */
export function moveTarget(
  view: QueueView,
  id: number,
  direction: "up" | "down"
): number | null {
  const index = view.items.findIndex((item) => item.id === id);
  if (index < 0) return null;
  const target = direction === "up" ? index : index + 2;
  if (target < 1 || target > view.items.length) return null;
  return target;
}

export type QueueFailure =
  /** The item changed, moved on or is being sent: the list is shown again. */
  | "stale"
  | "sending"
  /** It belongs to an earlier run now. */
  | "held"
  /** Sent, or settled, meanwhile. */
  | "not_staged"
  /** The request never left the phone. */
  | "not_sent"
  /** It may have taken effect: a timeout or a dropped connection. */
  | "unknown"
  | "other";

/** What a failed queue request means for the user. */
export function queueFailure(error: unknown): QueueFailure {
  const text = error instanceof Error ? error.message : String(error);
  if (text === NOT_SENT) return "not_sent";
  const coded = /^\[([a-z_]+)\]\s*(.*)$/s.exec(text);
  if (!coded) return "unknown";
  const detail = (coded[2] ?? "").trim();
  // A receipt the CLI printed with a failing exit status, such as a settle
  // that left the send `outcome_unknown`.
  if (detail.startsWith("{")) return receiptKey(detail) === null ? "other" : "unknown";
  const code = detailCode(detail) ?? coded[1] ?? "";
  if (UNKNOWN_CODES.has(code)) return "unknown";
  switch (code) {
    case "queue_stale":
      return "stale";
    case "queue_sending":
      return "sending";
    case "queue_held":
      return "held";
    case "queue_not_staged":
      return "not_staged";
    default:
      return "other";
  }
}

/** The operation key of a printed receipt whose outcome is unknown. */
function receiptKey(detail: string): string | null {
  try {
    const outcome = outcomeOfReceipt(JSON.parse(detail));
    return outcome.kind === "unknown" ? outcome.operationKey : null;
  } catch {
    return "";
  }
}

/** The operation key a failed send names, when it names one. */
export function failureKey(error: unknown): string | null {
  const text = error instanceof Error ? error.message : String(error);
  const detail = /^\[[a-z_]+\]\s*(.*)$/s.exec(text)?.[1]?.trim() ?? "";
  if (detail.startsWith("{")) return receiptKey(detail) || null;
  return operationKeyIn(text);
}

/** The first line of a preview, for a row. */
export function previewLine(preview: string | null): string | null {
  if (preview === null) return null;
  return preview.trim().split("\n")[0] ?? "";
}
