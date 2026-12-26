// HTML 双缓冲零白屏热重载容器：维护前后两帧 sandbox iframe，支持滚动位置保留、深浅色主题同步与外链安全门控。

import { useCallback, useEffect, useRef, useState } from "react";
import { useDocumentTheme } from "../../components/asyncHooks";
import { Button } from "../../components/controls";
import { canNativeHtmlPreview } from "../../state/connection";
import {
  clampBlockedHref,
  postToFrame,
  sanitizeExternalPreviewUrl,
  sanitizeLocalPreviewHref,
  SCROLL_RESTORE_WAIT_MS,
  SWAP_TIMEOUT_MS,
  type BufferSlot,
  type LinkPrompt,
  type PendingSwap,
} from "./htmlPreviewHelpers";
import {
  acquireHtmlPreview,
  createBlobHtmlPreview,
  type HtmlPreviewResource,
} from "./usePreviewAssets";
import layout from "../../components/layout.module.css";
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
  const slotsRef = useRef<[BufferSlot | null, BufferSlot | null]>([null, null]);
  const activeIdxRef = useRef<0 | 1>(0);
  const seqRef = useRef(0);
  const revisionRef = useRef(0);
  const scrollRef = useRef({ x: 0, y: 0 });
  const pendingSwapRef = useRef<PendingSwap | null>(null);
  const theme = useDocumentTheme();
  const themeRef = useRef(theme);
  themeRef.current = theme;
  const activePropRef = useRef(active);
  activePropRef.current = active;
  const onOpenLocalRef = useRef(onOpenLocal);
  onOpenLocalRef.current = onOpenLocal;

  const closePort = useCallback((idx: 0 | 1) => {
    const port = portsRef.current[idx];
    if (!port) return;
    portsRef.current[idx] = null;
    port.onmessage = null;
    try {
      port.close();
    } catch {
      // 已关闭端口静默忽略。
    }
  }, []);

  const writeSlots = useCallback((next: [BufferSlot | null, BufferSlot | null]) => {
    slotsRef.current = next;
    setSlots(next);
  }, []);

  const cancelPendingTimers = useCallback(() => {
    const p = pendingSwapRef.current;
    if (!p) return;
    if (p.scrollTimer !== null) clearTimeout(p.scrollTimer);
    if (p.swapTimer !== null) clearTimeout(p.swapTimer);
    if (p.raf1 !== null) cancelAnimationFrame(p.raf1);
    if (p.raf2 !== null) cancelAnimationFrame(p.raf2);
    p.scrollTimer = p.swapTimer = p.raf1 = p.raf2 = null;
  }, []);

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
          requestAnimationFrame(() => {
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
    [cancelPendingTimers, closePort, writeSlots],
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

  // 处理来自指定槽位的桥接消息；trusted 为 true 表示消息经不可伪造的每帧 MessageChannel 到达。
  const handleBridgeMessage = useCallback(
    (slotIdx: 0 | 1, slotKey: number, data: Record<string, unknown>, trusted: boolean) => {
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
        const x = Number(data.x);
        const y = Number(data.y);
        if (Number.isFinite(x) && Number.isFinite(y)) {
          scrollRef.current = { x: Math.max(0, x), y: Math.max(0, y) };
        }
        return;
      }

      // 隐藏保活期间绝不响应后台 iframe 的链接跳转请求，避免强制切回标签抢焦点。
      if (!activePropRef.current) return;

      if (type === "mesh-preview-external-link") {
        const safeUrl = sanitizeExternalPreviewUrl(data.href);
        if (safeUrl) {
          setLinkPrompt({ kind: "external", url: safeUrl });
        } else {
          setLinkPrompt({ kind: "blocked", url: clampBlockedHref(data.href) });
        }
        return;
      }

      if (type === "mesh-preview-local-link") {
        const safeHref = sanitizeLocalPreviewHref(data.href);
        if (!safeHref) {
          setLinkPrompt({ kind: "blocked", url: clampBlockedHref(data.href) });
          return;
        }
        // 非可信通道（未经每帧 MessageChannel）严禁静默触发宿主文件导航，一律降级为人工确认条。
        if (!trusted) {
          setLinkPrompt({ kind: "local", url: safeHref });
          return;
        }
        if (onOpenLocalRef.current?.(safeHref)) {
          setLinkPrompt(null);
        } else {
          setLinkPrompt({ kind: "blocked", url: clampBlockedHref(data.href) });
        }
        return;
      }

      if (type === "mesh-preview-blocked-link") {
        setLinkPrompt({ kind: "blocked", url: clampBlockedHref(data.href) });
      }
    },
    [scheduleTwoRafSwap],
  );

  // 加载新版 HTML 到空闲帧，旧帧保持可见直到新帧加载、恢复滚动并绘制两帧后原子切屏。
  useEffect(() => {
    const rev = (revisionRef.current += 1);
    let disposed = false;
    setLinkPrompt(null);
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
        handleBridgeMessage(pending.slotIdx, pending.key, data, false);
        return;
      }

      if (!activeWin || !activeSlot || event.source !== activeWin) return;
      handleBridgeMessage(activeIdxNow, activeSlot.key, data, false);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [handleBridgeMessage]);

  const handleFrameLoad = (slotIdx: 0 | 1, key: number) => {
    const frame = frameRefs.current[slotIdx];
    const slot = slotsRef.current[slotIdx];
    closePort(slotIdx);

    if (frame?.contentWindow && typeof MessageChannel === "function") {
      try {
        const channel = new MessageChannel();
        portsRef.current[slotIdx] = channel.port1;
        channel.port1.onmessage = (pe: MessageEvent) => {
          const data = pe.data as Record<string, unknown> | null;
          if (!data || typeof data !== "object") return;
          handleBridgeMessage(slotIdx, key, data, true);
        };
        frame.contentWindow.postMessage(
          { type: "mesh-preview-init-port", theme: themeRef.current },
          "*",
          [channel.port2],
        );
      } catch {
        closePort(slotIdx);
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

  const handleFrameError = (slotIdx: 0 | 1, key: number) => {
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
  };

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
              onError={() => handleFrameError(idx, slot.key)}
            />
          );
        })}
      </div>

      {staleNotice ? (
        <div className={`${styles.banner} ${styles.bannerWarn}`} role="status">
          <span className={`${layout.truncateFlex} ${styles.bannerText}`}>{staleNotice}</span>
          <div className={styles.bannerActions}>
            <Button size="xs" variant="primary" onClick={() => setReloadNonce((n) => n + 1)}>
              重试
            </Button>
            <Button size="xs" variant="ghost" onClick={() => setStaleNotice(null)}>
              关闭
            </Button>
          </div>
        </div>
      ) : null}

      {linkPrompt ? (
        <div
          className={
            linkPrompt.kind === "blocked" ? `${styles.banner} ${styles.bannerWarn}` : styles.banner
          }
          role="status"
        >
          <span className={`${layout.truncateFlex} ${styles.bannerText}`} title={linkPrompt.url}>
            {linkPrompt.kind === "blocked"
              ? `已阻止不安全链接：${linkPrompt.url}`
              : linkPrompt.kind === "local"
                ? `本地链接：${linkPrompt.url}`
                : `外部链接：${linkPrompt.url}`}
          </span>
          <div className={styles.bannerActions}>
            {linkPrompt.kind === "local" ? (
              <Button
                size="xs"
                variant="primary"
                onClick={() => {
                  const ok = onOpenLocalRef.current?.(linkPrompt.url);
                  if (ok) setLinkPrompt(null);
                  else setLinkPrompt({ kind: "blocked", url: clampBlockedHref(linkPrompt.url) });
                }}
              >
                打开
              </Button>
            ) : null}
            {linkPrompt.kind === "external" ? (
              <>
                <Button
                  size="xs"
                  variant="primary"
                  onClick={() => {
                    onOpenExternal(linkPrompt.url);
                    setLinkPrompt(null);
                  }}
                >
                  打开链接
                </Button>
                <Button
                  size="xs"
                  onClick={() => {
                    onCopyLink(linkPrompt.url);
                    setLinkPrompt(null);
                  }}
                >
                  复制
                </Button>
              </>
            ) : null}
            <Button size="xs" variant="ghost" onClick={() => setLinkPrompt(null)}>
              关闭
            </Button>
          </div>
        </div>
      ) : null}
    </div>
  );
}
