import React, { useMemo, useRef, useState } from "react";
import {
  ActivityIndicator,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  TextInput,
  View,
} from "react-native";
import {
  ArrowUp,
  Inbox,
  ListPlus,
  Mic,
  MicOff,
  Paperclip,
  Square,
  Terminal,
  X,
} from "lucide-react-native";
import { useTranslation } from "react-i18next";
import {
  draftOwnerOf,
  heldDrafts,
  outcomeOfError,
  outcomeOfReceipt,
  type DraftContent,
  type SendOutcome,
} from "../drafts/model";
import { useComposerDraft, type DraftNotice } from "../drafts/useComposerDraft";
import type { AgentRow, PluginCommandDef } from "../protocol/schemas";
import { ConfirmModal } from "./ConfirmModal";
import { HeldDraftsSheet } from "./HeldDraftsSheet";
import { useMasilTheme } from "../theme/ThemeProvider";
import { FONTS } from "../theme/typography";
import { useVoiceDictation } from "../voice/useVoiceDictation";

/** Whether a plugin command ran, and the text it returned for the composer. */
export interface PluginResult {
  ok: boolean;
  draft?: string | null;
}

/**
 * The parent mounts one composer per agent run (`key={ownerKey(...)}`), so a
 * composer's text, pending saves and late results stay with its own run.
 */
interface MobileComposerProps {
  hostId: string;
  agent: AgentRow;
  /** The host's listed agents, to find drafts of runs that are gone. */
  agents: AgentRow[];
  isWorking: boolean;
  pluginCommands?: PluginCommandDef[];
  /** Resolves to the prompt receipt. */
  onSend: (text: string) => Promise<unknown>;
  onPluginCommand?: (cmd: PluginCommandDef, args: string) => Promise<PluginResult>;
  onQueueAdd: (text: string) => Promise<unknown>;
  onInterrupt: () => Promise<void>;
}

function noticeText(
  notice: DraftNotice,
  t: (key: string, opts?: Record<string, unknown>) => string
): string {
  switch (notice.kind) {
    case "no_identity":
      return t("draftNoIdentity");
    case "load_failed":
      return t("draftLoadFailed", { error: notice.error });
    case "save_failed":
      return t("draftSaveFailed", { error: notice.error });
    case "conflict":
      return t("draftConflict");
    case "adopt_busy":
      return t("heldDraftBusy");
    case "action_failed":
      return notice.error;
  }
}

