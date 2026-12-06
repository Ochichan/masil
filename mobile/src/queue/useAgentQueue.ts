import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { NOT_SENT, outcomeOfReceipt } from "../drafts/model";
import { getHostClient } from "../hosts/HostRuntimeController";
import type { AgentRow } from "../protocol/schemas";
import {
  addToQueue,
  copyQueueItem,
  editQueueItem,
  listQueue,
  moveQueueItem,
  removeQueueItem,
  sendQueueItem,
  showQueueItem,
  type QueueClient,
} from "./api";
import {
  EMPTY_QUEUE,
  failureKey,
  moveTarget,
  parseQueueView,
  queueFailure,
  type QueueItem,
  type QueueView,
} from "./model";

export interface QueueBody {
  id: number;
  revision: number;
  body: string;
}

export type SaveResult = "saved" | "conflict" | "failed";

export interface AgentQueue {
  view: QueueView;
  /** Why the last list did not load; the list then shows what it had. */
  loadError: string | null;
  /** What the last change came to, when it needs reading. */
  notice: string | null;
  /** The item a change is on its way for. */
  busy: number | null;
  load: () => Promise<void>;
  send: (item: QueueItem) => Promise<void>;
  remove: (item: QueueItem) => Promise<void>;
  copy: (item: QueueItem) => Promise<void>;
  move: (item: QueueItem, direction: "up" | "down") => Promise<void>;
  /** The whole body, for the editor; null when it could not be read. */
  show: (item: QueueItem) => Promise<QueueBody | null>;
  save: (edit: QueueBody) => Promise<SaveResult>;
  saveAsNew: (body: string) => Promise<boolean>;
  dismissNotice: () => void;
}

/**
 * One agent's queue on one host. A list that answers after the screen moved
 * to another agent is dropped; every change reloads the list, whatever its
 * result, so the rows show what the host has now.
 */
