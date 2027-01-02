// 会话改名弹窗：从会话行菜单打开，回车保存，没连上时保留输入。

import { useState } from "react";
import { Button, TextInput } from "../../components/controls";
import { isPlainEnter, shouldIgnoreImeKeyDown } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { rename } from "../../state/actions";
import { requireConnection } from "../../state/hubActions";
import type { Session } from "../../state/types";
import { useModalBack } from "../hooks";
import styles from "./RenameDialog.module.css";

export function RenameDialog(props: { session: Session; onClose: () => void }) {
  const { session, onClose } = props;
  const [title, setTitle] = useState(session.title);
  useModalBack(onClose);
  const next = title.trim();
  const save = () => {
    if (!next) return;
    if (next !== session.title) {
      if (!requireConnection()) return;
      void rename(session.id, next);
    }
    onClose();
  };
  return (
    <Dialog
      narrow
      title="改名"
      onClose={onClose}
      footer={
        <Button variant="primary" disabled={!next} onClick={save}>
          保存
        </Button>
      }
    >
      <TextInput
        className={styles.input}
        autoFocus
        aria-label="会话名称"
        enterKeyHint="done"
        value={title}
        onFocus={(e) => e.target.select()}
        onChange={(e) => setTitle(e.target.value)}
        onKeyDown={(e) => {
          if (shouldIgnoreImeKeyDown(e) || !isPlainEnter(e)) return;
          e.preventDefault();
          save();
        }}
      />
    </Dialog>
  );
}
