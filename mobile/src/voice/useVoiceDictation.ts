import { useCallback, useEffect, useRef, useState } from "react";
import { useAudioRecorder } from "expo-audio";
import {
  getHostClient,
  subscribeVoiceTranscriptions,
  useHostRuntimeStore,
} from "../hosts/HostRuntimeController";
import {
  RecordingPresets,
  ensureMicrophonePermission,
  uploadRecordedAudioToHost,
} from "./host-stt-upload";
import { deliverToDraft } from "../drafts/drafts";
import type { DraftOwner } from "../drafts/model";
import {
  OsSpeechSession,
  isOsSpeechAvailable,
  startOsSpeechRecognition,
} from "./os-speech";

/**
 * Where spoken text goes. A composer names its run's draft, so a result
 * that arrives after the user moved to another agent still reaches the run
 * it was recorded for. A plain field takes text only while it is mounted.
 */
export type VoiceTarget =
  | { draft: DraftOwner; lostMessage: string }
  | { onText: (text: string) => void };

/**
 * Host transcripts still on their way, by channel. One listener outlives
 * every composer, so a late transcript is not dropped with its composer.
 */
const pendingTranscripts = new Map<number, (text: string) => void>();
let transcriptRouting: (() => void) | null = null;

function routeTranscripts() {
  if (transcriptRouting) return;
  transcriptRouting = subscribeVoiceTranscriptions((ev) => {
    const deliver = pendingTranscripts.get(ev.channelId);
    if (!deliver) return;
    pendingTranscripts.delete(ev.channelId);
    if (ev.ok && ev.text) deliver(ev.text);
  });
}

export function useVoiceDictation(
  hostId: string | null,
  targetAgent: string | undefined,
  lang: "ko" | "en",
  target: VoiceTarget
) {
  const voiceMode = useHostRuntimeStore((s) => s.voiceMode);
  const recorder = useAudioRecorder(RecordingPresets.HIGH_QUALITY);
  const [recording, setRecording] = useState(false);
  const [transcribing, setTranscribing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const osSessionRef = useRef<OsSpeechSession | null>(null);
  const pendingChannelRef = useRef<number | null>(null);

  const targetRef = useRef(target);
  targetRef.current = target;
  const mountedRef = useRef(true);

  /** The delivery for a recording starting now. */
  const deliveryNow = useCallback((): ((text: string) => void) => {
    const now = targetRef.current;
    if ("draft" in now) {
      const { draft, lostMessage } = now;
      return (text) => {
        void deliverToDraft(draft, { text, join: "space" }).then((kept) => {
          if (!kept && mountedRef.current) setError(lostMessage);
        });
      };
    }
    return (text) => {
      const latest = targetRef.current;
      if (mountedRef.current && "onText" in latest) latest.onText(text);
    };
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    routeTranscripts();
    // This hook's spinner and error; the text goes through the router.
    const unsubscribe = subscribeVoiceTranscriptions((ev) => {
      if (pendingChannelRef.current !== ev.channelId) return;
      pendingChannelRef.current = null;
      setTranscribing(false);
      if (!ev.ok && ev.error) setError(ev.error);
    });
    return () => {
      mountedRef.current = false;
      unsubscribe();
      // A final OS result after this still goes where it was started for.
      osSessionRef.current?.stop();
      osSessionRef.current = null;
    };
  }, []);

  const start = useCallback(async () => {
    setError(null);
    if (voiceMode === "os" && isOsSpeechAvailable()) {
      const deliver = deliveryNow();
      const sess = startOsSpeechRecognition(
        lang,
        (text, isFinal) => {
          if (isFinal) {
            setRecording(false);
            if (text.trim()) deliver(text.trim());
          }
        },
        (msg) => {
          setRecording(false);
          setError(msg);
        }
      );
      if (sess) {
        osSessionRef.current = sess;
        setRecording(true);
        return;
      }
    }

    // Host E2EE STT recording path (also fallback when OS Speech API is not exposed).
    const ok = await ensureMicrophonePermission();
    if (!ok) {
      setError("Microphone permission denied");
      return;
    }
    await recorder.prepareToRecordAsync();
    recorder.record();
    setRecording(true);
  }, [deliveryNow, lang, recorder, voiceMode]);

  const stop = useCallback(async () => {
    if (osSessionRef.current) {
      osSessionRef.current.stop();
      osSessionRef.current = null;
      setRecording(false);
      return;
    }
    if (!recording) return;
    setRecording(false);
    try {
      await recorder.stop();
      const uri = recorder.uri;
      if (!uri || !hostId) return;
      const client = getHostClient(hostId);
      if (!client) {
        setError("Host is disconnected");
        return;
      }
      setTranscribing(true);
      const deliver = deliveryNow();
      const channel = await uploadRecordedAudioToHost(
        client,
        uri,
        targetAgent,
        "composer"
      );
      pendingTranscripts.set(channel, deliver);
      pendingChannelRef.current = channel;
    } catch (e) {
      setTranscribing(false);
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [deliveryNow, hostId, recorder, recording, targetAgent]);

  return { recording, transcribing, error, start, stop };
}
