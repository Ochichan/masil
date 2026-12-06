import React, { useEffect, useRef, useState } from "react";
import {
  ActivityIndicator,
  Modal,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  TextInput,
  View,
} from "react-native";
import { ArrowDown, ArrowUp } from "lucide-react-native";
import { useTranslation } from "react-i18next";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { previewLine, type QueueAction, type QueueItem } from "../queue/model";
import type { AgentQueue, QueueBody } from "../queue/useAgentQueue";
import { useMasilTheme } from "../theme/ThemeProvider";
import { FONTS, TABULAR_NUMS } from "../theme/typography";
import { ConfirmModal } from "./ConfirmModal";

/** The host's limit on a queued prompt with its paths (queue.rs TEXT_BYTES). */
const BODY_LIMIT = 32_768;

interface QueueSheetProps {
  visible: boolean;
  agentName: string;
  queue: AgentQueue;
  /** The host takes edit, move and copy (`queue_editing`). */
  editing: boolean;
  onClose: () => void;
}

type Confirm = { kind: "send" | "settle" | "remove"; item: QueueItem };

interface Editor {
  edit: QueueBody;
  /** Saving it failed because the item moved on: it can go in as new. */
  conflict: boolean;
  saving: boolean;
}

const STATE_KEYS: Record<string, string> = {
  staged: "queueStateStaged",
  sending: "queueStateSending",
  sent: "queueStateSent",
  unknown: "queueStateUnknown",
  not_sent: "queueStateNotSent",
};

/**
 * One agent's prompt queue. Nothing here sends on its own: sending, settling
 * and removing each ask first, and an earlier run's prompts only copy.
 */
