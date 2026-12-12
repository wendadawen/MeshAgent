// 工作区「网页」视图：观察与接管当前会话已打开页面，不提供通用浏览器任意地址导航。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { Popover } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import { capabilities, openExternalUrl } from "../../state/connection";
import { errorLine, reportError, toError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo, PanelTabItem, Session } from "../../state/types";
import { selectTab, syncWebTabs } from "../../state/ui";
import {
  attachCdp,
  detachCdp,
  ensureWebBrowser,
  extractCdpText,
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  resizeCdp,
} from "../../state/workspace";
import { useDismiss } from "../hooks";
import { WebDownloadsButton } from "./WebDownloadsButton";
import { WebKeyboardBar } from "./WebKeyboardBar";
import { WebPreviewNotice, type WebDownloadNotice } from "./WebPreviewNotice";
import { WebStage } from "./WebStage";
import { WebTextReader } from "./WebTextReader";
import {
  clearTimerList,
  computeWebViewport,
  dataUrlForFrame,
  emptyAttachMeta,
  formatWebDisplayUrl,
  isBlankBrowserUrl,
  matchesWebTabEvent,
  observeElementResize,
  scheduleScopedTimer,
  viewportKey,
  webStatusCopy,
  type WebAttachMeta,
  type WebScopeGuard,
  type WebViewportMode,
} from "./webViewport";
import styles from "./WebTab.module.css";

const CLOSED_READER = { open: false, loading: false, text: "" };
const IDLE_BOOT = { loading: false, error: null as string | null };
const EMPTY_FRAME = { src: null as string | null, width: 1280, height: 800 };

function isHubOnline(hubId: string | null): boolean {
  if (!hubId) return false;
  const s = useMesh.getState();
  return s.hubId === hubId && s.connection.state === "connected";
}

