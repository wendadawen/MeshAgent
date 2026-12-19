// 轻量按需 Worktree 管理弹窗：复用 Portal Dialog 渲染，直读实时会话状态，支持创建隔离工作树、绑定空闲会话与一键清理孤儿 Worktree。

import { memo, useCallback, useEffect, useRef, useState } from "react";
import { Button } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { reportError } from "../../state/errors";
import { useSession } from "../../state/selectors";
import { toast } from "../../state/store";
import type { WorktreeInfo } from "../../protocol";
import {
  createWorktree,
  listWorktrees,
  pruneWorktrees,
  removeWorktree,
} from "../../state/workspace";
import { useModalBack } from "../hooks";
import layout from "../../components/layout.module.css";
import styles from "./WorktreeDialog.module.css";
import chrome from "./workspaceChrome.module.css";

export const WorktreeDialog = memo(function WorktreeDialog(props: {
  sessionId: string;
  currentBranch: string | null;
  onClose: () => void;
}) {
  const { sessionId, currentBranch, onClose } = props;
  const session = useSession(sessionId);
  useModalBack(onClose);

  const [items, setItems] = useState<WorktreeInfo[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [branchName, setBranchName] = useState("");
  const [baseRef, setBaseRef] = useState(currentBranch ?? "");
  const isBusySession = session?.status === "running" || session?.status === "waiting_approval";
  const isChildSession = Boolean(session?.parent_id);
  const canBind = Boolean(session) && !isChildSession && !isBusySession;
  const [bindSession, setBindSession] = useState(true);

  const mountedRef = useRef(true);
  const sessionIdRef = useRef(sessionId);
  sessionIdRef.current = sessionId;
  const listReqSeqRef = useRef(0);
  const opReqSeqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      listReqSeqRef.current += 1;
      opReqSeqRef.current += 1;
    };
  }, []);

  const isCurrentList = (sid: string, seq: number) =>
    mountedRef.current && sessionIdRef.current === sid && listReqSeqRef.current === seq;
  const isCurrentOp = (sid: string, seq: number) =>
    mountedRef.current && sessionIdRef.current === sid && opReqSeqRef.current === seq;

  const reload = useCallback(async () => {
    const sid = sessionId;
    const seq = (listReqSeqRef.current += 1);
    setLoading(true);
    try {
      const list = await listWorktrees(sid);
      if (isCurrentList(sid, seq)) setItems(list);
    } catch (err) {
      if (isCurrentList(sid, seq)) reportError(err);
    } finally {
      if (isCurrentList(sid, seq)) setLoading(false);
    }
  }, [sessionId]);

  useEffect(() => {
    setItems([]);
    setBusy(false);
    setBaseRef(currentBranch ?? "");
    opReqSeqRef.current += 1;
    void reload();
  }, [reload, currentBranch]);

  const handleCreate = async () => {
    const sid = sessionId;
    const seq = (opReqSeqRef.current += 1);
    setBusy(true);
    try {
      const shouldBind = bindSession && canBind;
      const info = await createWorktree(
        sid,
        branchName.trim() || null,
        baseRef.trim() || null,
        shouldBind,
      );
      if (!isCurrentOp(sid, seq)) return;
      toast(
        shouldBind
          ? `已创建并切换至隔离 Worktree（${info.branch ?? "新分支"}）`
          : `已创建隔离 Worktree（${info.branch ?? "新分支"}）`,
        "check",
      );
      setBranchName("");
      await reload();
    } catch (err) {
      if (isCurrentOp(sid, seq)) reportError(err);
    } finally {
      if (isCurrentOp(sid, seq)) setBusy(false);
    }
  };

  const handleRemove = async (wt: WorktreeInfo) => {
    const sid = sessionId;
    const seq = (opReqSeqRef.current += 1);
    setBusy(true);
    try {
      const res = await removeWorktree(sid, wt.path);
      if (!isCurrentOp(sid, seq)) return;
      if (res.removed) {
        toast("已清理托管 Worktree", "check");
        await reload();
      } else {
        toast(res.reason || "未能删除该 Worktree", "alert");
      }
    } catch (err) {
      if (isCurrentOp(sid, seq)) reportError(err);
    } finally {
      if (isCurrentOp(sid, seq)) setBusy(false);
    }
  };

  const handlePrune = async () => {
    const sid = sessionId;
    const seq = (opReqSeqRef.current += 1);
    setBusy(true);
    try {
      const res = await pruneWorktrees(sid);
      if (!isCurrentOp(sid, seq)) return;
      if (res.removed.length > 0) {
        toast(`已清理 ${res.removed.length} 个孤儿 Worktree`, "check");
      } else if (res.skipped.length > 0) {
        toast(`跳过 ${res.skipped.length} 个使用中或有改动的 Worktree`, "alert");
      } else {
        toast("没有可清理的孤儿 Worktree", "check");
      }
      await reload();
    } catch (err) {
      if (isCurrentOp(sid, seq)) reportError(err);
    } finally {
      if (isCurrentOp(sid, seq)) setBusy(false);
    }
  };

  return (
    <Dialog title="隔离 Worktree 管理" onClose={onClose}>
      <div className={styles.body}>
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
              checked={bindSession && canBind}
              disabled={!canBind}
              onChange={(e) => setBindSession(e.target.checked)}
            />
            <span>
              创建后立即将当前会话工作目录切换至该 Worktree
              {isBusySession ? "（会话运行中不可切换）" : ""}
            </span>
          </label>
          <div className={chrome.actionsEnd}>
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
            <div className={chrome.paneEmpty}>正在读取 Worktree…</div>
          ) : items.length === 0 ? (
            <div className={chrome.paneEmpty}>暂无 Worktree</div>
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
                  <div className={`${layout.truncate} ${styles.path}`} title={wt.path}>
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
    </Dialog>
  );
});
