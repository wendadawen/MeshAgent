// 工作区「后台」标签页：展示当前会话 Agent 进程状态 + 启动/停止/实时查看会话级后台常驻任务日志。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { relAgo, VENDOR_NAME } from "../../state/format";
import type { BgTaskInfo, Session } from "../../state/types";
import {
  listBgTasks,
  onWorkspaceEvent,
  readBgTaskLog,
  startBgTask,
  stopBgTask,
} from "../../state/workspace";
import styles from "./BgTasksTab.module.css";

export function BgTasksTab(props: { session: Session }) {
  const { session } = props;
  const [tasks, setTasks] = useState<BgTaskInfo[]>([]);
  const [command, setCommand] = useState("");
  const [starting, setStarting] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [log, setLog] = useState("");
  const [truncated, setTruncated] = useState(false);
  const mountedRef = useRef(true);
  const listReqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    const seq = (listReqRef.current += 1);
    try {
      const list = await listBgTasks(session.id);
      if (!mountedRef.current || listReqRef.current !== seq) return;
      setTasks(list);
      setSelectedId((cur) => (cur && list.some((t) => t.id === cur) ? cur : (list[0]?.id ?? null)));
    } catch (err) {
      if (mountedRef.current && listReqRef.current === seq) reportError(err);
    }
  }, [session.id]);

  useEffect(() => {
    setTasks([]);
    setSelectedId(null);
    setLog("");
    void reload();
  }, [reload]);

  useEffect(() => {
    if (!selectedId) {
      setLog("");
      setTruncated(false);
      return;
    }
    let cancelled = false;
    void readBgTaskLog(selectedId)
      .then((res) => {
        if (cancelled) return;
        setLog(res.output);
        setTruncated(res.truncated);
      })
      .catch((err) => {
        if (!cancelled) reportError(err);
      });
    return () => {
      cancelled = true;
    };
  }, [selectedId]);

  useEffect(() => {
    return onWorkspaceEvent((env) => {
      if (env.event.type === "bg_task_updated" && env.event.task.session_id === session.id) {
        const updated = env.event.task;
        setTasks((prev) => {
          const rest = prev.filter((t) => t.id !== updated.id);
          return [updated, ...rest].sort((a, b) => b.started_at - a.started_at);
        });
      } else if (env.event.type === "bg_task_output" && env.event.task_id === selectedId) {
        const chunk = env.event.chunk;
        setLog((prev) => (prev.length > 140_000 ? prev.slice(-100_000) + chunk : prev + chunk));
      }
    });
  }, [session.id, selectedId]);

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    const cmd = command.trim();
    if (!cmd || starting) return;
    setStarting(true);
    try {
      const created = await startBgTask(session.id, cmd);
      if (!mountedRef.current) return;
      setCommand("");
      setTasks((prev) => [created, ...prev.filter((t) => t.id !== created.id)]);
      setSelectedId(created.id);
    } catch (err) {
      if (mountedRef.current) reportError(err);
    } finally {
      if (mountedRef.current) setStarting(false);
    }
  };

  const stop = async (taskId: string) => {
    try {
      const updated = await stopBgTask(taskId);
      setTasks((prev) => prev.map((t) => (t.id === updated.id ? updated : t)));
    } catch (err) {
      reportError(err);
    }
  };

  const selected = tasks.find((t) => t.id === selectedId) ?? null;

  return (
    <div className={styles.root}>
      <div className={styles.agentBar}>
        <span className={session.process_alive ? styles.dotOn : styles.dotOff} />
        <span className={styles.agentLabel}>
          {VENDOR_NAME[session.provider]} ·{" "}
          {session.process_alive ? "Agent 进程在线" : "Agent 进程休眠"}
        </span>
        <span className={styles.spacer} />
        <IconButton title="刷新任务列表" onClick={() => void reload()}>
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>

      <form className={styles.form} onSubmit={(e) => void submit(e)}>
        <input
          className={styles.input}
          value={command}
          onChange={(e) => setCommand(e.target.value)}
          placeholder="输入后台命令（如 npm run dev、cargo watch）"
          autoComplete="off"
        />
        <Button size="xs" variant="primary" type="submit" disabled={!command.trim() || starting}>
          {starting ? "启动中…" : "启动"}
        </Button>
      </form>

      <div className={styles.taskList}>
        {tasks.length === 0 ? (
          <div className={styles.empty}>暂无后台任务，可在上方输入常驻命令启动</div>
        ) : (
          tasks.map((task) => (
            <div
              key={task.id}
              className={
                task.id === selectedId ? `${styles.taskRow} ${styles.taskActive}` : styles.taskRow
              }
            >
              <button
                type="button"
                className={styles.taskMain}
                onClick={() => setSelectedId(task.id)}
              >
                <span
                  className={
                    task.running
                      ? styles.dotOn
                      : task.exit_code === 0
                        ? styles.dotOk
                        : styles.dotErr
                  }
                />
                <span className={styles.taskText}>
                  <span className={styles.taskCmd}>{task.command}</span>
                  <span className={styles.taskMeta}>
                    {task.running
                      ? `运行中${task.pid ? ` · PID ${task.pid}` : ""}`
                      : `已结束（退出码 ${task.exit_code ?? 0}）`}
                    {" · "}
                    {relAgo(task.started_at, Date.now())}
                  </span>
                </span>
              </button>
              {task.running ? (
                <Button size="xs" onClick={() => void stop(task.id)}>
                  停止
                </Button>
              ) : null}
            </div>
          ))
        )}
      </div>

      {selected ? (
        <div className={styles.logWrap}>
          <div className={styles.logHead}>
            <span>任务日志 · {selected.command}</span>
            {truncated ? <span className={styles.trunc}>仅保留末尾 128 KB</span> : null}
          </div>
          <pre className={styles.logBody}>{log || "等待输出…"}</pre>
        </div>
      ) : null}
    </div>
  );
}
