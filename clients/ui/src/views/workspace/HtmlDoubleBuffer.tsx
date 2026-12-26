// HTML 双缓冲零白屏热重载容器：维护前后两帧 sandbox iframe，支持滚动位置保留、深浅色主题同步与外链安全门控。

import { useCallback, useEffect, useRef, useState } from "react";
import { useDocumentTheme } from "../../components/asyncHooks";
import { Button } from "../../components/controls";
import { canNativeHtmlPreview } from "../../state/connection";
import {
  clampBlockedHref,
  clampPreviewScroll,
  clearPendingSwapTimers,
  createPromptThrottler,
  extractAllowedPreviewShortcut,
  postToFrame,
  safeClosePort,
  sanitizeExternalPreviewUrl,
  sanitizeLocalPreviewHref,
  SCROLL_RESTORE_WAIT_MS,
  SWAP_TIMEOUT_MS,
  type BufferSlot,
  type LinkPrompt,
  type PendingSwap,
  type PromptThrottler,
} from "./htmlPreviewHelpers";
import { HtmlLinkBanner, HtmlStaleBanner } from "./HtmlPreviewBanner";
import {
  acquireHtmlPreview,
  createBlobHtmlPreview,
  type HtmlPreviewResource,
} from "./usePreviewAssets";
import styles from "./HtmlDoubleBuffer.module.css";
import chrome from "./workspaceChrome.module.css";

export { sanitizeExternalPreviewUrl, sanitizeLocalPreviewHref };

