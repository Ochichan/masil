import { describe, expect, it } from "vitest";
import {
  copyQueueItem,
  editQueueItem,
  moveQueueItem,
  removeQueueItem,
  sendQueueItem,
  showQueueItem,
  type QueueClient,
} from "./api";

function recorder() {
  const calls: [string, Record<string, unknown> | undefined][] = [];
  const client: QueueClient = {
    request: async <T>(type: string, params?: Record<string, unknown>) => {
      calls.push([type, params]);
      return {} as T;
    },
  };
  return { client, calls };
}

const agent = { server_socket: "/tmp/s", pane: "%3", name: "builder" };
const base = { server_socket: "/tmp/s", pane: "%3", target: "%3" };

describe("queue requests", () => {
  it("carry the item and the revision the user saw", async () => {
    const { client, calls } = recorder();
    await sendQueueItem(client, agent, 7, 4);
    await removeQueueItem(client, agent, 7, 5);
    await editQueueItem(client, agent, 7, "new text", 6);
    await moveQueueItem(client, agent, 7, 2, 7);
    await showQueueItem(client, agent, 7);
    await copyQueueItem(client, agent, 9);
    expect(calls).toEqual([
      ["agent.queue.send.request", { ...base, item_id: 7, revision: 4 }],
      ["agent.queue.remove.request", { ...base, item_id: 7, revision: 5 }],
      ["agent.queue.edit.request", { ...base, item_id: 7, text: "new text", revision: 6 }],
      ["agent.queue.move.request", { ...base, item_id: 7, position: 2, revision: 7 }],
      ["agent.queue.show.request", { ...base, item_id: 7 }],
      ["agent.queue.copy.request", { ...base, item_id: 9 }],
    ]);
  });

  it("target the agent by name when it has no pane", async () => {
    const { client, calls } = recorder();
    await sendQueueItem(client, { ...agent, pane: "" }, 1, 1);
    expect(calls[0]?.[1]?.target).toBe("builder");
  });
});
