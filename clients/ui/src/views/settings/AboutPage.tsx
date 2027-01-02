// 「关于」设置页：应用版本、分阶段更新检查/重试与镜像下载加速配置。

import { useEffect, useState } from "react";
import { useSubmitLock } from "../../components/asyncHooks";
import { Button, Select, Switch, TextInput } from "../../components/controls";
import { Markdown } from "../../components/Markdown";
import { openExternalUrl } from "../../state/connection";
import { useMesh } from "../../state/store";
import { checkForUpdates, saveUpdateConfig, useUpdater } from "../../state/updater";
import type { UpdateMirrorMode } from "../../bridge/interface";
import { InterruptDialog } from "../InterruptDialog";
import { useUpdateAction } from "../useUpdateAction";
import { Card, formatAppVersion, Group, Row } from "./parts";
import aboutStyles from "./SettingsPages.module.css";
import styles from "./Settings.module.css";

const MIRROR_MODES: { value: UpdateMirrorMode; label: string }[] = [
  { value: "auto", label: "自动" },
  { value: "direct", label: "直连 GitHub" },
  { value: "custom", label: "自定义镜像" },
];

export function AboutPage() {
  const connection = useMesh((s) => s.connection);
  const supported = useUpdater((s) => s.supported);
  const config = useUpdater((s) => s.config);
  const checking = useUpdater((s) => s.checking);
  const [customDraft, setCustomDraft] = useState<string | null>(null);
  const [editingCustom, setEditingCustom] = useState(false);
  const customUrl = customDraft ?? config.customUrl;
  const displayMode: UpdateMirrorMode = editingCustom ? "custom" : config.mode;
  const mirrorLock = useSubmitLock();
  const action = useUpdateAction();
  const { update, busy: acting, confirm } = action;

  useEffect(() => {
    // 异步 getUpdateConfig 回包时保留用户正在输入的自定义镜像草稿，仅在无草稿时随模式同步。
    if (customDraft === null && config.mode !== "custom") {
      setEditingCustom(false);
    }
  }, [config.mode, customDraft]);

  const appVer = formatAppVersion(update.current, connection) ?? "";

  const statusText = (() => {
    switch (update.status) {
      case "up_to_date":
        return "已是最新版本";
      case "available":
      case "ready":
        return `v${update.version} 可更新`;
      case "waiting_idle":
        return `${update.activeWork} 个任务完成后更新到 v${update.version}`;
      case "downloading":
        return `正在下载 v${update.version} · ${update.percent}%`;
      case "installing":
        return `正在更新到 v${update.version}`;
      case "error":
        return action.errorMessage;
      default:
        return undefined;
    }
  })();
  const notes =
    update.status === "ready" || update.status === "available" ? update.notes?.trim() : undefined;

  const busy =
    checking ||
    update.status === "checking" ||
    update.status === "downloading" ||
    update.status === "installing" ||
    update.status === "waiting_idle";
  const trimmedCustomUrl = customUrl.trim();
  const canSaveCustom =
    trimmedCustomUrl.length > 0 &&
    (config.mode !== "custom" || trimmedCustomUrl !== config.customUrl);
  const mirrorHint = "校验官方签名，不可用时回落直连";

  const saveMirror = (patch: Parameters<typeof saveUpdateConfig>[0]) => {
    mirrorLock.run(async () => {
      const ok = await saveUpdateConfig(patch);
      if (ok && mirrorLock.mountedRef.current && patch.customUrl !== undefined) {
        setCustomDraft(null);
        setEditingCustom(false);
      }
    });
  };

  return (
    <>
      <Card>
        <Row label={`MeshAgent ${appVer}`} sub={statusText}>
          {!supported ? null : update.status === "waiting_idle" ? (
            <>
              <Button size="xs" variant="link" disabled={acting} onClick={action.cancelDeferred}>
                取消
              </Button>
              <Button size="xs" variant="link" disabled={acting} onClick={action.requestInstall}>
                现在更新
              </Button>
            </>
          ) : action.canInstall ? (
            <Button size="xs" variant="link" disabled={acting} onClick={action.requestInstall}>
              {update.status === "error" ? "重试" : "更新"}
            </Button>
          ) : update.status === "downloading" || update.status === "installing" ? null : (
            <Button size="xs" variant="link" disabled={busy} onClick={() => void checkForUpdates()}>
              {checking || update.status === "checking" ? "检查中…" : "检查更新"}
            </Button>
          )}
        </Row>
        {notes ? (
          <div className={aboutStyles.updateNotes}>
            <Markdown text={notes} onOpenLink={openExternalUrl} />
          </div>
        ) : null}
        {supported ? (
          <Row label="自动检查更新">
            <Switch
              on={config.autoCheck}
              disabled={mirrorLock.busy}
              label="自动检查更新"
              onChange={(autoCheck) => saveMirror({ autoCheck })}
            />
          </Row>
        ) : null}
      </Card>
      {supported ? (
        <>
          <Group title="下载加速" />
          <Card>
            <Row label="更新源" hint={mirrorHint}>
              <Select
                title="更新源"
                value={displayMode}
                disabled={busy || mirrorLock.busy}
                groups={[{ options: MIRROR_MODES }]}
                onChange={(v) => {
                  const nextMode = v as UpdateMirrorMode;
                  if (nextMode === "custom" && !config.customUrl.trim()) {
                    setEditingCustom(true);
                    return;
                  }
                  setEditingCustom(false);
                  setCustomDraft(null);
                  if (nextMode !== config.mode) saveMirror({ mode: nextMode });
                }}
              />
            </Row>
            {displayMode === "custom" ? (
              <div className={styles.row}>
                <TextInput
                  grow
                  disabled={busy || mirrorLock.busy}
                  value={customUrl}
                  onChange={(e) => setCustomDraft(e.target.value)}
                  placeholder="https://你的加速镜像域名/"
                />
                <Button
                  size="sm"
                  variant="primary"
                  disabled={busy || mirrorLock.busy || !canSaveCustom}
                  onClick={() => saveMirror({ mode: "custom", customUrl: trimmedCustomUrl })}
                >
                  {mirrorLock.busy ? "保存中…" : "保存"}
                </Button>
              </div>
            ) : null}
          </Card>
        </>
      ) : null}
      {confirm ? <InterruptDialog {...confirm} /> : null}
    </>
  );
}
