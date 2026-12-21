// 同机项目与文件的 VS Code 一键直开入口。

import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import {
  canOpenWorkspaceEditor,
  isOnThisMachine,
  openWorkspaceEditor,
} from "../../state/connection";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import { useMesh } from "../../state/store";

export function EditorOpenMenu(props: { sessionId: string; path?: string }) {
  const { sessionId, path } = props;
  const session = useMesh((s) => s.sessions.find((item) => item.id === sessionId));
  const hub = useMesh((s) => s.hubs.find((item) => item.hubId === s.hubId));

  if (
    !session?.cwd ||
    !canOpenWorkspaceEditor() ||
    !isOnThisMachine(hub) ||
    (path && isAbsoluteFilePath(path))
  ) {
    return null;
  }
  return (
    <IconButton title="在 VS Code 中打开" onClick={() => openWorkspaceEditor(sessionId, path)}>
      <Icon name="compose" size={14} />
    </IconButton>
  );
}
