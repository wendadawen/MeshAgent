// 工作区「网页」标签页：宿主机真实 Chrome 实况（默认与 Agent 共享同一浏览器；桌面端支持直输中英文/粘贴，移动端按需展开键盘条）。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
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
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  resizeCdp,
  sendCdpInput,
} from "../../state/workspace";
import {
  computeWebViewport,
  dataUrlForFrame,
  isBlankBrowserUrl,
  mapStagePoint,
  SPECIAL_CDP_KEYS,
  viewportKey,
  type WebViewportMode,
} from "./webViewport";
import styles from "./WebTab.module.css";

export function WebTab(props: { session: Session }) {
  const { session } = props;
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
  const lastTouchScrollAtRef = useRef(0);
  const touchStartRef = useRef<{ x: number; y: number; moved: boolean } | null>(null);
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const imeComposingRef = useRef(false);
  const webOpenRequest = useMesh((s) => s.webOpenRequest);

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
      try {
        const vp = computeWebViewport(stageRef.current, viewportModeRef.current);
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
          window.setTimeout(() => {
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
            window.setTimeout(() => {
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
    [connectTarget, session.id],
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
      void detachCurrent();
    };
  }, [bootBrowser, detachCurrent]);

  useEffect(() => {
    return onWorkspaceEvent((env) => {
      if (
        env.event.type === "web_screencast_frame" &&
        env.event.tab_id === attachedTabRef.current
      ) {
        setFrameSrc(dataUrlForFrame(env.event.image_base64));
        if (env.event.width > 0 && env.event.height > 0) {
          setFrameSize({ width: env.event.width, height: env.event.height });
        }
        if (env.event.target_url && env.event.target_url !== "about:blank") {
          setUrlInput(env.event.target_url);
        }
      }
    });
  }, []);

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
      setTargets((prev) => [...prev, created]);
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
      const remain = targets.filter((t) => t.id !== target.id);
      setTargets(remain);
      if (activeTargetId === target.id) {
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
      const vp = computeWebViewport(stageRef.current, viewportModeRef.current);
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
      window.setTimeout(() => void refreshTabs(), 800);
    } catch (err) {
      reportError(err);
    }
  };

  const handleStageClick = (e: React.MouseEvent<HTMLImageElement>) => {
    if (Date.now() - lastTouchScrollAtRef.current < 280) return;
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapStagePoint(e.currentTarget, e.clientX, e.clientY, frameSize);
    if (!pt) return;
    if (capabilities().hasHardwareKeyboard && imeInputRef.current) {
      imeInputRef.current.focus({ preventScroll: true });
    } else {
      e.currentTarget.focus();
    }
    void sendCdpInput(id, { kind: "click", x: pt.x, y: pt.y, button: "left" }).catch(reportError);
  };

  const handleStageWheel = (e: React.WheelEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapStagePoint(e.currentTarget, e.clientX, e.clientY, frameSize);
    if (!pt) return;
    void sendCdpInput(id, {
      kind: "wheel",
      x: pt.x,
      y: pt.y,
      delta_x: Math.round(e.deltaX),
      delta_y: Math.round(e.deltaY),
    }).catch(reportError);
  };

  const handleTouchStart = (e: React.TouchEvent<HTMLImageElement>) => {
    const t = e.touches[0];
    if (!t) return;
    touchStartRef.current = { x: t.clientX, y: t.clientY, moved: false };
  };

  const handleTouchMove = (e: React.TouchEvent<HTMLImageElement>) => {
    const id = attachedTabRef.current;
    const t = e.touches[0];
    const prev = touchStartRef.current;
    if (!id || !t || !prev) return;
    const dx = prev.x - t.clientX;
    const dy = prev.y - t.clientY;
    if (Math.abs(dx) > 6 || Math.abs(dy) > 6) {
      prev.moved = true;
      lastTouchScrollAtRef.current = Date.now();
      prev.x = t.clientX;
      prev.y = t.clientY;
      const pt = mapStagePoint(e.currentTarget, t.clientX, t.clientY, frameSize);
      if (pt) {
        void sendCdpInput(id, {
          kind: "wheel",
          x: pt.x,
          y: pt.y,
          delta_x: Math.round(dx * 2),
          delta_y: Math.round(dy * 2),
        }).catch(() => undefined);
      }
    }
  };

  const handleTouchEnd = () => {
    touchStartRef.current = null;
  };

  const sendKey = (key: string) => {
    const id = attachedTabRef.current;
    if (!id) return;
    void sendCdpInput(id, { kind: "key", key }).catch(reportError);
  };

  const handleImeKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    const id = attachedTabRef.current;
    if (!id || imeComposingRef.current || e.nativeEvent.isComposing) return;
    if (e.metaKey || e.ctrlKey) return;
    if (SPECIAL_CDP_KEYS.has(e.key)) {
      e.preventDefault();
      void sendCdpInput(id, { kind: "key", key: e.key }).catch(reportError);
    }
  };

  const handleImeChange = (e: React.ChangeEvent<HTMLInputElement>) => {
    if (imeComposingRef.current) return;
    const text = e.target.value;
    e.target.value = "";
    const id = attachedTabRef.current;
    if (id && text) {
      void sendCdpInput(id, { kind: "text", text }).catch(reportError);
    }
  };

  const handleImeCompositionEnd = (e: React.CompositionEvent<HTMLInputElement>) => {
    imeComposingRef.current = false;
    const text = e.currentTarget.value;
    e.currentTarget.value = "";
    const id = attachedTabRef.current;
    if (id && text) {
      void sendCdpInput(id, { kind: "text", text }).catch(reportError);
    }
  };

  const handleImePaste = (e: React.ClipboardEvent<HTMLInputElement>) => {
    const id = attachedTabRef.current;
    const text = e.clipboardData.getData("text");
    if (!id || !text) return;
    e.preventDefault();
    void sendCdpInput(id, { kind: "text", text }).catch(reportError);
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
          onChange={(e) => setUrlInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing) void goToUrl();
          }}
        />
        <Button size="xs" variant="primary" onClick={() => void goToUrl()}>
          前往
        </Button>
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

      <div className={styles.stageWrap} ref={stageRef}>
        <input
          ref={imeInputRef}
          type="text"
          aria-hidden="true"
          tabIndex={-1}
          className={styles.imeProxy}
          onKeyDown={handleImeKeyDown}
          onChange={handleImeChange}
          onCompositionStart={() => {
            imeComposingRef.current = true;
          }}
          onCompositionEnd={handleImeCompositionEnd}
          onPaste={handleImePaste}
        />
        {frameSrc ? (
          <img
            src={frameSrc}
            alt="浏览器实况"
            tabIndex={0}
            className={styles.cdpImg}
            onClick={handleStageClick}
            onWheel={handleStageWheel}
            onTouchStart={handleTouchStart}
            onTouchMove={handleTouchMove}
            onTouchEnd={handleTouchEnd}
          />
        ) : (
          <div className={styles.empty}>等待画面…</div>
        )}
      </div>

      {showKeyboard ? (
        <div className={styles.inputBar}>
          <input
            className={styles.textInput}
            value={textInput}
            placeholder="输入文字到页面焦点…"
            onChange={(e) => setTextInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.nativeEvent.isComposing) void submitText(true);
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
