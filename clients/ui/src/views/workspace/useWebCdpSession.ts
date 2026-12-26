// 网页实况 CDP 会话生命周期 Hook：串行化 detach/attach、弹窗感知首帧看门狗、视口同步与事件订阅。

import { useCallback, useEffect, useRef, useState } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { capabilities } from "../../state/connection";
import { errorLine, reportError, toError } from "../../state/errors";
import { toast, useMesh } from "../../state/store";
import type { CdpTargetInfo, PanelTabItem, Session, WebCdpNavAction } from "../../state/types";
import { getWebSyncGen, syncWebTabs } from "../../state/ui";
import {
  attachCdp,
  getWebBrowserStatus,
  listCdpTargets,
  navigateCdp,
  resizeCdp,
} from "../../state/workspace";
import { onWorkspaceEvent } from "../../state/workspaceEvents";
import { openLocalUrlInWebTab } from "./openWebUrl";
import { useWebOverlays } from "./useWebOverlays";
import type { AiCursorPulse } from "./webFrameDecoder";
import {
  clearTimerList,
  computeWebViewport,
  emptyAttachMeta,
  enqueueDetachIds,
  isBlankBrowserUrl,
  matchesNavGoalUrl,
  matchesWebTabEvent,
  mimeForFrame,
  normalizeWebUrl,
  scheduleScopedTimer,
  viewportKey,
  type StageFrameSink,
  type WebAttachMeta,
  type WebScopeGuard,
} from "./webViewport";

const FIRST_FRAME_TIMEOUT_MS = 12000;
let nextCdpTabSeq = 0;