export function HtmlDoubleBuffer(props: {
  title: string;
  html: string;
  active?: boolean;
  refreshTick?: number;
  onOpenExternal: (url: string) => void;
  onCopyLink: (url: string) => void;
  onOpenLocal?: (href: string) => boolean;
}) {
  const {
    title,
    html,
    active = true,
    refreshTick = 0,
    onOpenExternal,
    onCopyLink,
    onOpenLocal,
  } = props;
  const [slots, setSlots] = useState<[BufferSlot | null, BufferSlot | null]>([null, null]);
  const [activeIdx, setActiveIdx] = useState<0 | 1>(0);
  const [linkPrompt, setLinkPrompt] = useState<LinkPrompt | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [staleNotice, setStaleNotice] = useState<string | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);

  const frameRefs = useRef<[HTMLIFrameElement | null, HTMLIFrameElement | null]>([null, null]);
  const portsRef = useRef<[MessagePort | null, MessagePort | null]>([null, null]);
  const initPortKeyRef = useRef<[number | null, number | null]>([null, null]);
  const slotsRef = useRef<[BufferSlot | null, BufferSlot | null]>([null, null]);
  const activeIdxRef = useRef<0 | 1>(0);
  const seqRef = useRef(0);
  const revisionRef = useRef(0);
  const scrollRef = useRef({ x: 0, y: 0 });
  const pendingSwapRef = useRef<PendingSwap | null>(null);
  const postSwapRafRef = useRef<number | null>(null);
  const lastShortcutAtRef = useRef(0);
  const throttlerRef = useRef<PromptThrottler | null>(null);
  if (!throttlerRef.current) {
    throttlerRef.current = createPromptThrottler((next) => setLinkPrompt(next));
  }
  const theme = useDocumentTheme();
  const themeRef = useRef(theme);
  themeRef.current = theme;
  const activePropRef = useRef(active);
  activePropRef.current = active;
  const onOpenLocalRef = useRef(onOpenLocal);
  onOpenLocalRef.current = onOpenLocal;

  const cancelPostSwapRaf = useCallback(() => {
    if (postSwapRafRef.current !== null) {
      cancelAnimationFrame(postSwapRafRef.current);
      postSwapRafRef.current = null;
    }
  }, []);

  const closePort = useCallback((idx: 0 | 1, resetInitKey = true) => {
    if (resetInitKey) initPortKeyRef.current[idx] = null;
    const port = portsRef.current[idx];
    portsRef.current[idx] = null;
    safeClosePort(port);
  }, []);

  const writeSlots = useCallback((next: [BufferSlot | null, BufferSlot | null]) => {
    slotsRef.current = next;
    setSlots(next);
  }, []);

  const cancelPendingTimers = useCallback(() => {
    cancelPostSwapRaf();
    clearPendingSwapTimers(pendingSwapRef.current);
  }, [cancelPostSwapRaf]);

  const matchPending = (slotIdx: 0 | 1, key: number): PendingSwap | null => {
    const p = pendingSwapRef.current;
    return p && !p.swapped && p.slotIdx === slotIdx && p.key === key ? p : null;
  };

  const finalizeSwap = useCallback(
    (slotIdx: 0 | 1, key: number, commit: boolean, notice?: string) => {
      const pending = matchPending(slotIdx, key);
      if (!pending) return;
      pending.swapped = true;
      cancelPendingTimers();
      pendingSwapRef.current = null;
      setStaleNotice(commit ? null : (notice ?? null));

      const curSlots = slotsRef.current;
      const target = curSlots[slotIdx];
      if (!target || target.key !== key) return;
      const updated: [BufferSlot | null, BufferSlot | null] = [...curSlots];
      if (commit) {
        const oldIdx: 0 | 1 = slotIdx === 0 ? 1 : 0;
        const oldSlot = curSlots[oldIdx];
        updated[oldIdx] = null;
        activeIdxRef.current = slotIdx;
        setActiveIdx(slotIdx);
        setLoadError(null);
        closePort(oldIdx);
        writeSlots(updated);
        oldSlot?.resource.release();
        // 切屏可见后再补发一次滚动恢复，避免隐藏态首次布局前 scrollHeight 为 0 被夹零。
        const { x, y } = scrollRef.current;
        if (x > 0 || y > 0) {
          cancelPostSwapRaf();
          postSwapRafRef.current = requestAnimationFrame(() => {
            postSwapRafRef.current = null;
            if (activeIdxRef.current !== slotIdx) return;
            const msg = { type: "mesh-preview-restore-scroll", x, y };
            const port = portsRef.current[slotIdx];
            if (port) port.postMessage(msg);
            else postToFrame(frameRefs.current[slotIdx], msg);
          });
        }
      } else {
        updated[slotIdx] = null;
        closePort(slotIdx);
        writeSlots(updated);
        target.resource.release();
      }
    },
    [cancelPendingTimers, cancelPostSwapRaf, closePort, writeSlots],
  );

  const scheduleTwoRafSwap = useCallback(
    (slotIdx: 0 | 1, key: number) => {
      const pending = matchPending(slotIdx, key);
      if (!pending) return;
      if (pending.scrollTimer !== null) {
        clearTimeout(pending.scrollTimer);
        pending.scrollTimer = null;
      }
      if (pending.raf1 !== null || pending.raf2 !== null) return;
      pending.raf1 = requestAnimationFrame(() => {
        pending.raf1 = null;
        pending.raf2 = requestAnimationFrame(() => {
          pending.raf2 = null;
          finalizeSwap(slotIdx, key, true);
        });
      });
    },
    [finalizeSwap],
  );

  // 处理来自指定槽位的桥接消息；sandbox="allow-scripts" 与页面同 realm，任何本地文件导航一律经宿主人工确认。
  const handleBridgeMessage = useCallback(
    (slotIdx: 0 | 1, slotKey: number, data: Record<string, unknown>) => {
      const type = data.type;
      const pending = pendingSwapRef.current;
      if (
        type === "mesh-preview-scroll-restored" &&
        pending &&
        pending.loaded &&
        pending.slotIdx === slotIdx &&
        pending.key === slotKey
      ) {
        scheduleTwoRafSwap(pending.slotIdx, pending.key);
        return;
      }

      if (activeIdxRef.current !== slotIdx) return;
      const activeSlot = slotsRef.current[slotIdx];
      if (!activeSlot || activeSlot.key !== slotKey) return;

      if (type === "mesh-preview-scroll") {
        const clamped = clampPreviewScroll(data.x, data.y);
        if (clamped) {
          cancelPostSwapRaf();
          scrollRef.current = clamped;
        }
        return;
      }

      // 隐藏保活期间绝不响应后台 iframe 的链接或快捷键请求，避免强制切回标签抢焦点。
      if (!activePropRef.current) return;

      if (type === "mesh-preview-shortcut") {
        const shortcut = extractAllowedPreviewShortcut(data);
        const now = Date.now();
        if (!shortcut || now - lastShortcutAtRef.current < 150) return;
        lastShortcutAtRef.current = now;
        window.dispatchEvent(
          new KeyboardEvent("keydown", {
            ...shortcut,
            bubbles: true,
            cancelable: true,
          }),
        );
        return;
      }

      if (type === "mesh-preview-external-link") {
        const safeUrl = sanitizeExternalPreviewUrl(data.href);
        throttlerRef.current?.emit(
          safeUrl
            ? { kind: "external", url: safeUrl }
            : { kind: "blocked", url: clampBlockedHref(data.href) },
        );
        return;
      }

      if (type === "mesh-preview-local-link") {
        const safeHref = sanitizeLocalPreviewHref(data.href);
        throttlerRef.current?.emit(
          safeHref
            ? { kind: "local", url: safeHref }
            : { kind: "blocked", url: clampBlockedHref(data.href) },
        );
        return;
      }

      if (type === "mesh-preview-blocked-link") {
        throttlerRef.current?.emit({ kind: "blocked", url: clampBlockedHref(data.href) });
      }
    },
    [cancelPostSwapRaf, scheduleTwoRafSwap],
  );

  // 加载新版 HTML 到空闲帧，旧帧保持可见直到新帧加载、恢复滚动并绘制两帧后原子切屏。
  useEffect(() => {
    const rev = (revisionRef.current += 1);
    let disposed = false;
    throttlerRef.current?.clear(true);
    setLoadError(null);
    setStaleNotice(null);

    const dropStaleStandby = () => {
      const pending = pendingSwapRef.current;
      cancelPendingTimers();
      pendingSwapRef.current = null;
      if (!pending) return;
      const curSlots = slotsRef.current;
      const stale = curSlots[pending.slotIdx];
      if (stale && stale.key === pending.key && pending.slotIdx !== activeIdxRef.current) {
        const next: [BufferSlot | null, BufferSlot | null] = [...curSlots];
        next[pending.slotIdx] = null;
        closePort(pending.slotIdx);
        writeSlots(next);
        stale.resource.release();
      }
    };

    const handleAcquireFailure = () => {
      if (disposed || revisionRef.current !== rev) return;
      const curSlots = slotsRef.current;
      const curActive = activeIdxRef.current;
      if (!curSlots[curActive]) {
        setLoadError("HTML 预览资源创建失败，请刷新重试");
        return;
      }
      const standbyIdx: 0 | 1 = curActive === 0 ? 1 : 0;
      const staleStandby = curSlots[standbyIdx];
      if (staleStandby) {
        const next: [BufferSlot | null, BufferSlot | null] = [...curSlots];
        next[standbyIdx] = null;
        closePort(standbyIdx);
        writeSlots(next);
        staleStandby.resource.release();
      }
      setStaleNotice("新内容预览创建失败，当前仍显示上一版预览");
    };

    const mountResource = (resource: HtmlPreviewResource) => {
      if (disposed || revisionRef.current !== rev) {
        resource.release();
        return;
      }
      const key = (seqRef.current += 1);
      const curSlots = slotsRef.current;
      const curActive = activeIdxRef.current;

      if (!curSlots[curActive]) {
        const leftoverIdx: 0 | 1 = curActive === 0 ? 1 : 0;
        const leftover = curSlots[leftoverIdx];
        closePort(leftoverIdx);
        const next: [BufferSlot | null, BufferSlot | null] = [{ key, resource }, null];
        activeIdxRef.current = 0;
        setActiveIdx(0);
        writeSlots(next);
        leftover?.resource.release();
        return;
      }

      const standbyIdx: 0 | 1 = curActive === 0 ? 1 : 0;
      const superseded = curSlots[standbyIdx];
      cancelPendingTimers();
      closePort(standbyIdx);
      pendingSwapRef.current = {
        slotIdx: standbyIdx,
        key,
        loaded: false,
        swapped: false,
        scrollTimer: null,
        // 仅在帧已就绪（loaded）时强制切屏；未就绪则保留旧帧防白屏，并提示用户可重试最新内容。
        swapTimer: setTimeout(() => {
          const cur = matchPending(standbyIdx, key);
          if (!cur) return;
          finalizeSwap(
            standbyIdx,
            key,
            cur.loaded,
            cur.loaded ? undefined : "新内容渲染超时，当前仍显示上一版预览",
          );
        }, SWAP_TIMEOUT_MS),
        raf1: null,
        raf2: null,
      };
      const next: [BufferSlot | null, BufferSlot | null] = [...curSlots];
      next[standbyIdx] = { key, resource };
      writeSlots(next);
      superseded?.resource.release();
    };

    if (!canNativeHtmlPreview()) {
      const resource = createBlobHtmlPreview(html);
      if (resource) mountResource(resource);
      else handleAcquireFailure();
      return () => {
        disposed = true;
        dropStaleStandby();
      };
    }

    void acquireHtmlPreview(html)
      .then((resource) => {
        if (!resource) {
          handleAcquireFailure();
          return;
        }
        mountResource(resource);
      })
      .catch(() => {
        handleAcquireFailure();
      });

    return () => {
      disposed = true;
      dropStaleStandby();
    };
  }, [html, refreshTick, reloadNonce, cancelPendingTimers, closePort, finalizeSwap, writeSlots]);

  // 组件卸载时取消定时器并立即释放全部前后台预览句柄与 MessagePort。
  useEffect(() => {
    return () => {
      cancelPendingTimers();
      throttlerRef.current?.clear(false);
      pendingSwapRef.current = null;
      closePort(0);
      closePort(1);
      const [s0, s1] = slotsRef.current;
      slotsRef.current = [null, null];
      s0?.resource.release();
      s1?.resource.release();
    };
  }, [cancelPendingTimers, closePort]);

  // 同步主应用深浅色主题给当前挂载的所有 iframe。
  useEffect(() => {
    postToFrame(frameRefs.current[0], { type: "mesh-preview-theme", theme });
    postToFrame(frameRefs.current[1], { type: "mesh-preview-theme", theme });
  }, [theme]);

  // 监听来自无 MessageChannel 的帧（如旧原生预览桥）的窗口消息；本地链接绝不静默放行。
  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      const data = event.data as Record<string, unknown> | null;
      if (!data || typeof data !== "object") return;
      const activeIdxNow = activeIdxRef.current;
      const activeWin = frameRefs.current[activeIdxNow]?.contentWindow ?? null;
      const activeSlot = slotsRef.current[activeIdxNow];
      const pending = pendingSwapRef.current;
      const standbyWin = pending
        ? (frameRefs.current[pending.slotIdx]?.contentWindow ?? null)
        : null;

      if (
        data.type === "mesh-preview-scroll-restored" &&
        pending &&
        standbyWin &&
        event.source === standbyWin
      ) {
        handleBridgeMessage(pending.slotIdx, pending.key, data);
        return;
      }

      if (!activeWin || !activeSlot || event.source !== activeWin) return;
      handleBridgeMessage(activeIdxNow, activeSlot.key, data);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [handleBridgeMessage]);

  const handleFrameLoad = (slotIdx: 0 | 1, key: number) => {
    const frame = frameRefs.current[slotIdx];
    const slot = slotsRef.current[slotIdx];
    // 同一 (slotIdx, key) 仅允许首次 load 签发端口，防止 iframe 内部二次跳转骗取新端口。
    if (initPortKeyRef.current[slotIdx] === key) {
      closePort(slotIdx, false);
      return;
    }
    initPortKeyRef.current[slotIdx] = key;
    closePort(slotIdx, false);

    if (frame?.contentWindow && typeof MessageChannel === "function") {
      try {
        const channel = new MessageChannel();
        portsRef.current[slotIdx] = channel.port1;
        channel.port1.onmessage = (pe: MessageEvent) => {
          const data = pe.data as Record<string, unknown> | null;
          if (!data || typeof data !== "object") return;
          handleBridgeMessage(slotIdx, key, data);
        };
        frame.contentWindow.postMessage(
          { type: "mesh-preview-init-port", theme: themeRef.current },
          "*",
          [channel.port2],
        );
      } catch {
        closePort(slotIdx, false);
      }
    }
    postToFrame(frame, { type: "mesh-preview-theme", theme: themeRef.current });

    const pending = matchPending(slotIdx, key);
    if (!pending) return;
    pending.loaded = true;

    const { x, y } = scrollRef.current;
    if (x > 0 || y > 0) {
      const msg = { type: "mesh-preview-restore-scroll", x, y };
      const port = portsRef.current[slotIdx];
      if (port && slot && !slot.resource.native) port.postMessage(msg);
      else postToFrame(frame, msg);
      pending.scrollTimer = setTimeout(() => {
        scheduleTwoRafSwap(slotIdx, key);
      }, SCROLL_RESTORE_WAIT_MS);
    } else {
      scheduleTwoRafSwap(slotIdx, key);
    }
  };

  const handleFrameError = useCallback(
    (slotIdx: 0 | 1, key: number) => {
      if (matchPending(slotIdx, key)) {
        finalizeSwap(slotIdx, key, false, "新内容加载失败，当前仍显示上一版预览");
        return;
      }
      const curSlots = slotsRef.current;
      const target = curSlots[slotIdx];
      if (activeIdxRef.current === slotIdx && target?.key === key) {
        const updated: [BufferSlot | null, BufferSlot | null] = [...curSlots];
        updated[slotIdx] = null;
        closePort(slotIdx);
        writeSlots(updated);
        target.resource.release();
        setLoadError("HTML 预览渲染失败，请刷新重试");
      }
    },
    [closePort, finalizeSwap, writeSlots],
  );

  // React 不会为 iframe 绑定非冒泡原生 error 监听，必须直挂 DOM 事件以触发失败兜底。
  const slot0Key = slots[0]?.key ?? null;
  const slot1Key = slots[1]?.key ?? null;
  useEffect(() => {
    const cleanups: Array<() => void> = [];
    const pairs: Array<[0 | 1, number | null]> = [
      [0, slot0Key],
      [1, slot1Key],
    ];
    for (const [idx, key] of pairs) {
      const el = frameRefs.current[idx];
      if (!el || key === null) continue;
      const onError = () => handleFrameError(idx, key);
      el.addEventListener("error", onError);
      cleanups.push(() => el.removeEventListener("error", onError));
    }
    return () => {
      for (const fn of cleanups) fn();
    };
  }, [slot0Key, slot1Key, handleFrameError]);

  const activeSlot = slots[activeIdx];
  const hasAnySlot = Boolean(slots[0] || slots[1]);

  return (
    <div className={`${chrome.paneFlex} ${styles.root}`}>
      <div className={styles.stage}>
        {loadError && !activeSlot ? (
          <div className={`${chrome.paneEmpty} ${styles.errorState}`} role="alert">
            <span>{loadError}</span>
            <Button size="xs" variant="primary" onClick={() => setReloadNonce((n) => n + 1)}>
              重试
            </Button>
          </div>
        ) : !hasAnySlot ? (
          <div className={chrome.paneEmpty}>正在加载 HTML…</div>
        ) : null}
        {([0, 1] as const).map((idx) => {
          const slot = slots[idx];
          if (!slot) return null;
          const isActive = idx === activeIdx;
          return (
            <iframe
              key={slot.key}
              ref={(el) => {
                frameRefs.current[idx] = el;
              }}
              title={title}
              src={slot.resource.url}
              sandbox="allow-scripts"
              inert={!isActive || undefined}
              aria-hidden={!isActive || undefined}
              data-buffer-role={isActive ? "active" : "standby"}
              className={
                isActive ? `${styles.frame} ${styles.active}` : `${styles.frame} ${styles.standby}`
              }
              onLoad={() => handleFrameLoad(idx, slot.key)}
            />
          );
        })}
      </div>

      {staleNotice ? (
        <HtmlStaleBanner
          notice={staleNotice}
          onRetry={() => setReloadNonce((n) => n + 1)}
          onDismiss={() => setStaleNotice(null)}
        />
      ) : null}

      {linkPrompt ? (
        <HtmlLinkBanner
          prompt={linkPrompt}
          onOpenLocal={(url) => {
            const ok = onOpenLocalRef.current?.(url);
            if (ok) throttlerRef.current?.clear(true);
            else {
              throttlerRef.current?.setImmediate({
                kind: "blocked",
                url: clampBlockedHref(url),
              });
            }
          }}
          onOpenExternal={(url) => {
            onOpenExternal(url);
            throttlerRef.current?.clear(true);
          }}
          onCopyLink={(url) => {
            onCopyLink(url);
            throttlerRef.current?.clear(true);
          }}
          onDismiss={() => throttlerRef.current?.clear(true)}
        />
      ) : null}
    </div>
  );
}
