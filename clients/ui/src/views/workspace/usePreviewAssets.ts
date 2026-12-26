// 文件预览资源：按内容管理 Blob 与原生隔离 HTML 预览生命周期，按预览作用域隔离 Markdown 插图缓存。
import { useEffect, useMemo, useState } from "react";
import { base64ToBytes } from "../../lib/bytes";
import {
  canNativeHtmlPreview,
  createNativeHtmlPreview,
  currentHubEpoch,
  isHubEpoch,
} from "../../state/connection";
import { resolveWorkspaceImageRef } from "../../state/linkRouter";
import { useMesh } from "../../state/store";
import { readWorkspaceFile } from "../../state/workspace";

export interface PreviewUrlState {
  url: string | null;
  failed: boolean;
}

export function usePreviewUrlState(
  content: string | null | undefined,
  type: string,
): PreviewUrlState {
  const [state, setState] = useState<PreviewUrlState>({ url: null, failed: false });
  useEffect(() => {
    if (content == null) {
      setState({ url: null, failed: false });
      return;
    }
    try {
      const data = type === "application/pdf" ? base64ToBytes(content) : content;
      const next = URL.createObjectURL(new Blob([data], { type }));
      setState({ url: next, failed: false });
      return () => URL.revokeObjectURL(next);
    } catch {
      setState({ url: null, failed: true });
    }
  }, [content, type]);
  return state;
}

export function usePreviewUrl(content: string | null | undefined, type: string) {
  return usePreviewUrlState(content, type).url;
}

function utf8ToBase64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

export interface HtmlPreviewResource {
  url: string;
  native: boolean;
  release: () => void;
}

