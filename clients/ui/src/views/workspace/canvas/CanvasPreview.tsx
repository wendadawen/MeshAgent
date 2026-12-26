// 画布预览的生命周期：独立 Worker、受限渲染结果、用户事件与局部状态恢复。

import { useEffect, useRef, useState } from "react";
import { useDocumentTheme } from "../../../components/asyncHooks";
import { Button } from "../../../components/controls";
import { CanvasContent, type CanvasRenderer } from "./CanvasNodes";
import { parseCanvasReply, type CanvasReply, type CanvasRequest } from "./types";
import styles from "./CanvasPreview.module.css";

const MAX_STATE_CHARS = 262_144;

function readLocalState(key: string) {
  try {
    const value = localStorage.getItem(key);
    if (!value || value.length > MAX_STATE_CHARS) return "{}";
    const parsed: unknown = JSON.parse(value);
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? value : "{}";
  } catch {
    return "{}";
  }
}

export default function CanvasPreview(props: {
  source: string;
  identity: string;
  loadData: () => Promise<string>;
  refreshTick: number;
  onOpenLink: CanvasRenderer["onOpenLink"];
  onSource: () => void;
}) {
  const { source, identity, loadData, refreshTick } = props;
  const [tree, setTree] = useState<unknown>(null);
  const [view, setView] = useState<Record<string, unknown>[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [ready, setReady] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const container = useRef<HTMLDivElement>(null);
  const sendRequest = useRef<((request: CanvasRequest) => void) | null>(null);
  const theme = useDocumentTheme();
  const themeRef = useRef(theme);
  themeRef.current = theme;

  useEffect(() => {
    let disposed = false;
    let instance: Worker | null = null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let pending = 0;
    const storageKey = `mesh.canvas.state:${identity}`;
    setTree(null);
    setView([]);
    setError(null);
    setReady(false);
    const finishError = (rawMessage: unknown) => {
      if (disposed) return;
      disposed = true;
      clearTimeout(timer);
      instance?.terminate();
      sendRequest.current = null;
      const message =
        typeof rawMessage === "string" && rawMessage.trim()
          ? rawMessage.trim()
          : "画布预览失败，请重试";
      setError(message);
      setReady(false);
    };
    const armTimeout = () => {
      clearTimeout(timer);
      timer = setTimeout(() => finishError("画布响应超时，请重试"), 20000);
    };
    const post = (request: CanvasRequest) => {
      if (disposed || !instance) return;
      pending += 1;
      if (pending > 128) {
        finishError("画布交互请求过多，请重新加载");
        return;
      }
      if (pending === 1) armTimeout();
      instance.postMessage(request);
    };
    const run = async () => {
      try {
        const data = await loadData();
        if (disposed) return;
        instance = new Worker(new URL("./evaluator.worker.ts", import.meta.url), {
          type: "module",
        });
        sendRequest.current = post;
        instance.onmessage = (event: MessageEvent<CanvasReply>) => {
          if (disposed) return;
          const reply: unknown = event.data;
          if (!reply || typeof reply !== "object" || Array.isArray(reply)) {
            finishError("画布返回了无效消息");
            return;
          }
          const rec = reply as Record<string, unknown>;
          if (rec.type === "error") {
            finishError(rec.message);
            return;
          }
          if (rec.type !== "render" || typeof rec.payload !== "string") {
            finishError("画布返回了无效消息");
            return;
          }
          try {
            const result = parseCanvasReply(rec.payload);
            pending = Math.max(0, pending - 1);
            if (pending > 0) armTimeout();
            else clearTimeout(timer);
            setTree(result.tree);
            setView(result.view);
            setReady(true);
            // 仅显式为空对象 "{}" 时清理存储；"" 为超过 256 KB 的哨兵值，不可抹除既有持久化数据。
            if (result.state === "{}") {
              try {
                localStorage.removeItem(storageKey);
              } catch {
                /* 清理失败时继续本次预览。 */
              }
            } else if (result.state && result.state.length <= MAX_STATE_CHARS) {
              try {
                localStorage.setItem(storageKey, result.state);
              } catch {
                /* 存储空间不足时继续本次预览。 */
              }
            }
          } catch (err) {
            finishError(err instanceof Error ? err.message : String(err));
          }
        };
        instance.onerror = (event) => finishError(event.message || "画布运行环境加载失败");
        instance.onmessageerror = () => finishError("画布返回的数据无法读取");
        const request: CanvasRequest = {
          type: "load",
          source,
          data,
          localState: readLocalState(storageKey),
          theme: themeRef.current,
        };
        post(request);
      } catch (err) {
        finishError(err instanceof Error ? err.message : String(err));
      }
    };
    timer = setTimeout(() => finishError("画布加载超时，请重试"), 20000);
    void run();
    return () => {
      disposed = true;
      clearTimeout(timer);
      instance?.terminate();
      sendRequest.current = null;
    };
  }, [source, identity, loadData, refreshTick, attempt]);

  useEffect(() => {
    sendRequest.current?.({ type: "theme", theme });
  }, [theme]);

  useEffect(() => {
    const root = container.current;
    if (!root) return;
    for (const item of view) {
      if (item.type === "scroll" && typeof item.top === "number" && Number.isFinite(item.top)) {
        root.scrollTo?.({ top: Math.max(0, item.top) });
      }
      if (item.type === "focus" && typeof item.id === "string" && /^\d{1,12}$/.test(item.id)) {
        root.querySelector(`[data-canvas-view="${item.id}"]`)?.scrollIntoView?.({ block: "start" });
      }
    }
  }, [view]);

  return (
    <div className={styles.root} ref={container} aria-busy={!ready && !error}>
      {error ? (
        <div className={styles.message} role="alert">
          <span>画布预览失败：{error}</span>
          <Button size="sm" onClick={() => setAttempt((v) => v + 1)}>
            重新加载
          </Button>
          <Button size="sm" onClick={props.onSource}>
            查看源码
          </Button>
        </div>
      ) : ready ? (
        <CanvasContent
          value={tree}
          renderer={{
            onOpenLink: props.onOpenLink,
            onEvent: (id, value) => {
              const request: CanvasRequest = { type: "event", id, value };
              sendRequest.current?.(request);
            },
          }}
        />
      ) : (
        <div className={styles.message}>正在渲染画布…</div>
      )}
    </div>
  );
}