export function useAgentQueue(
  hostId: string | null,
  agent: AgentRow | null,
  editing: boolean,
  notify: (text: string, isError?: boolean) => void,
  /** Called after a send the host answered, so the timeline catches up. */
  onSent?: () => void
): AgentQueue {
  const { t } = useTranslation();
  const [raw, setRaw] = useState<unknown>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState<number | null>(null);
  const serial = useRef(0);
  const onSentRef = useRef(onSent);
  onSentRef.current = onSent;
  const owner = hostId && agent ? `${hostId}::${agent.remote_id}` : "";
  const ownerRef = useRef(owner);
  ownerRef.current = owner;

  const view = useMemo(
    () =>
      raw === null
        ? EMPTY_QUEUE
        : parseQueueView(raw, agent?.run ?? "", editing),
    [raw, agent?.run, editing]
  );
  const viewRef = useRef(view);
  viewRef.current = view;

  // The agent identity a request is for, fixed when it starts.
  const target = useMemo(
    () => ({
      server_socket: agent?.server_socket ?? "",
      pane: agent?.pane ?? "",
      name: agent?.name ?? "",
    }),
    [agent?.server_socket, agent?.pane, agent?.name]
  );

  useEffect(() => {
    serial.current += 1;
    setRaw(null);
    setLoadError(null);
    setNotice(null);
    setBusy(null);
  }, [owner]);

  const load = useCallback(async () => {
    if (!hostId || !owner) return;
    const client = getHostClient(hostId);
    if (!client || client.connectionState !== "connected") return;
    const mine = ++serial.current;
    const forOwner = owner;
    try {
      const value = await listQueue(client, target);
      if (mine !== serial.current || ownerRef.current !== forOwner) return;
      setRaw(value);
      setLoadError(null);
    } catch (e) {
      if (mine !== serial.current || ownerRef.current !== forOwner) return;
      setLoadError(e instanceof Error ? e.message : String(e));
    }
  }, [hostId, owner, target]);

  useEffect(() => {
    void load();
  }, [load]);

  const failureText = useCallback(
    (error: unknown): string => {
      switch (queueFailure(error)) {
        case "stale":
          return t("queueStale");
        case "sending":
          return t("queueSending");
        case "held":
          return t("queueHeldError");
        case "not_staged":
          return t("queueNotStaged");
        case "not_sent":
          return t("sendFailed", { error: t("disconnected") });
        case "unknown":
          return t("queueOutcomeUnknown");
        default:
          return error instanceof Error ? error.message : String(error);
      }
    },
    [t]
  );

  /** One change; the list reloads after it whatever happened. */
  const act = useCallback(
    async <T>(
      id: number | null,
      run: (client: QueueClient) => Promise<T>
    ): Promise<
      | { ok: true; value: T; current: boolean }
      | { ok: false; error: unknown; current: boolean }
    > => {
      const client = hostId && owner ? getHostClient(hostId) : null;
      if (!client) {
        const error = new Error(NOT_SENT);
        setNotice(failureText(error));
        return { ok: false, error, current: true };
      }
      const forOwner = owner;
      setBusy(id);
      setNotice(null);
      try {
        const value = await run(client);
        return { ok: true, value, current: ownerRef.current === forOwner };
      } catch (error) {
        const current = ownerRef.current === forOwner;
        if (current) setNotice(failureText(error));
        return { ok: false, error, current };
      } finally {
        if (ownerRef.current === forOwner) {
          setBusy(null);
          await load();
        }
      }
    },
    [hostId, owner, failureText, load]
  );

  const send = useCallback(
    async (item: QueueItem) => {
      const result = await act(item.id, (client) =>
        sendQueueItem(client, target, item.id, item.revision)
      );
      // A late answer for an agent the screen left says nothing here.
      if (!result.current) return;
      if (!result.ok) {
        const key = failureKey(result.error) ?? item.operationKey;
        if (queueFailure(result.error) === "unknown" && key) {
          setNotice(t("queueResolveHint", { key }));
        }
        return;
      }
      onSentRef.current?.();
      const outcome = outcomeOfReceipt(result.value);
      if (outcome.kind === "delivered") {
        notify(t("queueSent"));
      } else {
        const key =
          outcome.kind === "unknown" && outcome.operationKey
            ? outcome.operationKey
            : item.operationKey ?? "";
        setNotice(t("queueResolveHint", { key }));
      }
    },
    [act, target, notify, t]
  );

  const remove = useCallback(
    async (item: QueueItem) => {
      await act(item.id, (client) =>
        removeQueueItem(client, target, item.id, item.revision)
      );
    },
    [act, target]
  );

  const copy = useCallback(
    async (item: QueueItem) => {
      const result = await act(item.id, (client) =>
        copyQueueItem(client, target, item.id)
      );
      if (result.ok && result.current) notify(t("queueCopied"));
    },
    [act, target, notify, t]
  );

  const move = useCallback(
    async (item: QueueItem, direction: "up" | "down") => {
      const position = moveTarget(viewRef.current, item.id, direction);
      if (position === null) return;
      await act(item.id, (client) =>
        moveQueueItem(client, target, item.id, position, item.revision)
      );
    },
    [act, target]
  );

  const show = useCallback(
    async (item: QueueItem): Promise<QueueBody | null> => {
      const client = hostId && owner ? getHostClient(hostId) : null;
      if (!client) {
        setNotice(t("sendFailed", { error: t("disconnected") }));
        return null;
      }
      const forOwner = owner;
      // The body of an agent the screen left must not open in the editor.
      const current = () => ownerRef.current === forOwner;
      setBusy(item.id);
      try {
        const value = await showQueueItem(client, target, item.id);
        if (!current()) return null;
        const body = typeof value.body === "string" ? value.body : null;
        const revision =
          typeof value.revision === "number" ? value.revision : null;
        if (body === null || revision === null) {
          setNotice(t("queueNotStaged"));
          return null;
        }
        return { id: item.id, revision, body };
      } catch (error) {
        if (!current()) return null;
        setNotice(failureText(error));
        void load();
        return null;
      } finally {
        if (current()) setBusy(null);
      }
    },
    [hostId, owner, target, t, failureText, load]
  );

  const save = useCallback(
    async (edit: QueueBody): Promise<SaveResult> => {
      const result = await act(edit.id, (client) =>
        editQueueItem(client, target, edit.id, edit.body, edit.revision)
      );
      if (result.ok) {
        if (result.current) notify(t("queueSaved"));
        return "saved";
      }
      const failure = queueFailure(result.error);
      return failure === "stale" ||
        failure === "held" ||
        failure === "not_staged" ||
        failure === "sending"
        ? "conflict"
        : "failed";
    },
    [act, target, notify, t]
  );

  const saveAsNew = useCallback(
    async (body: string) => {
      const result = await act(null, (client) =>
        addToQueue(client, target, body)
      );
      if (result.ok && result.current) notify(t("queueAdded"));
      return result.ok;
    },
    [act, target, notify, t]
  );

  const dismissNotice = useCallback(() => setNotice(null), []);

  return {
    view,
    loadError,
    notice,
    busy,
    load,
    send,
    remove,
    copy,
    move,
    show,
    save,
    saveAsNew,
    dismissNotice,
  };
}
