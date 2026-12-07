// 工作区「网页」标签页：支持「本机开发服务代理预览」与「本机浏览器 CDP 实况投屏交互」双模式。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import type { CdpTargetInfo, Session, WebProxyResponse } from "../../state/types";
import {
  attachCdp,
  detachCdp,
  fetchWebProxy,
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  sendCdpInput,
} from "../../state/workspace";
import styles from "./WebTab.module.css";

type WebMode = "proxy" | "cdp";

export function WebTab(props: { session: Session }) {
  const { session } = props;
  const [mode, setMode] = useState<WebMode>("proxy");

  // 本机代理模式状态
  const [urlInput, setUrlInput] = useState("http://localhost:5173/");
  const [history, setHistory] = useState<string[]>([]);
  const [proxyResp, setProxyResp] = useState<WebProxyResponse | null>(null);
  const [loadingProxy, setLoadingProxy] = useState(false);

  // CDP 实况模式状态
  const [cdpPort, setCdpPort] = useState("9222");
  const [targets, setTargets] = useState<CdpTargetInfo[]>([]);
  const [loadingTargets, setLoadingTargets] = useState(false);
  const [attachedTabId, setAttachedTabId] = useState<string | null>(null);
  const attachedTabRef = useRef<string | null>(null);
  const [frameSrc, setFrameSrc] = useState<string | null>(null);
  const [frameSize, setFrameSize] = useState({ width: 1024, height: 640 });
  const [cdpNavUrl, setCdpNavUrl] = useState("");
  const [cdpText, setCdpText] = useState("");

  const detachCurrent = useCallback(async () => {
    const id = attachedTabRef.current;
    attachedTabRef.current = null;
    setAttachedTabId(null);
    setFrameSrc(null);
    if (id) {
      await detachCdp(id).catch(() => undefined);
    }
  }, []);

  useEffect(() => {
    return () => {
      void detachCurrent();
    };
  }, [detachCurrent]);

  useEffect(() => {
    return onWorkspaceEvent((env) => {
      if (
        env.event.type === "web_screencast_frame" &&
        env.event.tab_id === attachedTabRef.current
      ) {
        setFrameSrc(`data:image/jpeg;base64,${env.event.image_base64}`);
        if (env.event.width > 0 && env.event.height > 0) {
          setFrameSize({ width: env.event.width, height: env.event.height });
        }
        if (env.event.target_url) setCdpNavUrl(env.event.target_url);
      }
    });
  }, []);

  const loadProxyUrl = async (targetUrl: string, pushHist = true) => {
    const clean = targetUrl.trim();
    if (!clean) return;
    setLoadingProxy(true);
    try {
      const resp = await fetchWebProxy(clean);
      setProxyResp(resp);
      setUrlInput(resp.final_url);
      if (pushHist) setHistory((prev) => [...prev.slice(-19), resp.final_url]);
    } catch (err) {
      reportError(err);
    } finally {
      setLoadingProxy(false);
    }
  };

  const goBackProxy = () => {
    const prevUrl = history[history.length - 2];
    if (!prevUrl) return;
    setHistory((h) => h.slice(0, -1));
    void loadProxyUrl(prevUrl, false);
  };

  const scanCdp = async () => {
    const port = Number.parseInt(cdpPort, 10) || 9222;
    setLoadingTargets(true);
    try {
      const list = await listCdpTargets(port);
      setTargets(list);
    } catch (err) {
      reportError(err);
    } finally {
      setLoadingTargets(false);
    }
  };

  const connectTarget = async (target: CdpTargetInfo) => {
    await detachCurrent();
    const tabId = `cdp-${session.id}-${Date.now().toString(36)}`;
    try {
      await attachCdp(session.id, tabId, target.ws_url, 1024, 640);
      attachedTabRef.current = tabId;
      setAttachedTabId(tabId);
      setCdpNavUrl(target.url);
    } catch (err) {
      reportError(err);
    }
  };

  const handleStageClick = (e: React.MouseEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const rect = e.currentTarget.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const x = Math.round(((e.clientX - rect.left) / rect.width) * frameSize.width);
    const y = Math.round(((e.clientY - rect.top) / rect.height) * frameSize.height);
    void sendCdpInput(id, { kind: "click", x, y, button: "left" }).catch(reportError);
  };

  const handleStageWheel = (e: React.WheelEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const x = Math.round(((e.clientX - rect.left) / Math.max(rect.width, 1)) * frameSize.width);
    const y = Math.round(((e.clientY - rect.top) / Math.max(rect.height, 1)) * frameSize.height);
    void sendCdpInput(id, {
      kind: "wheel",
      x,
      y,
      delta_x: Math.round(e.deltaX),
      delta_y: Math.round(e.deltaY),
    }).catch(() => undefined);
  };

  const submitCdpText = async (e: React.FormEvent) => {
    e.preventDefault();
    const id = attachedTabRef.current;
    if (!id || !cdpText) return;
    try {
      await sendCdpInput(id, { kind: "text", text: cdpText });
      await sendCdpInput(id, { kind: "key", key: "Enter" });
      setCdpText("");
    } catch (err) {
      reportError(err);
    }
  };

  const isHtml = proxyResp?.content_type.toLowerCase().includes("html") ?? false;

  return (
    <div className={styles.root}>
      <div className={styles.modeBar}>
        <button
          type="button"
          className={mode === "proxy" ? `${styles.modeBtn} ${styles.modeOn}` : styles.modeBtn}
          onClick={() => setMode("proxy")}
        >
          本机预览
        </button>
        <button
          type="button"
          className={mode === "cdp" ? `${styles.modeBtn} ${styles.modeOn}` : styles.modeBtn}
          onClick={() => setMode("cdp")}
        >
          浏览器实况 (CDP)
        </button>
      </div>

      {mode === "proxy" ? (
        <>
          <form
            className={styles.bar}
            onSubmit={(e) => {
              e.preventDefault();
              void loadProxyUrl(urlInput);
            }}
          >
            <IconButton title="后退" disabled={history.length < 2} onClick={goBackProxy}>
              <Icon name="back" size={14} />
            </IconButton>
            <IconButton
              title="刷新"
              disabled={loadingProxy}
              onClick={() => void loadProxyUrl(urlInput, false)}
            >
              <Icon name="refresh" size={14} spin={loadingProxy} />
            </IconButton>
            <label className={styles.url}>
              <Icon name="globe" size={13} />
              <input
                value={urlInput}
                onChange={(e) => setUrlInput(e.target.value)}
                placeholder="http://localhost:5173/"
                autoComplete="off"
              />
            </label>
            <Button size="xs" type="submit" disabled={loadingProxy}>
              前往
            </Button>
          </form>
          {proxyResp ? (
            <div className={styles.stage}>
              {isHtml ? (
                <iframe
                  className={styles.iframe}
                  title={proxyResp.final_url}
                  sandbox="allow-scripts allow-forms"
                  srcDoc={proxyResp.body}
                />
              ) : (
                <pre className={styles.textBody}>{proxyResp.body}</pre>
              )}
            </div>
          ) : (
            <div className={styles.empty}>
              <Icon name="globe" size={26} />
              <span>
                输入 Hub 机器上的本机开发地址（如 http://localhost:5173），经安全回环代理预览
              </span>
            </div>
          )}
        </>
      ) : (
        <>
          {attachedTabId ? (
            <>
              <form
                className={styles.bar}
                onSubmit={(e) => {
                  e.preventDefault();
                  if (cdpNavUrl.trim()) {
                    void navigateCdp(attachedTabId, { kind: "goto", url: cdpNavUrl.trim() }).catch(
                      reportError,
                    );
                  }
                }}
              >
                <IconButton
                  title="后退"
                  onClick={() =>
                    void navigateCdp(attachedTabId, { kind: "back" }).catch(reportError)
                  }
                >
                  <Icon name="back" size={14} />
                </IconButton>
                <IconButton
                  title="刷新"
                  onClick={() =>
                    void navigateCdp(attachedTabId, { kind: "reload" }).catch(reportError)
                  }
                >
                  <Icon name="refresh" size={14} />
                </IconButton>
                <label className={styles.url}>
                  <input
                    value={cdpNavUrl}
                    onChange={(e) => setCdpNavUrl(e.target.value)}
                    placeholder="导航到网址…"
                    autoComplete="off"
                  />
                </label>
                <Button size="xs" onClick={() => void detachCurrent()}>
                  断开
                </Button>
              </form>
              <div className={styles.stage}>
                {frameSrc ? (
                  <img
                    className={styles.frame}
                    src={frameSrc}
                    alt="CDP 实时画面"
                    onClick={handleStageClick}
                    onWheel={handleStageWheel}
                  />
                ) : (
                  <div className={styles.empty}>正在等待浏览器画面帧…</div>
                )}
              </div>
              <form className={styles.cdpInputBar} onSubmit={(e) => void submitCdpText(e)}>
                <input
                  className={styles.cdpInput}
                  value={cdpText}
                  onChange={(e) => setCdpText(e.target.value)}
                  placeholder="输入文字并回车发送到浏览器焦点处…"
                  autoComplete="off"
                />
                <Button size="xs" type="submit" disabled={!cdpText}>
                  发送
                </Button>
              </form>
            </>
          ) : (
            <>
              <div className={styles.bar}>
                <span className={styles.portLabel}>CDP 端口</span>
                <input
                  className={styles.portInput}
                  value={cdpPort}
                  onChange={(e) => setCdpPort(e.target.value)}
                  inputMode="numeric"
                />
                <Button size="xs" disabled={loadingTargets} onClick={() => void scanCdp()}>
                  {loadingTargets ? "扫描中…" : "扫描本机浏览器标签"}
                </Button>
              </div>
              <div className={styles.targetList}>
                {targets.length === 0 ? (
                  <div className={styles.empty}>
                    <Icon name="globe" size={26} />
                    <span>
                      使用 <code>--remote-debugging-port=9222</code> 启动 Chrome 或浏览器 MCP
                      后，点击上方扫描并接入实况画面
                    </span>
                  </div>
                ) : (
                  targets.map((t) => (
                    <button
                      key={t.id}
                      type="button"
                      className={styles.targetRow}
                      onClick={() => void connectTarget(t)}
                    >
                      <span className={styles.targetTitle}>{t.title || "未命名标签"}</span>
                      <span className={styles.targetUrl}>{t.url}</span>
                    </button>
                  ))
                )}
              </div>
            </>
          )}
        </>
      )}
    </div>
  );
}