export function QueueSheet({
  visible,
  agentName,
  queue,
  editing,
  onClose,
}: QueueSheetProps) {
  const { palette } = useMasilTheme();
  const { t } = useTranslation();
  const insets = useSafeAreaInsets();
  const [confirm, setConfirm] = useState<Confirm | null>(null);
  const [editor, setEditor] = useState<Editor | null>(null);
  const { view } = queue;
  // Bumped each time the sheet closes, so an answer that arrives after it
  // (the screen may show another agent by then) does not reopen the editor.
  const shown = useRef(0);

  useEffect(() => {
    if (!visible) {
      shown.current += 1;
      setConfirm(null);
      setEditor(null);
    }
  }, [visible]);

  const openEditor = async (item: QueueItem) => {
    const mine = shown.current;
    const edit = await queue.show(item);
    if (edit && mine === shown.current) {
      setEditor({ edit, conflict: false, saving: false });
    }
  };

  const saveEditor = async () => {
    if (!editor || editor.saving || !editor.edit.body.trim()) return;
    const mine = shown.current;
    setEditor({ ...editor, saving: true });
    if (editor.conflict) {
      const ok = await queue.saveAsNew(editor.edit.body);
      if (mine !== shown.current) return;
      setEditor(ok ? null : { ...editor, saving: false });
      return;
    }
    const result = await queue.save(editor.edit);
    if (mine !== shown.current) return;
    if (result === "saved") setEditor(null);
    else
      setEditor({
        ...editor,
        saving: false,
        conflict: result === "conflict",
      });
  };

  const button = (
    item: QueueItem,
    action: QueueAction,
    label: string,
    onPress: () => void,
    tone: "accent" | "plain" = "plain"
  ) => (
    <Pressable
      key={action}
      onPress={onPress}
      disabled={queue.busy !== null}
      accessibilityRole="button"
      accessibilityLabel={label}
      style={[
        styles.action,
        {
          backgroundColor: tone === "accent" ? palette.accentSoft : palette.raised,
          opacity: queue.busy !== null && queue.busy !== item.id ? 0.5 : 1,
        },
      ]}
    >
      <Text
        style={[
          styles.actionText,
          { color: tone === "accent" ? palette.accent : palette.text },
        ]}
      >
        {label}
      </Text>
    </Pressable>
  );

  const iconButton = (
    item: QueueItem,
    direction: "up" | "down",
    enabled: boolean
  ) => {
    const Icon = direction === "up" ? ArrowUp : ArrowDown;
    const usable = enabled && queue.busy === null;
    return (
      <Pressable
        key={direction}
        onPress={() => void queue.move(item, direction)}
        disabled={!usable}
        hitSlop={6}
        accessibilityRole="button"
        accessibilityLabel={t(direction === "up" ? "queueMoveUp" : "queueMoveDown")}
        style={[
          styles.iconAction,
          { backgroundColor: palette.raised, opacity: usable ? 1 : 0.4 },
        ]}
      >
        <Icon size={14} color={palette.text} />
      </Pressable>
    );
  };

  const row = (item: QueueItem, index: number | null) => {
    const preview = previewLine(item.preview);
    const has = (action: QueueAction) => item.actions.includes(action);
    const stateKey = STATE_KEYS[item.state];
    const meta = [
      index === null ? t("queueEarlierPlace") : `#${index + 1}`,
      stateKey ? t(stateKey) : item.state,
      item.attachments > 0 ? t("queueAttachments", { count: item.attachments }) : null,
    ]
      .filter(Boolean)
      .join(" · ");
    return (
      <View
        key={item.id}
        style={[
          styles.row,
          { backgroundColor: palette.canvas, borderColor: palette.track },
        ]}
      >
        <View style={styles.rowHead}>
          <Text
            numberOfLines={1}
            style={[styles.rowMeta, { color: palette.muted }]}
          >
            {meta}
          </Text>
          {queue.busy === item.id ? (
            <ActivityIndicator size="small" color={palette.muted} />
          ) : null}
        </View>
        <Text
          numberOfLines={2}
          style={[
            styles.rowTitle,
            { color: preview === null ? palette.muted : palette.text },
          ]}
        >
          {preview ?? t("queueBodyCleared")}
        </Text>
        {item.note && item.state === "staged" ? (
          <Text numberOfLines={2} style={[styles.note, { color: palette.warning }]}>
            {t("queueNotSentBecause", { note: item.note })}
          </Text>
        ) : null}
        {has("resolve") ? (
          <Text style={[styles.note, { color: palette.warning }]}>
            {t("queueResolveHint", { key: item.operationKey ?? "" })}
          </Text>
        ) : null}
        <View style={styles.actions}>
          {has("move") && index !== null ? (
            <>
              {iconButton(item, "up", index > 0)}
              {iconButton(item, "down", index < view.items.length - 1)}
            </>
          ) : null}
          <View style={styles.spacer} />
          {has("edit")
            ? button(item, "edit", t("queueEdit"), () => void openEditor(item))
            : null}
          {has("copy")
            ? button(item, "copy", t("queueCopy"), () => void queue.copy(item))
            : null}
          {has("remove")
            ? button(item, "remove", t("queueRemove"), () =>
                setConfirm({ kind: "remove", item })
              )
            : null}
          {has("settle")
            ? button(
                item,
                "settle",
                t("queueSettle"),
                () => setConfirm({ kind: "settle", item }),
                "accent"
              )
            : null}
          {has("send")
            ? button(
                item,
                "send",
                t("queueSendNow"),
                () => setConfirm({ kind: "send", item }),
                "accent"
              )
            : null}
        </View>
      </View>
    );
  };

  const banner = (text: string, tone: "warning" | "danger", onPress?: () => void, action?: string) => (
    <View
      style={[
        styles.banner,
        {
          backgroundColor: tone === "danger" ? palette.dangerSoft : palette.warningSoft,
        },
      ]}
    >
      <Text
        style={[
          styles.bannerText,
          { color: tone === "danger" ? palette.danger : palette.warning },
        ]}
      >
        {text}
      </Text>
      {onPress && action ? (
        <Pressable onPress={onPress} hitSlop={8}>
          <Text style={[styles.bannerAction, { color: palette.accent }]}>{action}</Text>
        </Pressable>
      ) : null}
    </View>
  );

  const empty = view.items.length === 0 && view.held.length === 0;
  const confirmText = confirm
    ? {
        send: [t("queueSendTitle"), t("queueSendBody", { name: agentName })],
        settle: [t("queueSettleTitle"), t("queueSettleBody")],
        remove: [t("queueRemoveTitle"), t("queueRemoveBody")],
      }[confirm.kind]
    : ["", ""];

  return (
    <Modal visible={visible} transparent animationType="slide" onRequestClose={onClose}>
      <View style={styles.backdrop}>
        <View
          style={[
            styles.sheet,
            {
              backgroundColor: palette.panel,
              borderColor: palette.track,
              paddingBottom: Math.max(insets.bottom, 16) + 8,
            },
          ]}
        >
          <View style={styles.header}>
            <Text style={[styles.title, { color: palette.text }]}>
              {t("queueTitle", { name: agentName })}
            </Text>
            <Pressable onPress={onClose} hitSlop={8}>
              <Text style={[styles.close, { color: palette.accent }]}>{t("queueClose")}</Text>
            </Pressable>
          </View>
          <Text style={[styles.sub, { color: palette.muted }]}>{t("queueHint")}</Text>
          {!editing ? banner(t("queueUpdateHost"), "warning") : null}
          {view.runChanged ? banner(t("queueRunChanged"), "warning") : null}
          {queue.loadError
            ? banner(
                t("queueLoadFailed", { error: queue.loadError }),
                "danger",
                () => void queue.load(),
                t("queueRetry")
              )
            : null}
          {queue.notice
            ? banner(queue.notice, "warning", queue.dismissNotice, t("queueDismiss"))
            : null}
          <ScrollView style={styles.list} contentContainerStyle={{ paddingBottom: 4 }}>
            {empty ? (
              <Text style={[styles.sub, { color: palette.muted }]}>{t("queueEmpty")}</Text>
            ) : null}
            {view.items.map((item, index) => row(item, index))}
            {view.held.length > 0 ? (
              <View style={styles.section}>
                <Text style={[styles.sectionTitle, { color: palette.text }]}>
                  {t("queueEarlier")}
                </Text>
                <Text style={[styles.sub, { color: palette.muted }]}>
                  {t("queueEarlierHint")}
                </Text>
              </View>
            ) : null}
            {view.held.map((item) => row(item, null))}
          </ScrollView>
        </View>
      </View>

      <ConfirmModal
        visible={confirm !== null}
        title={confirmText[0] ?? ""}
        body={confirmText[1] ?? ""}
        destructive={confirm?.kind === "remove"}
        onCancel={() => setConfirm(null)}
        onConfirm={() => {
          const chosen = confirm;
          setConfirm(null);
          if (!chosen) return;
          if (chosen.kind === "remove") void queue.remove(chosen.item);
          else void queue.send(chosen.item);
        }}
      />

      <Modal
        visible={editor !== null}
        transparent
        animationType="fade"
        onRequestClose={() => setEditor(null)}
      >
        <View style={[styles.editorBackdrop, { paddingTop: insets.top + 24 }]}>
          {editor ? (
            <View
              style={[
                styles.editor,
                { backgroundColor: palette.panel, borderColor: palette.track },
              ]}
            >
              <Text style={[styles.title, { color: palette.text }]}>
                {editor.conflict ? t("queueSaveAsNewTitle") : t("queueEditTitle")}
              </Text>
              {editor.conflict ? (
                <Text style={[styles.sub, { color: palette.warning }]}>
                  {t("queueEditConflict")}
                </Text>
              ) : null}
              <TextInput
                value={editor.edit.body}
                onChangeText={(body) =>
                  setEditor({ ...editor, edit: { ...editor.edit, body } })
                }
                multiline
                autoFocus
                maxLength={BODY_LIMIT}
                editable={!editor.saving}
                style={[
                  styles.textarea,
                  {
                    backgroundColor: palette.canvas,
                    borderColor: palette.track,
                    color: palette.text,
                  },
                ]}
              />
              <View style={styles.editorActions}>
                <Pressable
                  onPress={() => setEditor(null)}
                  style={[styles.action, { backgroundColor: palette.raised }]}
                >
                  <Text style={[styles.actionText, { color: palette.text }]}>
                    {t("cancel")}
                  </Text>
                </Pressable>
                <Pressable
                  onPress={() => void saveEditor()}
                  disabled={editor.saving || !editor.edit.body.trim()}
                  style={[
                    styles.action,
                    {
                      backgroundColor: palette.accentSoft,
                      opacity: editor.saving || !editor.edit.body.trim() ? 0.5 : 1,
                    },
                  ]}
                >
                  <Text style={[styles.actionText, { color: palette.accent }]}>
                    {editor.conflict ? t("queueSaveAsNew") : t("queueSave")}
                  </Text>
                </Pressable>
              </View>
            </View>
          ) : null}
        </View>
      </Modal>
    </Modal>
  );
}

