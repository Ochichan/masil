/**
 * Composer draft identity and send-outcome rules for the mobile app.
 *
 * A draft belongs to one agent run on one host: host, server socket, pane
 * and run must all match a listed agent for the draft to be bound to it.
 * Name, cwd and provider are never compared, so a restarted agent in the
 * same pane does not inherit the previous run's text; that draft is held
 * until the user adopts or discards it.
 */
import type { AgentRow } from "../protocol/schemas";

export interface DraftOwner {
  hostId: string;
  serverSocket: string;
  pane: string;
  run: string;
}

export interface DraftContent {
  body: string;
  attachment: string | null;
}

export interface StoredDraft extends DraftContent {
  id: string;
  owner: DraftOwner;
  revision: number;
  /** Set while the outcome of the last send is unknown: the operation key, or "". */
  sendUnknown: string | null;
  updatedMs: number;
}

export interface DamagedDraft {
  id: string;
  reason: string;
}

export interface DraftList {
  drafts: StoredDraft[];
  damaged: DamagedDraft[];
}

export function draftOwnerOf(hostId: string, agent: AgentRow): DraftOwner {
  return {
    hostId,
    serverSocket: agent.server_socket ?? "",
    pane: agent.pane_id || agent.pane || "",
    run: agent.run ?? "",
  };
}

/** Only a run with an identity can keep a draft across restarts. */
export function canPersist(owner: DraftOwner): boolean {
  return owner.run !== "" && owner.pane !== "";
}

export function ownerKey(owner: DraftOwner): string {
  return JSON.stringify([owner.hostId, owner.serverSocket, owner.pane, owner.run]);
}

export function sameOwner(a: DraftOwner, b: DraftOwner): boolean {
  return (
    a.hostId === b.hostId &&
    a.serverSocket === b.serverSocket &&
    a.pane === b.pane &&
    a.run === b.run
  );
}

export function isEmptyContent(content: DraftContent): boolean {
  return content.body.trim() === "" && !content.attachment;
}

export function sameContent(a: DraftContent, b: DraftContent): boolean {
  return a.body === b.body && (a.attachment ?? null) === (b.attachment ?? null);
}

export function boundDraft(
  list: DraftList,
  owner: DraftOwner
): StoredDraft | null {
  return list.drafts.find((d) => sameOwner(d.owner, owner)) ?? null;
}

/** Drafts of this host whose run is not in the agent list. */
export function heldDrafts(
  list: DraftList,
  hostId: string,
  agents: AgentRow[]
): StoredDraft[] {
  const listed = agents.map((a) => draftOwnerOf(hostId, a));
  return list.drafts.filter(
    (d) =>
      d.owner.hostId === hostId && !listed.some((o) => sameOwner(o, d.owner))
  );
}

export type SendOutcome =
  | { kind: "delivered" }
  | { kind: "not_delivered" }
  | { kind: "unknown"; operationKey: string };

/** Codes whose outcome is unknown, mirroring `managed::failure` Class::Unknown. */
export const UNKNOWN_CODES: ReadonlySet<string> = new Set([
  "wait_timeout",
  "interrupt_partial",
  "ticket_gap",
  "receipt_not_retained",
  "epoch_closed",
  "epoch_unknown",
  "sequence_exhausted",
  "ledger_corrupt",
  "retire_mismatch",
  "api_timeout",
  "outcome_unknown",
  "observation_lost",
  "literal_partial",
]);

const DELIVERED_STAGES = new Set([
  "delivered",
  "native_accepted",
  "user_confirmed_delivered",
  // A literal slash or shell command: text and Enter reached the pane.
  "keys_delivered",
]);

const NOT_DELIVERED_STAGES = new Set([
  "not_delivered",
  "user_confirmed_not_delivered",
]);

/** The message of a request refused before it left the phone (`HostClient.request`). */
export const NOT_SENT = "Host is not connected";

/** The operation key in text that names its `operation resolve` command. */
export function operationKeyIn(text: string): string | null {
  const match = /operation resolve ([^\s`]+)/.exec(text);
  return match?.[1] ?? null;
}

/** What a prompt request's receipt says about delivery. */
export function outcomeOfReceipt(value: unknown): SendOutcome {
  const receipt = (value ?? {}) as Record<string, unknown>;
  const stage = typeof receipt.stage === "string" ? receipt.stage : "";
  if (DELIVERED_STAGES.has(stage)) return { kind: "delivered" };
  if (NOT_DELIVERED_STAGES.has(stage)) return { kind: "not_delivered" };
  const key =
    typeof receipt.operation_key === "string" ? receipt.operation_key : "";
  return { kind: "unknown", operationKey: key };
}

/**
 * The failure code in a host error detail. The host relays the CLI's
 * stderr, `masil-agent: error[CODE]: CODE: detail`, and the managed store
 * wraps codes as `store_unavailable: CODE: detail`.
 */
export function detailCode(detail: string): string | null {
  const printed = /error\[([a-z_]+)\]/.exec(detail)?.[1];
  if (printed) return printed;
  const bare = detail.replace(/^store_unavailable: /, "");
  return /^([a-z_]+):/.exec(bare)?.[1] ?? null;
}

/**
 * What a failed request says about delivery. A request that never left the
 * phone was not delivered; a timeout or a dropped connection after it left
 * may have been. A host failure is unknown when its code is.
 */
export function outcomeOfError(error: unknown): SendOutcome {
  const text = error instanceof Error ? error.message : String(error);
  if (text === NOT_SENT) {
    return { kind: "not_delivered" };
  }
  const unknown: SendOutcome = {
    kind: "unknown",
    operationKey: operationKeyIn(text) ?? "",
  };
  const coded = /^\[([a-z_]+)\]\s*(.*)$/s.exec(text);
  if (!coded) return unknown;
  const code = coded[1] ?? "";
  const detail = (coded[2] ?? "").trim();
  if (UNKNOWN_CODES.has(code)) return unknown;
  // A receipt the CLI printed with a failing exit status, such as `pending`.
  if (detail.startsWith("{")) {
    try {
      return outcomeOfReceipt(JSON.parse(detail));
    } catch {
      return unknown;
    }
  }
  const inner = detailCode(detail);
  if (inner && UNKNOWN_CODES.has(inner)) return unknown;
  if (operationKeyIn(detail)) return unknown;
  return { kind: "not_delivered" };
}

/** The first line of a draft, for a list. */
export function draftPreview(body: string, max = 80): string {
  const line = body.trim().split("\n")[0] ?? "";
  return line.length > max ? `${line.slice(0, max - 1)}…` : line;
}
