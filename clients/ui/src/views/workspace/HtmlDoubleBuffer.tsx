// HTML 双缓冲零白屏热重载容器：维护前后两帧 sandbox iframe，支持滚动位置保留、深浅色主题同步与外链安全门控。

import { useCallback, useEffect, useRef, useState } from "react";
import { useDocumentTheme } from "../../components/asyncHooks";
import { Button } from "../../components/controls";
import { canNativeHtmlPreview } from "../../state/connection";
import {
  acquireHtmlPreview,
  createBlobHtmlPreview,
  type HtmlPreviewResource,
} from "./usePreviewAssets";
import layout from "../../components/layout.module.css";
import styles from "./HtmlDoubleBuffer.module.css";
import chrome from "./workspaceChrome.module.css";

interface BufferSlot {
  key: number;
  resource: HtmlPreviewResource;
}

interface LinkPrompt {
  kind: "external" | "blocked";
  url: string;
}

interface PendingSwap {
  slotIdx: 0 | 1;
  key: number;
  loaded: boolean;
  swapped: boolean;
  scrollTimer: ReturnType<typeof setTimeout> | null;
  swapTimer: ReturnType<typeof setTimeout> | null;
  raf1: number | null;
  raf2: number | null;
}

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/g;
const MAX_PREVIEW_HREF_LEN = 2048;
const MAX_BLOCKED_HREF_LEN = 512;
const SWAP_TIMEOUT_MS = 5000;
const SCROLL_RESTORE_WAIT_MS = 120;

/** 仅放行显式 `http:` / `https:` 无凭据绝对外链，彻底拒绝凭据钓鱼链接、`javascript:`、`vbscript:`、`data:`、`blob:` 与超长/畸形输入。 */
export function sanitizeExternalPreviewUrl(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const cleaned = raw.replace(CONTROL_CHAR_RE, "").trim();
  if (!cleaned || cleaned.length > MAX_PREVIEW_HREF_LEN) return null;
  try {
    const parsed = new URL(cleaned);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password || !parsed.hostname.replace(/\.$/, "").trim()) {
      return null;
    }
    return parsed.href;
  } catch {
    return null;
  }
}

/** 仅放行无协议、非绝对路径、非控制字符且长度受限的相对本地链接候选，最终边界由宿主路径路由复核。 */
export function sanitizeLocalPreviewHref(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const cleaned = raw.replace(CONTROL_CHAR_RE, "").trim();
  if (
    !cleaned ||
    cleaned.length > MAX_PREVIEW_HREF_LEN ||
    cleaned.startsWith("#") ||
    /^(?:[a-zA-Z][a-zA-Z0-9+.-]*:|[/\\~])/.test(cleaned)
  ) {
    return null;
  }
  return cleaned;
}

function clampBlockedHref(raw: unknown): string {
  const cleaned = String(raw ?? "")
    .replace(CONTROL_CHAR_RE, "")
    .trim();
  return cleaned.length > MAX_BLOCKED_HREF_LEN
    ? `${cleaned.slice(0, MAX_BLOCKED_HREF_LEN)}…`
    : cleaned;
}

function postToFrame(frame: HTMLIFrameElement | null, message: Record<string, unknown>) {
  try {
    frame?.contentWindow?.postMessage(message, "*");
  } catch {
    // 沙箱帧卸载或受限时静默忽略。
  }
}

