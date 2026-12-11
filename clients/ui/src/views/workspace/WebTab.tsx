// 工作区「网页」视图：宿主机真实 Chrome 实况（单层顶栏 1 对 1 绑定真实页面，内嵌极简地址栏）。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { registerBackHandler } from "../../state/back";
import { capabilities, openExternalUrl } from "../../state/connection";
import { directDownloadUrl } from "../../state/linkRouter";
import { errorLine, reportError, toError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo, PanelTabItem, Session } from "../../state/types";
import { clearWebOpenRequest, syncWebTabs } from "../../state/ui";
import {
  attachCdp,
  createCdpTab,
  detachCdp,
  ensureWebBrowser,
  extractCdpText,
  listCdpTargets,
  navigateCdp,
  onWorkspaceEvent,
  resizeCdp,
} from "../../state/workspace";
import { WebStage } from "./WebStage";
import { WebAddressForm } from "./WebAddressForm";
import { WebDownloadsButton } from "./WebDownloadsButton";
import { WebKeyboardBar } from "./WebKeyboardBar";
import { WebPreviewNotice, type WebDownloadNotice } from "./WebPreviewNotice";
import { WebTextReader } from "./WebTextReader";
import {
  computeWebViewport,
  dataUrlForFrame,
  isBlankBrowserUrl,
  viewportKey,
  type WebViewportMode,
} from "./webViewport";
import styles from "./WebTab.module.css";

