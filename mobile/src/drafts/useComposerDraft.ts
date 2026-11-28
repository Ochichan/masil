/**
 * React wrapper of the run's shared `DraftSession`. The composer is keyed by
 * its owner, so moving to another agent mounts a new composer, and this
 * one's late results only touch its own run.
 */
import { useEffect, useState } from "react";
import { AppState } from "react-native";
import { draftSession, mountDraftSession } from "./drafts";
import type { DraftOwner } from "./model";
import type { Arrival, SessionState } from "./session";

export type { DraftNotice } from "./session";

export function useComposerDraft(owner: DraftOwner) {
  const [session] = useState(() => draftSession(owner));
  const [state, setState] = useState<SessionState>(() => session.current);

  useEffect(() => {
    const unsubscribe = session.subscribe(setState);
    setState(session.current);
    const unmount = mountDraftSession(session);
    // Saved when the app leaves the foreground and when the composer goes.
    const sub = AppState.addEventListener("change", (next) => {
      if (next !== "active") void session.flush();
    });
    return () => {
      unsubscribe();
      sub.remove();
      unmount();
    };
  }, [session]);

  return {
    ...state,
    persist: session.persist,
    // Each reads the session's latest content, which may be newer than
    // this render's (an arrival in the same tick).
    setBody: (body: string) =>
      session.edit({ ...session.current.content, body }),
    setAttachment: (attachment: string | null) =>
      session.edit({ ...session.current.content, attachment }),
    arrive: (arrival: Arrival) => session.arrive(arrival),
    beginSend: () => session.beginSend(),
    finishSend: session.finishSend.bind(session),
    adopt: session.adopt.bind(session),
    discardHeld: session.discardHeld.bind(session),
    refreshList: () => session.refreshList(),
  };
}
