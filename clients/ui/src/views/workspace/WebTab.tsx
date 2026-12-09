// 工作区「网页」标签页：宿主机真实 Chrome 实况（按根会话隔离标签并共享登录态，实时跟随 Agent 浏览操作）。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { capabilities } from "../../state/connection";
import { errorLine, reportError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo, Session, WebBrowserInfo } from "../../state/types";
import { clearWebOpenRequest } from "../../state/ui";
import {
  attachCdp,
  closeCdpTab,
  createCdpTab,
  detachCdp,
  ensureWebBrowser,
  extractCdpText,
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  resizeCdp,
  sendCdpInput,
} from "../../state/workspace";
import { WebStage } from "./WebStage";
import { WebTextReader } from "./WebTextReader";
import {
  computeWebViewport,
  dataUrlForFrame,
  isBlankBrowserUrl,
  viewportKey,
  type WebViewportMode,
} from "./webViewport";
import styles from "./WebTab.module.css";

export function WebTab(props: { session: Session }) {
  const { session } = props;
  const rootOwnerId = session.parent_id ?? session.id;
  const [browser, setBrowser] = useState<WebBrowserInfo | null>(null);
  const [targets, setTargets] = useState<CdpTargetInfo[]>([]);
  const [activeTargetId, setActiveTargetId] = useState<string | null>(null);
  const [booting, setBooting] = useState(false);
  const [bootError, setBootError] = useState<string | null>(null);
  const [frameSrc, setFrameSrc] = useState<string | null>(null);
  const [frameSize, setFrameSize] = useState({ width: 1280, height: 800 });
  const [urlInput, setUrlInput] = useState("");
  const [viewportMode, setViewportMode] = useState<WebViewportMode>("fit");
  const [showKeyboard, setShowKeyboard] = useState(false);
  const [textInput, setTextInput] = useState("");
  const [readerOpen, setReaderOpen] = useState(false);
  const [readerLoading, setReaderLoading] = useState(false);
  const [readerText, setReaderText] = useState("");

  const stageRef = useRef<HTMLDivElement | null>(null);
  const attachedTabRef = useRef<string | null>(null);
  const attachSeqRef = useRef(0);
  const mountedRef = useRef(true);
  const browserRef = useRef<WebBrowserInfo | null>(null);
  const targetsRef = useRef<CdpTargetInfo[]>([]);
  const activeTargetIdRef = useRef<string | null>(null);
  const pendingUrlRef = useRef<string | null>(null);
  const viewportModeRef = useRef<WebViewportMode>("fit");
  const lastViewportKeyRef = useRef("");
  const urlEditingRef = useRef(false);
  const readerSeqRef = useRef(0);
  const timersRef = useRef<number[]>([]);
  const webOpenRequest = useMesh((s) => s.webOpenRequest);

  const scheduleTimer = useCallback((fn: () => void, ms: number) => {
    const id = window.setTimeout(() => {
      timersRef.current = timersRef.current.filter((t) => t !== id);
      if (mountedRef.current) fn();
    }, ms);
    timersRef.current.push(id);
  }, []);

  browserRef.current = browser;
  targetsRef.current = targets;
  activeTargetIdRef.current = activeTargetId;
  viewportModeRef.current = viewportMode;

  const detachCurrent = useCallback(async () => {
    attachSeqRef.current += 1;
    const id = attachedTabRef.current;
    attachedTabRef.current = null;
    if (mountedRef.current) setFrameSrc(null);
    if (id) await detachCdp(id).catch(() => undefined);
  }, []);

  const connectTarget = useCallback(
    async (target: CdpTargetInfo): Promise<string | null> => {
      await detachCurrent();
      const seq = (attachSeqRef.current += 1);
      const tabId = `cdp-${session.id}-${Date.now().toString(36)}-${seq}`;
      attachedTabRef.current = tabId;
      setReaderOpen(false);
      try {
        const vp = computeWebViewport(
          stageRef.current,
          viewportModeRef.current,
          capabilities().hasHardwareKeyboard,
        );
        lastViewportKeyRef.current = viewportKey(vp);
        setFrameSize({ width: vp.width, height: vp.height });
        await attachCdp(session.id, tabId, target.ws_url, vp.width, vp.height, vp.dpr, vp.mobile);
        if (!mountedRef.current || attachSeqRef.current !== seq) {
          void detachCdp(tabId).catch(() => undefined);
          return null;
        }
        setActiveTargetId(target.id);
        setUrlInput(target.url === "about:blank" ? "" : target.url);
        return tabId;
      } catch (err) {
        if (attachedTabRef.current === tabId) attachedTabRef.current = null;
        if (mountedRef.current && attachSeqRef.current === seq) reportError(err);
        return null;
      }
    },
    [detachCurrent, session.id],
  );

  const openUrlInBrowser = useCallback(
    async (
      info: WebBrowserInfo,
      url: string,
      curTargets: CdpTargetInfo[],
      curActiveId: string | null,
    ) => {
      try {
        const active = curTargets.find((t) => t.id === curActiveId);
        if (active && isBlankBrowserUrl(active.url) && attachedTabRef.current) {
          setUrlInput(url);
          await navigateCdp(attachedTabRef.current, { kind: "goto", url });
          scheduleTimer(() => {
            void listCdpTargets(info.port, session.id)
              .then((next) => mountedRef.current && setTargets(next))
              .catch(() => undefined);
          }, 900);
          return;
        }
        const blank = !curActiveId ? curTargets.find((t) => isBlankBrowserUrl(t.url)) : undefined;
        if (blank) {
          const tabId = await connectTarget(blank);
          if (tabId && mountedRef.current) {
            setUrlInput(url);
            await navigateCdp(tabId, { kind: "goto", url });
            scheduleTimer(() => {
              void listCdpTargets(info.port, session.id)
                .then((next) => mountedRef.current && setTargets(next))
                .catch(() => undefined);
            }, 900);
          }
          return;
        }
        const created = await createCdpTab(info.port, url, session.id);
        if (!mountedRef.current) return;
        setTargets((prev) => [...prev.filter((t) => t.id !== created.id), created]);
        await connectTarget(created);
      } catch (err) {
        if (mountedRef.current) reportError(err);
      }
    },
    [connectTarget, scheduleTimer, session.id],
  );

  const bootBrowser = useCallback(async () => {
    const req = useMesh.getState().webOpenRequest;
    if (req && req.sessionId === session.id) {
      pendingUrlRef.current = req.url;
      clearWebOpenRequest(req.tick);
    }
    setTargets([]);
    setActiveTargetId(null);
    setBooting(true);
    setBootError(null);
    try {
      const info = await ensureWebBrowser(session.id);
      if (!mountedRef.current) return;
      browserRef.current = info;
      setBrowser(info);
      setTargets(info.targets);
      const pendingUrl = pendingUrlRef.current;
      if (pendingUrl) {
        pendingUrlRef.current = null;
        void openUrlInBrowser(info, pendingUrl, info.targets, null);
      } else if (info.targets[0]) {
        void connectTarget(info.targets[0]);
      }
    } catch (err) {
      if (mountedRef.current) {
        setBootError(errorLine(err));
      }
    } finally {
      if (mountedRef.current) setBooting(false);
    }
  }, [connectTarget, openUrlInBrowser, session.id]);

  useEffect(() => {
    if (!webOpenRequest || webOpenRequest.sessionId !== session.id) return;
    clearWebOpenRequest(webOpenRequest.tick);
    const liveBrowser = browserRef.current;
    if (liveBrowser) {
      void openUrlInBrowser(
        liveBrowser,
        webOpenRequest.url,
        targetsRef.current,
        activeTargetIdRef.current,
      );
    } else {
      pendingUrlRef.current = webOpenRequest.url;
    }
  }, [webOpenRequest, session.id, openUrlInBrowser]);

  useEffect(() => {
    mountedRef.current = true;
    void bootBrowser();
    return () => {
      mountedRef.current = false;
      for (const id of timersRef.current) window.clearTimeout(id);
      timersRef.current = [];
      void detachCurrent();
    };
  }, [bootBrowser, detachCurrent]);

  // 订阅实时画面帧与根会话标签页变更（Agent 打开/跳转/切换标签时，右侧面板自动同步并跟进显示）。
  useEffect(() => {
    let syncInFlight = false;
    let pendingFollow: string | null = null;

    const syncTargets = async (followId: string | null) => {
      const liveBrowser = browserRef.current;
      if (!liveBrowser) return;
      if (syncInFlight) {
        if (followId) pendingFollow = followId;
        return;
      }
      syncInFlight = true;
      try {
        const next = await listCdpTargets(liveBrowser.port, session.id);
        if (!mountedRef.current) return;
        setTargets(next);
        const targetToFollow = followId ? next.find((t) => t.id === followId) : undefined;
        if (targetToFollow && targetToFollow.id !== activeTargetIdRef.current) {
          void connectTarget(targetToFollow);
        } else if (
          activeTargetIdRef.current &&
          !next.some((t) => t.id === activeTargetIdRef.current)
        ) {
          if (next[0]) {
            void connectTarget(next[0]);
          } else {
            void detachCurrent();
            setActiveTargetId(null);
          }
        } else {
          const cur = next.find((t) => t.id === activeTargetIdRef.current);
          if (!urlEditingRef.current && cur && cur.url && cur.url !== "about:blank") {
            setUrlInput(cur.url);
          }
        }
      } catch {
        // 瞬态刷新失败不打断用户当前画面
      } finally {
        syncInFlight = false;
        if (pendingFollow && mountedRef.current) {
          const nextFollow = pendingFollow;
          pendingFollow = null;
          void syncTargets(nextFollow);
        }
      }
    };

    return onWorkspaceEvent((env) => {
      if (
        env.event.type === "web_screencast_frame" &&
        env.event.tab_id === attachedTabRef.current
      ) {
        setFrameSrc(dataUrlForFrame(env.event.image_base64));
        if (env.event.width > 0 && env.event.height > 0) {
          setFrameSize({ width: env.event.width, height: env.event.height });
        }
        if (
          !urlEditingRef.current &&
          env.event.target_url &&
          env.event.target_url !== "about:blank"
        ) {
          setUrlInput(env.event.target_url);
        }
        return;
      }
      if (env.event.type === "web_targets_changed" && env.event.owner_id === rootOwnerId) {
        void syncTargets(env.event.active_target_id);
      }
    });
  }, [connectTarget, detachCurrent, rootOwnerId, session.id]);

  const refreshTabs = async () => {
    if (!browser) return;
    try {
      const next = await listCdpTargets(browser.port, session.id);
      if (mountedRef.current) setTargets(next);
    } catch (err) {
      reportError(err);
    }
  };

  const handleNewTab = async () => {
    if (!browser) return;
    try {
      const created = await createCdpTab(browser.port, null, session.id);
      if (!mountedRef.current) return;
      setTargets((prev) => [...prev.filter((t) => t.id !== created.id), created]);
      await connectTarget(created);
    } catch (err) {
      reportError(err);
    }
  };

  const handleCloseTab = async (target: CdpTargetInfo) => {
    if (!browser) return;
    try {
      await closeCdpTab(browser.port, target.id);
      if (!mountedRef.current) return;
      const remain = targetsRef.current.filter((t) => t.id !== target.id);
      targetsRef.current = remain;
      setTargets(remain);
      if (activeTargetIdRef.current === target.id) {
        if (remain[0]) {
          await connectTarget(remain[0]);
        } else {
          await detachCurrent();
          setActiveTargetId(null);
        }
      }
    } catch (err) {
      reportError(err);
    }
  };

  useEffect(() => {
    const syncViewport = () => {
      const id = attachedTabRef.current;
      if (!id) return;
      const vp = computeWebViewport(
        stageRef.current,
        viewportModeRef.current,
        capabilities().hasHardwareKeyboard,
      );
      const key = viewportKey(vp);
      if (key === lastViewportKeyRef.current) return;
      lastViewportKeyRef.current = key;
      void resizeCdp(id, vp.width, vp.height, vp.dpr, vp.mobile).catch(() => undefined);
    };
    syncViewport();
    const el = stageRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    let timer = 0;
    const ro = new ResizeObserver(() => {
      window.clearTimeout(timer);
      timer = window.setTimeout(syncViewport, 220);
    });
    ro.observe(el);
    return () => {
      window.clearTimeout(timer);
      ro.disconnect();
    };
  }, [viewportMode, activeTargetId]);

  const goToUrl = async () => {
    const id = attachedTabRef.current;
    const raw = urlInput.trim();
    if (!id || !raw) return;
    try {
      await navigateCdp(id, { kind: "goto", url: raw });
      scheduleTimer(() => void refreshTabs(), 800);
    } catch (err) {
      reportError(err);
    }
  };

  const sendKey = (key: string) => {
    const id = attachedTabRef.current;
    if (!id) return;
    void sendCdpInput(id, { kind: "key", key }).catch(reportError);
  };

  const submitText = async (withEnter = false) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const body = textInput;
    if (body) {
      await sendCdpInput(id, { kind: "text", text: body }).catch(reportError);
      setTextInput("");
    }
    if (withEnter) {
      await sendCdpInput(id, { kind: "key", key: "Enter" }).catch(reportError);
    }
  };

  const openTextReader = async () => {
    const id = attachedTabRef.current;
    if (!id) return;
    const seq = (readerSeqRef.current += 1);
    setReaderOpen(true);
    setReaderLoading(true);
    try {
      const text = await extractCdpText(id, false);
      if (mountedRef.current && readerSeqRef.current === seq && attachedTabRef.current === id) {
        setReaderText(text);
      }
    } catch (err) {
      if (mountedRef.current && readerSeqRef.current === seq) {
        setReaderOpen(false);
        reportError(err);
      }
    } finally {
      if (mountedRef.current && readerSeqRef.current === seq) setReaderLoading(false);
    }
  };

  if (booting && !browser) {
    return <div className={styles.empty}>正在启动浏览器…</div>;
  }

  if (bootError && !browser) {
    return (
      <div className={styles.errorWrap}>
        <div className={styles.errorText}>{bootError}</div>
        <Button size="sm" variant="primary" onClick={() => void bootBrowser()}>
          重试
        </Button>
      </div>
    );
  }

  return (
    <div className={styles.root}>
      <div className={styles.browserTabs}>
        <div className={styles.tabStrip}>
          {targets.map((t) => (
            <div
              key={t.id}
              className={activeTargetId === t.id ? `${styles.bTab} ${styles.bTabOn}` : styles.bTab}
            >
              <button
                type="button"
                className={styles.bTabBtn}
                onClick={() => void connectTarget(t)}
              >
                {t.title || t.url || "新标签页"}
              </button>
              {targets.length > 1 ? (
                <button
                  type="button"
                  className={styles.bTabClose}
                  aria-label="关闭标签页"
                  onClick={() => void handleCloseTab(t)}
                >
                  <Icon name="x" size={10} />
                </button>
              ) : null}
            </div>
          ))}
        </div>
        <IconButton title="新建标签页" onClick={() => void handleNewTab()}>
          <Icon name="plus" size={14} />
        </IconButton>
      </div>

      <div className={styles.navBar}>
        <IconButton
          title="后退"
          disabled={!activeTargetId}
          onClick={() =>
            attachedTabRef.current &&
            void navigateCdp(attachedTabRef.current, { kind: "back" }).catch(reportError)
          }
        >
          <Icon name="back" size={14} />
        </IconButton>
        <IconButton
          title="前进"
          disabled={!activeTargetId}
          onClick={() =>
            attachedTabRef.current &&
            void navigateCdp(attachedTabRef.current, { kind: "forward" }).catch(reportError)
          }
        >
          <Icon name="chevR" size={14} />
        </IconButton>
        <IconButton
          title="刷新"
          disabled={!activeTargetId}
          onClick={() =>
            attachedTabRef.current &&
            void navigateCdp(attachedTabRef.current, { kind: "reload" }).catch(reportError)
          }
        >
          <Icon name="refresh" size={14} />
        </IconButton>
        <input
          className={styles.urlInput}
          value={urlInput}
          placeholder="输入任意网址…"
          onFocus={() => {
            urlEditingRef.current = true;
          }}
          onBlur={() => {
            urlEditingRef.current = false;
          }}
          onChange={(e) => setUrlInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isComposing(e)) {
              urlEditingRef.current = false;
              e.currentTarget.blur();
              void goToUrl();
            }
          }}
        />
        <Button size="xs" variant="primary" onClick={() => void goToUrl()}>
          前往
        </Button>
        <IconButton
          title="提取页面正文（便于划选复制）"
          disabled={!activeTargetId}
          active={readerOpen}
          onClick={() => (readerOpen ? setReaderOpen(false) : void openTextReader())}
        >
          <Icon name="file" size={14} />
        </IconButton>
        <IconButton
          title={viewportMode === "fit" ? "切到桌面宽屏" : "切回自适应视口"}
          active={viewportMode === "desktop"}
          onClick={() => setViewportMode((m) => (m === "fit" ? "desktop" : "fit"))}
        >
          <Icon name={viewportMode === "desktop" ? "monitor" : "phone"} size={14} />
        </IconButton>
        <IconButton
          title="输入键盘"
          active={showKeyboard}
          onClick={() => setShowKeyboard((v) => !v)}
        >
          <Icon name="keyboard" size={14} />
        </IconButton>
      </div>

      <div className={styles.stageShell}>
        <WebStage
          stageRef={stageRef}
          attachedTabRef={attachedTabRef}
          frameSrc={frameSrc}
          frameSize={frameSize}
        />
        {readerOpen ? (
          <WebTextReader
            text={readerText}
            loading={readerLoading}
            onRefresh={() => void openTextReader()}
            onClose={() => setReaderOpen(false)}
          />
        ) : null}
      </div>

      {showKeyboard ? (
        <div className={styles.inputBar}>
          <input
            className={styles.textInput}
            value={textInput}
            placeholder="输入文字到页面焦点…"
            onChange={(e) => setTextInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !isComposing(e)) void submitText(true);
            }}
          />
          <Button size="xs" onClick={() => void submitText(false)}>
            输入
          </Button>
          <button type="button" className={styles.keyPill} onClick={() => sendKey("Enter")}>
            ↵
          </button>
          <button type="button" className={styles.keyPill} onClick={() => sendKey("Backspace")}>
            ⌫
          </button>
          <button type="button" className={styles.keyPill} onClick={() => sendKey("Tab")}>
            Tab
          </button>
        </div>
      ) : null}
    </div>
  );
}
