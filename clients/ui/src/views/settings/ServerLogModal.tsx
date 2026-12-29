// Hub 服务日志弹窗：从 HubPages.tsx 拆出以控制单文件体量；切 Hub 或断线时自动关闭并丢弃过期回包。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Button } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import * as conn from "../../state/connection";
import { errorLine, reportError, toError } from "../../state/errors";
import { formatBytes } from "../../lib/format";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { readServerLog } from "../../state/workspace";
import { useHubSlotGuard, useModalBack } from "../hooks";
import { FilterInput, filterLogLines } from "../../components/FilterInput";
import styles from "./ServerLogModal.module.css";

export function ServerLogModal(props: {
  logPath: string | null;
  canOpenLocal: boolean;
  onClose: () => void;
}) {
  const { logPath } = props;
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const [loading, setLoading] = useState(false);
  const [content, setContent] = useState("");
  const [truncated, setTruncated] = useState(false);
  const [sizeBytes, setSizeBytes] = useState(0);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const preRef = useRef<HTMLPreElement>(null);
  const filterInputRef = useRef<HTMLInputElement | null>(null);
  const scrollRafRef = useRef<number | null>(null);
  const guard = useHubSlotGuard<"log">();
  const initialHubRef = useRef(hubId);
  const onlineRef = useRef(online);
  onlineRef.current = online;

  useEffect(
    () => () => {
      if (scrollRafRef.current !== null) {
        window.cancelAnimationFrame(scrollRafRef.current);
        scrollRafRef.current = null;
      }
    },
    [],
  );

  useEffect(() => {
    if (hubId !== initialHubRef.current || !online) {
      props.onClose();
    }
  }, [hubId, online, props.onClose]);

  const load = useCallback(async () => {
    if (!onlineRef.current || useMesh.getState().hubId !== initialHubRef.current) return;
    const alive = guard.begin("log");
    setLoading(true);
    setLoadError(null);
    try {
      const res = await readServerLog(500);
      if (!alive()) return;
      setContent(res.content);
      setTruncated(res.truncated);
      setSizeBytes(res.size_bytes);
      if (scrollRafRef.current !== null) window.cancelAnimationFrame(scrollRafRef.current);
      scrollRafRef.current = window.requestAnimationFrame(() => {
        scrollRafRef.current = null;
        if (guard.isMounted() && preRef.current) {
          preRef.current.scrollTop = preRef.current.scrollHeight;
        }
      });
    } catch (err) {
      if (alive()) {
        setLoadError(errorLine(toError(err)));
        reportError(err);
      }
    } finally {
      if (alive()) setLoading(false);
    }
  }, [guard]);

  useModalBack(props.onClose);
  useEffect(() => {
    if (!online || hubId !== initialHubRef.current) return;
    void load();
  }, [hubId, online, load]);

  const filterResult = useMemo(() => filterLogLines(content, filter), [content, filter]);

  const displayContent =
    loading && !content
      ? "正在读取日志…"
      : loadError && !content
        ? `读取日志失败：${loadError}`
        : !content
          ? "暂无日志"
          : filterResult.active && filterResult.matched === 0
            ? "无匹配日志行"
            : filterResult.text;

  return (
    <Dialog title="Hub 服务日志" onClose={props.onClose}>
      <div className={styles.logBar}>
        <span className={styles.logMeta}>
          {formatBytes(sizeBytes)}
          {truncated ? " · 已截断，仅显示末尾片段" : ""}
          {filterResult.active ? ` · 匹配 ${filterResult.matched} / ${filterResult.total} 行` : ""}
        </span>
        <div className={styles.logActs}>
          <Button size="xs" disabled={loading} onClick={() => void load()}>
            {loading ? "读取中…" : loadError ? "重试" : "刷新"}
          </Button>
          <Button
            size="xs"
            disabled={!filterResult.text}
            onClick={() => copyText(filterResult.text, "已复制日志")}
          >
            复制
          </Button>
          {props.canOpenLocal && logPath ? (
            <Button size="xs" onClick={() => conn.openLocalPath(logPath)}>
              {conn.capabilities().platform === "macos" ? "访达显示" : "打开目录"}
            </Button>
          ) : null}
        </div>
      </div>
      <FilterInput
        className={styles.logFilter}
        inputRef={filterInputRef}
        value={filter}
        placeholder="筛选日志…"
        ariaLabel="筛选 Hub 服务日志"
        clearLabel="清空筛选"
        onChange={setFilter}
      />
      {loadError && content ? (
        <div className={styles.logMeta} role="alert">
          刷新日志失败：{loadError}
        </div>
      ) : null}
      <pre
        ref={preRef}
        className={styles.logPre}
        role={loadError && !content ? "alert" : undefined}
      >
        {displayContent}
      </pre>
    </Dialog>
  );
}
