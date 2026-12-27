// 工作区「网页」面板（仅 Electron 桌面端）：原生 Chromium 标签栏、工具栏与 WebContentsView 视口同步。

import { useEffect, useRef, useState } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { Button, IconButton } from "../../components/controls";
import { Icon } from "../../components/Icon";
import { useCompositionGuard } from "../../components/keys";
import { capabilities } from "../../state/connection";
import {
  activateDesktopBrowserTab,
  closeAllDesktopBrowserTabs,
  closeDesktopBrowserTab,
  createDesktopBrowserTab,
  desktopBrowserNavAction,
  navigateDesktopBrowser,
  normalizeDesktopBrowserUrl,
  setDesktopBrowserBounds,
  setDesktopBrowserVisible,
  toggleDesktopBrowserDevTools,
  useDesktopBrowser,
} from "../../state/desktopBrowser";
import { toast, useMesh } from "../../state/store";
import styles from "./WebTab.module.css";
import chrome from "./workspaceChrome.module.css";

const DOM_OVERLAY_SELECTOR =
  '[role="dialog"], [role="alertdialog"], [data-fullscreen-overlay], [data-mesh-popover], [data-ss-pop]';

function formatTabTitle(title: string, url: string): string {
  const cleanTitle = title.trim();
  if (cleanTitle && cleanTitle !== "about:blank") return cleanTitle;
  const cleanUrl = url.trim();
  if (cleanUrl && cleanUrl !== "about:blank") {
    try {
      return new URL(cleanUrl).host || cleanUrl;
    } catch {
      return cleanUrl;
    }
  }
  return "新标签页";
}

const hasDomOverlay = () =>
  typeof document !== "undefined" && Boolean(document.querySelector(DOM_OVERLAY_SELECTOR));

export function WebTab(props: { active?: boolean }) {
  const { active = true } = props;
  const supported = capabilities().canNativeBrowser;
  const tabs = useDesktopBrowser((s) => s.tabs);
  const activeId = useDesktopBrowser((s) => s.activeId);
  const overlayCount = useDesktopBrowser((s) => s.overlayCount);
  const mode = useMesh((s) => s.mode);
  const activeTab = tabs.find((t) => t.id === activeId) ?? tabs[0] ?? null;
  const activeUrl = activeTab?.url ?? "";
  const [urlInput, setUrlInput] = useState(activeUrl);
  const [editingUrl, setEditingUrl] = useState(false);
  const [domOverlay, setDomOverlay] = useState(hasDomOverlay);
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const ime = useCompositionGuard();

  useEffect(() => {
    if (!editingUrl) setUrlInput(activeUrl === "about:blank" ? "" : activeUrl);
  }, [activeTab?.id, activeUrl, editingUrl]);

  useEffect(() => {
    if (!supported || typeof MutationObserver === "undefined") return;
    const check = () => {
      const next = hasDomOverlay();
      setDomOverlay((prev) => (prev === next ? prev : next));
    };
    check();
    const obs = new MutationObserver(check);
    obs.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["role", "data-fullscreen-overlay", "data-mesh-popover", "data-ss-pop"],
    });
    return () => obs.disconnect();
  }, [supported]);

  const canShow =
    supported && active && mode === "chat" && overlayCount === 0 && !domOverlay && tabs.length > 0;

  useEffect(() => {
    if (!supported) {
      setDesktopBrowserVisible(false);
      return;
    }
    const sync = () => {
      const el = viewportRef.current;
      if (!canShow || !el) return setDesktopBrowserVisible(false);
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return setDesktopBrowserVisible(false);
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
  }, [supported, canShow, activeTab?.id]);

  if (!supported) return null;

  const submitUrl = () => {
    const raw = urlInput.trim();
    if (!raw) return;
    const safeUrl = normalizeDesktopBrowserUrl(raw);
    if (!safeUrl) {
      toast("请输入有效的 HTTP(S) 网址", "alert", "", "error");
      return;
    }
    setUrlInput(safeUrl);
    void (activeTab ? navigateDesktopBrowser(safeUrl) : createDesktopBrowserTab(safeUrl));
  };

  return (
    <div className={chrome.root}>
      <div className={styles.tabStripBar}>
        <div className={styles.tabList} role="tablist" aria-label="网页标签页">
          {tabs.map((t) => {
            const isSelected = activeTab?.id === t.id;
            const title = formatTabTitle(t.title, t.url);
            return (
              <div
                key={t.id}
                className={isSelected ? `${styles.tabItem} ${styles.tabItemOn}` : styles.tabItem}
              >
                <button
                  type="button"
                  role="tab"
                  aria-selected={isSelected}
                  className={styles.tabBtn}
                  title={title}
                  onClick={() => void activateDesktopBrowserTab(t.id)}
                >
                  <Icon
                    name={t.loading ? "spin" : "globe"}
                    size={12}
                    className={t.loading ? styles.tabSpin : styles.tabIcon}
                  />
                  <span className={styles.tabTitle}>{title}</span>
                </button>
                <button
                  type="button"
                  className={styles.tabClose}
                  aria-label={`关闭 ${title}`}
                  onClick={() => void closeDesktopBrowserTab(t.id)}
                >
                  <Icon name="x" size={11} />
                </button>
              </div>
            );
          })}
        </div>
        <IconButton
          title="新建网页标签"
          aria-label="新建网页标签"
          onClick={() => void createDesktopBrowserTab()}
        >
          <Icon name="plus" size={14} />
        </IconButton>
      </div>

      <div className={styles.navBar}>
        <IconButton
          title="后退"
          aria-label="后退"
          disabled={!activeTab?.canGoBack}
          onClick={() => void desktopBrowserNavAction("back")}
        >
          <Icon name="back" size={14} />
        </IconButton>
        <IconButton
          title="前进"
          aria-label="前进"
          disabled={!activeTab?.canGoForward}
          onClick={() => void desktopBrowserNavAction("forward")}
        >
          <Icon name="forward" size={14} />
        </IconButton>
        <IconButton
          title="刷新"
          aria-label="刷新"
          disabled={!activeTab}
          onClick={() => void desktopBrowserNavAction("reload")}
        >
          <Icon name="refresh" size={14} />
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
          title="开发者工具"
          aria-label="开发者工具"
          disabled={!activeTab}
          onClick={() => void toggleDesktopBrowserDevTools()}
        >
          <Icon name="sliders" size={14} />
        </IconButton>
        <IconButton
          title="关闭全部标签"
          aria-label="关闭全部标签"
          disabled={tabs.length === 0}
          onClick={() => void closeAllDesktopBrowserTabs()}
        >
          <Icon name="power" size={14} />
        </IconButton>
      </div>

      {tabs.length === 0 ? (
        <div className={styles.emptyState}>
          <Icon name="globe" size={28} className={styles.emptyIcon} />
          <div className={styles.emptyTitle}>未打开任何网页标签</div>
          <div className={styles.emptyDesc}>使用桌面端原生 Chromium 内嵌浏览与调试本地服务</div>
          <Button variant="primary" size="sm" onClick={() => void createDesktopBrowserTab()}>
            新建网页标签
          </Button>
        </div>
      ) : (
        <div ref={viewportRef} className={styles.viewport} data-browser-viewport="true" />
      )}
    </div>
  );
}
