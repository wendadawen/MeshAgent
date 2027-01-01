// 「关于」设置页：应用版本、分阶段更新检查/重试与镜像下载加速配置。

import { useEffect, useState } from "react";
import { useSubmitLock } from "../../components/asyncHooks";
import { Button, Select, Switch, TextInput } from "../../components/controls";
import { useMesh } from "../../state/store";
import { saveUpdateConfig, useUpdater } from "../../state/updater";
import type { UpdateMirrorMode } from "../../bridge/interface";
import { triggerCheckForUpdates, useUpdateAction } from "../useUpdateAction";
import { Card, formatAppVersion, Group, Row, Value } from "./parts";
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
  const {
    update,
    isUiHotUpdate,
    installing,
    activeWork,
    canPreserveLocalHub,
    canDeferUntilIdle,
    notes,
    isLongNotes,
    notesExpanded,
    toggleNotes,
    confirming,
    confirmNote,
    primaryLabel,
    errorMessage,
    canRetryInstall,
    requestInstall,
    confirmInstall,
    deferInstall,
    forceInstallNow,
    cancelDeferred,
    cancelConfirm,
  } = useUpdateAction();

  useEffect(() => {
    // 异步 getUpdateConfig 回包时保留用户正在输入的自定义镜像草稿，仅在无草稿时随模式同步。
    if (customDraft === null && config.mode !== "custom") {
      setEditingCustom(false);
    }
  }, [config.mode, customDraft]);

  const appVer = formatAppVersion(update.current, connection) ?? "—";

  const hotSwapSuffix =
    !isUiHotUpdate && canPreserveLocalHub && activeWork > 0 ? "（不断后台）" : "";

  const statusText = (() => {
    switch (update.status) {
      case "checking":
        return "正在检查更新…";
      case "up_to_date":
        return `${appVer} · 已是最新版本`;
      case "available":
        return `${appVer} · 发现新版本 v${update.version}${hotSwapSuffix}`;
      case "ready":
        return `${appVer} · v${update.version} 已就绪${hotSwapSuffix}`;
      case "waiting_idle":
        return `${appVer} · 已预约空闲后自动更新至 v${update.version}（${update.activeWork} 个任务运行中）`;
      case "downloading":
        return `正在下载 v${update.version}${update.percent > 0 ? `（${update.percent}%）` : "…"}`;
      case "installing":
        return isUiHotUpdate
          ? `正在应用界面更新 v${update.version}…`
          : `正在准备安装 v${update.version}…`;
      case "error":
        return `${appVer} · ${errorMessage ?? update.message}`;
      default:
        return appVer;
    }
  })();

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
      <Group title="版本与更新" />
      <Card>
        <Row label="MeshAgent" sub={statusText} mono={update.status === "idle"}>
          {supported ? (
            update.status === "waiting_idle" ? (
              <span className={styles.inline}>
                <Button size="sm" disabled={installing} onClick={cancelDeferred}>
                  取消预约
                </Button>
                <Button size="sm" variant="primary" disabled={installing} onClick={forceInstallNow}>
                  强制重启
                </Button>
              </span>
            ) : update.status === "ready" || update.status === "available" ? (
              <Button size="sm" variant="primary" disabled={installing} onClick={requestInstall}>
                {installing ? "准备中…" : primaryLabel}
              </Button>
            ) : canRetryInstall ? (
              <span className={styles.inline}>
                <Button size="sm" variant="primary" disabled={installing} onClick={requestInstall}>
                  {installing ? "准备中…" : "重试更新"}
                </Button>
                <Button
                  size="sm"
                  disabled={busy || installing}
                  onClick={() => void triggerCheckForUpdates()}
                >
                  检查更新
                </Button>
              </span>
            ) : (
              <Button size="sm" disabled={busy} onClick={() => void triggerCheckForUpdates()}>
                {checking || update.status === "checking" ? "检查中…" : "检查更新"}
              </Button>
            )
          ) : (
            <Value tone="off">不支持应用内更新</Value>
          )}
        </Row>
        {confirming ? (
          <div className={styles.row}>
            <span className={aboutStyles.updateWarn}>{confirmNote}</span>
            <span className={styles.spacer} />
            <Button size="xs" disabled={installing} onClick={cancelConfirm}>
              稍后
            </Button>
            {canDeferUntilIdle ? (
              <>
                <Button size="xs" disabled={installing} onClick={confirmInstall}>
                  强制重启
                </Button>
                <Button size="xs" variant="primary" disabled={installing} onClick={deferInstall}>
                  {installing ? "准备中…" : "空闲后自动更新"}
                </Button>
              </>
            ) : (
              <Button size="xs" variant="primary" disabled={installing} onClick={confirmInstall}>
                {installing ? "准备中…" : "确认重启更新"}
              </Button>
            )}
          </div>
        ) : null}
        {notes ? (
          <div className={aboutStyles.updateNotes}>
            <div className={aboutStyles.updateNotesHead}>
              <span>更新说明</span>
              {isLongNotes ? (
                <Button size="xs" onClick={toggleNotes}>
                  {notesExpanded ? "收起日志" : "展开日志"}
                </Button>
              ) : null}
            </div>
            <div
              className={`${aboutStyles.updateNotesBody}${isLongNotes && !notesExpanded ? ` ${aboutStyles.updateNotesClamp}` : ""}`}
            >
              {notes}
            </div>
          </div>
        ) : null}
        {supported ? (
          <Row label="启动时自动检查更新">
            <Switch
              on={config.autoCheck}
              disabled={mirrorLock.busy}
              label="启动时自动检查更新"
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
    </>
  );
}
