// 轻量按需 Worktree 管理弹窗：创建隔离工作树并可选绑定当前空闲会话、查看列表与一键清理孤儿 Worktree。

import { memo, useCallback, useEffect, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { toast } from "../../state/store";
import type { WorktreeInfo } from "../../protocol";
import type { Session } from "../../state/types";
import {
  createWorktree,
  listWorktrees,
  pruneWorktrees,
  removeWorktree,
} from "../../state/workspace";
import styles from "./WorktreeDialog.module.css";

export const WorktreeDialog = memo(function WorktreeDialog(props: {
  session: Session;
  currentBranch: string | null;
  onClose: () => void;
  onCreated?: (info: WorktreeInfo, bound: boolean) => void;
}) {
  const { session, currentBranch, onClose, onCreated } = props;
  const [items, setItems] = useState<WorktreeInfo[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [branchName, setBranchName] = useState("");
  const [baseRef, setBaseRef] = useState(currentBranch ?? "");
  const isBusySession = session.status === "running" || session.status === "waiting_approval";
  const [bindSession, setBindSession] = useState(!session.parent_id && !isBusySession);

  const reload = useCallback(async () => {
    setLoading(true);
    try {
      const list = await listWorktrees(session.id);
      setItems(list);
    } catch (err) {
      reportError(err);
    } finally {
      setLoading(false);
    }
  }, [session.id]);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const handleCreate = async () => {
    setBusy(true);
    try {
      const shouldBind = bindSession && !session.parent_id && !isBusySession;
      const info = await createWorktree(
        session.id,
        branchName.trim() || null,
        baseRef.trim() || null,
        shouldBind,
      );
      toast(
        shouldBind
          ? `已创建并切换至隔离 Worktree（${info.branch ?? "新分支"}）`
          : `已创建隔离 Worktree（${info.branch ?? "新分支"}）`,
        "check",
      );
      setBranchName("");
      onCreated?.(info, shouldBind);
      await reload();
    } catch (err) {
      reportError(err);
    } finally {
      setBusy(false);
    }
  };

  const handleRemove = async (wt: WorktreeInfo) => {
    setBusy(true);
    try {
      const res = await removeWorktree(session.id, wt.path);
      if (res.removed) {
        toast("已清理托管 Worktree", "check");
        await reload();
      } else {
        toast(res.reason || "未能删除该 Worktree", "alert");
      }
    } catch (err) {
      reportError(err);
    } finally {
      setBusy(false);
    }
  };

  const handlePrune = async () => {
    setBusy(true);
    try {
      const res = await pruneWorktrees(session.id);
      if (res.removed.length > 0) {
        toast(`已清理 ${res.removed.length} 个孤儿 Worktree`, "check");
      } else if (res.skipped.length > 0) {
        toast(`跳过 ${res.skipped.length} 个使用中或有改动的 Worktree`, "alert");
      } else {
        toast("没有可清理的孤儿 Worktree", "check");
      }
      await reload();
    } catch (err) {
      reportError(err);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      className={styles.backdrop}
      role="dialog"
      aria-modal="true"
      aria-label="隔离 Worktree 管理"
    >
      <div className={styles.card}>
        <div className={styles.head}>
          <span className={styles.title}>Worktree 隔离与清理</span>
          <IconButton title="关闭" onClick={onClose}>
            <Icon name="x" size={14} />
          </IconButton>
        </div>

        <div className={styles.section}>
          <div className={styles.fieldRow}>
            <input
              type="text"
              className={styles.input}
              placeholder="新分支名（留空自动生成 wt-xxxxxxxx）"
              value={branchName}
              onChange={(e) => setBranchName(e.target.value)}
            />
            <input
              type="text"
              className={styles.inputShort}
              placeholder="基线（默认 HEAD）"
              value={baseRef}
              onChange={(e) => setBaseRef(e.target.value)}
            />
          </div>
          <label className={styles.checkRow}>
            <input
              type="checkbox"
              checked={bindSession && !session.parent_id && !isBusySession}
              disabled={Boolean(session.parent_id) || isBusySession}
              onChange={(e) => setBindSession(e.target.checked)}
            />
            <span>
              创建后立即将当前会话工作目录切换至该 Worktree
              {isBusySession ? "（会话运行中不可切换）" : ""}
            </span>
          </label>
          <div className={styles.actions}>
            <Button size="xs" variant="primary" disabled={busy} onClick={() => void handleCreate()}>
              创建隔离 Worktree
            </Button>
            <Button size="xs" disabled={busy} onClick={() => void handlePrune()}>
              清理孤儿 Worktree
            </Button>
          </div>
        </div>

        <div className={styles.list}>
          {loading ? (
            <div className={styles.empty}>正在读取 Worktree…</div>
          ) : items.length === 0 ? (
            <div className={styles.empty}>暂无 Worktree</div>
          ) : (
            items.map((wt) => (
              <div key={wt.path} className={styles.item}>
                <div className={styles.itemMain}>
                  <div className={styles.itemTop}>
                    <span className={styles.branch}>{wt.branch ?? wt.head_sha ?? "游离 HEAD"}</span>
                    {wt.is_main ? <span className={styles.chip}>主工作区</span> : null}
                    {wt.is_managed ? <span className={styles.chip}>托管</span> : null}
                    {wt.dirty ? <span className={styles.chipWarn}>有改动</span> : null}
                    {wt.active_sessions > 0 ? (
                      <span className={styles.chip}>{wt.active_sessions} 个会话</span>
                    ) : null}
                  </div>
                  <div className={styles.path} title={wt.path}>
                    {wt.path}
                  </div>
                </div>
                {wt.is_managed && !wt.is_main ? (
                  <Button
                    size="xs"
                    disabled={busy || wt.dirty || wt.active_sessions > 0}
                    title={
                      wt.active_sessions > 0
                        ? "仍有未归档会话使用中"
                        : wt.dirty
                          ? "存在未提交改动，已保护拒删"
                          : "安全删除此托管 Worktree"
                    }
                    onClick={() => void handleRemove(wt)}
                  >
                    清理
                  </Button>
                ) : null}
              </div>
            ))
          )}
        </div>
      </div>
    </div>
  );
});
