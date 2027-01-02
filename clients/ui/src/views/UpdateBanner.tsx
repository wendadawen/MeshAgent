// 顶部横幅：连接状态（ConnBanner）与应用更新（UpdateBanner），都只占一行。

import { useEffect, useState, type ReactNode } from "react";
import { Icon, type IconName } from "../components/Icon";
import { useSubmitLock } from "../components/asyncHooks";
import { Button, IconButton, ProgressBar } from "../components/controls";
import { refreshLocalHub } from "../state/connection";
import { errorText, reportError } from "../state/errors";
import { setHubNetwork, startHub, switchHub, upgradeLocalHub } from "../state/hubActions";
import { useHubStatus, useNeedsRepair } from "../state/selectors";
import { useMesh } from "../state/store";
import { checkForUpdates, dismissUpdateBanner, useUpdater } from "../state/updater";
import { openDialog } from "../state/ui";
import { InterruptDialog } from "./InterruptDialog";
import { useLocalWork, useUpdateAction } from "./useUpdateAction";
import styles from "./Banner.module.css";

function Banner(props: {
  tone: "warn" | "accent";
  icon: IconName;
  spin?: boolean;
  text: string;
  percent?: number;
  children?: ReactNode;
}) {
  return (
    <div className={`${styles.banner} ${styles[props.tone]}`}>
      <Icon name={props.icon} size={14} spin={props.spin} />
      <span className={styles.msg} title={props.text}>
        {props.text}
      </span>
      {props.children}
      {props.percent !== undefined ? (
        <span className={styles.progress}>
          <ProgressBar variant="line" percent={props.percent} warnAt={100} />
        </span>
      ) : null}
    </div>
  );
}

/** 连接横幅：同机 Hub 停止时提供启动入口，断线时展示原因或重连进度。 */
export function ConnBanner() {
  const hubId = useMesh((s) => s.hubId);
  return <ConnBannerBody key={hubId} />;
}

function ConnBannerBody() {
  const connection = useMesh((s) => s.connection);
  const reconnectGrace = useMesh((s) => s.reconnectGrace);
  const hubName = useMesh((s) => s.hubName);
  const busy = useMesh((s) => s.localHubBusy);
  const { localStopped, current } = useHubStatus();
  const needsRepair = useNeedsRepair();
  const lock = useSubmitLock(reportError);

  if (busy || connection.state === "connected" || connection.state === "connecting") return null;
  const button = (label: string, pending: string, task: () => Promise<unknown>) => (
    <Button size="xs" variant="link" disabled={lock.busy} onClick={() => lock.run(task)}>
      {lock.busy ? pending : label}
    </Button>
  );
  if (localStopped) {
    // 还没有 Hub 时由页面中央的「启动 Hub」负责，不在两处说同一件事。
    if (!current) return null;
    return (
      <Banner tone="warn" icon="power" text="Hub 已停止">
        {button("启动", "启动中…", startHub)}
      </Banner>
    );
  }
  if (needsRepair) {
    return (
      <Banner tone="warn" icon="alert" text={`${hubName} 需要重新配对`}>
        <Button size="xs" variant="link" onClick={() => openDialog({ kind: "addHub", scan: true })}>
          重新配对
        </Button>
      </Banner>
    );
  }
  const reset =
    current && current.networkMode !== "auto"
      ? button("切回自动", "切换中…", () => setHubNetwork({ networkMode: "auto" }))
      : null;
  if (connection.state === "disconnected" && connection.reason) {
    return (
      <Banner
        tone="warn"
        icon="alert"
        text={`无法连接 ${hubName}：${errorText(connection.reason)}`}
      >
        {reset ?? (current ? button("重新连接", "重连中…", () => switchHub(current.hubId)) : null)}
      </Banner>
    );
  }
  if (connection.state !== "reconnecting" || reconnectGrace !== null) return null;
  return (
    <Banner
      tone="warn"
      icon="spin"
      spin
      text={`${hubName} 已断开，重连中（${connection.attempt}）`}
    >
      {reset}
    </Banner>
  );
}

