// 主会话归档前的活跃工作核查与整体确认弹窗：避免一键误停主会话、附属协作或后台任务。

import { createPortal } from "react-dom";
import { Button } from "../../components/controls";
import { Dialog } from "../../components/overlays";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { listBgTasks } from "../../state/workspace";
import { useModalBack } from "../hooks";
import styles from "./Sidebar.module.css";

export interface ArchivePlan {
  title: string;
  sessionIds: string[];
  reasons: string[];
}

/** 汇总待归档主会话及其附属协作、后台命令/定时器的活跃状态；切换 Hub 或目标失效时返回 null。 */
export async function buildArchivePlan(
  targets: Session[],
  title: string,
): Promise<ArchivePlan | null> {
  const epoch = currentHubEpoch();
  const targetIds = new Set(targets.map((s) => s.id));
  const snapshot = () => {
    const all = useMesh.getState().sessions;
    return {
      live: all.filter((s) => targetIds.has(s.id) && !s.archived && !s.parent_id),
      kids: all.filter((s) => s.parent_id !== null && targetIds.has(s.parent_id) && !s.archived),
    };
  };

  const initial = snapshot();
  if (initial.live.length === 0) return null;

  let runningCommands = 0;
  let runningTimers = 0;
  let bgCheckFailed = false;
  if (useMesh.getState().connection.state === "connected") {
    const bgIds = [...initial.live.map((s) => s.id), ...initial.kids.map((k) => k.id)];
    const results = await Promise.allSettled(bgIds.map((id) => listBgTasks(id)));
    if (!isHubEpoch(epoch)) return null;
    for (const res of results) {
      if (res.status === "rejected") {
        bgCheckFailed = true;
        continue;
      }
      for (const t of res.value) {
        if (t.status !== "running") continue;
        if (t.kind === "timer") runningTimers += 1;
        else runningCommands += 1;
      }
    }
  }

  const latest = snapshot();
  if (latest.live.length === 0) return null;
  const multi = latest.live.length > 1;
  const count = (list: Session[], status: Session["status"]) =>
    list.filter((s) => s.status === status).length;
  const runningMain = count(latest.live, "running");
  const waitingMain = count(latest.live, "waiting_approval");
  const runningKids = count(latest.kids, "running");
  const waitingKids = count(latest.kids, "waiting_approval");

  const reasons = [
    runningMain > 0 && (multi ? `${runningMain} 个执行中的主会话` : "当前主会话正在执行"),
    waitingMain > 0 &&
      (multi ? `${waitingMain} 个等待审批或回答的主会话` : "当前主会话等待审批或回答"),
    runningKids > 0 && `${runningKids} 个进行中的附属协作`,
    waitingKids > 0 && `${waitingKids} 个等待审批或回答的附属协作`,
    runningCommands > 0 && `${runningCommands} 个运行中的后台命令`,
    runningTimers > 0 && `${runningTimers} 个运行中的定时唤醒`,
    bgCheckFailed && "未能核实后台命令或定时唤醒状态，归档将一并停止相关后台工作",
  ].filter((x): x is string => Boolean(x));

  return { title, sessionIds: latest.live.map((s) => s.id), reasons };
}

export function ArchiveConfirmDialog(props: {
  plan: ArchivePlan;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  useModalBack(props.onCancel);
  const { plan } = props;
  return createPortal(
    <Dialog
      title={plan.sessionIds.length > 1 ? `确认归档「${plan.title}」` : "确认归档会话"}
      narrow
      onClose={props.onCancel}
      footer={
        <>
          <Button onClick={props.onCancel}>取消</Button>
          <Button variant="danger" onClick={props.onConfirm}>
            确认停止并归档
          </Button>
        </>
      }
    >
      <div className={styles.confirmBody}>
        <div>归档「{plan.title}」将同时停止以下活跃工作：</div>
        <ul className={styles.confirmList}>
          {plan.reasons.map((item) => (
            <li key={item}>{item}</li>
          ))}
        </ul>
        <div className={styles.confirmNote}>
          协作记录将随主会话一并归档，恢复时仅恢复记录、不重跑任务；已单独继续的独立会话不受影响。
        </div>
      </div>
    </Dialog>,
    document.body,
  );
}
