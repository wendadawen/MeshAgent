// 同代际、同父会话共享一个请求。请求期间的新脏标记只追加一轮补取，失败时保留脏位并退避。
import { commitCollabSnapshot } from "./collaboration";
import { currentHubEpoch, invoke, isHubEpoch } from "./rpc";
import { useMesh } from "./store";

interface Refresh {
  version: number;
  failures: number;
  task?: Promise<void>;
  timer?: number;
}
const refreshes = new Map<string, Refresh>();

export function clearCollabRefreshes() {
  for (const r of refreshes.values()) window.clearTimeout(r.timer);
  refreshes.clear();
}

export function refreshCollabIfDirty(parentId: string, expectedEpoch?: number): Promise<void> {
  const epoch = expectedEpoch ?? currentHubEpoch();
  const hubId = useMesh.getState().hubId;
  const key = `${epoch}:${parentId}`;
  const existing = refreshes.get(key);
  const online = () =>
    isHubEpoch(epoch) &&
    useMesh.getState().hubId === hubId &&
    useMesh.getState().connection.state === "connected";
  if (
    !hubId ||
    !online() ||
    existing?.timer !== undefined ||
    !useMesh.getState().collabDirty[parentId]
  ) {
    return existing?.task ?? Promise.resolve();
  }
  const slot: Refresh = existing ?? { version: 0, failures: 0 };
  refreshes.set(key, slot);
  const current = () => refreshes.get(key) === slot && online();
  const claimDirty = () => {
    if (!useMesh.getState().collabDirty[parentId]) return;
    slot.version++;
    useMesh.setState((s) => {
      const { [parentId]: _dirty, ...rest } = s.collabDirty;
      return { collabDirty: rest };
    });
  };
  claimDirty();
  if (slot.task) return slot.task;
  const run = async (version: number) => {
    try {
      while (current()) {
        const reply = await invoke({ type: "get_collab_snapshot", parent_id: parentId });
        if (!current()) return;
        if (reply.type !== "collab_snapshot") throw new Error("协作快照响应类型错误");
        slot.failures = 0;
        // 新一轮失效已发生：旧快照连临时展示都不做，避免过期子会话被合入且无法删除。
        claimDirty();
        if (slot.version !== version) {
          version = slot.version;
          continue;
        }
        useMesh.setState((s) => {
          const next = commitCollabSnapshot(
            hubId,
            s.collabs[parentId],
            reply.collab,
            s.collabTurnEvents,
          );
          return {
            collabs: { ...s.collabs, [parentId]: next.collab },
            collabTurnEvents: next.collabTurnEvents,
          };
        });
        claimDirty();
        if (version === slot.version) break;
        version = slot.version;
      }
    } catch {
      if (!current()) return;
      const delay = Math.min(30_000, 500 * 2 ** Math.min(slot.failures++, 6));
      slot.timer = window.setTimeout(() => {
        slot.timer = undefined;
        if (
          current() &&
          useMesh.getState().activeId === parentId &&
          useMesh.getState().collabDirty[parentId]
        ) {
          void refreshCollabIfDirty(parentId, epoch);
        } else if (refreshes.get(key) === slot) refreshes.delete(key);
      }, delay);
      useMesh.setState((s) => ({ collabDirty: { ...s.collabDirty, [parentId]: true } }));
    } finally {
      slot.task = undefined;
      if (slot.timer === undefined && refreshes.get(key) === slot) refreshes.delete(key);
    }
  };
  slot.task = run(slot.version);
  return slot.task;
}