export function MobileComposer({
  hostId,
  agent,
  agents,
  isWorking,
  pluginCommands = [],
  onSend,
  onPluginCommand,
  onQueueAdd,
  onInterrupt,
}: MobileComposerProps) {
  const { palette } = useMasilTheme();
  const { t, i18n } = useTranslation();
  const [owner] = useState(() => draftOwnerOf(hostId, agent));
  const drafts = useComposerDraft(owner);
  const draft = drafts.content.body;
  const attachment = drafts.content.attachment;
  const setDraft = drafts.setBody;
  const setAttachment = drafts.setAttachment;
  const [busy, setBusy] = useState(false);
  const [confirmResend, setConfirmResend] = useState<
    null | "send" | "queue"
  >(null);
  const [heldOpen, setHeldOpen] = useState(false);
  const held = useMemo(
    () => heldDrafts(drafts.list, hostId, agents),
    [drafts.list, hostId, agents]
  );
  const heldCount = held.length + drafts.list.damaged.length;
  const agentName = agent.name || agent.pane;

  const matchingSlashCommands = useMemo(() => {
    if (!pluginCommands.length) return [];
    const trimmed = draft.trimStart();
    if (!trimmed.startsWith("/") || trimmed.includes("\n")) return [];
    const token = trimmed.slice(1).split(/\s+/)[0]?.toLowerCase() ?? "";
    if (trimmed.includes(" ")) return [];
    return pluginCommands
      .filter(
        (c) =>
          !token ||
          c.slash.toLowerCase().startsWith(token) ||
          c.title.toLowerCase().includes(token)
      )
      .slice(0, 6);
  }, [draft, pluginCommands]);

  const lang = i18n.language.startsWith("ko") ? "ko" : "en";
  const voice = useVoiceDictation(hostId, agentName, lang, {
    draft: owner,
    lostMessage: t("voiceDraftLost"),
  });

  const hasText = draft.trim().length > 0;

  const finalText = (content: DraftContent): string => {
    const body = content.body.trim();
    if (!body) return "";
    return content.attachment ? `${body}\n\nFile: ${content.attachment}` : body;
  };

  /** The plugin command a composer text runs, when it names one. */
  const pluginCall = (content: DraftContent, text: string) => {
    if (content.attachment || !onPluginCommand || !text.startsWith("/")) {
      return null;
    }
    const firstSpace = text.indexOf(" ");
    const cmdToken = (
      firstSpace === -1 ? text.slice(1) : text.slice(1, firstSpace)
    ).toLowerCase();
    const args = firstSpace === -1 ? "" : text.slice(firstSpace + 1).trim();
    const cmd = pluginCommands.find((c) => c.slash.toLowerCase() === cmdToken);
    return cmd ? { cmd, args } : null;
  };

  const sending = useRef(false);

  /**
   * Sends what the draft holds when the send starts (`token.content`, which
   * may be newer than this render). The draft goes only once delivery is
   * confirmed. A plugin's returned text fills the composer afterwards, so it
   * replaces the command it answers instead of joining it.
   */
  const dispatch = async (
    go: (content: DraftContent) => Promise<PluginResult | SendOutcome>
  ): Promise<void> => {
    if (sending.current) return;
    sending.current = true;
    setBusy(true);
    try {
      const token = await drafts.beginSend();
      const result = await go(token.content);
      const outcome: SendOutcome =
        "ok" in result
          ? { kind: result.ok ? "delivered" : "not_delivered" }
          : result;
      await drafts.finishSend(token, outcome);
      if ("ok" in result && result.draft) drafts.arrive({ text: result.draft });
    } finally {
      sending.current = false;
      setBusy(false);
    }
  };

  const notSent: SendOutcome = { kind: "not_delivered" };

  const handleSend = async (confirmed = false) => {
    if (!hasText || busy || !drafts.loaded) return;
    if (drafts.sendUnknown !== null && !confirmed) {
      setConfirmResend("send");
      return;
    }
    await dispatch(async (content) => {
      const text = finalText(content);
      if (!text) return notSent;
      const plugin = pluginCall(content, text);
      if (plugin && onPluginCommand) {
        return onPluginCommand(plugin.cmd, plugin.args);
      }
      // Error feedback is shown by the parent; the draft stays for a retry.
      return onSend(text).then(outcomeOfReceipt, outcomeOfError);
    });
  };

  const handleSelectSlash = async (cmd: PluginCommandDef) => {
    if (cmd.argument_hint) {
      setDraft(`/${cmd.slash} `);
      return;
    }
    if (onPluginCommand && !busy && drafts.loaded) {
      // Only the slash token was in the composer; it goes once the command ran.
      await dispatch(() => onPluginCommand(cmd, ""));
    }
  };

  const handleQueue = async (confirmed = false) => {
    if (!hasText || busy || !drafts.loaded) return;
    if (drafts.sendUnknown !== null && !confirmed) {
      setConfirmResend("queue");
      return;
    }
    // An enqueue that timed out may have been added; the draft stays marked.
    await dispatch(async (content) => {
      const text = finalText(content);
      if (!text) return notSent;
      return onQueueAdd(text).then(
        (): SendOutcome => ({ kind: "delivered" }),
        outcomeOfError
      );
    });
  };

  const handleInterrupt = async () => {
    if (busy) return;
    setBusy(true);
    try {
      await onInterrupt();
    } catch {
      // Handled by parent toast.
    } finally {
      setBusy(false);
    }
  };

  return (
    <View
      style={[
        styles.wrapper,
        { backgroundColor: palette.canvas, borderTopColor: palette.hairline },
      ]}
    >
      {isWorking ? (
        <View style={styles.workingBar}>
          <View
            style={[
              styles.spinnerRing,
              { borderColor: palette.borderSubtle },
            ]}
          >
            <ActivityIndicator size="small" color={palette.success} />
          </View>
          <Text style={[styles.workingLabel, { color: palette.textSecondary }]}>
            {t("working")}
          </Text>
        </View>
      ) : null}

      {attachment ? (
        <View
          style={[
            styles.chip,
            { backgroundColor: palette.raised, borderColor: palette.borderSubtle },
          ]}
        >
          <Paperclip size={12} color={palette.accent} />
          <Text
            numberOfLines={1}
            style={[styles.chipText, { color: palette.text }]}
          >
            {attachment}
          </Text>
          <Pressable onPress={() => setAttachment(null)} hitSlop={8}>
            <X size={13} color={palette.muted} />
          </Pressable>
        </View>
      ) : null}

      {matchingSlashCommands.length > 0 ? (
        <View
          style={[
            styles.slashBox,
            {
              backgroundColor: palette.panel,
              borderColor: palette.borderSubtle,
            },
          ]}
        >
          <ScrollView keyboardShouldPersistTaps="handled" style={{ maxHeight: 190 }}>
            {matchingSlashCommands.map((cmd, idx) => (
              <Pressable
                key={`${cmd.plugin_id}:${cmd.id}`}
                onPress={() => void handleSelectSlash(cmd)}
                style={[
                  styles.slashRow,
                  idx > 0 && {
                    borderTopWidth: 1,
                    borderTopColor: palette.hairline,
                  },
                ]}
              >
                <Terminal size={13} color={palette.accent} />
                <View style={{ flex: 1, minWidth: 0 }}>
                  <View style={styles.slashTop}>
                    <Text style={[styles.slashName, { color: palette.accent }]}>
                      /{cmd.slash}
                      {cmd.argument_hint ? ` ${cmd.argument_hint}` : ""}
                    </Text>
                    <Text
                      numberOfLines={1}
                      style={[styles.slashPlugin, { color: palette.muted }]}
                    >
                      {cmd.plugin_id}
                    </Text>
                  </View>
                  <Text
                    numberOfLines={1}
                    style={[styles.slashDesc, { color: palette.textSecondary }]}
                  >
                    {cmd.description || cmd.title}
                  </Text>
                </View>
              </Pressable>
            ))}
          </ScrollView>
        </View>
      ) : null}

      {voice.error ? (
        <Text style={[styles.voiceError, { color: palette.danger }]}>
          {voice.error}
        </Text>
      ) : null}

      {drafts.sendUnknown !== null ? (
        <Text
          style={[styles.voiceError, { color: palette.warning }]}
        >
          {drafts.sendUnknown
            ? t("draftSendUnknownKey", { key: drafts.sendUnknown })
            : t("draftSendUnknown")}
        </Text>
      ) : null}

      {drafts.notice ? (
        <Text
          style={[
            styles.voiceError,
            {
              color:
                drafts.notice.kind === "no_identity"
                  ? palette.muted
                  : palette.danger,
            },
          ]}
        >
          {noticeText(drafts.notice, t)}
        </Text>
      ) : null}

      {heldCount > 0 ? (
        <Pressable
          onPress={() => {
            void drafts.refreshList();
            setHeldOpen(true);
          }}
          style={[
            styles.chip,
            { backgroundColor: palette.raised, borderColor: palette.borderSubtle },
          ]}
          accessibilityRole="button"
        >
          <Inbox size={12} color={palette.accent} />
          <Text style={[styles.chipText, { color: palette.text }]}>
            {t("heldDraftsChip", { count: heldCount })}
          </Text>
        </Pressable>
      ) : null}

      <View
        style={[
          styles.composerBox,
          {
            backgroundColor: palette.panel,
            borderColor: palette.hairline,
          },
        ]}
      >
        <Pressable
          onPress={() => void (voice.recording ? voice.stop() : voice.start())}
          style={[
            styles.ghostBtn,
            voice.recording && { backgroundColor: palette.danger },
          ]}
          accessibilityLabel={
            voice.recording ? t("voiceStop") : t("voiceStart")
          }
        >
          {voice.transcribing ? (
            <ActivityIndicator size="small" color={palette.accent} />
          ) : voice.recording ? (
            <MicOff size={17} color="#ffffff" />
          ) : (
            <Mic size={17} color={palette.muted} />
          )}
        </Pressable>

        <View style={styles.inputWrap}>
          {draft.length === 0 ? (
            <Text
              pointerEvents="none"
              numberOfLines={1}
              style={[styles.placeholder, { color: palette.muted }]}
            >
              {t("composerPlaceholder")}
            </Text>
          ) : null}
          <TextInput
            value={draft}
            editable={drafts.loaded}
            onChangeText={setDraft}
            multiline
            maxLength={16000}
            style={[styles.input, { color: palette.text }]}
          />
        </View>

        {hasText ? (
          <Pressable
            onPress={() => void handleQueue()}
            disabled={busy}
            style={[styles.ghostBtn, { backgroundColor: palette.raised }]}
            accessibilityLabel={t("queue")}
          >
            <ListPlus size={16} color={palette.text} />
          </Pressable>
        ) : null}

        {isWorking && !hasText ? (
          <Pressable
            onPress={() => void handleInterrupt()}
            disabled={busy}
            style={[
              styles.primaryBtn,
              {
                backgroundColor: palette.raised,
                borderWidth: 1,
                borderColor: palette.borderSubtle,
                opacity: busy ? 0.6 : 1,
              },
            ]}
            accessibilityLabel={t("interrupt")}
          >
            {busy ? (
              <ActivityIndicator size="small" color={palette.text} />
            ) : (
              <Square size={12} color="#ffffff" fill="#ffffff" />
            )}
          </Pressable>
        ) : (
          <Pressable
            onPress={() => void handleSend()}
            disabled={!hasText || busy}
            style={[
              styles.primaryBtn,
              {
                backgroundColor: hasText ? palette.accent : palette.disabledBg,
                borderWidth: hasText ? 0 : 1,
                borderColor: palette.borderSubtle,
              },
            ]}
            accessibilityLabel={t("send")}
          >
            {busy ? (
              <ActivityIndicator size="small" color={palette.accentText} />
            ) : (
              <ArrowUp
                size={17}
                color={hasText ? palette.accentText : palette.disabledText}
                strokeWidth={2.4}
              />
            )}
          </Pressable>
        )}
      </View>

      <ConfirmModal
        visible={confirmResend !== null}
        title={t("draftResendTitle")}
        body={t("draftResendBody")}
        destructive
        onCancel={() => setConfirmResend(null)}
        onConfirm={() => {
          const action = confirmResend;
          setConfirmResend(null);
          if (action === "queue") void handleQueue(true);
          else void handleSend(true);
        }}
      />

      <HeldDraftsSheet
        visible={heldOpen}
        held={held}
        damaged={drafts.list.damaged}
        onClose={() => setHeldOpen(false)}
        onAdopt={async (d) => {
          if (await drafts.adopt(d)) setHeldOpen(false);
        }}
        onDiscard={(d) => void drafts.discardHeld(d)}
      />
    </View>
  );
}

