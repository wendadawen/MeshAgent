// 工作区「网页」面板（仅 Electron 桌面端）：标签页已融入工作区最顶栏，面板内只保留唯一一条 34px 极简导航栏与原生 Chromium 视口。

import { useEffect, useMemo, useRef, useState } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { Button, IconButton } from "../../components/controls";
import { Icon } from "../../components/Icon";
import { useCompositionGuard } from "../../components/keys";
import { capabilities } from "../../state/connection";
import {
  createDesktopBrowserTab,
  desktopBrowserNavAction,
  navigateDesktopBrowser,
  normalizeDesktopBrowserUrl,
  selectSessionBrowserTabs,
  setDesktopBrowserBounds,
  setDesktopBrowserSession,
  setDesktopBrowserVisible,
  toggleDesktopBrowserDevTools,
  useDesktopBrowser,
} from "../../state/desktopBrowser";
import { isOnThisMachine } from "../../state/localHub";
import { toast, useMesh } from "../../state/store";
import { RemoteWebView } from "./RemoteWebView";
import styles from "./WebTab.module.css";
import chrome from "./workspaceChrome.module.css";

const DOM_OVERLAY_SELECTOR =
  '[role="dialog"], [role="alertdialog"], [data-fullscreen-overlay], [data-mesh-popover], [data-ss-pop]';

const hasDomOverlay = () =>
  typeof document !== "undefined" && Boolean(document.querySelector(DOM_OVERLAY_SELECTOR));

export function WebTab(props: { sessionId: string; ownerId?: string; active?: boolean }) {
  const { sessionId, ownerId, active = true } = props;
  const isRemoteHub = useMesh((s) => {
    const hub = s.hubs.find((item) => item.hubId === s.hubId);
    return hub !== undefined && !isOnThisMachine(hub);
  });
  if (!capabilities().canNativeBrowser || isRemoteHub) {
    return <RemoteWebView sessionId={sessionId} active={active} />;
  }
  return <NativeWebTab sessionId={ownerId ?? sessionId} active={active} />;
}

