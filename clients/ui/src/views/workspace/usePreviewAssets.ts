// 文件预览资源：按内容管理 Blob 与原生隔离 HTML 预览生命周期，按预览作用域隔离 Markdown 插图缓存。
import { useEffect, useMemo, useState } from "react";
import { base64ToBytes } from "../../state/bytes";
import {
  canNativeHtmlPreview,
  createNativeHtmlPreview,
  currentHubEpoch,
  isHubEpoch,
} from "../../state/connection";
import { resolveWorkspaceImageRef } from "../../state/linkRouter";
import { useMesh } from "../../state/store";
import { readWorkspaceFile } from "../../state/workspace";

export function usePreviewUrl(content: string | null | undefined, type: string) {
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    if (content == null) {
      setUrl(null);
      return;
    }
    try {
      const data = type === "application/pdf" ? base64ToBytes(content) : content;
      const next = URL.createObjectURL(new Blob([data], { type }));
      setUrl(next);
      return () => URL.revokeObjectURL(next);
    } catch {
      setUrl(null);
    }
  }, [content, type]);
  return url;
}

export interface HtmlPreviewResource {
  url: string;
  native: boolean;
  release: () => void;
}

/** 同步构造 UTF-8 HTML Blob 预览资源（纯网页与测试环境零延迟回落）。 */
export function createBlobHtmlPreview(html: string): HtmlPreviewResource | null {
  try {
    const blobUrl = URL.createObjectURL(new Blob([html], { type: "text/html;charset=utf-8" }));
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

/** 为独立 HTML 预览生成隔离 URL：桌面/移动端优先走独立源 `meshpreview` 协议，纯网页与测试环境同步回落 UTF-8 Blob URL。 */
export function useHtmlPreviewUrl(html: string | null | undefined): string | null {
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    if (html == null) {
      setUrl(null);
      return;
    }
    if (!canNativeHtmlPreview()) {
      const resource = createBlobHtmlPreview(html);
      setUrl(resource?.url ?? null);
      return () => resource?.release();
    }
    let disposed = false;
    let release: (() => void) | null = null;
    setUrl(null);
    void acquireHtmlPreview(html).then((resource) => {
      if (disposed) {
        resource?.release();
        return;
      }
      if (resource) {
        release = resource.release;
        setUrl(resource.url);
      } else {
        setUrl(null);
      }
    });
    return () => {
      disposed = true;
      release?.();
      release = null;
    };
  }, [html]);
  return url;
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
              ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(res.content)}`
              : null;
        rememberImage(cache, target, url);
        return url;
      } catch {
        return null;
      }
    };
  }, [hubId, sessionId, path, refreshTick]);
}
