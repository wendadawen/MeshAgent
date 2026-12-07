// 对话顶栏：返回 / 展开侧栏、可改名标题、路径、上下文胶囊（会话信息弹层）与工作区开关。

import { useCallback, useRef, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { IconButton, ProgressBar } from "../../components/controls";
import { Popover } from "../../components/overlays";
import { rename } from "../../state/actions";
import { toggleSideDrawer } from "../../state/side";
import {
  formatResetIn,
  limit,
  sessionDir,
  tailPath,
  titleOf,
  tokens,
  VENDOR_NAME,
} from "../../state/format";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { copyText, setNarrowView, togglePanel } from "../../state/ui";
import { useDismiss, useNow } from "../hooks";
import { QuotaPopover, resolveSessionQuota } from "./QuotaPopover";
import { SessionInfo } from "./SessionInfo";
import styles from "./TopBar.module.css";

/** 上限为 0 表示尚未接入，只显示已用量。 */
export function contextText(session: Session): string {
  const used = session.context_used === null ? "—" : tokens(session.context_used);
  return session.context_limit > 0 ? `${used} / ${limit(session.context_limit)}` : used;
}

export function contextPercent(session: Session): number | null {
  return session.context_limit > 0
    ? ((session.context_used ?? 0) / session.context_limit) * 100
    : null;
}

export function TopBar(props: {
  session: Session;
  narrow: boolean;
  collapsed: boolean;
  onExpand: () => void;
}) {
  const { session } = props;
  const [infoOpen, setInfoOpen] = useState(false);
  const [quotaOpen, setQuotaOpen] = useState(false);
  const infoRef = useRef<HTMLDivElement>(null);
  const quotaRef = useRef<HTMLDivElement>(null);
  const panelOpen = useMesh((s) => s.panels[session.id]?.open ?? false);
  const sideOpen = useMesh((s) => Boolean(s.sideOpen[session.id]));
  const hasSide = useMesh((s) => s.sessions.some((x) => x.side_of === session.id && !x.archived));
  const connected = useMesh((s) => s.connection.state === "connected");
  const quotas = useMesh((s) => s.quotas);
  const closeInfo = useCallback(() => setInfoOpen(false), []);
  const closeQuota = useCallback(() => setQuotaOpen(false), []);
  useDismiss(infoRef, infoOpen, closeInfo);
  useDismiss(quotaRef, quotaOpen, closeQuota);
  const now = useNow(60_000);
  const dataDir = useMesh((s) =>
    s.connection.state === "connected" ? s.connection.server.data_dir : null,
  );
  const dir = sessionDir(session, dataDir);
  const pct = contextPercent(session);
  const quota = resolveSessionQuota(quotas, session.provider, session.model);
  const quotaReset = quota ? formatResetIn(quota.resetsAt, now) : "";
  const quotaDepletedWithAlt = Boolean(quota && quota.remaining === 0 && quota.hasOtherAvailable);
  const quotaTitle = quota
    ? quotaDepletedWithAlt
      ? `${VENDOR_NAME[session.provider]} · ${quota.label} 已用尽（其他模型或厂商仍有可用额度，点击查看）`
      : `${VENDOR_NAME[session.provider]} · ${quota.label} 剩余 ${quota.remaining}%${quotaReset ? `（${quotaReset}）` : ""}`
    : `${VENDOR_NAME[session.provider]} 实时额度（点击查看全部厂商）`;
  const quotaTone = quota
    ? quota.remaining <= 5
      ? styles.quotaZero
      : quota.remaining <= 20
        ? styles.quotaLow
        : ""
    : "";

  return (
    <header className={styles.top}>
      {props.narrow ? (
        <IconButton title="返回" onClick={() => setNarrowView("list")}>
          <Icon name="back" />
        </IconButton>
      ) : props.collapsed ? (
        <IconButton title="展开侧栏" onClick={props.onExpand}>
          <Icon name="sidebar" />
        </IconButton>
      ) : null}

      <div className={styles.titleWrap}>
        <EditableText
          value={titleOf(session)}
          onCommit={(next) => void rename(session.id, next)}
          className={styles.title}
          inputClassName={styles.titleInput}
        />
        <button
          type="button"
          className={styles.path}
          title={dir}
          onClick={() => copyText(dir, "已复制路径")}
        >
          {tailPath(dir, 3)}
        </button>
      </div>

      <div className={styles.anchor} ref={quotaRef}>
        <button
          type="button"
          className={[styles.ctx, quotaTone, quotaOpen ? styles.ctxOn : ""]
            .filter(Boolean)
            .join(" ")}
          title={quotaTitle}
          onClick={() => {
            setInfoOpen(false);
            setQuotaOpen((v) => !v);
          }}
        >
          {quota ? (
            <>
              <span className={styles.ctxBar}>
                <ProgressBar
                  percent={quota.remaining}
                  variant="thin"
                  tone="remaining"
                  warnAt={20}
                />
              </span>
              <span className={styles.quotaText}>
                <span className={styles.quotaLabel}>
                  {quotaDepletedWithAlt ? "当前" : quota.shortTag}
                </span>
                <span>{quota.remaining}%</span>
              </span>
            </>
          ) : (
            <>
              <Icon name="chart" size={13} />
              <span className={styles.quotaLabel}>额度</span>
            </>
          )}
        </button>
        {quotaOpen ? (
          <Popover placement="below-end">
            <QuotaPopover
              currentProvider={session.provider}
              currentModel={session.model}
              onClose={closeQuota}
            />
          </Popover>
        ) : null}
      </div>

      <div className={styles.anchor} ref={infoRef}>
        <button
          type="button"
          className={infoOpen ? `${styles.ctx} ${styles.ctxOn}` : styles.ctx}
          title="会话信息"
          onClick={() => {
            setQuotaOpen(false);
            setInfoOpen((v) => !v);
          }}
        >
          {pct === null ? null : (
            <span className={styles.ctxBar}>
              <ProgressBar percent={pct} variant="thin" warnAt={70} />
            </span>
          )}
          {contextText(session)}
        </button>
        {infoOpen ? (
          <Popover placement="below-end" className={styles.info}>
            <SessionInfo session={session} />
          </Popover>
        ) : null}
      </div>
      {!session.side_of && !session.archived ? (
        <button
          type="button"
          className={sideOpen ? `${styles.ctx} ${styles.ctxOn}` : styles.ctx}
          title="旁路对话 (/side · Cmd/Ctrl+Shift+S)"
          disabled={!connected && !sideOpen}
          onClick={() => void toggleSideDrawer(session.id)}
        >
          <Icon name="spark" size={13} />
          <span className={styles.quotaLabel}>旁路</span>
          {hasSide && !sideOpen ? <span className={styles.sideDot} aria-hidden="true" /> : null}
        </button>
      ) : null}
      {props.narrow || !panelOpen ? (
        <IconButton title="展开工作区" onClick={() => togglePanel(session.id, props.narrow)}>
          <Icon name="panelR" />
        </IconButton>
      ) : null}
    </header>
  );
}
