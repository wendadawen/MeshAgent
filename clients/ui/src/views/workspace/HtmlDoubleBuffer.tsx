// HTML 双缓冲零白屏热重载容器：维护前后两帧 sandbox iframe，支持滚动位置保留、深浅色主题同步与外链安全门控。

import { useCallback, useEffect, useRef, useState } from "react";
import { Button } from "../../components/controls";
import { canNativeHtmlPreview } from "../../state/connection";
import {
  acquireHtmlPreview,
  createBlobHtmlPreview,
  type HtmlPreviewResource,
} from "./usePreviewAssets";
import styles from "./HtmlDoubleBuffer.module.css";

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
const SWAP_TIMEOUT_MS = 5000;
const SCROLL_RESTORE_WAIT_MS = 120;

/** 仅放行显式 `http:` / `https:` 绝对外链，彻底拒绝 `javascript:`、`vbscript:`、`data:`、`blob:` 与畸形输入。 */
export function sanitizeExternalPreviewUrl(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const cleaned = raw.replace(CONTROL_CHAR_RE, "").trim();
  if (!cleaned) return null;
  try {
    const parsed = new URL(cleaned);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    return parsed.href;
  } catch {
    return null;
  }
}

function readCurrentTheme(): "light" | "dark" {
  return document.documentElement.dataset.theme === "dark" ? "dark" : "light";
}

function postToFrame(frame: HTMLIFrameElement | null, message: Record<string, unknown>) {
  try {
    frame?.contentWindow?.postMessage(message, "*");
  } catch {
    // 沙箱帧卸载或受限时静默忽略。
  }
}

/**
 * 仅用于非 Tauri 纯网页 UTF-8 Blob 回落模式的最小桥接脚本（遵循白名单外链策略）。
 * 桌面/移动端原生 `meshpreview://` 统一由 Rust `crates/connector/src/html_preview.rs` 注入，不重复注入。
 */
const FALLBACK_BRIDGE_MARKER = "data-mesh-preview-bridge";
const FALLBACK_BRIDGE_SCRIPT =
  '<script data-mesh-preview-bridge>(function(){"use strict";var p=window.parent,r=0,lx=-1,ly=-1,E=/^https?:\\/\\//i;' +
  'function c(v){return String(v||"").replace(/[\\u0000-\\u001f\\u007f]/g,"").trim();}' +
  'function m(d){try{if(p&&p!==window)p.postMessage(d,"*");}catch(_){}}' +
  'window.addEventListener("scroll",function(){if(!r)r=requestAnimationFrame(function(){r=0;var x=scrollX||0,y=scrollY||0;if(x!==lx||y!==ly){lx=x;ly=y;m({type:"mesh-preview-scroll",x:x,y:y});}});},{passive:true});' +
  'window.addEventListener("message",function(e){if(e.source!==p||!e.data||typeof e.data!=="object")return;var d=e.data;' +
  'if(d.type==="mesh-preview-theme"&&(d.theme==="dark"||d.theme==="light")){document.documentElement.setAttribute("data-theme",d.theme);document.documentElement.style.colorScheme=d.theme;}' +
  'else if(d.type==="mesh-preview-restore-scroll"){var x=Number(d.x),y=Number(d.y);if(isFinite(x)&&isFinite(y)){scrollTo(x,y);requestAnimationFrame(function(){scrollTo(x,y);lx=scrollX||0;ly=scrollY||0;m({type:"mesh-preview-scroll-restored"});});}}});' +
  'document.addEventListener("click",function(e){var t=e.target;if(t&&t.nodeType!==1)t=t.parentElement;var a=t&&t.closest?t.closest("a,area"):null;if(!a)return;var h=a.getAttribute("href");if(h===null)return;var u=c(h);if(u.charAt(0)==="#")return;e.preventDefault();e.stopPropagation();m({type:E.test(u)?"mesh-preview-external-link":"mesh-preview-blocked-link",href:u});},true);' +
  "})();</script>";

function withFallbackBridge(html: string): string {
  if (html.includes(FALLBACK_BRIDGE_MARKER)) return html;
  const lower = html.toLowerCase();
  const doctypeStart = lower.indexOf("<!doctype");
  if (doctypeStart >= 0) {
    const doctypeEnd = lower.indexOf(">", doctypeStart);
    if (doctypeEnd >= 0) {
      return `${html.slice(0, doctypeEnd + 1)}${FALLBACK_BRIDGE_SCRIPT}${html.slice(doctypeEnd + 1)}`;
    }
  }
  return `${FALLBACK_BRIDGE_SCRIPT}${html}`;
}