/** 更新横幅或旧版 Hub 横幅可见期间定时同步本机 Hub 的任务数，避免按过时的数字提示。 */
function usePollLocalHub(active: boolean) {
  useEffect(() => {
    if (!active) return;
    const poll = () => void refreshLocalHub().catch(() => undefined);
    poll();
    const id = window.setInterval(poll, 5_000);
    return () => window.clearInterval(id);
  }, [active]);
}

export function UpdateBanner() {
  const dismissed = useUpdater((s) => s.dismissedVersion);
  const { localOutdated } = useHubStatus();
  const hasLocalHub = useMesh((s) => s.localHub.supported);
  const action = useUpdateAction();
  const { update, busy, confirm } = action;
  usePollLocalHub(
    localOutdated !== null ||
      (hasLocalHub && ["ready", "available", "waiting_idle"].includes(update.status)),
  );

  const dialog = confirm ? <InterruptDialog {...confirm} /> : null;
  const dismiss = (key: string) => (
    <IconButton size="sm" title="忽略" disabled={busy} onClick={() => dismissUpdateBanner(key)}>
      <Icon name="x" size={14} />
    </IconButton>
  );
  const install = (label: string) => (
    <Button size="xs" variant="link" disabled={busy} onClick={action.requestInstall}>
      {label}
    </Button>
  );

  if (update.status === "ready" || update.status === "available") {
    if (dismissed !== update.version) {
      return (
        <Banner tone="accent" icon="download" text={`v${update.version} 可更新`}>
          {install("更新")}
          {dismiss(update.version)}
          {dialog}
        </Banner>
      );
    }
  } else if (update.status === "waiting_idle") {
    return (
      <Banner
        tone="accent"
        icon="clock"
        text={`${update.activeWork} 个任务完成后更新到 v${update.version}`}
      >
        {install("现在更新")}
        <IconButton size="sm" title="取消更新" disabled={busy} onClick={action.cancelDeferred}>
          <Icon name="x" size={14} />
        </IconButton>
        {dialog}
      </Banner>
    );
  } else if (update.status === "downloading") {
    return (
      <Banner
        tone="accent"
        icon="download"
        text={`正在下载 ${update.percent}%`}
        percent={update.percent}
      />
    );
  } else if (update.status === "installing") {
    return <Banner tone="accent" icon="spin" spin text={`正在更新到 v${update.version}`} />;
  } else if (update.status === "error" && action.errorMessage && dismissed !== update.message) {
    return (
      <Banner tone="warn" icon="alert" text={action.errorMessage}>
        {action.canInstall ? (
          install("重试")
        ) : (
          <Button size="xs" variant="link" disabled={busy} onClick={() => void checkForUpdates()}>
            重试
          </Button>
        )}
        {dismiss(update.message)}
        {dialog}
      </Banner>
    );
  }
  return localOutdated ? <OutdatedHubBanner version={localOutdated.appVersion} /> : null;
}

/** 应用已更新、本机 Hub 还是旧版：内嵌 Hub 空闲时会自动换新，也可以手动立即换。 */
function OutdatedHubBanner(props: { version: string }) {
  const restarting = useMesh((s) => s.localHubBusy);
  const autoManaged = useMesh((s) => Boolean(s.localHub.embedded));
  const { work } = useLocalWork();
  const [confirming, setConfirming] = useState(false);
  return (
    <Banner
      tone="accent"
      icon={restarting ? "spin" : "download"}
      spin={restarting}
      text={
        restarting
          ? `正在更新 Hub 到 v${props.version}`
          : autoManaged
            ? `空闲后更新 Hub 到 v${props.version}`
            : `Hub 可更新到 v${props.version}`
      }
    >
      {restarting ? null : (
        <Button
          size="xs"
          variant="link"
          onClick={() => (work.total === 0 ? void upgradeLocalHub() : setConfirming(true))}
        >
          {autoManaged ? "现在更新" : "更新"}
        </Button>
      )}
      {confirming && work.total !== 0 ? (
        <InterruptDialog
          work={work}
          onClose={() => setConfirming(false)}
          onNow={() => void upgradeLocalHub()}
        />
      ) : null}
    </Banner>
  );
}
