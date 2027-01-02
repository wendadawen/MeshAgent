// 会话进程可折叠卡片：展示层级、资源占用、监听端口与二次确认终止。

import { memo } from "react";
import { Icon } from "../../components/Icon";
import { formatBytes } from "../../lib/format";
import type { SessionProcessEntry } from "../../state/types";
import { copyText } from "../../state/ui";
import { cpuText, shortProcessName, validListeningPorts } from "./TaskItemRow";
import styles from "./TasksTab.module.css";
import chrome from "./workspaceChrome.module.css";

export const procKeyOf = (pid: number) => `proc:${pid}`;

export const ProcessTreeCard = memo(function ProcessTreeCard(props: {
  treeOpen: boolean;
  loaded: boolean;
  error: string | null;
  connected: boolean;
  readOnly?: boolean;
  totalCount: number;
  visibleProcs: readonly SessionProcessEntry[];
  hiddenInternalCount: number;
  showInternal: boolean;
  expandedPids: readonly number[];
  depths: ReadonlyMap<number, number>;
  confirmArmed: string | null;
  busyKeys: readonly string[];
  onToggleTree: () => void;
  onTogglePid: (pid: number) => void;
  onToggleInternal: () => void;
  onConfirmKill: (procKey: string, pid: number) => void;
  onOpenPort?: (port: number) => void;
  isRemoteHub?: boolean;
}) {
  const {
    treeOpen,
    loaded,
    error,
    connected,
    readOnly = false,
    totalCount,
    visibleProcs,
    hiddenInternalCount,
    showInternal,
    expandedPids,
    depths,
    confirmArmed,
    busyKeys,
    onToggleTree,
    onTogglePid,
    onToggleInternal,
    onConfirmKill,
    onOpenPort,
    isRemoteHub = false,
  } = props;

  const totalMemoryBytes = visibleProcs.reduce(
    (sum, p) => sum + (Number.isFinite(p.memory_bytes) && p.memory_bytes > 0 ? p.memory_bytes : 0),
    0,
  );
  const summaryPorts = validListeningPorts(visibleProcs.flatMap((p) => p.listening_ports ?? []));

  return (
    <div className={styles.card}>
      <button
        type="button"
        aria-expanded={treeOpen}
        onClick={onToggleTree}
        className={styles.treeToggle}
      >
        <Icon name={treeOpen ? "chevD" : "chevR"} size={13} />
        <span className={styles.treeLabel}>进程</span>
        {visibleProcs.length > 0 ? (
          <span className={styles.sectionMeta}>
            <span className={styles.sectionCount}>{visibleProcs.length}</span>
            {totalMemoryBytes > 0 ? (
              <span className={styles.sectionStat}>· {formatBytes(totalMemoryBytes)}</span>
            ) : null}
            {summaryPorts.length > 0 ? (
              <span className={styles.sectionPorts}>
                · {summaryPorts.map((port) => `:${port}`).join(" ")}
              </span>
            ) : null}
          </span>
        ) : null}
      </button>

      {treeOpen && error ? (
        <div className={styles.treeError} role="alert">
          进程读取失败：{error}
        </div>
      ) : null}

      {!treeOpen || (error && totalCount === 0) ? null : !loaded ? (
        <div className={styles.treeEmpty}>正在扫描…</div>
      ) : totalCount === 0 ? (
        <div className={styles.treeEmpty}>暂无活跃进程</div>
      ) : (
        <div className={styles.procList}>
          {visibleProcs.length === 0 ? (
            <div className={styles.treeEmpty}>暂无用户进程</div>
          ) : (
            visibleProcs.map((p) => {
              const procKey = procKeyOf(p.pid);
              const armed = confirmArmed === procKey;
              const expanded = expandedPids.includes(p.pid);
              const depth = depths.get(p.pid) ?? 0;
              const depthCls = depth >= 2 ? styles.depth2 : depth === 1 ? styles.depth1 : "";
              return (
                <div
                  key={p.pid}
                  className={depthCls ? `${styles.procItem} ${depthCls}` : styles.procItem}
                >
                  <div className={styles.procRow}>
                    <button
                      type="button"
                      className={styles.procSummary}
                      aria-expanded={expanded}
                      onClick={() => onTogglePid(p.pid)}
                    >
                      <Icon
                        name={expanded ? "chevD" : "chevR"}
                        size={11}
                        className={styles.procChev}
                      />
                      <span className={chrome.monoTrunc} title={p.command}>
                        {shortProcessName(p.command)}
                      </span>
                      <span className={styles.procMetric}>
                        {cpuText(p.cpu_percent_tenths)} · {formatBytes(p.memory_bytes)}
                      </span>
                    </button>
                    {!p.is_root ? (
                      <button
                        type="button"
                        className={
                          armed ? `${styles.actionBtn} ${styles.actionDanger}` : styles.actionBtn
                        }
                        disabled={!connected || readOnly || busyKeys.includes(procKey)}
                        onClick={() => onConfirmKill(procKey, p.pid)}
                      >
                        {busyKeys.includes(procKey) ? "终止中…" : armed ? "确认终止" : "终止"}
                      </button>
                    ) : null}
                  </div>
                  {(() => {
                    const ports = validListeningPorts(p.listening_ports);
                    if (ports.length === 0) return null;
                    return (
                      <div className={styles.portRow}>
                        {ports.map((port) => {
                          const url = `http://127.0.0.1:${port}`;
                          const opening = busyKeys.includes(`port:${port}`);
                          return (
                            <span key={port} className={styles.portChip}>
                              {onOpenPort ? (
                                <button
                                  type="button"
                                  className={styles.portOpen}
                                  disabled={!connected || readOnly || opening}
                                  title={
                                    isRemoteHub
                                      ? `在远端网页视图查看 :${port}`
                                      : `在网页面板打开 ${url}`
                                  }
                                  onClick={() => onOpenPort(port)}
                                >
                                  <Icon name="globe" size={11} />
                                  <span>{opening ? "打开中…" : `:${port}`}</span>
                                </button>
                              ) : (
                                <span className={styles.portOpen}>:{port}</span>
                              )}
                              <button
                                type="button"
                                className={styles.portCopy}
                                title={`复制 ${url}`}
                                aria-label={`复制 ${url}`}
                                onClick={() => void copyText(url, `已复制 ${url}`)}
                              >
                                <Icon name="copy" size={10} />
                              </button>
                            </span>
                          );
                        })}
                      </div>
                    );
                  })()}
                  {expanded ? (
                    <div className={styles.procDetail}>
                      <div className={styles.procMeta}>
                        <span>PID {p.pid}</span>
                        <span>{p.elapsed}</span>
                      </div>
                      <div className={styles.procCmd}>{p.command}</div>
                    </div>
                  ) : null}
                </div>
              );
            })
          )}
          {hiddenInternalCount > 0 ? (
            <button type="button" className={styles.infraToggle} onClick={onToggleInternal}>
              {showInternal
                ? `隐藏内置进程（${hiddenInternalCount}）`
                : `显示内置进程（${hiddenInternalCount}）`}
            </button>
          ) : null}
        </div>
      )}
    </div>
  );
});
