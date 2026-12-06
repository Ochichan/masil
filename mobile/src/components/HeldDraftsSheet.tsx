import React, { useState } from "react";
import {
  FlatList,
  Modal,
  Pressable,
  StyleSheet,
  Text,
  View,
} from "react-native";
import { useTranslation } from "react-i18next";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import {
  draftPreview,
  type DamagedDraft,
  type StoredDraft,
} from "../drafts/model";
import { useMasilTheme } from "../theme/ThemeProvider";
import { FONTS } from "../theme/typography";
import { ConfirmModal } from "./ConfirmModal";

interface HeldDraftsSheetProps {
  visible: boolean;
  /** Drafts of runs that are not listed now. */
  held: StoredDraft[];
  damaged: DamagedDraft[];
  onClose: () => void;
  onAdopt: (draft: StoredDraft) => Promise<void>;
  onDiscard: (draft: { id: string; revision: number }) => void;
}

type Row =
  | { kind: "held"; draft: StoredDraft }
  | { kind: "damaged"; draft: DamagedDraft };

/**
 * Drafts kept for runs that are gone. One moves to this agent only when the
 * user picks it, and goes only after a confirm.
 */
export function HeldDraftsSheet({
  visible,
  held,
  damaged,
  onClose,
  onAdopt,
  onDiscard,
}: HeldDraftsSheetProps) {
  const { palette } = useMasilTheme();
  const { t } = useTranslation();
  const insets = useSafeAreaInsets();
  const [confirm, setConfirm] = useState<{ id: string; revision: number } | null>(
    null
  );
  const rows: Row[] = [
    ...[...held]
      .sort((a, b) => b.updatedMs - a.updatedMs)
      .map((draft): Row => ({ kind: "held", draft })),
    ...damaged.map((draft): Row => ({ kind: "damaged", draft })),
  ];

  return (
    <Modal
      visible={visible}
      transparent
      animationType="slide"
      onRequestClose={onClose}
    >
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
              {t("heldDraftsTitle")}
            </Text>
            <Pressable onPress={onClose} hitSlop={8}>
              <Text style={[styles.close, { color: palette.accent }]}>
                {t("cancel")}
              </Text>
            </Pressable>
          </View>
          <Text style={[styles.sub, { color: palette.muted }]}>
            {t("heldDraftsHint")}
          </Text>
          <FlatList
            data={rows}
            keyExtractor={(row) => row.draft.id}
            style={styles.list}
            renderItem={({ item }) => (
              <View
                style={[
                  styles.row,
                  { backgroundColor: palette.canvas, borderColor: palette.track },
                ]}
              >
                {item.kind === "held" ? (
                  <>
                    <Text
                      numberOfLines={2}
                      style={[styles.rowTitle, { color: palette.text }]}
                    >
                      {draftPreview(item.draft.body) ||
                        item.draft.attachment ||
                        ""}
                    </Text>
                    <Text
                      numberOfLines={1}
                      style={[styles.rowMeta, { color: palette.muted }]}
                    >
                      {t("heldDraftOrigin", {
                        pane: item.draft.owner.pane,
                        run: item.draft.owner.run.slice(0, 8),
                      })}
                      {item.draft.sendUnknown !== null
                        ? ` · ${t("heldDraftUnknownMark")}`
                        : ""}
                    </Text>
                  </>
                ) : (
                  <Text style={[styles.rowTitle, { color: palette.danger }]}>
                    {t("heldDraftDamaged", { reason: item.draft.reason })}
                  </Text>
                )}
                <View style={styles.actions}>
                  {item.kind === "held" ? (
                    <Pressable
                      onPress={() => void onAdopt(item.draft)}
                      style={[styles.action, { backgroundColor: palette.accentSoft }]}
                    >
                      <Text style={[styles.actionText, { color: palette.accent }]}>
                        {t("heldDraftUse")}
                      </Text>
                    </Pressable>
                  ) : null}
                  <Pressable
                    onPress={() =>
                      setConfirm({
                        id: item.draft.id,
                        revision:
                          item.kind === "held" ? item.draft.revision : 0,
                      })
                    }
                    style={[styles.action, { backgroundColor: palette.raised }]}
                  >
                    <Text style={[styles.actionText, { color: palette.text }]}>
                      {t("heldDraftDiscard")}
                    </Text>
                  </Pressable>
                </View>
              </View>
            )}
          />
        </View>
      </View>
      <ConfirmModal
        visible={confirm !== null}
        title={t("heldDraftDiscardTitle")}
        body={t("heldDraftDiscardBody")}
        destructive
        onCancel={() => setConfirm(null)}
        onConfirm={() => {
          if (confirm) onDiscard(confirm);
          setConfirm(null);
        }}
      />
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
    maxHeight: "75%",
    gap: 8,
  },
  header: {
    flexDirection: "row",
    justifyContent: "space-between",
    alignItems: "center",
  },
  title: {
    fontFamily: FONTS.semi,
    fontSize: 15,
  },
  close: {
    fontFamily: FONTS.semi,
    fontSize: 13,
  },
  sub: {
    fontFamily: FONTS.regular,
    fontSize: 12,
  },
  list: {
    marginTop: 6,
  },
  row: {
    borderWidth: 1,
    borderRadius: 8,
    padding: 10,
    marginBottom: 8,
    gap: 6,
  },
  rowTitle: {
    fontFamily: FONTS.regular,
    fontSize: 13.5,
  },
  rowMeta: {
    fontFamily: FONTS.mono,
    fontSize: 11,
  },
  actions: {
    flexDirection: "row",
    justifyContent: "flex-end",
    gap: 8,
  },
  action: {
    borderRadius: 8,
    paddingHorizontal: 10,
    paddingVertical: 6,
  },
  actionText: {
    fontFamily: FONTS.semi,
    fontSize: 12.5,
  },
});
