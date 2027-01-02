// 会中断本机任务的操作（更新、重启 Hub）统一用这个弹窗确认。

import type { ReactNode } from "react";
import { Button } from "../components/controls";
import { Dialog } from "../components/overlays";
import { useModalBack } from "./hooks";
import type { LocalWork } from "./useUpdateAction";

export function InterruptDialog(props: {
  work: LocalWork;
  disabled?: boolean;
  onClose: () => void;
  onNow: () => void;
  /** 可以等空闲时提供；等待是更稳妥的选择，作为主按钮。 */
  onDefer?: () => void;
}) {
  useModalBack(props.onClose);
  const { total, detail } = props.work;
  const run = (action: () => void) => () => {
    props.onClose();
    action();
  };
  const button = (label: string, action: () => void, primary = false): ReactNode => (
    <Button
      variant={primary ? "primary" : undefined}
      disabled={props.disabled}
      onClick={run(action)}
    >
      {label}
    </Button>
  );
  return (
    <Dialog
      title={total === null ? "更新可能会中断任务" : `更新会中断 ${total} 个任务`}
      narrow
      onClose={props.onClose}
      footer={
        <>
          <Button onClick={props.onClose}>取消</Button>
          {button("现在更新", props.onNow, !props.onDefer)}
          {props.onDefer ? button("等空闲再更新", props.onDefer, true) : null}
        </>
      }
    >
      {detail}
    </Dialog>
  );
}