export function useWebCdpSession(opts: {
  session: Session;
  tab: PanelTabItem;
  active: boolean;
  onResetLocalUi: () => void;
}) {
  const { session, tab, active, onResetLocalUi } = opts;
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const connGen = useMesh((s) =>
    s.connection.state === "connected" ? (s.connection.connGen ?? 0) : 0,
  );
  const target = tab.cdpTarget ?? null;
  const port = tab.cdpPort ?? null;
  const rootOwnerId = session.parent_id ?? session.id;

  const [error, setError] = useState<string | null>(null);
  const [urlInput, setUrlInput] = useState("");

  const stageRef = useRef<HTMLDivElement | null>(null);
  const frameSinkRef = useRef<StageFrameSink | null>(null);
  const agentPointerSinkRef = useRef<((pulse: AiCursorPulse) => void) | null>(null);
  const frameSizeRef = useRef({ width: 1280, height: 800 });
  const urlEditingRef = useRef(false);
  const attachedTabRef = useRef<string | null>(null);
  const pendingTabIdRef = useRef<string | null>(null);
  const detachedIdsRef = useRef<Set<string>>(new Set());
  const pendingNavRef = useRef<{ targetId: string; url: string } | null>(null);
  const navTargetUrlRef = useRef<{ url: string; until: number } | null>(null);
  const navBusyRef = useRef(false);
  const navGenRef = useRef(0);
  const prevScopeIdentityRef = useRef(`${hubId ?? ""}\0${session.id}\0${target?.id ?? ""}`);
  const frameWatchdogRef = useRef<number | null>(null);
  const metaRef = useRef<WebAttachMeta>(emptyAttachMeta());
  const onResetLocalUiRef = useRef(onResetLocalUi);
  onResetLocalUiRef.current = onResetLocalUi;

  const overlays = useWebOverlays({
    sessionId: session.id,
    rootOwnerId,
    connected,
    hubId,
    attachedTabRef,
    pendingTabIdRef,
    targetId: target?.id ?? null,
    agentPointerSinkRef,
  });
  const hasDialog = Boolean(overlays.dialog);
  const hasDialogRef = useRef(hasDialog);
  hasDialogRef.current = hasDialog;
  const resetOverlays = overlays.resetOverlays;

  const lifeRef = useRef({
    scopeSeq: 0,
    attachSeq: 0,
    mounted: true,
    timers: [] as number[],
  });
  const liveRef = useRef({ hubId, connected, active, sessionId: session.id, port, target });
  liveRef.current = { hubId, connected, active, sessionId: session.id, port, target };

  const captureScope = useCallback((): WebScopeGuard | null => {
    const { hubId: curHub, connected: isConn, active: isActive, sessionId } = liveRef.current;
    if (!curHub || !isConn || !isActive) return null;
    const seq = lifeRef.current.scopeSeq;
    return {
      hubId: curHub,
      sessionId,
      isCurrent: () =>
        lifeRef.current.mounted &&
        lifeRef.current.scopeSeq === seq &&
        liveRef.current.connected &&
        liveRef.current.active &&
        liveRef.current.hubId === curHub &&
        liveRef.current.sessionId === sessionId,
    };
  }, []);

  const clearFrameWatchdog = useCallback(() => {
    if (frameWatchdogRef.current !== null) {
      window.clearTimeout(frameWatchdogRef.current);
      frameWatchdogRef.current = null;
    }
  }, []);

  const detachCurrent = useCallback(
    (waitScope?: { hubId: string; sessionId: string }): Promise<void> => {
      lifeRef.current.attachSeq += 1;
      clearFrameWatchdog();
      clearTimerList(lifeRef.current.timers);
      resetOverlays();
      const readyId = attachedTabRef.current;
      const inflightId = metaRef.current.pendingTabId;
      const ownerHubId = metaRef.current.hubId;
      const ownerSessionId = metaRef.current.sessionId;
      attachedTabRef.current = null;
      pendingTabIdRef.current = null;
      metaRef.current = emptyAttachMeta();
      frameSinkRef.current?.(null);
      const ids: string[] = [];
      for (const candidate of [readyId, inflightId]) {
        if (!candidate || detachedIdsRef.current.has(candidate)) continue;
        if (detachedIdsRef.current.size > 64) detachedIdsRef.current.clear();
        detachedIdsRef.current.add(candidate);
        ids.push(candidate);
      }
      const ownDetach = enqueueDetachIds(ownerHubId, ownerSessionId, ids);
      const targetWait = waitScope
        ? enqueueDetachIds(waitScope.hubId, waitScope.sessionId, [])
        : null;
      if (!targetWait || targetWait === ownDetach) return ownDetach;
      return Promise.all([ownDetach, targetWait]).then(() => undefined);
    },
    [clearFrameWatchdog, resetOverlays],
  );

  const armFrameWatchdog = useCallback(
    (scope: WebScopeGuard, tabId: string) => {
      clearFrameWatchdog();
      if (
        hasDialogRef.current ||
        metaRef.current.waitingFrame !== tabId ||
        attachedTabRef.current !== tabId
      ) {
        return;
      }
      frameWatchdogRef.current = window.setTimeout(() => {
        frameWatchdogRef.current = null;
        if (
          !scope.isCurrent() ||
          hasDialogRef.current ||
          metaRef.current.waitingFrame !== tabId ||
          attachedTabRef.current !== tabId
        ) {
          return;
        }
        void detachCurrent();
        setError("当前网页暂未返回画面，请重试连接");
      }, FIRST_FRAME_TIMEOUT_MS);
    },
    [clearFrameWatchdog, detachCurrent],
  );

  // 存在活跃 JS 弹窗时挂起 12s 首帧看门狗；弹窗关闭后若仍在等待首帧则重新计时。
  useEffect(() => {
    if (hasDialog) {
      clearFrameWatchdog();
      return;
    }
    const tabId = attachedTabRef.current;
    const scope = captureScope();
    if (scope && tabId && metaRef.current.waitingFrame === tabId) {
      armFrameWatchdog(scope, tabId);
    }
  }, [hasDialog, armFrameWatchdog, captureScope, clearFrameWatchdog]);

  const resetScope = useCallback(
    (preserveUrlEditing = false) => {
      lifeRef.current.scopeSeq += 1;
      pendingNavRef.current = null;
      navBusyRef.current = false;
      navGenRef.current += 1;
      if (!preserveUrlEditing) {
        urlEditingRef.current = false;
        navTargetUrlRef.current = null;
      }
      void detachCurrent();
      if (!lifeRef.current.mounted) return;
      setError(null);
      frameSizeRef.current = { width: 1280, height: 800 };
      if (!preserveUrlEditing) setUrlInput("");
      onResetLocalUiRef.current();
    },
    [detachCurrent],
  );

  const refreshTargets = useCallback(async () => {
    const scope = captureScope();
    if (!scope) return;
    const syncGen = getWebSyncGen(scope.sessionId);
    const info = await getWebBrowserStatus().catch(() => null);
    if (!info || !scope.isCurrent()) return;
    const nextPort = info.port > 0 ? info.port : 0;
    liveRef.current.port = nextPort > 0 ? nextPort : null;
    const targets =
      nextPort > 0 ? await listCdpTargets(nextPort, scope.sessionId).catch(() => null) : [];
    if (!targets || !scope.isCurrent()) return;
    syncWebTabs(scope.sessionId, nextPort, targets, null, syncGen);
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
      await detachCurrent(scope);
      if (
        !scope.isCurrent() ||
        lifeRef.current.attachSeq !== seq ||
        liveRef.current.target?.id !== nextTarget.id
      ) {
        return null;
      }
      nextCdpTabSeq += 1;
      const tabId = `cdp-${scope.sessionId}-${Date.now().toString(36)}-${nextCdpTabSeq}`;
      pendingTabIdRef.current = tabId;
      metaRef.current = {
        ...emptyAttachMeta(),
        pendingTabId: tabId,
        hubId: scope.hubId,
        sessionId: scope.sessionId,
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
          if (pendingTabIdRef.current === tabId) pendingTabIdRef.current = null;
          if (!detachedIdsRef.current.has(tabId)) {
            if (detachedIdsRef.current.size > 64) detachedIdsRef.current.clear();
            detachedIdsRef.current.add(tabId);
            void enqueueDetachIds(scope.hubId, scope.sessionId, [tabId]);
          }
          return null;
        }
        metaRef.current.pendingTabId = null;
        pendingTabIdRef.current = null;
        metaRef.current.lastViewportKey = viewportKey(vp);
        attachedTabRef.current = tabId;
        armFrameWatchdog(scope, tabId);
        void syncViewport();
      } catch (err) {
        if (metaRef.current.pendingTabId === tabId) metaRef.current.pendingTabId = null;
        if (pendingTabIdRef.current === tabId) pendingTabIdRef.current = null;
        if (pendingNavRef.current?.targetId === nextTarget.id) pendingNavRef.current = null;
        if (scope.isCurrent() && lifeRef.current.attachSeq === seq) {
          resetOverlays();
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
          if (scope.isCurrent() && attachedTabRef.current === tabId) {
            if (navTargetUrlRef.current?.url === queued.url) navTargetUrlRef.current = null;
            if (!urlEditingRef.current) {
              const prevUrl = metaRef.current.lastSyncedUrl;
              setUrlInput(prevUrl && !isBlankBrowserUrl(prevUrl) ? prevUrl : "");
            }
            reportError(err);
          }
        }
      }
      return tabId;
    },
    [armFrameWatchdog, captureScope, detachCurrent, refreshTargets, resetOverlays, syncViewport],
  );

  // 声明在主生命周期之前，保证 StrictMode 复挂先置 true，卸载时跳过无效 setState。
  useEffect(() => {
    lifeRef.current.mounted = true;
    return () => {
      lifeRef.current.mounted = false;
    };
  }, []);

  // 订阅实时画面帧，声明在 connectTarget 之前保证先建监听再建流。
  useEffect(() => {
    if (!hubId || !connected || !active) return;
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
        clearFrameWatchdog();
        metaRef.current.waitingFrame = null;
        clearTimerList(lifeRef.current.timers);
        frameSinkRef.current?.(null);
        lifeRef.current.attachSeq += 1;
        attachedTabRef.current = null;
        pendingTabIdRef.current = null;
        metaRef.current.pendingTabId = null;
        resetOverlays();
        setError(event.detail);
        return;
      }
      const nextWidth =
        Number.isFinite(event.width) && event.width > 0 ? event.width : frameSizeRef.current.width;
      const nextHeight =
        Number.isFinite(event.height) && event.height > 0
          ? event.height
          : frameSizeRef.current.height;
      frameSizeRef.current = { width: nextWidth, height: nextHeight };
      // 帧数据直推送入画布解码槽并附带 tabId，确保首帧在 attach 落定前也能及时回传 ACK。
      frameSinkRef.current?.({
        base64: event.image_base64,
        mime: mimeForFrame(event.image_base64),
        width: nextWidth,
        height: nextHeight,
        tabId: event.tab_id,
        ...(event.frame_id !== undefined ? { frameId: event.frame_id } : {}),
      });
      if (event.target_url && event.target_url !== "about:blank") {
        // 新 URL 导航在途期间拒绝旧帧将地址栏回滚覆盖；同源校验避免前缀钓鱼域提前解锁。
        const navGoal = navTargetUrlRef.current;
        const holdingNavUrl =
          navGoal !== null &&
          Date.now() < navGoal.until &&
          !matchesNavGoalUrl(event.target_url, navGoal.url);
        if (navGoal && !holdingNavUrl) navTargetUrlRef.current = null;
        if (!urlEditingRef.current && !holdingNavUrl) setUrlInput(event.target_url);
        if (event.target_url !== metaRef.current.lastSyncedUrl) {
          metaRef.current.lastSyncedUrl = event.target_url;
          scheduleScopedTimer(lifeRef.current.timers, scope, () => void refreshTargets(), 500);
        }
      }
    });
  }, [
    hubId,
    connected,
    active,
    session.id,
    rootOwnerId,
    captureScope,
    clearFrameWatchdog,
    connectTarget,
    refreshTargets,
    resetOverlays,
    overlays.handleOverlayEvent,
  ]);

  // 会话、Hub、连接态（含无感切链 connGen 递增）、可见态或选定页面变化时清理旧画面与连接。
  useEffect(() => {
    const scopeIdentity = `${hubId ?? ""}\0${session.id}\0${target?.id ?? ""}`;
    const sameIdentity = prevScopeIdentityRef.current === scopeIdentity;
    prevScopeIdentityRef.current = scopeIdentity;
    if (!hubId || !connected) {
      resetScope(sameIdentity && urlEditingRef.current);
      return;
    }
    if (!active) {
      pendingNavRef.current = null;
      void detachCurrent();
      return;
    }
    if (liveRef.current.target) void connectTarget(liveRef.current.target);
    return () => {
      if (!liveRef.current.active && lifeRef.current.mounted) {
        void detachCurrent();
      } else {
        const nextIdentity = `${liveRef.current.hubId ?? ""}\0${liveRef.current.sessionId}\0${liveRef.current.target?.id ?? ""}`;
        resetScope(nextIdentity === scopeIdentity && urlEditingRef.current);
      }
    };
  }, [
    hubId,
    connected,
    active,
    connGen,
    session.id,
    target?.id,
    target?.ws_url,
    connectTarget,
    detachCurrent,
    resetScope,
  ]);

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
    if (!hubId || !connected || !active || !target?.id) return;
    void syncViewport();
    return observeElementResize(stageRef.current, () => void syncViewport(), 220);
  }, [hubId, connected, active, target?.id, syncViewport]);

  const openingUrlRef = useRef(false);
  const goToUrl = useCallback(async () => {
    const scope = captureScope();
    if (!scope) return;
    const trimmed = urlInput.trim();
    if (!trimmed) return;
    const url = normalizeWebUrl(urlInput);
    if (!url) {
      toast("仅支持打开有效的 http:// 或 https:// 网址", "alert", "", "error");
      return;
    }
    const prevUrlInput = urlInput;
    const prevNavGoal = navTargetUrlRef.current;
    setUrlInput(url);
    navTargetUrlRef.current = { url, until: Date.now() + 5000 };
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
      if (navTargetUrlRef.current?.url === url) navTargetUrlRef.current = prevNavGoal;
      if (scope.isCurrent()) {
        if (!urlEditingRef.current) {
          const synced = metaRef.current.lastSyncedUrl;
          setUrlInput(synced && !isBlankBrowserUrl(synced) ? synced : prevUrlInput);
        }
        reportError(err);
      }
    }
  }, [captureScope, connectTarget, refreshTargets, urlInput]);

  const runNavAction = useCallback(
    async (action: Extract<WebCdpNavAction, { kind: "back" | "forward" | "reload" }>) => {
      if (navBusyRef.current) return;
      const scope = captureScope();
      if (!scope || !target) return;
      const gen = (navGenRef.current += 1);
      navBusyRef.current = true;
      try {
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
        if (navGenRef.current === gen) navBusyRef.current = false;
      }
    },
    [captureScope, connectTarget, refreshTargets, target],
  );

  const markFrameReceived = useCallback(() => {
    metaRef.current.waitingFrame = null;
    clearFrameWatchdog();
  }, [clearFrameWatchdog]);

  return {
    hubId,
    connected,
    target,
    error,
    urlInput,
    setUrlInput,
    urlEditingRef,
    stageRef,
    frameSinkRef,
    agentPointerSinkRef,
    attachedTabRef,
    overlays,
    connectTarget,
    goToUrl,
    runNavAction,
    markFrameReceived,
  };
}