function NativeWebTab(props: { sessionId: string; active: boolean }) {
  const { sessionId, active } = props;
  const supported = true;
  const allTabs = useDesktopBrowser((s) => s.tabs);
  const activeId = useDesktopBrowser((s) => s.activeId);
  const activeBySession = useDesktopBrowser((s) => s.activeBySession);
  const overlayCount = useDesktopBrowser((s) => s.overlayCount);
  const mode = useMesh((s) => s.mode);
  const { tabs, activeTab } = useMemo(
    () => selectSessionBrowserTabs(allTabs, activeId, activeBySession, sessionId),
    [allTabs, activeId, activeBySession, sessionId],
  );
  const activeUrl = activeTab?.url ?? "";
  const [urlInput, setUrlInput] = useState(activeUrl);
  const [editingUrl, setEditingUrl] = useState(false);
  const [domOverlay, setDomOverlay] = useState(hasDomOverlay);
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const ime = useCompositionGuard();

  useEffect(() => {
    if (!supported || !active) return;
    setDesktopBrowserSession(sessionId);
  }, [supported, active, sessionId]);

  useEffect(() => {
    if (!editingUrl) setUrlInput(activeUrl === "about:blank" ? "" : activeUrl);
  }, [activeTab?.id, activeUrl, editingUrl]);

  const shouldObserve = supported && active && mode === "chat" && tabs.length > 0;

  useEffect(() => {
    if (!shouldObserve || typeof MutationObserver === "undefined") {
      setDomOverlay(false);
      return;
    }
    let raf: number | null = null;
    const check = () => {
      const next = hasDomOverlay();
      setDomOverlay((prev) => (prev === next ? prev : next));
    };
    const scheduleCheck = () => {
      if (raf !== null) return;
      raf = window.requestAnimationFrame(() => {
        raf = null;
        check();
      });
    };
    check();
    const obs = new MutationObserver(scheduleCheck);
    obs.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["role", "data-fullscreen-overlay", "data-mesh-popover", "data-ss-pop"],
    });
    return () => {
      if (raf !== null) window.cancelAnimationFrame(raf);
      obs.disconnect();
    };
  }, [shouldObserve]);

  const canShow = shouldObserve && overlayCount === 0 && !domOverlay;

  useEffect(() => {
    if (!canShow) {
      setDesktopBrowserVisible(false);
      return;
    }
    const sync = () => {
      const el = viewportRef.current;
      if (!el) return setDesktopBrowserVisible(false);
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return setDesktopBrowserVisible(false);
      setDesktopBrowserSession(sessionId);
      setDesktopBrowserBounds({
        x: rect.left,
        y: rect.top,
        width: rect.width,
        height: rect.height,
      });
      setDesktopBrowserVisible(true);
    };
    sync();
    const offResize = viewportRef.current
      ? observeElementResize(viewportRef.current, sync)
      : () => undefined;
    window.addEventListener("resize", sync);
    window.addEventListener("scroll", sync, { capture: true, passive: true });
    return () => {
      offResize();
      window.removeEventListener("resize", sync);
      window.removeEventListener("scroll", sync, true);
      setDesktopBrowserVisible(false);
    };
  }, [canShow, activeTab?.id, sessionId]);

  const submitUrl = () => {
    const raw = urlInput.trim();
    if (!raw) return;
    const safeUrl = normalizeDesktopBrowserUrl(raw);
    if (!safeUrl) {
      toast("请输入有效的 HTTP(S) 网址", "alert", "", "error");
      return;
    }
    setUrlInput(safeUrl);
    setDesktopBrowserSession(sessionId);
    void (activeTab
      ? navigateDesktopBrowser(safeUrl, sessionId)
      : createDesktopBrowserTab(safeUrl, sessionId));
  };

  return (
    <div className={chrome.root}>
      <div className={styles.navBar}>
        <IconButton
          size="sm"
          title="后退"
          aria-label="后退"
          disabled={!activeTab?.canGoBack}
          onClick={() => void desktopBrowserNavAction("back", sessionId)}
        >
          <Icon name="back" size={13} />
        </IconButton>
        <IconButton
          size="sm"
          title="前进"
          aria-label="前进"
          disabled={!activeTab?.canGoForward}
          onClick={() => void desktopBrowserNavAction("forward", sessionId)}
        >
          <Icon name="forward" size={13} />
        </IconButton>
        <IconButton
          size="sm"
          title="刷新"
          aria-label="刷新"
          disabled={!activeTab}
          onClick={() => void desktopBrowserNavAction("reload", sessionId)}
        >
          <Icon
            name={activeTab?.loading ? "spin" : "refresh"}
            size={13}
            className={activeTab?.loading ? styles.tabSpin : undefined}
          />
        </IconButton>
        <form
          className={styles.urlForm}
          onSubmit={(e) => {
            e.preventDefault();
            submitUrl();
          }}
        >
          <input
            type="text"
            className={styles.urlInput}
            aria-label="网页地址"
            placeholder="输入网址后按回车访问"
            value={urlInput}
            onFocus={() => setEditingUrl(true)}
            onBlur={() => setEditingUrl(false)}
            onChange={(e) => setUrlInput(e.target.value)}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => {
              if (e.key === "Enter" && ime.shouldIgnoreKeyDown(e)) e.preventDefault();
            }}
          />
        </form>
        <IconButton
          size="sm"
          title="开发者工具"
          aria-label="开发者工具"
          disabled={!activeTab}
          onClick={() => void toggleDesktopBrowserDevTools(sessionId)}
        >
          <Icon name="sliders" size={13} />
        </IconButton>
      </div>

      {tabs.length === 0 ? (
        <div className={styles.emptyState}>
          <Icon name="globe" size={26} className={styles.emptyIcon} />
          <div className={styles.emptyTitle}>当前会话未打开网页</div>
          <div className={styles.emptyDesc}>
            每个会话独立维护网页标签，并共享桌面端内置浏览器登录态
          </div>
          <Button
            variant="primary"
            size="sm"
            onClick={() => {
              setDesktopBrowserSession(sessionId);
              void createDesktopBrowserTab(undefined, sessionId);
            }}
          >
            新建网页标签
          </Button>
        </div>
      ) : (
        <div ref={viewportRef} className={styles.viewport} data-browser-viewport="true" />
      )}
    </div>
  );
}
