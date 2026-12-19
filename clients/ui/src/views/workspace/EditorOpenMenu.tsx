// 同机项目与文件的外部编辑器入口。

import { useCallback, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import {
  canOpenWorkspaceEditor,
  isOnThisMachine,
  openWorkspaceEditor,
} from "../../state/connection";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import { useMesh } from "../../state/store";
import { useDismiss } from "../hooks";
import styles from "./FilesTab.module.css";

export function EditorOpenMenu(props: { sessionId: string; path?: string }) {
  const { sessionId, path } = props;
  const session = useMesh((s) => s.sessions.find((item) => item.id === sessionId));
  const hub = useMesh((s) => s.hubs.find((item) => item.hubId === s.hubId));
  const [open, setOpen] = useState(false);
  const anchor = useRef<HTMLDivElement>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchor, open, close);

  if (
    !session?.cwd ||
    !canOpenWorkspaceEditor() ||
    !isOnThisMachine(hub) ||
    (path && isAbsoluteFilePath(path))
  )
    return null;
  return (
    <div className={styles.moreAnchor} ref={anchor}>
      <IconButton title="在编辑器中打开" active={open} onClick={() => setOpen((value) => !value)}>
        <Icon name="compose" size={14} />
      </IconButton>
      {open ? (
        <Popover placement="below-end" mobileSheet sheetTitle="打开方式" onDismiss={close}>
          <MenuItem
            label="Visual Studio Code"
            onClick={() => {
              close();
              openWorkspaceEditor(sessionId, "vscode", path);
            }}
          />
          <MenuItem
            label="Cursor"
            onClick={() => {
              close();
              openWorkspaceEditor(sessionId, "cursor", path);
            }}
          />
        </Popover>
      ) : null}
    </div>
  );
}
