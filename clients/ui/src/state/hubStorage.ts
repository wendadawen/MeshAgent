// Hub 存储空间查询与一键瘦身 RPC 封装。

import type { HubStorageCleanupResult, HubStorageStats } from "../protocol";
import { expectReply, invoke } from "./rpc";

/** 查询当前 Hub 数据目录各分类磁盘占用统计。 */
export async function loadHubStorage(): Promise<HubStorageStats> {
  const reply = expectReply(await invoke({ type: "get_hub_storage" }), "hub_storage");
  return {
    db_bytes: reply.db_bytes,
    browser_cache_bytes: reply.browser_cache_bytes,
    browser_output_bytes: reply.browser_output_bytes,
    logs_bytes: reply.logs_bytes,
    other_bytes: reply.other_bytes,
    total_bytes: reply.total_bytes,
  };
}

/** 执行 Hub 存储一键瘦身（清理安全缓存、快照与僵尸会话并压缩数据库）。 */
export async function cleanupHubStorage(): Promise<HubStorageCleanupResult> {
  const reply = expectReply(await invoke({ type: "cleanup_hub_storage" }), "hub_storage_cleanup");
  return {
    reclaimed_bytes: reply.reclaimed_bytes,
    purged_zombie_sessions: reply.purged_zombie_sessions,
    storage: reply.storage,
  };
}
