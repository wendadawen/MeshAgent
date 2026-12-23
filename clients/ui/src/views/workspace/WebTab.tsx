// 工作区「网页」视图：地址栏导航、实时画布接管与会话/Hub/断线严格隔离。

import { useCallback, useEffect, useRef, useState } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { Button } from "../../components/controls";
import { capabilities, isOnThisMachine } from "../../state/connection";
import { errorLine, reportError, toError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo, PanelTabItem, Session, WebCdpNavAction } from "../../state/types";
import { bumpWebSyncGen, getWebSyncGen, syncWebTabs } from "../../state/ui";
import {
  attachCdp,
  closeWebBrowser,
  detachCdp,
  focusBrowserTab,
  getWebBrowserStatus,
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  resizeCdp,
} from "../../state/workspace";
import { WebNavBar } from "./WebAddressForm";
import { WebKeyboardBar } from "./WebKeyboardBar";
import { WebNativeCard } from "./WebNativeCard";
import { WebOverlayDialogs } from "./WebOverlayDialogs";
import { openLocalUrlInWebTab } from "./openWebUrl";
import type { AiCursorPulse } from "./webFrameDecoder";
import { WebStage } from "./WebStage";
import { useWebOverlays } from "./useWebOverlays";
import {
  clearTimerList,
  computeWebViewport,
  dataUrlForFrame,
  emptyAttachMeta,
  isBlankBrowserUrl,
  matchesWebTabEvent,
  normalizeWebUrl,
  scheduleScopedTimer,
  viewportKey,
  type StageFrameSink,
  type WebAttachMeta,
  type WebScopeGuard,
} from "./webViewport";
import styles from "./WebTab.module.css";
import chrome from "./workspaceChrome.module.css";

function isHubOnline(hubId: string | null): boolean {
  if (!hubId) return false;
  const s = useMesh.getState();
  return s.hubId === hubId && s.connection.state === "connected";
}

/** 统一关闭会话浏览器：先递增同步代际并立即清空顶栏网页标签，防止慢列表回包复活。 */
export async function closeSessionWebBrowser(sessionId: string): Promise<void> {
  bumpWebSyncGen(sessionId);
  syncWebTabs(sessionId, 0, []);
  try {
    await closeWebBrowser(sessionId);
  } catch (err) {
    reportError(err);
  }
}

