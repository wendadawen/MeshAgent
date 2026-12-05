// 当前打开的弹窗（同一时间最多一个）。

import { useMesh } from "../../state/store";
import { NewSessionDialog } from "./NewSessionDialog";
import { AddHubDialog, RosterDialog } from "./RosterDialogs";

export function Dialogs() {
  const dialog = useMesh((s) => s.dialog);
  if (!dialog) return null;
  switch (dialog.kind) {
    case "new":
      return <NewSessionDialog dir={dialog.dir} noDir={dialog.noDir} />;
    case "roster":
      return <RosterDialog sessionId={dialog.sessionId} />;
    case "addHub":
      return <AddHubDialog />;
  }
}
