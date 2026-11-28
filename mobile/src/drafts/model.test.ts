import { describe, expect, it } from "vitest";
import {
  NOT_SENT,
  draftOwnerOf,
  outcomeOfError,
  outcomeOfReceipt,
} from "./model";
import type { AgentRow } from "../protocol/schemas";

const err = (m: string) => new Error(m);

describe("send outcomes", () => {
  it("reads delivery from the receipt stage", () => {
    expect(outcomeOfReceipt({ stage: "delivered" }).kind).toBe("delivered");
    expect(outcomeOfReceipt({ stage: "native_accepted" }).kind).toBe("delivered");
    expect(outcomeOfReceipt({ stage: "keys_delivered" }).kind).toBe("delivered");
    expect(outcomeOfReceipt({ stage: "not_delivered" }).kind).toBe("not_delivered");
    expect(
      outcomeOfReceipt({ stage: "unknown", operation_key: "run:r/prompt/2" })
    ).toEqual({ kind: "unknown", operationKey: "run:r/prompt/2" });
    expect(outcomeOfReceipt(null).kind).toBe("unknown");
  });

  it("treats only a request that never left the phone as not delivered", () => {
    expect(outcomeOfError(err(NOT_SENT)).kind).toBe("not_delivered");
    expect(outcomeOfError(err("RPC timeout: agent.prompt.request")).kind).toBe(
      "unknown"
    );
    expect(outcomeOfError(err("Connection closed")).kind).toBe("unknown");
    expect(outcomeOfError(err("something odd")).kind).toBe("unknown");
  });

  it("reads the codes the host relays from the CLI's stderr and receipts", () => {
    // `agent/src/main.rs` prints `masil-agent: error[CODE]: message`.
    expect(
      outcomeOfError(
        err("[prompt_failed] masil-agent: error[wait_timeout]: wait_timeout: no reply")
      ).kind
    ).toBe("unknown");
    expect(
      outcomeOfError(
        err(
          "[prompt_failed] masil-agent: error[outcome_unknown]: store_unavailable: outcome_unknown: check, then `agent operation resolve run:r/prompt/8`"
        )
      )
    ).toEqual({ kind: "unknown", operationKey: "run:r/prompt/8" });
    expect(
      outcomeOfError(
        err("[prompt_failed] store_unavailable: wait_timeout: lost the reply")
      ).kind
    ).toBe("unknown");
    expect(
      outcomeOfError(
        err(
          "[prompt_failed] masil-agent: error[identity_mismatch]: identity_mismatch: run changed"
        )
      ).kind
    ).toBe("not_delivered");
    // A receipt printed with a failing exit status becomes the error text.
    expect(
      outcomeOfError(
        err(
          '[prompt_failed] {"operation":3,"run":"r","stage":"unknown","operation_key":"run:r/prompt/3"}'
        )
      )
    ).toEqual({ kind: "unknown", operationKey: "run:r/prompt/3" });
    expect(
      outcomeOfError(err('[prompt_failed] {"stage":"not_delivered"}')).kind
    ).toBe("not_delivered");
  });

  it("reads unknown codes, also inside prompt_failed", () => {
    expect(outcomeOfError(err("[literal_partial] typed, Enter unsure")).kind).toBe(
      "unknown"
    );
    expect(outcomeOfError(err("[outcome_unknown] maybe")).kind).toBe("unknown");
    expect(
      outcomeOfError(
        err("[prompt_failed] wait_timeout: check, then `agent operation resolve run:r/prompt/7`")
      )
    ).toEqual({ kind: "unknown", operationKey: "run:r/prompt/7" });
    expect(
      outcomeOfError(err("[prompt_failed] identity_mismatch: run changed")).kind
    ).toBe("not_delivered");
    expect(outcomeOfError(err("[invalid_argument] too long")).kind).toBe(
      "not_delivered"
    );
  });
});

describe("draft owner", () => {
  it("prefers the pane id and keeps the run", () => {
    const agent = {
      server_socket: "/s",
      pane: "work:1.0",
      pane_id: "%4",
      run: "r9",
    } as AgentRow;
    expect(draftOwnerOf("h", agent)).toEqual({
      hostId: "h",
      serverSocket: "/s",
      pane: "%4",
      run: "r9",
    });
  });
});
