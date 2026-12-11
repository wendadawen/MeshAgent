// 当前打开的弹窗（同一时间最多一个），打开期间向返回栈注册关闭处理器。

import { useEffect } from "react";
import { registerBackHandler } from "../../state/back";
import { useMesh } from "../../state/store";
import { closeDialog } from "../../state/ui";
import { NewSessionDialog } from "./NewSessionDialog";
import { AddHubDialog, RosterDialog } from "./RosterDialogs";

export function Dialogs() {
  const dialog = useMesh((s) => s.dialog);

  useEffect(() => {
    if (!dialog) return;
    return registerBackHandler(() => {
      closeDialog();
      return true;
    });
  }, [dialog]);

  if (!dialog) return null;
  switch (dialog.kind) {
    case "new":
      return (
        <NewSessionDialog
          dir={dialog.dir}
          noDir={dialog.noDir}
          initialDraft={dialog.initialDraft}
        />
      );
    case "roster":
      return <RosterDialog sessionId={dialog.sessionId} />;
    case "addHub":
      return <AddHubDialog initialScan={dialog.scan} />;
  }
}
