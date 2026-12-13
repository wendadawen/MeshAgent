// 工作区「网页」视图：地址栏导航、实时画布接管与会话/Hub/断线严格隔离。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { capabilities } from "../../state/connection";
import { errorLine, reportError, toError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo, PanelTabItem, Session } from "../../state/types";
import { syncWebTabs } from "../../state/ui";
import {
  attachCdp,
  detachCdp,
  ensureWebBrowser,
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  resizeCdp,
} from "../../state/workspace";
import { WebAddressForm } from "./WebAddressForm";
import { WebKeyboardBar } from "./WebKeyboardBar";
import { WebPreviewNotice } from "./WebPreviewNotice";
import { WebStage } from "./WebStage";
import {
  clearTimerList,
  computeWebViewport,
  createWebTab,
  dataUrlForFrame,
  emptyAttachMeta,
  isBlankBrowserUrl,
  matchesWebTabEvent,
  normalizeWebUrl,
  observeElementResize,
  scheduleScopedTimer,
  viewportKey,
  webStatusCopy,
  type WebAttachMeta,
  type WebScopeGuard,
} from "./webViewport";
import styles from "./WebTab.module.css";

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
  const [urlInput, setUrlInput] = useState("");
  const [showKeyboard, setShowKeyboard] = useState(false);
  const [textInput, setTextInput] = useState("");

  const stageRef = useRef<HTMLDivElement | null>(null);
  const urlEditingRef = useRef(false);
  const attachedTabRef = useRef<string | null>(null);
  const pendingNavRef = useRef<{ targetId: string; url: string } | null>(null);
  const metaRef = useRef<WebAttachMeta>(emptyAttachMeta());
  const lifeRef = useRef({
    scopeSeq: 0,
    attachSeq: 0,
    mounted: true,
    timers: [] as number[],
  });
  const liveRef = useRef({ hubId, connected, sessionId: session.id, port, target });
  liveRef.current = { hubId, connected, sessionId: session.id, port, target };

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
    }
    if (!isHubOnline(ownerHubId)) return;
    if (readyId) await detachCdp(readyId).catch(() => undefined);
    if (inflightId && inflightId !== readyId) await detachCdp(inflightId).catch(() => undefined);
  }, []);

  const resetScope = useCallback(() => {
    lifeRef.current.scopeSeq += 1;
    pendingNavRef.current = null;
    urlEditingRef.current = false;
    void detachCurrent();
    if (!lifeRef.current.mounted) return;
    setBoot(IDLE_BOOT);
    setFrame(EMPTY_FRAME);
    setUrlInput("");
    setTextInput("");
    setShowKeyboard(false);
  }, [detachCurrent]);

  const refreshTargets = useCallback(async () => {
    const scope = captureScope();
    const livePort = liveRef.current.port;
    if (!scope || !livePort) return;
    try {
      const next = await listCdpTargets(livePort, scope.sessionId);
      if (scope.isCurrent()) syncWebTabs(scope.sessionId, livePort, next);
    } catch {
      if (!scope.isCurrent() || !liveRef.current.target) return;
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
        const vp = computeWebViewport(stageRef.current, capabilities().hasHardwareKeyboard);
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
      setBoot((b) => (b.error ? { ...b, error: null } : b));
      if (!urlEditingRef.current) {
        setUrlInput(isBlankBrowserUrl(nextTarget.url) ? "" : nextTarget.url);
      }
      try {
        const vp = computeWebViewport(stageRef.current, capabilities().hasHardwareKeyboard);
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
        const queued = pendingNavRef.current;
        if (queued && queued.targetId === nextTarget.id) {
          pendingNavRef.current = null;
          await navigateCdp(tabId, { kind: "goto", url: queued.url });
          if (scope.isCurrent()) {
            scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 600);
          }
        }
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

  // 声明在主生命周期之前，保证 StrictMode 复挂先置 true，卸载时跳过无效 setState。
  useEffect(() => {
    lifeRef.current.mounted = true;
    return () => {
      lifeRef.current.mounted = false;
    };
  }, []);

  // 会话、Hub、连接态或选定页面变化时清理旧画面与连接，再按当前目标附着。
  useEffect(() => {
    if (!hubId || !connected) {
      resetScope();
      return;
    }
    if (liveRef.current.target) void connectTarget(liveRef.current.target);
    return () => resetScope();
  }, [hubId, connected, session.id, target?.id, target?.ws_url, connectTarget, resetScope]);

  useEffect(() => {
    if (!connected) {
      setUrlInput("");
      return;
    }
    if (!urlEditingRef.current && target?.url && !isBlankBrowserUrl(target.url)) {
      setUrlInput(target.url);
    }
  }, [connected, target]);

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
        if (canReattach) void connectTarget(curTarget);
        return;
      }
      if (event.type !== "web_screencast_frame" && event.type !== "web_preview_failed") {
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
        if (!urlEditingRef.current) setUrlInput(event.target_url);
        if (event.target_url !== metaRef.current.lastSyncedUrl) {
          metaRef.current.lastSyncedUrl = event.target_url;
          scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 500);
        }
      }
    });
  }, [hubId, connected, session.id, rootOwnerId, captureScope, connectTarget, refreshTargets]);

  useEffect(() => {
    if (!hubId || !connected || !target?.id) return;
    void syncViewport();
    return observeElementResize(stageRef.current, () => void syncViewport());
  }, [hubId, connected, target?.id, syncViewport]);

  const goToUrl = async () => {
    const scope = captureScope();
    if (!scope) return;
    const url = normalizeWebUrl(urlInput);
    if (!url) return;
    setUrlInput(url);
    try {
      const curTarget = liveRef.current.target;
      if (!curTarget) {
        setBoot({ loading: true, error: null });
        const info = await ensureWebBrowser(scope.sessionId);
        if (!scope.isCurrent()) return;
        liveRef.current.port = info.port;
        if (info.targets.length > 0) {
          const first = info.targets[0]!;
          pendingNavRef.current = { targetId: first.id, url };
          syncWebTabs(scope.sessionId, info.port, info.targets, first.id);
        } else {
          const created = await createWebTab(info.port, scope.sessionId, url);
          if (!scope.isCurrent()) return;
          syncWebTabs(scope.sessionId, info.port, [created], created.id);
        }
        setBoot(IDLE_BOOT);
        return;
      }
      const id = attachedTabRef.current;
      if (id) {
        await navigateCdp(id, { kind: "goto", url });
        if (scope.isCurrent()) {
          scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 600);
        }
        return;
      }
      pendingNavRef.current = { targetId: curTarget.id, url };
      if (!metaRef.current.pendingTabId) void connectTarget(curTarget);
    } catch (err) {
      if (scope.isCurrent()) {
        setBoot((b) => (b.loading ? { ...b, loading: false } : b));
        reportError(err);
      }
    }
  };

  const reloadCurrentPage = async () => {
    const scope = captureScope();
    if (!scope || !target) return;
    try {
      const id = attachedTabRef.current ?? (await connectTarget(target));
      if (!id || !scope.isCurrent() || attachedTabRef.current !== id) return;
      await navigateCdp(id, { kind: "reload" });
      if (scope.isCurrent()) {
        scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 600);
      }
    } catch (err) {
      if (scope.isCurrent()) reportError(err);
    }
  };

  const status = webStatusCopy(connected, Boolean(target));
  const stageScopeKey = `${hubId ?? ""}:${session.id}:${target?.id ?? ""}:${connected ? "1" : "0"}`;
  const frameSize = { width: frame.width, height: frame.height };

  return (
    <div className={styles.root}>
      <div className={styles.navBar}>
        <WebAddressForm
          value={urlInput}
          disabled={!connected}
          onChange={setUrlInput}
          onEditing={(editing) => {
            urlEditingRef.current = editing;
          }}
          onSubmit={() => void goToUrl()}
        />
        <IconButton
          title="刷新"
          disabled={!connected || !target || boot.loading}
          onClick={() => void reloadCurrentPage()}
        >
          <Icon name="refresh" size={14} />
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
          onRetry={() => {
            if (target) void connectTarget(target);
          }}
        />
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
