// 移动端/远端只读查看桌面端内置浏览器画面的状态层 RPC 封装。

import type { RemoteBrowserSnapshot } from "../protocol";
import { invoke } from "./connection";
import { expectReply } from "./rpc";

export interface RemoteBrowserSnapshotQuery {
  tabId?: string;
  maxWidth?: number;
  quality?: number;
}

export async function fetchRemoteBrowserSnapshot(
  sessionId: string,
  opts: RemoteBrowserSnapshotQuery = {},
): Promise<RemoteBrowserSnapshot> {
  const reply = await invoke({
    type: "web_remote_snapshot",
    session_id: sessionId,
    ...(opts.tabId ? { tab_id: opts.tabId } : {}),
    ...(opts.maxWidth !== undefined ? { max_width: opts.maxWidth } : {}),
    ...(opts.quality !== undefined ? { quality: opts.quality } : {}),
  });
  const { type: _, ...snapshot } = expectReply(reply, "web_remote_snapshot");
  return snapshot;
}