const HTML_PREVIEW_BRIDGE_SCRIPT = [
  "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob: data: https:; style-src 'unsafe-inline' blob: data: https:; img-src data: blob: https:; font-src data: blob: https:; media-src data: blob: https:; connect-src data: blob:; worker-src blob:; child-src 'none'; form-action 'none'; base-uri 'none'; object-src 'none';\">",
  '<style data-mesh-preview-theme>:where(html[data-theme="dark"]:not([data-mesh-keep-light])){color-scheme:dark;background:#141518;color:#e4e4e7}:where(html[data-theme="light"]){color-scheme:light}:where(html[data-mesh-keep-light]){color-scheme:light;background:#ffffff;color:#18181b}</style>',
  '<script data-mesh-preview-bridge>(function(){"use strict";',
  "var p=window.parent,port=null,raf=0,lastX=-1,lastY=-1,restoring=false,restoreToken=0,curTheme=null;",
  "var EXT=/^https?:\\/\\//i;",
  "var BAD_LOCAL=/^(?:[a-z][a-z0-9+.-]*:|[/\\\\~])/i;",
  "var HAS_HIDDEN=/[\\u0000-\\u0008\\u000b\\u000c\\u000e-\\u001f\\u007f\\u061c\\u200b-\\u200f\\u202a-\\u202e\\u2060-\\u2069\\ufeff]/;",
  "var STRIP_HIDDEN=/[\\u0000-\\u001f\\u007f\\u061c\\u200b-\\u200f\\u202a-\\u202e\\u2060-\\u2069\\ufeff]/g;",
  "var mediaBackup=typeof WeakMap==='function'?new WeakMap():null;",
  'function clean(v){return String(v||"").replace(STRIP_HIDDEN,"").trim();}',
  "function parseRgb(c){var m=/rgba?\\(\\s*(\\d+(?:\\.\\d+)?)\\s*,\\s*(\\d+(?:\\.\\d+)?)\\s*,\\s*(\\d+(?:\\.\\d+)?)(?:\\s*,\\s*(\\d+(?:\\.\\d+)?))?\\s*\\)/i.exec(c||'');if(!m)return null;return{r:+m[1],g:+m[2],b:+m[3],a:m[4]===undefined?1:+m[4]};}",
  "function lum(rgb){function ch(v){var s=v/255;return s<=0.03928?s/12.92:Math.pow((s+0.055)/1.055,2.4);}return 0.2126*ch(rgb.r)+0.7152*ch(rgb.g)+0.0722*ch(rgb.b);}",
  "function walkMedia(list,t){if(!list||!mediaBackup)return;for(var i=0;i<list.length;i++){var r=list[i];if(r.cssRules){walkMedia(r.cssRules,t);}if(r.media){var orig=mediaBackup.get(r);if(orig===undefined){orig=r.media.mediaText;if(orig.indexOf('prefers-color-scheme')===-1)continue;mediaBackup.set(r,orig);}var next=orig.replace(/\\(\\s*prefers-color-scheme\\s*:\\s*dark\\s*\\)/gi,t==='dark'?'all':'not all').replace(/\\(\\s*prefers-color-scheme\\s*:\\s*light\\s*\\)/gi,t==='light'?'all':'not all');if(r.media.mediaText!==next)r.media.mediaText=next;}}}",
  "function syncMedia(t){try{var ss=document.styleSheets;for(var i=0;i<ss.length;i++){try{walkMedia(ss[i].cssRules,t);}catch(_){}}}catch(_){}}",
  "function hasAuthorColorRule(){try{var ss=document.styleSheets;for(var i=0;i<ss.length;i++){if(ss[i].ownerNode&&ss[i].ownerNode.hasAttribute&&ss[i].ownerNode.hasAttribute('data-mesh-preview-theme'))continue;var rs;try{rs=ss[i].cssRules;}catch(_){continue;}if(!rs)continue;for(var j=0;j<rs.length;j++){var st=rs[j].style;if(st&&st.color)return true;}}}catch(_){}return false;}",
  "function syncContrast(t){var d=document.documentElement,b=document.body;if(t!=='dark'||!b){d.removeAttribute('data-mesh-keep-light');return;}var had=d.hasAttribute('data-mesh-keep-light');d.setAttribute('data-mesh-keep-light','1');var hb=parseRgb(getComputedStyle(d).backgroundColor),bb=parseRgb(getComputedStyle(b).backgroundColor),hasBg=(hb&&hb.a>0.05)||(bb&&bb.a>0.05),bc=parseRgb(getComputedStyle(b).color),hasCol=!!(b.style&&b.style.color)||hasAuthorColorRule();if(!hasBg&&hasCol&&bc&&lum(bc)<0.4){d.style.colorScheme='light';return;}if(!had)d.removeAttribute('data-mesh-keep-light');d.style.colorScheme='dark';}",
  'function applyTheme(t){if(t!=="dark"&&t!=="light")return;curTheme=t;var d=document.documentElement;d.setAttribute("data-theme",t);d.style.colorScheme=t;syncMedia(t);syncContrast(t);}',
  'if(document.readyState==="loading"){document.addEventListener("DOMContentLoaded",function(){if(curTheme){syncMedia(curTheme);syncContrast(curTheme);}},{once:true});}',
  'function post(m){try{if(port){port.postMessage(m);return;}if(p&&p!==window&&m.type!=="mesh-preview-local-link")p.postMessage(m,"*");}catch(_){}}',
  'function scrollToPos(x,y){try{window.scrollTo({left:x,top:y,behavior:"auto"});}catch(_){window.scrollTo(x,y);}}',
  'function reportScroll(){raf=0;if(restoring)return;var x=window.scrollX||0,y=window.scrollY||0;if(x===lastX&&y===lastY)return;lastX=x;lastY=y;post({type:"mesh-preview-scroll",x:x,y:y});}',
  'window.addEventListener("scroll",function(){if(!raf&&!restoring)raf=window.requestAnimationFrame(reportScroll);},{passive:true});',
  'function handleHostMsg(d){if(!d||typeof d!=="object")return;',
  'if(d.type==="mesh-preview-theme"){applyTheme(d.theme);}',
  'else if(d.type==="mesh-preview-restore-scroll"){var x=Number(d.x),y=Number(d.y);if(!isFinite(x)||!isFinite(y))return;var tok=++restoreToken;restoring=true;var tries=0;function step(){if(tok!==restoreToken)return;tries+=1;scrollToPos(x,y);var sh=document.documentElement?document.documentElement.scrollHeight:0;if(tries<6&&sh<y+1){window.requestAnimationFrame(step);return;}lastX=window.scrollX||0;lastY=window.scrollY||0;restoring=false;post({type:"mesh-preview-scroll-restored"});}window.requestAnimationFrame(step);}',
  "}",
  'window.addEventListener("message",function(e){if(e.source!==p)return;var d=e.data;if(!d||typeof d!=="object")return;',
  'if(d.type==="mesh-preview-init-port"){if(typeof e.stopImmediatePropagation==="function")e.stopImmediatePropagation();if(!port&&e.ports&&e.ports[0]){port=e.ports[0];port.onmessage=function(pe){handleHostMsg(pe.data);};if(d.theme)applyTheme(d.theme);}return;}',
  "handleHostMsg(d);",
  "},true);",
  'function readHref(el){var v=el.getAttribute("href");if(v!==null)return v;v=el.getAttribute("xlink:href");if(v!==null)return v;return typeof el.getAttributeNS==="function"?el.getAttributeNS("http://www.w3.org/1999/xlink","href"):null;}',
  'function isNav(n){if(!n||n.nodeType!==1)return false;var t=String(n.localName||n.tagName||"").toLowerCase();return t==="a"||t==="area";}',
  'function findLink(e){if(typeof e.composedPath==="function"){var path=e.composedPath();for(var i=0;i<path.length;i++){if(isNav(path[i])&&readHref(path[i])!==null)return path[i];}}var el=e.target;if(el&&el.nodeType!==1)el=el.parentElement;return el&&typeof el.closest==="function"?el.closest("a,area"):null;}',
  "function isSameOriginAnchor(el){try{var base=new URL(document.baseURI||location.href);return base.href===location.href;}catch(_){return false;}}",
  'function interceptNav(e){var a=findLink(e);if(!a)return;var rawAttr=readHref(a);if(rawAttr===null)return;var raw=clean(rawAttr);if(HAS_HIDDEN.test(rawAttr)){e.preventDefault();e.stopPropagation();post({type:"mesh-preview-blocked-link",href:raw});return;}if(raw.charAt(0)==="#"){if(isSameOriginAnchor(a))return;e.preventDefault();e.stopPropagation();post({type:"mesh-preview-blocked-link",href:raw});return;}if(!raw){e.preventDefault();return;}e.preventDefault();e.stopPropagation();if(EXT.test(raw)){post({type:"mesh-preview-external-link",href:raw});}else if(e.isTrusted&&!BAD_LOCAL.test(raw)){post({type:"mesh-preview-local-link",href:raw});}else{post({type:"mesh-preview-blocked-link",href:raw});}}',
  'window.addEventListener("click",interceptNav,true);',
  'window.addEventListener("auxclick",function(e){if(e.button===1)interceptNav(e);},true);',
  'function forwardShortcut(e){var k=String(e.key||""),lo=k.toLowerCase(),mod=!!(e.metaKey||e.ctrlKey);var isEsc=k==="Escape"&&!mod&&!e.altKey&&!e.defaultPrevented;var isMod=mod&&!e.shiftKey&&((!e.altKey&&lo==="k")||(e.altKey&&lo==="e"));if(!isEsc&&!isMod)return;post({type:"mesh-preview-shortcut",key:k,code:String(e.code||""),metaKey:!!e.metaKey,ctrlKey:!!e.ctrlKey,altKey:!!e.altKey,shiftKey:!!e.shiftKey});}',
  'window.addEventListener("keydown",forwardShortcut,false);',
  'var openGuard=function(url){var rawAttr=String(url||""),raw=clean(rawAttr);if(!HAS_HIDDEN.test(rawAttr)&&EXT.test(raw)){post({type:"mesh-preview-external-link",href:raw});}else{post({type:"mesh-preview-blocked-link",href:raw});}return null;};',
  'try{Object.defineProperty(window,"open",{value:openGuard,writable:false,configurable:false});}catch(_){try{window.open=openGuard;}catch(__){}}',
  "})();</script>",
].join("");