const styles = StyleSheet.create({
  backdrop: {
    flex: 1,
    backgroundColor: "rgba(0,0,0,0.55)",
    justifyContent: "flex-end",
  },
  sheet: {
    borderTopLeftRadius: 16,
    borderTopRightRadius: 16,
    borderWidth: 1,
    padding: 16,
    maxHeight: "80%",
    gap: 8,
  },
  header: {
    flexDirection: "row",
    justifyContent: "space-between",
    alignItems: "center",
    gap: 12,
  },
  title: {
    fontFamily: FONTS.semi,
    fontSize: 15,
    flexShrink: 1,
  },
  close: {
    fontFamily: FONTS.semi,
    fontSize: 13,
  },
  sub: {
    fontFamily: FONTS.regular,
    fontSize: 12,
  },
  banner: {
    borderRadius: 8,
    paddingHorizontal: 10,
    paddingVertical: 8,
    flexDirection: "row",
    alignItems: "center",
    gap: 10,
  },
  bannerText: {
    flex: 1,
    fontFamily: FONTS.regular,
    fontSize: 12.5,
  },
  bannerAction: {
    fontFamily: FONTS.semi,
    fontSize: 12.5,
  },
  list: {
    marginTop: 4,
  },
  section: {
    marginTop: 8,
    marginBottom: 6,
    gap: 2,
  },
  sectionTitle: {
    fontFamily: FONTS.semi,
    fontSize: 13,
  },
  row: {
    borderWidth: 1,
    borderRadius: 8,
    padding: 10,
    marginBottom: 8,
    gap: 6,
  },
  rowHead: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: 8,
  },
  rowMeta: {
    flex: 1,
    fontFamily: FONTS.mono,
    fontSize: 11,
    fontVariant: TABULAR_NUMS,
  },
  rowTitle: {
    fontFamily: FONTS.regular,
    fontSize: 13.5,
  },
  note: {
    fontFamily: FONTS.regular,
    fontSize: 12,
  },
  actions: {
    flexDirection: "row",
    alignItems: "center",
    flexWrap: "wrap",
    gap: 8,
  },
  spacer: {
    flex: 1,
  },
  action: {
    borderRadius: 8,
    paddingHorizontal: 10,
    paddingVertical: 6,
  },
  iconAction: {
    borderRadius: 8,
    width: 30,
    height: 28,
    alignItems: "center",
    justifyContent: "center",
  },
  actionText: {
    fontFamily: FONTS.semi,
    fontSize: 12.5,
  },
  editorBackdrop: {
    flex: 1,
    backgroundColor: "rgba(0,0,0,0.55)",
    paddingHorizontal: 16,
  },
  editor: {
    borderWidth: 1,
    borderRadius: 12,
    padding: 14,
    gap: 10,
  },
  textarea: {
    borderWidth: 1,
    borderRadius: 8,
    minHeight: 120,
    maxHeight: 260,
    paddingHorizontal: 10,
    paddingVertical: 8,
    fontFamily: FONTS.regular,
    fontSize: 14,
    textAlignVertical: "top",
  },
  editorActions: {
    flexDirection: "row",
    justifyContent: "flex-end",
    gap: 8,
  },
});
