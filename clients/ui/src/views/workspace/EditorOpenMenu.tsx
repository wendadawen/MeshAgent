// 同机项目的 VS Code 一键直开入口。

import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { canOpenWorkspaceEditor, openWorkspaceEditor } from "../../state/connection";
import { isOnThisMachine } from "../../state/localHub";
import { useMesh } from "../../state/store";

export function EditorOpenMenu(props: { sessionId: string }) {
  const { sessionId } = props;
  const hasCwd = useMesh((s) => Boolean(s.sessions.find((item) => item.id === sessionId)?.cwd));
  const hub = useMesh((s) => s.hubs.find((item) => item.hubId === s.hubId));

  if (!hasCwd || !canOpenWorkspaceEditor() || !isOnThisMachine(hub)) {
    return null;
  }
  return (
    <IconButton title="在 VS Code 中打开" onClick={() => openWorkspaceEditor(sessionId)}>
      <Icon name="compose" size={14} />
    </IconButton>
  );
}