function isAsciiWs(ch: string | undefined): boolean {
  return ch === " " || ch === "\t" || ch === "\n" || ch === "\r" || ch === "\f";
}

function findCommentEnd(html: string, start: number): number | null {
  for (let i = start; i + 2 < html.length; i += 1) {
    if (html.startsWith("-->", i)) return i + 3;
    if (html.startsWith("--!>", i)) return i + 4;
  }
  return null;
}

function skipWsAndComments(html: string, start: number): number {
  let pos = start;
  while (pos < html.length) {
    while (pos < html.length && isAsciiWs(html[pos])) pos += 1;
    if (html.startsWith("<?", pos)) {
      const gt = html.indexOf(">", pos + 2);
      if (gt < 0) return html.length;
      pos = gt + 1;
      continue;
    }
    if (!html.startsWith("<!--", pos)) return pos;
    const body = pos + 4;
    if (html.startsWith(">", body)) pos = body + 1;
    else if (html.startsWith("->", body)) pos = body + 2;
    else {
      const end = findCommentEnd(html, body);
      if (end === null) return html.length;
      pos = end;
    }
  }
  return pos;
}

function matchDoctype(html: string, pos: number): number | null {
  if (html.length - pos < 9 || html.slice(pos, pos + 9).toLowerCase() !== "<!doctype") return null;
  const gt = html.indexOf(">", pos + 9);
  return gt < 0 ? null : gt + 1;
}

