/**
 * The queue RPCs (agent/src/remote/rpc.rs). Every change carries the
 * revision the user saw, so the host refuses it if the item changed since.
 */
import type { AgentRow } from "../protocol/schemas";

export interface QueueClient {
  request<T = Record<string, unknown>>(
    type: string,
    params?: Record<string, unknown>
  ): Promise<T>;
}

type Agent = Pick<AgentRow, "server_socket" | "pane" | "name">;

function base(agent: Agent): Record<string, unknown> {
  return {
    server_socket: agent.server_socket,
    pane: agent.pane,
    target: agent.pane || agent.name,
  };
}

export function listQueue(client: QueueClient, agent: Agent) {
  return client.request<Record<string, unknown>>(
    "agent.queue.list.request",
    base(agent)
  );
}

export function addToQueue(client: QueueClient, agent: Agent, text: string) {
  return client.request("agent.queue.add.request", { ...base(agent), text });
}

/** The whole body of one item, with its current revision. */
export function showQueueItem(client: QueueClient, agent: Agent, id: number) {
  return client.request<Record<string, unknown>>("agent.queue.show.request", {
    ...base(agent),
    item_id: id,
  });
}

export function editQueueItem(
  client: QueueClient,
  agent: Agent,
  id: number,
  text: string,
  revision: number
) {
  return client.request("agent.queue.edit.request", {
    ...base(agent),
    item_id: id,
    text,
    revision,
  });
}

/** `position` is the rank among the run's items (`moveTarget`). */
export function moveQueueItem(
  client: QueueClient,
  agent: Agent,
  id: number,
  position: number,
  revision: number
) {
  return client.request("agent.queue.move.request", {
    ...base(agent),
    item_id: id,
    position,
    revision,
  });
}

/** Sends, or settles a cut-off send of, this one item. */
export function sendQueueItem(
  client: QueueClient,
  agent: Agent,
  id: number,
  revision: number
) {
  return client.request<Record<string, unknown>>("agent.queue.send.request", {
    ...base(agent),
    item_id: id,
    revision,
  });
}

export function removeQueueItem(
  client: QueueClient,
  agent: Agent,
  id: number,
  revision: number
) {
  return client.request("agent.queue.remove.request", {
    ...base(agent),
    item_id: id,
    revision,
  });
}

/** A new item for the agent's current run with this item's body and paths. */
export function copyQueueItem(client: QueueClient, agent: Agent, id: number) {
  return client.request("agent.queue.copy.request", {
    ...base(agent),
    item_id: id,
  });
}
