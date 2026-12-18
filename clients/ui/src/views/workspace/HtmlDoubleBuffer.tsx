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
 * 为纯网页 UTF-8 Blob 回落模式注入与 Rust `html_preview.rs` 一致的轻量桥接脚本。
 * 桌面/移动端原生 `meshpreview://` 文档已由 Rust 端注入，跳过重复处理。
 */
const BLOB_BRIDGE_MARKER = "data-mesh-preview-bridge";
const BLOB_BRIDGE_SCRIPT = [
  '<script data-mesh-preview-bridge>(function(){"use strict";',
  "var p=window.parent,raf=0,lastX=-1,lastY=-1;",
  "var DANGER=/^(javascript|vbscript|data|blob):/i;",
  "var EXT=/^https?:/i;",
  'function clean(v){return String(v||"").replace(/[\\u0000-\\u001f\\u007f]/g,"").trim();}',
  'function applyTheme(t){if(t!=="dark"&&t!=="light")return;var d=document.documentElement;d.setAttribute("data-theme",t);d.style.colorScheme=t;}',
  'function post(m){try{if(p&&p!==window)p.postMessage(m,"*");}catch(_){}}',
  'function reportScroll(){raf=0;var x=window.scrollX||0,y=window.scrollY||0;if(x===lastX&&y===lastY)return;lastX=x;lastY=y;post({type:"mesh-preview-scroll",x:x,y:y});}',
  'window.addEventListener("scroll",function(){if(!raf)raf=window.requestAnimationFrame(reportScroll);},{passive:true});',
  'window.addEventListener("message",function(e){if(e.source!==p)return;var d=e.data;if(!d||typeof d!=="object")return;',
  'if(d.type==="mesh-preview-theme"){applyTheme(d.theme);}',
  'else if(d.type==="mesh-preview-restore-scroll"){var x=Number(d.x),y=Number(d.y);if(isFinite(x)&&isFinite(y)){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}window.requestAnimationFrame(function(){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}lastX=window.scrollX||0;lastY=window.scrollY||0;post({type:"mesh-preview-scroll-restored"});});}}',
  "});",
  'document.addEventListener("click",function(e){var t=e.target;if(!t||typeof t.closest!=="function")return;var a=t.closest("a[href]");if(!a)return;var raw=clean(a.getAttribute("href"));if(!raw||raw.charAt(0)==="#")return;if(DANGER.test(raw)){e.preventDefault();e.stopPropagation();post({type:"mesh-preview-blocked-link",href:raw});return;}if(EXT.test(raw)){e.preventDefault();e.stopPropagation();post({type:"mesh-preview-external-link",href:raw});}},true);',
  "})();</script>",
].join("");

function injectBlobBridge(html: string): string {
  if (html.includes(BLOB_BRIDGE_MARKER)) return html;
  const lower = html.toLowerCase();
  const headClose = lower.indexOf("</head>");
  if (headClose >= 0) {
    return `${html.slice(0, headClose)}${BLOB_BRIDGE_SCRIPT}${html.slice(headClose)}`;
  }
  const doctypeStart = lower.indexOf("<!doctype");
  if (doctypeStart >= 0) {
    const doctypeEnd = lower.indexOf(">", doctypeStart);
    if (doctypeEnd >= 0) {
      return `${html.slice(0, doctypeEnd + 1)}${BLOB_BRIDGE_SCRIPT}${html.slice(doctypeEnd + 1)}`;
    }
  }
  return `${BLOB_BRIDGE_SCRIPT}${html}`;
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

  const frameRefs = useRef<[HTMLIFrameElement | null, HTMLIFrameElement | null]>([null, null]);
  const slotsRef = useRef<[BufferSlot | null, BufferSlot | null]>([null, null]);
  const activeIdxRef = useRef<0 | 1>(0);
  const seqRef = useRef(0);
  const revisionRef = useRef(0);
  const scrollRef = useRef({ x: 0, y: 0 });
  const pendingSwapRef = useRef<{
    slotIdx: 0 | 1;
    key: number;
    swapped: boolean;
    scrollTimer: ReturnType<typeof setTimeout> | null;
    swapTimer: ReturnType<typeof setTimeout> | null;
    raf1: number | null;
    raf2: number | null;
  } | null>(null);

  slotsRef.current = slots;
  activeIdxRef.current = activeIdx;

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

  const commitSwap = useCallback(
    (slotIdx: 0 | 1, key: number) => {
      const pending = pendingSwapRef.current;
      if (!pending || pending.swapped || pending.slotIdx !== slotIdx || pending.key !== key) {
        return;
      }
      pending.swapped = true;
      cancelPendingTimers();
      pendingSwapRef.current = null;

      const oldIdx: 0 | 1 = slotIdx === 0 ? 1 : 0;
      const oldSlot = slotsRef.current[oldIdx];
      const nextSlot = slotsRef.current[slotIdx];
      if (!nextSlot || nextSlot.key !== key) return;

      activeIdxRef.current = slotIdx;
      setActiveIdx(slotIdx);
      setSlots((prev) => {
        const next: [BufferSlot | null, BufferSlot | null] = [...prev];
        next[oldIdx] = null;
        return next;
      });
      oldSlot?.resource.release();
    },
    [cancelPendingTimers],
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

    const mountResource = (resource: HtmlPreviewResource) => {
      if (disposed || revisionRef.current !== rev) {
        resource.release();
        return;
      }
      const key = (seqRef.current += 1);
      const curSlots = slotsRef.current;
      const curActive = activeIdxRef.current;

      if (!curSlots[curActive]) {
        const next: [BufferSlot | null, BufferSlot | null] = [null, null];
        next[0] = { key, resource };
        activeIdxRef.current = 0;
        setActiveIdx(0);
        setSlots(next);
        return;
      }

      const standbyIdx: 0 | 1 = curActive === 0 ? 1 : 0;
      const superseded = curSlots[standbyIdx];
      cancelPendingTimers();
      pendingSwapRef.current = {
        slotIdx: standbyIdx,
        key,
        swapped: false,
        scrollTimer: null,
        swapTimer: setTimeout(() => commitSwap(standbyIdx, key), SWAP_TIMEOUT_MS),
        raf1: null,
        raf2: null,
      };
      setSlots((prev) => {
        const next: [BufferSlot | null, BufferSlot | null] = [...prev];
        next[standbyIdx] = { key, resource };
        return next;
      });
      superseded?.resource.release();
    };

    if (!canNativeHtmlPreview()) {
      const resource = createBlobHtmlPreview(injectBlobBridge(html));
      if (resource) mountResource(resource);
      return () => {
        disposed = true;
      };
    }

    void acquireHtmlPreview(html).then((resource) => {
      if (!resource) return;
      mountResource(resource);
    });

    return () => {
      disposed = true;
    };
  }, [html, cancelPendingTimers, commitSwap]);

  // 组件卸载时取消定时器并立即释放全部前后台预览句柄。
  useEffect(() => {
    return () => {
      cancelPendingTimers();
      pendingSwapRef.current = null;
      slotsRef.current[0]?.resource.release();
      slotsRef.current[1]?.resource.release();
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

  const hasAnySlot = Boolean(slots[0] || slots[1]);

  return (
    <div className={styles.root}>
      <div className={styles.stage}>
        {!hasAnySlot ? <div className={styles.empty}>正在加载 HTML…</div> : null}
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