const styles = StyleSheet.create({
  wrapper: {
    borderTopWidth: 1,
    paddingHorizontal: 12,
    paddingTop: 8,
    paddingBottom: 10,
    gap: 8,
  },
  workingBar: {
    flexDirection: "row",
    alignItems: "center",
    gap: 8,
    paddingHorizontal: 4,
  },
  spinnerRing: {
    width: 22,
    height: 22,
    borderRadius: 11,
    borderWidth: 1.5,
    alignItems: "center",
    justifyContent: "center",
  },
  workingLabel: {
    fontFamily: FONTS.semi,
    fontSize: 12.5,
  },
  chip: {
    flexDirection: "row",
    alignItems: "center",
    alignSelf: "flex-start",
    gap: 6,
    borderWidth: 1,
    borderRadius: 8,
    paddingHorizontal: 9,
    paddingVertical: 5,
    maxWidth: "100%",
  },
  chipText: {
    fontFamily: FONTS.mono,
    fontSize: 11.5,
    flexShrink: 1,
  },
  voiceError: {
    fontFamily: FONTS.regular,
    fontSize: 11.5,
    paddingHorizontal: 4,
  },
  slashBox: {
    borderWidth: 1,
    borderRadius: 12,
    overflow: "hidden",
  },
  slashRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: 9,
    paddingHorizontal: 11,
    paddingVertical: 9,
  },
  slashTop: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: 8,
  },
  slashName: {
    fontFamily: FONTS.mono,
    fontSize: 12.5,
  },
  slashPlugin: {
    fontFamily: FONTS.mono,
    fontSize: 10.5,
  },
  slashDesc: {
    fontFamily: FONTS.regular,
    fontSize: 11.5,
    marginTop: 1,
  },
  composerBox: {
    flexDirection: "row",
    alignItems: "flex-end",
    borderWidth: 1,
    borderRadius: 16,
    paddingHorizontal: 6,
    paddingVertical: 6,
    gap: 6,
  },
  inputWrap: {
    flex: 1,
    justifyContent: "center",
    position: "relative",
  },
  placeholder: {
    position: "absolute",
    left: 6,
    right: 6,
    fontFamily: FONTS.regular,
    fontSize: 14,
    lineHeight: 20,
  },
  input: {
    minHeight: 36,
    maxHeight: 128,
    paddingHorizontal: 6,
    paddingVertical: 7,
    fontFamily: FONTS.regular,
    fontSize: 14,
    lineHeight: 20,
  },
  ghostBtn: {
    width: 34,
    height: 34,
    borderRadius: 10,
    alignItems: "center",
    justifyContent: "center",
  },
  primaryBtn: {
    width: 34,
    height: 34,
    borderRadius: 10,
    alignItems: "center",
    justifyContent: "center",
  },
});
