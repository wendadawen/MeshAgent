// 文件预览资源：按内容管理 Blob 生命周期，按预览作用域隔离 Markdown 插图缓存。
import { useEffect, useMemo, useState } from "react";
import { base64ToBytes } from "../../state/bytes";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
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