export function WebTab(props: {
  session: Session;
  tab: PanelTabItem;
  onCloseBrowser?: () => void;
}) {
  const { session, tab } = props;
  const hubId = useMesh((s) => s.hubId);
  const activeHub = useMesh((s) => s.hubs.find((h) => h.hubId === s.hubId));
  const connected = useMesh((s) => s.connection.state === "connected");
  const connGen = useMesh((s) =>
    s.connection.state === "connected" ? (s.connection.connGen ?? 0) : 0,
  );
  const target = tab.cdpTarget ?? null;
  const port = tab.cdpPort ?? null;
  const rootOwnerId = session.parent_id ?? session.id;
  const hasHardwareKeyboard = capabilities().hasHardwareKeyboard;
  const canUseNativeWindow = Boolean(
    hasHardwareKeyboard && isOnThisMachine(activeHub) && tab.cdpHeaded && port && target,
  );

  const [error, setError] = useState<string | null>(null);
  const [urlInput, setUrlInput] = useState("");
  const [showKeyboard, setShowKeyboard] = useState(false);
  const [textInput, setTextInput] = useState("");
  const [embedPreview, setEmbedPreview] = useState(true);
  const nativeMode = canUseNativeWindow && !embedPreview;

  const stageRef = useRef<HTMLDivElement | null>(null);
  const frameSinkRef = useRef<StageFrameSink | null>(null);
  const agentPointerSinkRef = useRef<((pulse: AiCursorPulse) => void) | null>(null);
  const frameSizeRef = useRef({ width: 1280, height: 800 });
  const urlEditingRef = useRef(false);
  const attachedTabRef = useRef<string | null>(null);
  const pendingNavRef = useRef<{ targetId: string; url: string } | null>(null);
  const metaRef = useRef<WebAttachMeta>(emptyAttachMeta());
  const overlays = useWebOverlays({
    sessionId: session.id,
    rootOwnerId,
    connected,
    hubId,
    attachedTabRef,
    targetId: target?.id ?? null,
    agentPointerSinkRef,
  });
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
    frameSinkRef.current?.(null);
    if (!isHubOnline(ownerHubId)) return;
    if (readyId) await detachCdp(readyId).catch(() => undefined);
    if (inflightId && inflightId !== readyId) await detachCdp(inflightId).catch(() => undefined);
  }, []);

  const resetOverlays = overlays.resetOverlays;
  const resetScope = useCallback(() => {
    lifeRef.current.scopeSeq += 1;
    pendingNavRef.current = null;
    urlEditingRef.current = false;
    resetOverlays();
    void detachCurrent();
    if (!lifeRef.current.mounted) return;
    setError(null);
    frameSizeRef.current = { width: 1280, height: 800 };
    setUrlInput("");
    setTextInput("");
    setShowKeyboard(false);
  }, [detachCurrent, resetOverlays]);

  const refreshTargets = useCallback(async () => {
    const scope = captureScope();
    if (!scope) return;
    const syncGen = getWebSyncGen(scope.sessionId);
    const info = await getWebBrowserStatus().catch(() => null);
    if (!info || !scope.isCurrent()) return;
    const port = info.port > 0 ? info.port : 0;
    liveRef.current.port = port > 0 ? port : null;
    const targets = port > 0 ? await listCdpTargets(port, scope.sessionId).catch(() => null) : [];
    if (!targets || !scope.isCurrent()) return;
    syncWebTabs(
      scope.sessionId,
      port,
      targets,
      null,
      syncGen,
      port > 0 ? Boolean(info.headed) : undefined,
    );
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
      setError((prev) => (prev ? null : prev));
      if (!urlEditingRef.current) {
        setUrlInput(isBlankBrowserUrl(nextTarget.url) ? "" : nextTarget.url);
      }
      try {
        const vp = computeWebViewport(stageRef.current, capabilities().hasHardwareKeyboard);
        frameSizeRef.current = { width: vp.width, height: vp.height };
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
              setError("当前网页暂未返回画面，请重试连接");
            }
          },
          12000,
        );
        void syncViewport();
      } catch (err) {
        if (metaRef.current.pendingTabId === tabId) metaRef.current.pendingTabId = null;
        if (scope.isCurrent() && lifeRef.current.attachSeq === seq) {
          setError(errorLine(err));
          if (toError(err).code === "browser_connection") void refreshTargets();
        }
        return null;
      }
      // 已附着的句柄由正常生命周期回收。排队导航失败不等于连接失败。
      const queued = pendingNavRef.current;
      if (queued && queued.targetId === nextTarget.id) {
        pendingNavRef.current = null;
        try {
          await navigateCdp(tabId, { kind: "goto", url: queued.url });
          if (scope.isCurrent() && attachedTabRef.current === tabId) {
            scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 600);
          }
        } catch (err) {
          if (scope.isCurrent() && attachedTabRef.current === tabId) reportError(err);
        }
      }
      return tabId;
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

  // 订阅实时画面帧，声明在 connectTarget 之前并依赖 nativeMode，保证切入面板内预览时先建监听再建流。
  useEffect(() => {
    if (!hubId || !connected || nativeMode) return;
    return onWorkspaceEvent((env) => {
      const scope = captureScope();
      if (!scope || scope.hubId !== hubId) return;
      const event = env.event;
      if (overlays.handleOverlayEvent(env)) return;
      if (
        event.type === "web_targets_changed" &&
        (!event.owner_id || event.owner_id === rootOwnerId)
      ) {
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
      if (event.type === "web_preview_failed") {
        metaRef.current.waitingFrame = null;
        clearTimerList(lifeRef.current.timers);
        frameSinkRef.current?.(null);
        lifeRef.current.attachSeq += 1;
        attachedTabRef.current = null;
        metaRef.current.pendingTabId = null;
        resetOverlays();
        setError(event.detail);
        return;
      }
      const nextWidth = event.width > 0 ? event.width : frameSizeRef.current.width;
      const nextHeight = event.height > 0 ? event.height : frameSizeRef.current.height;
      frameSizeRef.current = { width: nextWidth, height: nextHeight };
      // 帧数据直推送入画布解码槽，避免 30fps 视频流触发 React 整树重渲染。
      frameSinkRef.current?.({
        src: dataUrlForFrame(event.image_base64),
        width: nextWidth,
        height: nextHeight,
        ...(event.frame_id !== undefined ? { frameId: event.frame_id } : {}),
      });
      if (event.target_url && event.target_url !== "about:blank") {
        if (!urlEditingRef.current) setUrlInput(event.target_url);
        if (event.target_url !== metaRef.current.lastSyncedUrl) {
          metaRef.current.lastSyncedUrl = event.target_url;
          scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 500);
        }
      }
    });
  }, [
    hubId,
    connected,
    nativeMode,
    session.id,
    rootOwnerId,
    captureScope,
    connectTarget,
    refreshTargets,
    resetOverlays,
    overlays.handleOverlayEvent,
  ]);

  // 会话、Hub、连接态（含无感切链 connGen 递增）或选定页面变化时清理旧画面与连接；桌面同机真窗口模式下跳过内嵌推流，避免挤压真实 Chrome 视口。
  useEffect(() => {
    if (!hubId || !connected || nativeMode) {
      resetScope();
      return;
    }
    if (liveRef.current.target) void connectTarget(liveRef.current.target);
    return () => resetScope();
  }, [
    hubId,
    connected,
    connGen,
    nativeMode,
    session.id,
    target?.id,
    target?.ws_url,
    connectTarget,
    resetScope,
  ]);

  const openNativeWindow = useCallback(
    async (action?: WebCdpNavAction) => {
      const scope = captureScope();
      const curTarget = liveRef.current.target;
      const curPort = liveRef.current.port;
      if (!scope || !curTarget || !curPort) return;
      try {
        await focusBrowserTab(curPort, curTarget.id, scope.sessionId, action);
        if (action && scope.isCurrent()) {
          scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 500);
        }
      } catch (err) {
        if (!scope.isCurrent()) return;
        if (toError(err).code === "browser_connection") void refreshTargets();
        else reportError(err);
      }
    },
    [captureScope, refreshTargets],
  );

  // 用户在真实 Chrome 窗口跳转完切回 MeshAgent 时，自动同步当前网址与标签标题。
  useEffect(() => {
    if (!hubId || !connected || !nativeMode) return;
    const onFocus = () => void refreshTargets();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [hubId, connected, nativeMode, refreshTargets]);

  useEffect(() => {
    if (!connected) {
      setUrlInput("");
      return;
    }
    if (!urlEditingRef.current) {
      setUrlInput(target?.url && !isBlankBrowserUrl(target.url) ? target.url : "");
    }
  }, [connected, target]);

  useEffect(() => {
    if (!hubId || !connected || nativeMode || !target?.id) return;
    void syncViewport();
    return observeElementResize(stageRef.current, () => void syncViewport(), 220);
  }, [hubId, connected, nativeMode, target?.id, syncViewport]);

  const openingUrlRef = useRef(false);
  const goToUrl = async () => {
    const scope = captureScope();
    if (!scope) return;
    const url = normalizeWebUrl(urlInput);
    if (!url) return;
    setUrlInput(url);
    const curTarget = liveRef.current.target;
    if (!curTarget) {
      if (openingUrlRef.current) return;
      openingUrlRef.current = true;
      try {
        await openLocalUrlInWebTab(scope.sessionId, url);
      } finally {
        openingUrlRef.current = false;
      }
      return;
    }
    if (nativeMode) {
      await openNativeWindow({ kind: "goto", url });
      return;
    }
    try {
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
      if (scope.isCurrent()) reportError(err);
    }
  };

  const navBusyRef = useRef(false);
  const runNavAction = async (
    action: Extract<WebCdpNavAction, { kind: "back" | "forward" | "reload" }>,
  ) => {
    if (navBusyRef.current) return;
    const scope = captureScope();
    if (!scope || !target) return;
    navBusyRef.current = true;
    try {
      if (nativeMode) return void (await openNativeWindow(action));
      const id =
        attachedTabRef.current ??
        (metaRef.current.pendingTabId ? null : await connectTarget(target));
      if (!id || !scope.isCurrent() || attachedTabRef.current !== id) return;
      await navigateCdp(id, action);
      if (scope.isCurrent())
        scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 600);
    } catch (err) {
      if (scope.isCurrent()) reportError(err);
    } finally {
      navBusyRef.current = false;
    }
  };

  const markFrameReceived = useCallback(() => {
    metaRef.current.waitingFrame = null;
  }, []);

  const emptyText = !connected
    ? "连接已断开，重连后恢复页面"
    : target
      ? "等待画面…"
      : "输入网址后按回车打开页面";
  const stageScopeKey = `${hubId ?? ""}:${session.id}:${target?.id ?? ""}:${connected ? "1" : "0"}`;

  return (
    <div className={chrome.root}>
      <WebNavBar
        connected={connected}
        hasTarget={Boolean(target)}
        urlInput={urlInput}
        canUseNativeWindow={canUseNativeWindow}
        embedPreview={embedPreview}
        hasHardwareKeyboard={hasHardwareKeyboard}
        showKeyboard={showKeyboard}
        onUrlChange={setUrlInput}
        onUrlEditing={(editing) => {
          urlEditingRef.current = editing;
        }}
        onSubmitUrl={() => void goToUrl()}
        onNavAction={(action) => void runNavAction(action)}
        onOpenNativeMode={() => setEmbedPreview(false)}
        onToggleKeyboard={() => setShowKeyboard((v) => !v)}
      />

      <div className={styles.stageShell}>
        {nativeMode && target ? (
          <WebNativeCard
            title={tab.title}
            url={target.url}
            onFocusWindow={() => void openNativeWindow()}
            onEmbedPreview={() => setEmbedPreview(true)}
            onCloseBrowser={props.onCloseBrowser ?? (() => void closeSessionWebBrowser(session.id))}
          />
        ) : (
          <>
            <WebStage
              stageRef={stageRef}
              attachedTabRef={attachedTabRef}
              agentPointerSinkRef={agentPointerSinkRef}
              onFrameDecoded={markFrameReceived}
              frameSinkRef={frameSinkRef}
              scopeKey={stageScopeKey}
              emptyText={emptyText}
            />
            <WebOverlayDialogs
              dialog={overlays.dialog}
              selectMenu={overlays.selectMenu}
              fileChooser={overlays.fileChooser}
              onRespondDialog={overlays.respondDialog}
              onSubmitSelect={overlays.submitSelect}
              onCloseSelect={overlays.closeSelect}
              onSubmitFiles={overlays.submitFiles}
              onCancelFiles={overlays.cancelFiles}
            />
            {connected && error ? (
              <div className={`${styles.errorWrap} ${styles.stageError}`} role="alert">
                <div className={styles.errorText}>{error}</div>
                <Button
                  size="sm"
                  variant="primary"
                  onClick={() => {
                    if (target) void connectTarget(target);
                  }}
                >
                  重试连接
                </Button>
              </div>
            ) : null}
          </>
        )}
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
