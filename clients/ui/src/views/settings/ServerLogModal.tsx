// Hub 服务日志弹窗：从 HubPages.tsx 拆出以控制单文件体量；切 Hub 或断线时自动关闭并丢弃过期回包。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Button } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import * as conn from "../../state/connection";
import { reportError } from "../../state/errors";
import { formatBytes } from "../../state/format";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import { readServerLog } from "../../state/workspace";
import { useModalBack } from "../hooks";
import { FilterInput, filterLogLines } from "../workspace/FilterInput";
import styles from "./Settings.module.css";

export function ServerLogModal(props: {
  logPath: string | null;
  canOpenLocal: boolean;
  onClose: () => void;
}) {
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const [loading, setLoading] = useState(false);
  const [content, setContent] = useState("");
  const [truncated, setTruncated] = useState(false);
  const [sizeBytes, setSizeBytes] = useState(0);
  const [filter, setFilter] = useState("");
  const preRef = useRef<HTMLPreElement>(null);
  const mountedRef = useRef(true);
  const reqSeqRef = useRef(0);
  const initialHubRef = useRef(hubId);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      reqSeqRef.current += 1;
    };
  }, []);

  useEffect(() => {
    if (hubId !== initialHubRef.current || !online) {
      props.onClose();
    }
  }, [hubId, online, props.onClose]);

  const load = useCallback(async () => {
    const epoch = conn.currentHubEpoch();
    const seq = (reqSeqRef.current += 1);
    setLoading(true);
    try {
      const res = await readServerLog(500);
      if (!mountedRef.current || !conn.isHubEpoch(epoch) || reqSeqRef.current !== seq) return;
      setContent(res.content);
      setTruncated(res.truncated);
      setSizeBytes(res.size_bytes);
      requestAnimationFrame(() => {
        if (mountedRef.current && preRef.current) {
          preRef.current.scrollTop = preRef.current.scrollHeight;
        }
      });
    } catch (err) {
      if (mountedRef.current && conn.isHubEpoch(epoch) && reqSeqRef.current === seq) {
        reportError(err);
      }
    } finally {
      if (mountedRef.current && conn.isHubEpoch(epoch) && reqSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, []);

  useModalBack(props.onClose);
  useEffect(() => {
    void load();
  }, [load]);

  const filterResult = useMemo(() => filterLogLines(content, filter), [content, filter]);

  const displayContent =
    loading && !content
      ? "正在读取日志…"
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
          {truncated ? " · 仅显示末尾 500 行" : ""}
          {filterResult.active ? ` · 匹配 ${filterResult.matched} / ${filterResult.total} 行` : ""}
        </span>
        <div className={styles.logActs}>
          <Button size="xs" disabled={loading} onClick={() => void load()}>
            {loading ? "读取中…" : "刷新"}
          </Button>
          <Button
            size="xs"
            disabled={!filterResult.text}
            onClick={() => copyText(filterResult.text, "已复制日志")}
          >
            复制
          </Button>
          {props.canOpenLocal && props.logPath ? (
            <Button size="xs" onClick={() => conn.openLocalPath(props.logPath!)}>
              {conn.capabilities().platform === "macos" ? "访达显示" : "打开目录"}
            </Button>
          ) : null}
        </div>
      </div>
      <FilterInput
        className={styles.logFilter}
        value={filter}
        placeholder="筛选日志…"
        ariaLabel="筛选 Hub 服务日志"
        clearLabel="清空筛选"
        onChange={setFilter}
      />
      <pre ref={preRef} className={styles.logPre}>
        {displayContent}
      </pre>
    </Dialog>
  );
}
