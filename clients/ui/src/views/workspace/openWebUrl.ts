// 在宿主机受控 Chrome 打开本地 URL 并切至右侧网页实况：复用已有同地址标签、清理冷启动空白页并防并发同步回跳。

import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo } from "../../state/types";
import {
  bumpWebSyncGen,
  finishWebTargetClosing,
  getWebSyncGen,
  isWebTargetClosing,
  markWebTargetClosing,
  syncWebTabs,
} from "../../state/ui";
import { closeCdpTab, createWebTab, ensureWebBrowser, listCdpTargets } from "../../state/workspace";
import { isBlankBrowserUrl } from "./webViewport";

function comparableLocalUrl(raw: string): string {
  try {
    const parsed = new URL(raw.trim());
    const pathname = parsed.pathname === "/" ? "" : parsed.pathname;
    return `${parsed.protocol}//${parsed.host}${pathname}${parsed.search}${parsed.hash}`.toLowerCase();
  } catch {
    return raw.trim().replace(/\/+$/, "").toLowerCase();
  }
}

/** 在当前会话的宿主机浏览器中打开指定本地 URL 并切换至对应网页标签。 */
export async function openLocalUrlInWebTab(sessionId: string, url: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  const startGen = getWebSyncGen(sessionId);
  const stillValid = () =>
    isHubEpoch(epoch) &&
    useMesh.getState().connection.state === "connected" &&
    startGen === getWebSyncGen(sessionId);

  try {
    const hadNoTabsBefore = (useMesh.getState().panels[sessionId]?.tabs.length ?? 0) === 0;
    const info = await ensureWebBrowser(sessionId);
    if (!stillValid() || info.port <= 0) return false;
    const headed = Boolean(info.headed);

    const beforeTargets = await listCdpTargets(info.port, sessionId).catch(() => info.targets);
    if (!stillValid()) return false;
    const beforeVisible = beforeTargets.filter((t) => !isWebTargetClosing(sessionId, t.id));
    const wantUrl = comparableLocalUrl(url);
    const matched = beforeVisible.find((t) => comparableLocalUrl(t.url) === wantUrl);
    if (matched) {
      const commitGen = bumpWebSyncGen(sessionId);
      syncWebTabs(sessionId, info.port, beforeVisible, matched.id, commitGen, headed);
      return true;
    }

    // 冷启动浏览器自带的唯一空白占位页，在打开目标端口后顺手清理，避免残留多余「新标签页」。
    const orphanBlank =
      hadNoTabsBefore && beforeVisible.length === 1 && isBlankBrowserUrl(beforeVisible[0]!.url)
        ? beforeVisible[0]!
        : null;

    const created = await createWebTab(info.port, sessionId, url);
    if (!stillValid()) return false;

    if (orphanBlank && orphanBlank.id !== created.id) {
      markWebTargetClosing(sessionId, orphanBlank.id);
      void closeCdpTab(info.port, orphanBlank.id, sessionId)
        .catch(() => undefined)
        .finally(() => finishWebTargetClosing(sessionId, orphanBlank.id));
    }

    const liveTargets = await listCdpTargets(info.port, sessionId).catch(() => null);
    if (!stillValid()) return false;
    const existing = useMesh.getState().panels[sessionId]?.tabs ?? [];
    const baseTargets: CdpTargetInfo[] =
      liveTargets ?? existing.map((t) => t.cdpTarget).filter((t): t is CdpTargetInfo => Boolean(t));
    const visible = baseTargets.filter(
      (t) =>
        !isWebTargetClosing(sessionId, t.id) &&
        (!orphanBlank || orphanBlank.id === created.id || t.id !== orphanBlank.id),
    );
    const merged = visible.some((t) => t.id === created.id) ? visible : [...visible, created];
    // 提交前递增代际，废止更早发起的并发 syncFromHub，彻底防止新开的网页标签被旧列表覆盖踢回「文件」。
    const commitGen = bumpWebSyncGen(sessionId);
    syncWebTabs(sessionId, info.port, merged, created.id, commitGen, headed);
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}
