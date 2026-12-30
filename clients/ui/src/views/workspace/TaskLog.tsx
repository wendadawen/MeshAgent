// 每个展开的任务独占日志状态；按任务稳定字段与刷新信号触发读取，轮询与补读串行，卸载后不再发起后续读取。
import { useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { errorLine } from "../../state/errors";
import type { BgTaskInfo } from "../../state/types";
import { readBgTaskLog } from "../../state/workspace";
import { FilterInput, filterLogLines } from "../../components/FilterInput";
import styles from "./TasksTab.module.css";

const LOG_POLL_INTERVAL_MS = 2000;

export function TaskLog({
  task,
  active = true,
  syncTick = 0,
}: {
  task: BgTaskInfo & { owner: string };
  active?: boolean;
  syncTick?: number;
}) {
  const { owner, id, status, finished_at: finishedAt, exit_code: exitCode } = task;
  const [log, setLog] = useState({ text: "", truncated: false });
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [logFilter, setLogFilter] = useState("");
  const inFlight = useRef<Promise<void> | null>(null);
  const filteredLog = useMemo(() => filterLogLines(log.text, logFilter), [log.text, logFilter]);

  useEffect(() => {
    setLog({ text: "", truncated: false });
    setError(null);
    setLoading(true);
  }, [owner, id]);

  useEffect(() => {
    if (!active) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = async () => {
      try {
        const res = await readBgTaskLog(owner, id);
        if (!disposed) {
          setError(null);
          setLog((prev) =>
            prev.text === res.log && prev.truncated === res.truncated
              ? prev
              : { text: res.log, truncated: res.truncated },
          );
        }
      } catch (err) {
        if (!disposed) {
          const detail = errorLine(err);
          setError(detail ? `日志读取失败：${detail}` : "日志读取失败，请点击刷新重试");
        }
      } finally {
        if (!disposed) {
          setLoading(false);
          if (status === "running") timer = setTimeout(schedule, LOG_POLL_INTERVAL_MS);
        }
      }
    };
    const schedule = () => {
      // 任务快照变更需补读终态；等待上次读取结束，仅最后一代继续。
      const next = () => (disposed ? undefined : read());
      const pending = inFlight.current ? inFlight.current.then(next) : read();
      inFlight.current = pending;
      void pending.then(() => {
        if (inFlight.current === pending) inFlight.current = null;
      });
    };
    schedule();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, [active, owner, id, status, finishedAt, exitCode, syncTick, refresh]);

  return (
    <div className={styles.logBox}>
      <div className={styles.logBar}>
        <span className={styles.logMeta}>
          {loading ? "读取日志中…" : log.truncated ? "尾部日志" : "日志"}
          {filteredLog.active ? ` · 匹配 ${filteredLog.matched} / ${filteredLog.total} 行` : ""}
        </span>
        <IconButton
          size="sm"
          title="刷新日志"
          aria-label="刷新日志"
          disabled={loading}
          onClick={() => {
            setLoading(true);
            setRefresh((n) => n + 1);
          }}
        >
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>
      <FilterInput
        variant="compact"
        value={logFilter}
        placeholder="筛选日志…"
        ariaLabel="筛选后台任务日志"
        clearLabel="清空筛选"
        onChange={setLogFilter}
      />
      {error && log.text ? (
        <div className={styles.statusErr} role="alert">
          刷新失败：{error}
        </div>
      ) : null}
      <pre className={styles.logPre}>
        {error && !log.text
          ? error
          : !log.text
            ? "暂无输出"
            : filteredLog.active && filteredLog.matched === 0
              ? "无匹配日志行"
              : filteredLog.text}
      </pre>
    </div>
  );
}
