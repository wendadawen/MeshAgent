// 「关于」设置页：应用版本、更新与更新说明、下载线路。

import { useSubmitLock } from "../../components/asyncHooks";
import { Button, Switch } from "../../components/controls";
import { Markdown } from "../../components/Markdown";
import { openExternalUrl } from "../../state/connection";
import { useMesh } from "../../state/store";
import { checkForUpdates, saveUpdateConfig, useUpdater } from "../../state/updater";
import { InterruptDialog } from "../InterruptDialog";
import { useUpdateAction } from "../useUpdateAction";
import { Card, CustomSelect, formatAppVersion, Row } from "./parts";
import aboutStyles from "./SettingsPages.module.css";

/** 一项设置对应两个字段：线路为「自动 / 直连」，或直接是自定义镜像地址。 */
const ROUTES = [
  { value: "auto", label: "自动" },
  { value: "direct", label: "直连 GitHub" },
] as const;

export function AboutPage() {
  const connection = useMesh((s) => s.connection);
  const supported = useUpdater((s) => s.supported);
  const config = useUpdater((s) => s.config);
  const checking = useUpdater((s) => s.checking);
  const autoCheckLock = useSubmitLock();
  const action = useUpdateAction();
  const { update, busy: acting, confirm } = action;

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
              disabled={autoCheckLock.busy}
              label="自动检查更新"
              onChange={(autoCheck) => autoCheckLock.run(() => saveUpdateConfig({ autoCheck }))}
            />
          </Row>
        ) : null}
        {supported ? (
          <Row label="下载线路">
            <CustomSelect
              title="下载线路"
              value={config.mode === "custom" ? config.customUrl : config.mode}
              options={
                config.customUrl
                  ? [...ROUTES, { value: config.customUrl, label: config.customUrl }]
                  : ROUTES
              }
              placeholder="https://镜像地址/"
              disabled={busy}
              onChange={(value) =>
                saveUpdateConfig(
                  value === "auto" || value === "direct"
                    ? { mode: value }
                    : { mode: "custom", customUrl: value },
                )
              }
            />
          </Row>
        ) : null}
      </Card>
      {confirm ? <InterruptDialog {...confirm} /> : null}
    </>
  );
}