export function HtmlDoubleBuffer(props: {
  title: string;
  html: string;
  onOpenExternal: (url: string) => void;
  onCopyLink: (url: string) => void;
  onOpenLocal?: (href: string) => boolean;
}) {
  const { title, html, onOpenExternal, onCopyLink, onOpenLocal } = props;
  const [slots, setSlots] = useState<[BufferSlot | null, BufferSlot | null]>([null, null]);
  const [activeIdx, setActiveIdx] = useState<0 | 1>(0);
  const [linkPrompt, setLinkPrompt] = useState<LinkPrompt | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [staleNotice, setStaleNotice] = useState<string | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);

  const frameRefs = useRef<[HTMLIFrameElement | null, HTMLIFrameElement | null]>([null, null]);
  const slotsRef = useRef<[BufferSlot | null, BufferSlot | null]>([null, null]);
  const activeIdxRef = useRef<0 | 1>(0);
  const seqRef = useRef(0);
  const revisionRef = useRef(0);
  const scrollRef = useRef({ x: 0, y: 0 });
  const pendingSwapRef = useRef<PendingSwap | null>(null);
  const theme = useDocumentTheme();
  const themeRef = useRef(theme);
  themeRef.current = theme;
  const onOpenLocalRef = useRef(onOpenLocal);
  onOpenLocalRef.current = onOpenLocal;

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
        writeSlots(updated);
        oldSlot?.resource.release();
      } else {
        updated[slotIdx] = null;
        writeSlots(updated);
        target.resource.release();
      }
    },
    [cancelPendingTimers, writeSlots],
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

  // 加载新版 HTML 到空闲帧，旧帧保持可见直到新帧加载、恢复滚动并绘制两帧后原子切屏。
  useEffect(() => {
    const rev = (revisionRef.current += 1);
    let disposed = false;
    setLinkPrompt(null);
    setLoadError(null);
    setStaleNotice(null);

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
        const leftover = curSlots[curActive === 0 ? 1 : 0];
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
        cancelPendingTimers();
        pendingSwapRef.current = null;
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
      cancelPendingTimers();
      pendingSwapRef.current = null;
    };
  }, [html, reloadNonce, cancelPendingTimers, finalizeSwap, writeSlots]);

  // 组件卸载时取消定时器并立即释放全部前后台预览句柄。
  useEffect(() => {
    return () => {
      cancelPendingTimers();
      pendingSwapRef.current = null;
      const [s0, s1] = slotsRef.current;
      slotsRef.current = [null, null];
      s0?.resource.release();
      s1?.resource.release();
    };
  }, [cancelPendingTimers]);

  // 同步主应用深浅色主题给当前挂载的所有 iframe。
  useEffect(() => {
    postToFrame(frameRefs.current[0], { type: "mesh-preview-theme", theme });
    postToFrame(frameRefs.current[1], { type: "mesh-preview-theme", theme });
  }, [theme]);

  // 监听 iframe 上报的滚动位置、回执、外链确认与危险协议拦截。
  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      const data = event.data as Record<string, unknown> | null;
      if (!data || typeof data !== "object") return;
      const type = data.type;
      const activeWin = frameRefs.current[activeIdxRef.current]?.contentWindow ?? null;
      const pending = pendingSwapRef.current;
      const standbyWin = pending
        ? (frameRefs.current[pending.slotIdx]?.contentWindow ?? null)
        : null;

      if (
        type === "mesh-preview-scroll-restored" &&
        pending &&
        pending.loaded &&
        standbyWin &&
        event.source === standbyWin
      ) {
        scheduleTwoRafSwap(pending.slotIdx, pending.key);
        return;
      }

      if (!activeWin || event.source !== activeWin) return;

      if (type === "mesh-preview-scroll") {
        const x = Number(data.x);
        const y = Number(data.y);
        if (Number.isFinite(x) && Number.isFinite(y)) {
          scrollRef.current = { x: Math.max(0, x), y: Math.max(0, y) };
        }
        return;
      }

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
        if (safeHref && onOpenLocalRef.current?.(safeHref)) {
          setLinkPrompt(null);
        } else {
          setLinkPrompt({ kind: "blocked", url: clampBlockedHref(data.href) });
        }
        return;
      }

      if (type === "mesh-preview-blocked-link") {
        setLinkPrompt({ kind: "blocked", url: clampBlockedHref(data.href) });
      }
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [scheduleTwoRafSwap]);

  const handleFrameLoad = (slotIdx: 0 | 1, key: number) => {
    const frame = frameRefs.current[slotIdx];
    postToFrame(frame, { type: "mesh-preview-theme", theme: themeRef.current });

    const pending = matchPending(slotIdx, key);
    if (!pending) return;
    pending.loaded = true;

    const { x, y } = scrollRef.current;
    if (x > 0 || y > 0) {
      postToFrame(frame, { type: "mesh-preview-restore-scroll", x, y });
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
              : `外部链接：${linkPrompt.url}`}
          </span>
          <div className={styles.bannerActions}>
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