export function HtmlDoubleBuffer(props: {
  title: string;
  html: string;
  onOpenExternal: (url: string) => void;
  onCopyLink: (url: string) => void;
}) {
  const { title, html, onOpenExternal, onCopyLink } = props;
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

  const writeSlots = useCallback((next: [BufferSlot | null, BufferSlot | null]) => {
    slotsRef.current = next;
    setSlots(next);
  }, []);

  const cancelPendingTimers = useCallback(() => {
    const pending = pendingSwapRef.current;
    if (!pending) return;
    if (pending.scrollTimer !== null) clearTimeout(pending.scrollTimer);
    if (pending.swapTimer !== null) clearTimeout(pending.swapTimer);
    if (pending.raf1 !== null) cancelAnimationFrame(pending.raf1);
    if (pending.raf2 !== null) cancelAnimationFrame(pending.raf2);
    pending.scrollTimer = null;
    pending.swapTimer = null;
    pending.raf1 = null;
    pending.raf2 = null;
  }, []);

  const abortStandby = useCallback(
    (slotIdx: 0 | 1, key: number, notice?: string) => {
      const pending = pendingSwapRef.current;
      if (!pending || pending.swapped || pending.slotIdx !== slotIdx || pending.key !== key) {
        return;
      }
      pending.swapped = true;
      cancelPendingTimers();
      pendingSwapRef.current = null;
      if (notice) setStaleNotice(notice);
      const curSlots = slotsRef.current;
      const stale = curSlots[slotIdx];
      if (!stale || stale.key !== key) return;
      const next: [BufferSlot | null, BufferSlot | null] = [...curSlots];
      next[slotIdx] = null;
      writeSlots(next);
      stale.resource.release();
    },
    [cancelPendingTimers, writeSlots],
  );

  const commitSwap = useCallback(
    (slotIdx: 0 | 1, key: number) => {
      const pending = pendingSwapRef.current;
      if (!pending || pending.swapped || pending.slotIdx !== slotIdx || pending.key !== key) {
        return;
      }
      pending.swapped = true;
      cancelPendingTimers();
      pendingSwapRef.current = null;
      setStaleNotice(null);

      const curSlots = slotsRef.current;
      const oldIdx: 0 | 1 = slotIdx === 0 ? 1 : 0;
      const oldSlot = curSlots[oldIdx];
      const nextSlot = curSlots[slotIdx];
      if (!nextSlot || nextSlot.key !== key) return;

      const updated: [BufferSlot | null, BufferSlot | null] = [...curSlots];
      updated[oldIdx] = null;
      activeIdxRef.current = slotIdx;
      setActiveIdx(slotIdx);
      writeSlots(updated);
      oldSlot?.resource.release();
    },
    [cancelPendingTimers, writeSlots],
  );

  const scheduleTwoRafSwap = useCallback(
    (slotIdx: 0 | 1, key: number) => {
      const pending = pendingSwapRef.current;
      if (!pending || pending.swapped || pending.slotIdx !== slotIdx || pending.key !== key) {
        return;
      }
      if (pending.scrollTimer !== null) {
        clearTimeout(pending.scrollTimer);
        pending.scrollTimer = null;
      }
      if (pending.raf1 !== null || pending.raf2 !== null) return;
      pending.raf1 = requestAnimationFrame(() => {
        pending.raf1 = null;
        pending.raf2 = requestAnimationFrame(() => {
          pending.raf2 = null;
          commitSwap(slotIdx, key);
        });
      });
    },
    [commitSwap],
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
      if (!slotsRef.current[activeIdxRef.current]) {
        setLoadError("HTML 预览资源创建失败，请刷新重试");
      }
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
          const cur = pendingSwapRef.current;
          if (!cur || cur.slotIdx !== standbyIdx || cur.key !== key) return;
          if (cur.loaded) {
            commitSwap(standbyIdx, key);
          } else {
            abortStandby(standbyIdx, key, "新内容渲染超时，当前仍显示上一版预览");
          }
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
      const resource = createBlobHtmlPreview(withFallbackBridge(html));
      if (resource) mountResource(resource);
      else handleAcquireFailure();
      return () => {
        disposed = true;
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
    };
  }, [html, reloadNonce, cancelPendingTimers, commitSwap, abortStandby, writeSlots]);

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

  // 监听主应用深浅色主题切换并同步给当前挂载的所有 iframe。
  useEffect(() => {
    const syncTheme = () => {
      const theme = readCurrentTheme();
      postToFrame(frameRefs.current[0], { type: "mesh-preview-theme", theme });
      postToFrame(frameRefs.current[1], { type: "mesh-preview-theme", theme });
    };
    const observer = new MutationObserver(syncTheme);
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme"],
    });
    return () => observer.disconnect();
  }, []);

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

      if (type === "mesh-preview-scroll-restored" && pending && event.source === standbyWin) {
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
          setLinkPrompt({ kind: "blocked", url: String(data.href ?? "") });
        }
        return;
      }

      if (type === "mesh-preview-blocked-link") {
        setLinkPrompt({ kind: "blocked", url: String(data.href ?? "") });
      }
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [scheduleTwoRafSwap]);

  const handleFrameLoad = (slotIdx: 0 | 1, key: number) => {
    const frame = frameRefs.current[slotIdx];
    postToFrame(frame, { type: "mesh-preview-theme", theme: readCurrentTheme() });

    const pending = pendingSwapRef.current;
    if (!pending || pending.slotIdx !== slotIdx || pending.key !== key) return;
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
    const pending = pendingSwapRef.current;
    if (pending && pending.slotIdx === slotIdx && pending.key === key) {
      abortStandby(slotIdx, key, "新内容加载失败，当前仍显示上一版预览");
      return;
    }
    if (activeIdxRef.current === slotIdx) {
      setLoadError("HTML 预览渲染失败，请刷新重试");
    }
  };

  const hasAnySlot = Boolean(slots[0] || slots[1]);

  return (
    <div className={styles.root}>
      <div className={styles.stage}>
        {loadError && !hasAnySlot ? (
          <div className={styles.empty} role="alert">
            {loadError}
          </div>
        ) : !hasAnySlot ? (
          <div className={styles.empty}>正在加载 HTML…</div>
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
          <span className={styles.bannerText}>{staleNotice}</span>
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
          <span className={styles.bannerText} title={linkPrompt.url}>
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
