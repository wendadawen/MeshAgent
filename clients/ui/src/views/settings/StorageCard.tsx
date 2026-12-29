// Hub 服务页的「存储空间」卡片：展示数据目录分项占用并提供安全的一键瘦身操作。

import { useCallback, useEffect, useRef, useState } from "react";
import { Button } from "../../components/controls";
import { useMountedRef } from "../../components/asyncHooks";
import { formatBytes } from "../../lib/format";
import type { HubStorageStats } from "../../protocol";
import { cleanupHubStorage, loadHubStorage } from "../../state/hubStorage";
import { currentHubEpoch, isHubEpoch } from "../../state/rpc";
import { reportError } from "../../state/errors";
import { toast, useMesh } from "../../state/store";
import { useHubActionLock } from "../hooks";
import { Card, Group, Row, Value } from "./parts";

const CLEANUP_HINT = "仅清理缓存与网页快照并压缩数据库，保留对话与网页登录态";

function formatBreakdown(stats: HubStorageStats): string {
  return [
    `数据库 ${formatBytes(stats.db_bytes)}`,
    `浏览器缓存 ${formatBytes(stats.browser_cache_bytes)}`,
    `网页快照 ${formatBytes(stats.browser_output_bytes)}`,
    `日志 ${formatBytes(stats.logs_bytes)}`,
    `附件及其他 ${formatBytes(stats.other_bytes)}`,
  ].join(" · ");
}

function cleanupToastText(reclaimedBytes: number, purgedZombieSessions: number): string {
  const base =
    reclaimedBytes > 0 ? `已释放 ${formatBytes(reclaimedBytes)}` : "已完成清理，无多余缓存可释放";
  if (purgedZombieSessions > 0) {
    return `${base} · 清理 ${purgedZombieSessions} 条无效会话`;
  }
  return base;
}

export function StorageCard(props: { online: boolean }) {
  const { online } = props;
  const hubId = useMesh((s) => s.hubId);
  const [stats, setStats] = useState<HubStorageStats | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const reqSeqRef = useRef(0);
  const mountedRef = useMountedRef();
  const cleanupLock = useHubActionLock<"cleanup">();

  const fetchStats = useCallback(() => {
    if (!online) return;
    const seq = (reqSeqRef.current += 1);
    const epoch = currentHubEpoch();
    setLoading(true);
    setLoadFailed(false);
    void loadHubStorage()
      .then((next) => {
        if (!mountedRef.current || reqSeqRef.current !== seq || !isHubEpoch(epoch)) return;
        setStats(next);
        setLoadFailed(false);
      })
      .catch((err) => {
        if (!mountedRef.current || reqSeqRef.current !== seq || !isHubEpoch(epoch)) return;
        setLoadFailed(true);
        reportError(err);
      })
      .finally(() => {
        if (mountedRef.current && reqSeqRef.current === seq) {
          setLoading(false);
        }
      });
  }, [online, mountedRef]);

  useEffect(() => {
    cleanupLock.reset();
  }, [hubId, cleanupLock.reset]);

  useEffect(() => {
    reqSeqRef.current += 1;
    setStats(null);
    setLoadFailed(false);
    setLoading(false);
    if (online) {
      fetchStats();
    }
  }, [hubId, online, fetchStats]);

  const handleCleanup = () => {
    if (!online || loading) return;
    void cleanupLock.run("cleanup", cleanupHubStorage, (res) => {
      // 使在途的旧查询回包失效，直接采纳瘦身返回的最新快照。
      reqSeqRef.current += 1;
      setLoading(false);
      setLoadFailed(false);
      setStats(res.storage);
      toast(cleanupToastText(res.reclaimed_bytes, res.purged_zombie_sessions));
    });
  };

  const cleaning = cleanupLock.busy;
  const subText = !online
    ? "连接 Hub 后可查看占用与清理"
    : loadFailed && !stats
      ? "读取存储占用失败"
      : stats
        ? formatBreakdown(stats)
        : loading
          ? "计算中…"
          : "—";

  return (
    <>
      <Group title="存储空间" />
      <Card>
        <Row label="总占用" sub={subText}>
          {loadFailed && !stats ? (
            <Button size="xs" disabled={!online || loading || cleaning} onClick={fetchStats}>
              重试
            </Button>
          ) : (
            <Value>{stats ? formatBytes(stats.total_bytes) : "—"}</Value>
          )}
        </Row>
        <Row label="一键瘦身" sub={CLEANUP_HINT}>
          <Button size="xs" disabled={!online || loading || cleaning} onClick={handleCleanup}>
            {cleaning ? "清理中…" : "一键瘦身"}
          </Button>
        </Row>
      </Card>
    </>
  );
}
