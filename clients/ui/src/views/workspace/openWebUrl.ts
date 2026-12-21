// 在宿主机受控 Chrome 新开标签并切至右侧网页实况：供进程监听端口一键打开本地预览使用。

import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo } from "../../state/types";
import { getWebSyncGen, isWebTargetClosing, syncWebTabs } from "../../state/ui";
import { createWebTab, ensureWebBrowser, listCdpTargets } from "../../state/workspace";

/** 在当前会话的宿主机浏览器中打开指定本地 URL 并切换至对应网页标签。 */
export async function openLocalUrlInWebTab(sessionId: string, url: string): Promise<boolean> {
  const epoch = currentHubEpoch();
  const startGen = getWebSyncGen(sessionId);
  const stillValid = () =>
    isHubEpoch(epoch) &&
    useMesh.getState().connection.state === "connected" &&
    startGen === getWebSyncGen(sessionId);

  try {
    const info = await ensureWebBrowser(sessionId);
    if (!stillValid() || info.port <= 0) return false;
    const created = await createWebTab(info.port, sessionId, url);
    if (!stillValid()) return false;
    const liveTargets = await listCdpTargets(info.port, sessionId).catch(() => null);
    if (!stillValid()) return false;
    const existing = useMesh.getState().panels[sessionId]?.tabs ?? [];
    const baseTargets: CdpTargetInfo[] =
      liveTargets ?? existing.map((t) => t.cdpTarget).filter((t): t is CdpTargetInfo => Boolean(t));
    const visible = baseTargets.filter((t) => !isWebTargetClosing(sessionId, t.id));
    const merged = visible.some((t) => t.id === created.id) ? visible : [...visible, created];
    syncWebTabs(sessionId, info.port, merged, created.id, startGen, Boolean(info.headed));
    return true;
  } catch (err) {
    if (isHubEpoch(epoch)) reportError(err);
    return false;
  }
}