function matchOpenTag(html: string, pos: number, name: string): number | null {
  if (html[pos] !== "<" || html.length - pos <= name.length + 1) return null;
  if (html.slice(pos + 1, pos + 1 + name.length).toLowerCase() !== name) return null;
  const boundary = html[pos + 1 + name.length];
  if (!isAsciiWs(boundary) && boundary !== "/" && boundary !== ">") return null;
  type AttrState = "beforeName" | "name" | "afterName" | "beforeValue" | "quoted" | "unquoted";
  let state: AttrState = "beforeName";
  let quote = "";
  for (let i = pos + 1 + name.length; i < html.length; i += 1) {
    const ch = html[i]!;
    if (state === "quoted") {
      if (ch === quote) {
        quote = "";
        state = "beforeName";
      }
      continue;
    }
    if (ch === ">") return i + 1;
    if (state === "beforeName") {
      if (!isAsciiWs(ch) && ch !== "/") state = "name";
    } else if (state === "name") {
      if (isAsciiWs(ch)) state = "afterName";
      else if (ch === "=") state = "beforeValue";
      else if (ch === "/") state = "beforeName";
    } else if (state === "afterName") {
      if (ch === "=") state = "beforeValue";
      else if (ch === "/") state = "beforeName";
      else if (!isAsciiWs(ch)) state = "name";
    } else if (state === "beforeValue") {
      if (isAsciiWs(ch)) continue;
      if (ch === '"' || ch === "'") {
        quote = ch;
        state = "quoted";
      } else {
        state = "unquoted";
      }
    } else if (isAsciiWs(ch)) {
      state = "beforeName";
    }
  }
  return null;
}

function findBridgeInsertPos(html: string): number {
  let pos = html.startsWith("\uFEFF") ? 1 : 0;
  let insertAt = pos;
  pos = skipWsAndComments(html, pos);
  const afterDoctype = matchDoctype(html, pos);
  if (afterDoctype !== null) {
    insertAt = afterDoctype;
    pos = skipWsAndComments(html, afterDoctype);
  }
  const afterHtml = matchOpenTag(html, pos, "html");
  if (afterHtml !== null) {
    insertAt = afterHtml;
    pos = skipWsAndComments(html, afterHtml);
  }
  const afterHead = matchOpenTag(html, pos, "head");
  if (afterHead !== null) insertAt = afterHead;
  return insertAt;
}

/** 将与 `meshpreview://` 一致的轻量桥接脚本注入 Blob HTML 头部，确保外链门控、主题同步与滚动保留全链路生效。 */
export function injectPreviewBridge(html: string): string {
  const insertAt = findBridgeInsertPos(html);
  return `${html.slice(0, insertAt)}${HTML_PREVIEW_BRIDGE_SCRIPT}${html.slice(insertAt)}`;
}

/** 同步构造 UTF-8 HTML Blob 预览资源（纯网页与测试环境零延迟回落，同步注入安全外链/主题/滚动桥接脚本）。 */
export function createBlobHtmlPreview(html: string): HtmlPreviewResource | null {
  try {
    const blobUrl = URL.createObjectURL(
      new Blob([injectPreviewBridge(html)], { type: "text/html;charset=utf-8" }),
    );
    let released = false;
    return {
      url: blobUrl,
      native: false,
      release: () => {
        if (released) return;
        released = true;
        URL.revokeObjectURL(blobUrl);
      },
    };
  } catch {
    return null;
  }
}

/** 申请一份隔离 HTML 预览资源：原生端优先走 `meshpreview://` 协议，失败或纯网页自动回落 UTF-8 Blob URL。 */
export async function acquireHtmlPreview(html: string): Promise<HtmlPreviewResource | null> {
  if (!canNativeHtmlPreview()) {
    return createBlobHtmlPreview(html);
  }
  try {
    const native = await createNativeHtmlPreview(html);
    if (native) {
      let released = false;
      return {
        url: native.url,
        native: true,
        release: () => {
          if (released) return;
          released = true;
          native.release();
        },
      };
    }
  } catch {
    // 原生协议注册失败时安全回落 UTF-8 Blob URL。
  }
  return createBlobHtmlPreview(html);
}

const IMAGE_CACHE_MAX = 48;

function rememberImage(cache: Map<string, string | null>, key: string, url: string | null) {
  if (!cache.has(key) && cache.size >= IMAGE_CACHE_MAX) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  cache.set(key, url);
}

export function useMarkdownImages(
  hubId: string | null,
  sessionId: string,
  path: string,
  refreshTick: number,
) {
  return useMemo(() => {
    // 每次刷新都创建独立缓存；迟到的旧请求只可能写回自己的旧缓存。
    const cache = new Map<string, string | null>();
    return async (src: string): Promise<string | null> => {
      const target = resolveWorkspaceImageRef(src, path);
      if (!target || useMesh.getState().hubId !== hubId) return null;
      if (cache.has(target)) return cache.get(target) ?? null;
      const epoch = currentHubEpoch();
      try {
        const res = await readWorkspaceFile(sessionId, target);
        if (!isHubEpoch(epoch)) return null;
        const url =
          res.mime_type && res.data_base64 && res.mime_type.startsWith("image/")
            ? `data:${res.mime_type};base64,${res.data_base64}`
            : res.mime_type === "image/svg+xml" && !res.truncated && res.content
              ? `data:image/svg+xml;base64,${utf8ToBase64(res.content)}`
              : null;
        rememberImage(cache, target, url);
        return url;
      } catch {
        return null;
      }
    };
  }, [hubId, sessionId, path, refreshTick]);
}