export function WebTab(props: { session: Session; tab?: PanelTabItem }) {
  const { session } = props;
  const storeTab = useMesh((s) => {
    const p = s.panels[session.id];
    if (!p) return undefined;
    return (
      p.tabs.find((t) => t.id === p.tab && t.type === "web") ?? p.tabs.find((t) => t.type === "web")
    );
  });
  const activeTab = props.tab ?? storeTab;
  const target = activeTab?.cdpTarget ?? null;
  const port = activeTab?.cdpPort ?? null;
  const hasHardwareKeyboard = capabilities().hasHardwareKeyboard;

  const [booting, setBooting] = useState(false);
  const [bootError, setBootError] = useState<string | null>(null);
  const [frameSrc, setFrameSrc] = useState<string | null>(null);
  const [downloadNotice, setDownloadNotice] = useState<WebDownloadNotice | null>(null);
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
  const pendingTabRef = useRef<string | null>(null);
  const waitingFrameRef = useRef<string | null>(null);
  const attachedTargetIdRef = useRef<string | null>(null);
  const attachSeqRef = useRef(0);
  const bootingRef = useRef(false);
  const mountedRef = useRef(true);
  const portRef = useRef<number | null>(port);
  const targetRef = useRef<CdpTargetInfo | null>(target);
  const pendingUrlRef = useRef<string | null>(null);
  const pendingNavRef = useRef<{ targetId: string; url: string } | null>(null);
  const viewportModeRef = useRef<WebViewportMode>("fit");
  const lastViewportKeyRef = useRef("");
  const resizingTabRef = useRef<string | null>(null);
  const urlEditingRef = useRef(false);
  const lastSyncedUrlRef = useRef("");
  const readerSeqRef = useRef(0);
  const timersRef = useRef<number[]>([]);
  const webOpenRequest = useMesh((s) => s.webOpenRequest);

  portRef.current = port;
  targetRef.current = target;
  viewportModeRef.current = viewportMode;

  const scheduleTimer = useCallback((fn: () => void, ms: number) => {
    const id = window.setTimeout(() => {
      timersRef.current = timersRef.current.filter((t) => t !== id);
      if (mountedRef.current) fn();
    }, ms);
    timersRef.current.push(id);
  }, []);

  const refreshTargets = useCallback(async () => {
    const livePort = portRef.current;
    if (!livePort) return;
    try {
      const next = await listCdpTargets(livePort, session.id);
      if (mountedRef.current) syncWebTabs(session.id, livePort, next);
    } catch {
      // 浏览器恢复后端口可能已变化，重新发现会话所属网页。
      const info = await ensureWebBrowser(session.id).catch(() => null);
      if (info && mountedRef.current) {
        portRef.current = info.port;
        syncWebTabs(session.id, info.port, info.targets);
      }
    }
  }, [session.id]);

  const detachCurrent = useCallback(async () => {
    attachSeqRef.current += 1;
    const readyId = attachedTabRef.current;
    const inflightId = pendingTabRef.current;
    attachedTabRef.current = null;
    pendingTabRef.current = null;
    attachedTargetIdRef.current = null;
    waitingFrameRef.current = null;
    if (mountedRef.current) {
      setFrameSrc(null);
      setDownloadNotice(null);
    }
    if (readyId) await detachCdp(readyId).catch(() => undefined);
    if (inflightId && inflightId !== readyId) {
      await detachCdp(inflightId).catch(() => undefined);
    }
  }, []);

  const measureViewport = useCallback(
    () =>
      computeWebViewport(
        stageRef.current,
        viewportModeRef.current,
        capabilities().hasHardwareKeyboard,
      ),
    [],
  );

  const syncViewport = useCallback(async () => {
    const id = attachedTabRef.current;
    if (!id || resizingTabRef.current === id) return;
    resizingTabRef.current = id;
    try {
      // 串行同步，等待上一条命令确认后再次测量，确保连接或调整期间的最新尺寸不会丢失。
      while (attachedTabRef.current === id) {
        const vp = measureViewport();
        const key = viewportKey(vp);
        if (key === lastViewportKeyRef.current) return;
        await resizeCdp(id, vp.width, vp.height, vp.dpr, vp.mobile);
        if (attachedTabRef.current === id) lastViewportKeyRef.current = key;
      }
    } catch {
      // 保留上次确认的视口，下次尺寸同步时可以重试。
    } finally {
      if (resizingTabRef.current === id) resizingTabRef.current = null;
    }
  }, [measureViewport]);

  const connectTarget = useCallback(
    async (nextTarget: CdpTargetInfo): Promise<string | null> => {
      const seq = attachSeqRef.current + 1;
      await detachCurrent();
      if (
        !mountedRef.current ||
        attachSeqRef.current !== seq ||
        targetRef.current?.id !== nextTarget.id
      )
        return null;
      const tabId = `cdp-${session.id}-${Date.now().toString(36)}-${seq}`;
      pendingTabRef.current = tabId;
      waitingFrameRef.current = tabId;
      attachedTargetIdRef.current = nextTarget.id;
      lastSyncedUrlRef.current = nextTarget.url;
      setReaderOpen(false);
      setBootError(null);
      setUrlInput(isBlankBrowserUrl(nextTarget.url) ? "" : nextTarget.url);
      try {
        const vp = measureViewport();
        setFrameSize({ width: vp.width, height: vp.height });
        await attachCdp(
          session.id,
          tabId,
          nextTarget.ws_url,
          vp.width,
          vp.height,
          vp.dpr,
          vp.mobile,
        );
        if (!mountedRef.current || attachSeqRef.current !== seq) {
          if (pendingTabRef.current === tabId) pendingTabRef.current = null;
          void detachCdp(tabId).catch(() => undefined);
          return null;
        }
        pendingTabRef.current = null;
        lastViewportKeyRef.current = viewportKey(vp);
        attachedTabRef.current = tabId;
        scheduleTimer(() => {
          if (waitingFrameRef.current === tabId && attachedTabRef.current === tabId) {
            void detachCurrent();
            setBootError("当前网页暂未返回画面，请重试连接");
          }
        }, 12000);
        // ResizeObserver 可能在连接尚未完成时已经通知过最终尺寸，连接成功必须补一次同步。
        void syncViewport();
        const queuedNav = pendingNavRef.current;
        if (queuedNav && queuedNav.targetId === nextTarget.id) {
          pendingNavRef.current = null;
          setUrlInput(queuedNav.url);
          await navigateCdp(tabId, { kind: "goto", url: queuedNav.url });
          scheduleTimer(() => void refreshTargets(), 900);
        }
        return tabId;
      } catch (err) {
        if (pendingTabRef.current === tabId) pendingTabRef.current = null;
        if (attachedTabRef.current === tabId) attachedTabRef.current = null;
        if (mountedRef.current && attachSeqRef.current === seq) {
          // 保留当前目标标记，避免清单刷新时对同一失败页面无限重连。
          setBootError(errorLine(err));
          if (toError(err).code === "browser_connection") void refreshTargets();
        }
        return null;
      }
    },
    [detachCurrent, measureViewport, refreshTargets, scheduleTimer, session.id, syncViewport],
  );

  const queueNavigation = useCallback(
    async (targetId: string, url: string) => {
      const id = attachedTargetIdRef.current === targetId ? attachedTabRef.current : null;
      if (id) {
        setDownloadNotice(null);
        setBootError(null);
        setUrlInput(url);
        await navigateCdp(id, { kind: "goto", url });
        scheduleTimer(() => void refreshTargets(), 900);
      } else {
        pendingNavRef.current = { targetId, url };
      }
    },
    [refreshTargets, scheduleTimer],
  );

  const openUrlInBrowser = useCallback(
    async (livePort: number, url: string) => {
      try {
        const curTarget = targetRef.current;
        const download = directDownloadUrl(url, lastSyncedUrlRef.current);
        if (download) {
          openExternalUrl(download);
          return;
        }
        if (curTarget && isBlankBrowserUrl(curTarget.url)) {
          await queueNavigation(curTarget.id, url);
          if (!attachedTabRef.current && !pendingTabRef.current) await connectTarget(curTarget);
          return;
        }
        let targetPort = livePort;
        let created: CdpTargetInfo;
        try {
          created = await createCdpTab(targetPort, null, session.id);
        } catch {
          // 端口可能因浏览器重启失效，自动回退重新发现并重试。
          const info = await ensureWebBrowser(session.id);
          if (!mountedRef.current) return;
          targetPort = info.port;
          portRef.current = targetPort;
          created = await createCdpTab(targetPort, null, session.id);
        }
        if (!mountedRef.current) return;
        const latest = await listCdpTargets(targetPort, session.id).catch(() => [created]);
        if (!mountedRef.current) return;
        const merged = latest.some((t) => t.id === created.id) ? latest : [...latest, created];
        await queueNavigation(created.id, url);
        syncWebTabs(session.id, targetPort, merged, created.id);
      } catch (err) {
        if (mountedRef.current) reportError(err);
      }
    },
    [connectTarget, queueNavigation, session.id],
  );

  const bootBrowser = useCallback(async () => {
    const req = useMesh.getState().webOpenRequest;
    if (req && req.sessionId === session.id) {
      pendingUrlRef.current = req.url;
      clearWebOpenRequest(req.tick);
    }
    bootingRef.current = true;
    setBooting(true);
    setBootError(null);
    try {
      const info = await ensureWebBrowser(session.id);
      if (!mountedRef.current) return;
      portRef.current = info.port;
      const pendingUrl = pendingUrlRef.current;
      if (pendingUrl) {
        pendingUrlRef.current = null;
        const blank = info.targets.find((t) => isBlankBrowserUrl(t.url));
        if (blank) {
          // 交由 target 监听 effect 单一入口执行 attach + goto，彻底消除重复 attach 竞态。
          pendingNavRef.current = { targetId: blank.id, url: pendingUrl };
          syncWebTabs(session.id, info.port, info.targets, blank.id);
          return;
        }
        const created = await createCdpTab(info.port, null, session.id);
        if (!mountedRef.current) return;
        const merged = info.targets.some((t) => t.id === created.id)
          ? info.targets
          : [...info.targets, created];
        await queueNavigation(created.id, pendingUrl);
        syncWebTabs(session.id, info.port, merged, created.id);
        return;
      }
      syncWebTabs(session.id, info.port, info.targets, info.targets[0]?.id ?? null);
    } catch (err) {
      if (mountedRef.current) setBootError(errorLine(err));
    } finally {
      bootingRef.current = false;
      if (mountedRef.current) setBooting(false);
    }
  }, [queueNavigation, session.id]);

  // 挂载/卸载生命周期：首次进入未绑定占位标签时拉起并同步 Chrome 标签。
  useEffect(() => {
    mountedRef.current = true;
    if (!targetRef.current) {
      void bootBrowser();
    }
    return () => {
      mountedRef.current = false;
      for (const id of timersRef.current) window.clearTimeout(id);
      timersRef.current = [];
      void detachCurrent();
    };
  }, [bootBrowser, detachCurrent]);

  // 顶栏切换不同网页标签时平滑切换 CDP 推流目标，无需卸载重建。
  useEffect(() => {
    if (!target) return;
    if (attachedTargetIdRef.current === target.id) {
      if (!urlEditingRef.current && target.url && !isBlankBrowserUrl(target.url)) {
        setUrlInput(target.url);
      }
      return;
    }
    void connectTarget(target);
  }, [connectTarget, target]);

  // 消费来自聊天区点击链接的 webOpenRequest。
  useEffect(() => {
    if (!webOpenRequest || webOpenRequest.sessionId !== session.id) return;
    clearWebOpenRequest(webOpenRequest.tick);
    const livePort = portRef.current;
    if (livePort) {
      void openUrlInBrowser(livePort, webOpenRequest.url);
    } else {
      pendingUrlRef.current = webOpenRequest.url;
      if (!bootingRef.current) void bootBrowser();
    }
  }, [webOpenRequest, session.id, openUrlInBrowser, bootBrowser]);

  useEffect(() => {
    if (!readerOpen) return;
    return registerBackHandler(() => {
      setReaderOpen(false);
      return true;
    });
  }, [readerOpen]);

  // 订阅实时画面帧，并在页面内跳转链接后自动刷新顶栏真实标题。
  useEffect(() => {
    return onWorkspaceEvent((env) => {
      const event = env.event;
      if (
        event.type === "web_targets_changed" &&
        event.owner_id === (session.parent_id ?? session.id) &&
        event.active_target_id === targetRef.current?.id &&
        !attachedTabRef.current &&
        !pendingTabRef.current &&
        attachedTargetIdRef.current === event.active_target_id &&
        targetRef.current
      ) {
        // Hub 已原地修复空白标签，跟进一次重新附着。
        void connectTarget(targetRef.current);
        return;
      }
      if (
        event.type !== "web_screencast_frame" &&
        event.type !== "web_download_requested" &&
        event.type !== "web_preview_failed"
      )
        return;
      if (event.tab_id !== attachedTabRef.current && event.tab_id !== pendingTabRef.current) return;
      waitingFrameRef.current = null;
      if (event.type === "web_download_requested") {
        setBootError(null);
        setDownloadNotice(event.download_id ? null : { url: event.url, fileName: event.file_name });
        return;
      }
      if (event.type === "web_preview_failed") {
        attachSeqRef.current += 1;
        attachedTabRef.current = null;
        pendingTabRef.current = null;
        setBootError(event.detail);
        return;
      }
      setFrameSrc(dataUrlForFrame(event.image_base64));
      if (event.width > 0 && event.height > 0) {
        setFrameSize({ width: event.width, height: event.height });
      }
      const nextUrl = event.target_url;
      if (nextUrl && nextUrl !== "about:blank") {
        if (!urlEditingRef.current) setUrlInput(nextUrl);
        if (nextUrl !== lastSyncedUrlRef.current) {
          lastSyncedUrlRef.current = nextUrl;
          scheduleTimer(() => void refreshTargets(), 500);
        }
      }
    });
  }, [connectTarget, refreshTargets, scheduleTimer, session.id, session.parent_id]);

  // 视口自适应同步。
  useEffect(() => {
    void syncViewport();
    const el = stageRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    let timer = 0;
    const ro = new ResizeObserver(() => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => void syncViewport(), 220);
    });
    ro.observe(el);
    return () => {
      window.clearTimeout(timer);
      ro.disconnect();
    };
  }, [viewportMode, target?.id, syncViewport]);

  const goToUrl = async () => {
    const raw = urlInput.trim();
    if (!raw) return;
    const download = directDownloadUrl(raw, lastSyncedUrlRef.current);
    if (download) {
      openExternalUrl(download);
      setUrlInput(isBlankBrowserUrl(lastSyncedUrlRef.current) ? "" : lastSyncedUrlRef.current);
      return;
    }
    try {
      if (target) {
        await queueNavigation(target.id, raw);
        if (!attachedTabRef.current && !pendingTabRef.current) await connectTarget(target);
      } else {
        pendingUrlRef.current = raw;
        await bootBrowser();
      }
    } catch (err) {
      reportError(err);
    }
  };

  const navigateHistory = async (kind: "back" | "forward" | "reload") => {
    try {
      const id = attachedTabRef.current ?? (target ? await connectTarget(target) : null);
      if (!id) return;
      setDownloadNotice(null);
      await navigateCdp(id, { kind });
      scheduleTimer(() => void refreshTargets(), 600);
    } catch (err) {
      reportError(err);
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

  if (booting && !target) {
    return <div className={styles.empty}>正在启动浏览器…</div>;
  }

  if (bootError && !target) {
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
      <div className={styles.navBar}>
        <IconButton title="后退" disabled={!target} onClick={() => navigateHistory("back")}>
          <Icon name="back" size={14} />
        </IconButton>
        <IconButton title="前进" disabled={!target} onClick={() => navigateHistory("forward")}>
          <Icon name="chevR" size={14} />
        </IconButton>
        <IconButton title="刷新" disabled={!target} onClick={() => navigateHistory("reload")}>
          <Icon name="refresh" size={14} />
        </IconButton>
        <WebAddressForm
          value={urlInput}
          onChange={setUrlInput}
          onEditing={(editing) => {
            urlEditingRef.current = editing;
          }}
          onSubmit={() => void goToUrl()}
        />
        <WebDownloadsButton sessionId={session.id} ownerId={session.parent_id ?? session.id} />
        <IconButton
          title="提取页面正文（便于划选复制）"
          disabled={!target}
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
        {hasHardwareKeyboard ? null : (
          <IconButton
            title="输入键盘"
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
          frameSrc={frameSrc}
          frameSize={frameSize}
        />
        <WebPreviewNotice
          error={bootError}
          download={downloadNotice}
          onRetry={() => void (target ? connectTarget(target) : bootBrowser())}
          onOpenDownload={openExternalUrl}
          onDismiss={() => {
            setDownloadNotice(null);
            if (!frameSrc && target) void connectTarget(target);
          }}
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

      {!hasHardwareKeyboard && showKeyboard ? (
        <WebKeyboardBar value={textInput} onChange={setTextInput} attachedTabRef={attachedTabRef} />
      ) : null}
    </div>
  );
}