export function WebTab(props: { session: Session; tab?: PanelTabItem }) {
  const { session } = props;
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const panelTabs = useMesh((s) => s.panels[session.id]?.tabs);
  const panelActiveTabId = useMesh((s) => s.panels[session.id]?.tab);

  const webTabs = useMemo(() => (panelTabs ?? []).filter((t) => Boolean(t.cdpTarget)), [panelTabs]);
  const storeTab = useMemo(
    () => panelTabs?.find((t) => t.id === panelActiveTabId) ?? panelTabs?.[0],
    [panelTabs, panelActiveTabId],
  );
  const activeTab = props.tab ?? storeTab;
  const target = activeTab?.cdpTarget ?? null;
  const port = activeTab?.cdpPort ?? null;
  const rootOwnerId = session.parent_id ?? session.id;
  const hasHardwareKeyboard = capabilities().hasHardwareKeyboard;

  const [boot, setBoot] = useState(IDLE_BOOT);
  const [frame, setFrame] = useState(EMPTY_FRAME);
  const [downloadNotice, setDownloadNotice] = useState<WebDownloadNotice | null>(null);
  const [currentUrl, setCurrentUrl] = useState("");
  const [viewportMode, setViewportMode] = useState<WebViewportMode>("fit");
  const [showKeyboard, setShowKeyboard] = useState(false);
  const [textInput, setTextInput] = useState("");
  const [reader, setReader] = useState(CLOSED_READER);
  const [pageMenuOpen, setPageMenuOpen] = useState(false);

  const stageRef = useRef<HTMLDivElement | null>(null);
  const pageMenuAnchorRef = useRef<HTMLDivElement | null>(null);
  const attachedTabRef = useRef<string | null>(null);
  const metaRef = useRef<WebAttachMeta>(emptyAttachMeta());
  const lifeRef = useRef({
    scopeSeq: 0,
    attachSeq: 0,
    readerSeq: 0,
    booting: false,
    mounted: true,
    timers: [] as number[],
  });
  const liveRef = useRef({ hubId, connected, sessionId: session.id, port, target, viewportMode });
  liveRef.current = { hubId, connected, sessionId: session.id, port, target, viewportMode };

  const closePageMenu = useCallback(() => setPageMenuOpen(false), []);
  useDismiss(pageMenuAnchorRef, pageMenuOpen, closePageMenu);

  const captureScope = useCallback((): WebScopeGuard | null => {
    const { hubId: curHub, connected: isConn, sessionId } = liveRef.current;
    if (!curHub || !isConn) return null;
    const seq = lifeRef.current.scopeSeq;
    return {
      hubId: curHub,
      sessionId,
      isCurrent: () =>
        lifeRef.current.mounted &&
        lifeRef.current.scopeSeq === seq &&
        liveRef.current.connected &&
        liveRef.current.hubId === curHub &&
        liveRef.current.sessionId === sessionId,
    };
  }, []);

  const detachCurrent = useCallback(async () => {
    lifeRef.current.attachSeq += 1;
    clearTimerList(lifeRef.current.timers);
    const readyId = attachedTabRef.current;
    const inflightId = metaRef.current.pendingTabId;
    const ownerHubId = metaRef.current.hubId;
    attachedTabRef.current = null;
    metaRef.current = emptyAttachMeta();
    if (lifeRef.current.mounted) {
      setFrame((f) => (f.src ? { ...f, src: null } : f));
      setDownloadNotice(null);
    }
    if (!isHubOnline(ownerHubId)) return;
    if (readyId) await detachCdp(readyId).catch(() => undefined);
    if (inflightId && inflightId !== readyId) await detachCdp(inflightId).catch(() => undefined);
  }, []);

  const resetScope = useCallback(() => {
    lifeRef.current.scopeSeq += 1;
    lifeRef.current.readerSeq += 1;
    lifeRef.current.booting = false;
    void detachCurrent();
    if (!lifeRef.current.mounted) return;
    setBoot(IDLE_BOOT);
    setFrame(EMPTY_FRAME);
    setDownloadNotice(null);
    setCurrentUrl("");
    setReader(CLOSED_READER);
    setTextInput("");
    setShowKeyboard(false);
    setPageMenuOpen(false);
  }, [detachCurrent]);

  const refreshTargets = useCallback(async () => {
    const scope = captureScope();
    const livePort = liveRef.current.port;
    if (!scope || !livePort) return;
    try {
      const next = await listCdpTargets(livePort, scope.sessionId);
      if (scope.isCurrent()) syncWebTabs(scope.sessionId, livePort, next);
    } catch {
      if (!scope.isCurrent()) return;
      const info = await ensureWebBrowser(scope.sessionId).catch(() => null);
      if (info && scope.isCurrent()) {
        liveRef.current.port = info.port;
        syncWebTabs(scope.sessionId, info.port, info.targets);
      }
    }
  }, [captureScope]);

  const syncViewport = useCallback(async () => {
    const scope = captureScope();
    const id = attachedTabRef.current;
    if (!scope || !id || metaRef.current.resizingTab === id) return;
    metaRef.current.resizingTab = id;
    try {
      while (attachedTabRef.current === id && scope.isCurrent()) {
        const vp = computeWebViewport(
          stageRef.current,
          liveRef.current.viewportMode,
          capabilities().hasHardwareKeyboard,
        );
        const key = viewportKey(vp);
        if (key === metaRef.current.lastViewportKey) return;
        await resizeCdp(id, vp.width, vp.height, vp.dpr, vp.mobile);
        if (attachedTabRef.current === id && scope.isCurrent()) {
          metaRef.current.lastViewportKey = key;
        }
      }
    } catch {
      // 保留上次确认的视口，下次尺寸同步时可以重试。
    } finally {
      if (metaRef.current.resizingTab === id) metaRef.current.resizingTab = null;
    }
  }, [captureScope]);

  const connectTarget = useCallback(
    async (nextTarget: CdpTargetInfo): Promise<string | null> => {
      const scope = captureScope();
      if (!scope) return null;
      const seq = lifeRef.current.attachSeq + 1;
      await detachCurrent();
      if (
        !scope.isCurrent() ||
        lifeRef.current.attachSeq !== seq ||
        liveRef.current.target?.id !== nextTarget.id
      ) {
        return null;
      }
      const tabId = `cdp-${scope.sessionId}-${Date.now().toString(36)}-${seq}`;
      metaRef.current = {
        ...emptyAttachMeta(),
        pendingTabId: tabId,
        hubId: scope.hubId,
        targetId: nextTarget.id,
        waitingFrame: tabId,
        lastSyncedUrl: nextTarget.url,
      };
      lifeRef.current.readerSeq += 1;
      setReader(CLOSED_READER);
      setBoot((b) => (b.error ? { ...b, error: null } : b));
      setDownloadNotice(null);
      setCurrentUrl(isBlankBrowserUrl(nextTarget.url) ? "" : nextTarget.url);
      try {
        const vp = computeWebViewport(
          stageRef.current,
          liveRef.current.viewportMode,
          capabilities().hasHardwareKeyboard,
        );
        setFrame({ src: null, width: vp.width, height: vp.height });
        await attachCdp(
          scope.sessionId,
          tabId,
          nextTarget.ws_url,
          vp.width,
          vp.height,
          vp.dpr,
          vp.mobile,
        );
        if (!scope.isCurrent() || lifeRef.current.attachSeq !== seq) {
          if (metaRef.current.pendingTabId === tabId) metaRef.current.pendingTabId = null;
          if (isHubOnline(scope.hubId)) void detachCdp(tabId).catch(() => undefined);
          return null;
        }
        metaRef.current.pendingTabId = null;
        metaRef.current.lastViewportKey = viewportKey(vp);
        attachedTabRef.current = tabId;
        scheduleScopedTimer(
          lifeRef.current.timers,
          scope,
          () => {
            if (metaRef.current.waitingFrame === tabId && attachedTabRef.current === tabId) {
              void detachCurrent();
              setBoot({ loading: false, error: "当前网页暂未返回画面，请重试连接" });
            }
          },
          12000,
        );
        void syncViewport();
        return tabId;
      } catch (err) {
        if (metaRef.current.pendingTabId === tabId) metaRef.current.pendingTabId = null;
        if (attachedTabRef.current === tabId) attachedTabRef.current = null;
        if (scope.isCurrent() && lifeRef.current.attachSeq === seq) {
          setBoot({ loading: false, error: errorLine(err) });
          if (toError(err).code === "browser_connection") void refreshTargets();
        }
        return null;
      }
    },
    [captureScope, detachCurrent, refreshTargets, syncViewport],
  );

  const bootBrowser = useCallback(async () => {
    const scope = captureScope();
    if (!scope) return;
    const seq = lifeRef.current.scopeSeq;
    lifeRef.current.booting = true;
    setBoot({ loading: true, error: null });
    try {
      const info = await ensureWebBrowser(scope.sessionId);
      if (!scope.isCurrent()) return;
      liveRef.current.port = info.port;
      syncWebTabs(scope.sessionId, info.port, info.targets, info.targets[0]?.id ?? null);
    } catch (err) {
      if (scope.isCurrent()) setBoot({ loading: false, error: errorLine(err) });
    } finally {
      if (lifeRef.current.scopeSeq === seq) {
        lifeRef.current.booting = false;
        if (lifeRef.current.mounted) setBoot((b) => (b.loading ? { ...b, loading: false } : b));
      }
    }
  }, [captureScope]);

  // 声明在主生命周期之前，保证 StrictMode 复挂先置 true，卸载时跳过无效 setState。
  useEffect(() => {
    lifeRef.current.mounted = true;
    return () => {
      lifeRef.current.mounted = false;
    };
  }, []);

  // 会话、Hub、连接态或选定页面变化时清理旧画面与连接，再按当前上下文同步或附着。
  useEffect(() => {
    if (!hubId || !connected) {
      resetScope();
      return;
    }
    if (liveRef.current.target) void connectTarget(liveRef.current.target);
    else void bootBrowser();
    return () => resetScope();
  }, [
    hubId,
    connected,
    session.id,
    target?.id,
    target?.ws_url,
    bootBrowser,
    connectTarget,
    resetScope,
  ]);

  useEffect(() => {
    if (connected && target?.url && !isBlankBrowserUrl(target.url)) setCurrentUrl(target.url);
  }, [connected, target]);

  const setReaderClosed = useCallback(
    () => setReader((r) => (r.open ? { ...r, open: false } : r)),
    [],
  );

  useEffect(() => {
    if (!reader.open) return;
    return registerBackHandler(() => {
      setReaderClosed();
      return true;
    });
  }, [reader.open, setReaderClosed]);

  // 订阅实时画面帧，切会话/切 Hub/断线时立即解绑旧监听并丢弃迟到事件。
  useEffect(() => {
    if (!hubId || !connected) return;
    return onWorkspaceEvent((env) => {
      const scope = captureScope();
      if (!scope || scope.hubId !== hubId) return;
      const event = env.event;
      if (event.type === "web_targets_changed" && event.owner_id === rootOwnerId) {
        const curTarget = liveRef.current.target;
        const canReattach =
          curTarget &&
          event.active_target_id === curTarget.id &&
          !attachedTabRef.current &&
          !metaRef.current.pendingTabId &&
          metaRef.current.targetId === event.active_target_id;
        if (!curTarget && !lifeRef.current.booting) void bootBrowser();
        else if (canReattach) void connectTarget(curTarget);
        return;
      }
      if (
        event.type !== "web_screencast_frame" &&
        event.type !== "web_download_requested" &&
        event.type !== "web_preview_failed"
      ) {
        return;
      }
      const matched = matchesWebTabEvent(
        env.session_id,
        event.tab_id,
        session.id,
        rootOwnerId,
        attachedTabRef.current,
        metaRef.current.pendingTabId,
      );
      if (!matched) return;
      metaRef.current.waitingFrame = null;
      if (event.type === "web_download_requested") {
        setBoot((b) => (b.error ? { ...b, error: null } : b));
        setDownloadNotice(event.download_id ? null : { url: event.url, fileName: event.file_name });
        return;
      }
      if (event.type === "web_preview_failed") {
        lifeRef.current.attachSeq += 1;
        attachedTabRef.current = null;
        metaRef.current.pendingTabId = null;
        setBoot({ loading: false, error: event.detail });
        return;
      }
      setFrame((prev) => ({
        src: dataUrlForFrame(event.image_base64),
        width: event.width > 0 ? event.width : prev.width,
        height: event.height > 0 ? event.height : prev.height,
      }));
      if (event.target_url && event.target_url !== "about:blank") {
        setCurrentUrl(event.target_url);
        if (event.target_url !== metaRef.current.lastSyncedUrl) {
          metaRef.current.lastSyncedUrl = event.target_url;
          scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 500);
        }
      }
    });
  }, [
    hubId,
    connected,
    session.id,
    rootOwnerId,
    bootBrowser,
    captureScope,
    connectTarget,
    refreshTargets,
  ]);

  useEffect(() => {
    if (!hubId || !connected || !target?.id) return;
    void syncViewport();
    return observeElementResize(stageRef.current, () => void syncViewport());
  }, [hubId, connected, viewportMode, target?.id, syncViewport]);

  const reloadCurrentPage = async () => {
    const scope = captureScope();
    if (!scope) return;
    if (!target) return bootBrowser();
    try {
      const id = attachedTabRef.current ?? (await connectTarget(target));
      if (!id || !scope.isCurrent() || attachedTabRef.current !== id) return;
      setDownloadNotice(null);
      await navigateCdp(id, { kind: "reload" });
      if (scope.isCurrent()) {
        scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 600);
      }
    } catch (err) {
      if (scope.isCurrent()) reportError(err);
    }
  };

  const openTextReader = async () => {
    const scope = captureScope();
    const id = attachedTabRef.current;
    if (!scope || !id) return;
    const seq = (lifeRef.current.readerSeq += 1);
    setReader((r) => ({ ...r, open: true, loading: true }));
    try {
      const text = await extractCdpText(id, false);
      if (scope.isCurrent() && lifeRef.current.readerSeq === seq && attachedTabRef.current === id) {
        setReader({ open: true, loading: false, text });
      }
    } catch (err) {
      if (scope.isCurrent() && lifeRef.current.readerSeq === seq) {
        setReader(CLOSED_READER);
        reportError(err);
      }
    } finally {
      if (lifeRef.current.mounted && lifeRef.current.readerSeq === seq) {
        setReader((r) => (r.loading ? { ...r, loading: false } : r));
      }
    }
  };

  if (connected && boot.loading && !target) {
    return <div className={styles.empty}>正在读取已打开页面…</div>;
  }
  if (connected && boot.error && !target) {
    return (
      <div className={styles.errorWrap}>
        <div className={styles.errorText}>{boot.error}</div>
        <Button size="sm" variant="primary" onClick={() => void bootBrowser()}>
          重试
        </Button>
      </div>
    );
  }

  const status = webStatusCopy(connected, Boolean(target), currentUrl || target?.url || "");
  const stageScopeKey = `${hubId ?? ""}:${session.id}:${target?.id ?? ""}:${connected ? "1" : "0"}`;
  const frameSize = { width: frame.width, height: frame.height };

  return (
    <div className={styles.root}>
      <div className={styles.navBar}>
        <div className={styles.pageMeta}>
          {connected && webTabs.length > 1 ? (
            <div ref={pageMenuAnchorRef} className={styles.pagePicker}>
              <Button
                size="xs"
                aria-expanded={pageMenuOpen}
                aria-haspopup="listbox"
                onClick={() => setPageMenuOpen((v) => !v)}
              >
                已打开页面（{webTabs.length}）
              </Button>
              {pageMenuOpen ? (
                <Popover placement="below-start">
                  <div className={styles.pageList} role="listbox" aria-label="选择已打开页面">
                    {webTabs.map((item) => {
                      const selected = item.id === activeTab?.id;
                      const urlText = formatWebDisplayUrl(item.cdpTarget?.url ?? "");
                      const cls = selected
                        ? `${styles.pageOption} ${styles.pageOptionActive}`
                        : styles.pageOption;
                      return (
                        <button
                          key={item.id}
                          type="button"
                          role="option"
                          aria-selected={selected}
                          className={cls}
                          onClick={() => {
                            setPageMenuOpen(false);
                            selectTab(session.id, item.id);
                          }}
                        >
                          <span className={styles.pageOptionTitle}>{item.title}</span>
                          {urlText ? <span className={styles.pageOptionUrl}>{urlText}</span> : null}
                        </button>
                      );
                    })}
                  </div>
                </Popover>
              ) : null}
            </div>
          ) : null}
          <span className={styles.pageUrl} title={status.fullUrl || undefined}>
            {status.locationLabel}
          </span>
        </div>
        <IconButton
          title="刷新"
          disabled={!connected || (!target && boot.loading)}
          onClick={() => void reloadCurrentPage()}
        >
          <Icon name="refresh" size={14} />
        </IconButton>
        <WebDownloadsButton sessionId={session.id} ownerId={rootOwnerId} />
        <IconButton
          title="提取页面正文（便于划选复制）"
          disabled={!connected || !target}
          active={reader.open}
          onClick={() => (reader.open ? setReaderClosed() : void openTextReader())}
        >
          <Icon name="file" size={14} />
        </IconButton>
        <IconButton
          title={viewportMode === "fit" ? "切到桌面宽屏" : "切回自适应视口"}
          disabled={!connected}
          active={viewportMode === "desktop"}
          onClick={() => setViewportMode((m) => (m === "fit" ? "desktop" : "fit"))}
        >
          <Icon name={viewportMode === "desktop" ? "monitor" : "phone"} size={14} />
        </IconButton>
        {hasHardwareKeyboard ? null : (
          <IconButton
            title="输入键盘"
            disabled={!connected || !target}
            active={showKeyboard}
            onClick={() => setShowKeyboard((v) => !v)}
          >
            <Icon name="keyboard" size={14} />
          </IconButton>
        )}
      </div>

      <div className={styles.stageShell}>
        <WebStage
          stageRef={stageRef}
          attachedTabRef={attachedTabRef}
          frameSrc={frame.src}
          frameSize={frameSize}
          scopeKey={stageScopeKey}
          emptyText={status.emptyText}
        />
        <WebPreviewNotice
          error={connected ? boot.error : null}
          download={connected ? downloadNotice : null}
          onRetry={() => void (target ? connectTarget(target) : bootBrowser())}
          onOpenDownload={openExternalUrl}
          onDismiss={() => {
            setDownloadNotice(null);
            if (connected && !frame.src && target) void connectTarget(target);
          }}
        />
        {connected && reader.open ? (
          <WebTextReader
            text={reader.text}
            loading={reader.loading}
            onRefresh={() => void openTextReader()}
            onClose={setReaderClosed}
          />
        ) : null}
      </div>

      {!hasHardwareKeyboard && connected && showKeyboard ? (
        <WebKeyboardBar
          value={textInput}
          onChange={setTextInput}
          attachedTabRef={attachedTabRef}
          disabled={!connected || !target}
        />
      ) : null}
    </div>
  );
}
