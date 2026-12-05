// 子会话编组编辑器与弹窗（第 4 期上线前显示空状态），以及添加 Hub 弹窗（第 2 期）。

import { useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, TextInput } from "../../components/controls";
import { isPlainEnter } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { notYet } from "../../state/hubActions";
import { useSession } from "../../state/selectors";
import { toast } from "../../state/store";
import { closeDialog } from "../../state/ui";
import styles from "./Dialogs.module.css";

export function RosterEditor() {
  return (
    <div className={styles.roster}>
      <div className={styles.rosterEmpty}>未配置，这个会话不会拉起子会话</div>
      <div className={styles.rosterFoot}>
        <Button size="xs" onClick={() => notYet(4)}>
          <Icon name="plus" size={13} />
          添加
        </Button>
      </div>
    </div>
  );
}

export function RosterDialog(props: { sessionId: string }) {
  const session = useSession(props.sessionId);
  return (
    <Dialog
      title="子会话编组"
      onClose={closeDialog}
      footer={
        <>
          <Button onClick={closeDialog}>取消</Button>
          <Button variant="primary" onClick={() => notYet(4)}>
            保存
          </Button>
        </>
      }
    >
      <div className={styles.label}>{session?.title ?? ""}</div>
      <RosterEditor />
    </Dialog>
  );
}

export function AddHubDialog() {
  const [code, setCode] = useState("");
  const connect = () => {
    if (!code.trim()) toast("请输入配对码", "alert");
    else notYet(2);
  };
  return (
    <Dialog
      title="添加 Hub"
      narrow
      onClose={closeDialog}
      footer={
        <>
          <Button onClick={closeDialog}>取消</Button>
          <Button variant="primary" onClick={connect}>
            连接
          </Button>
        </>
      }
    >
      <div className={styles.label}>配对码</div>
      <TextInput
        grow
        autoFocus
        className={styles.full}
        value={code}
        placeholder="MESH-XXXX-XXXX"
        onChange={(e) => setCode(e.target.value)}
        onKeyDown={(e) => {
          if (isPlainEnter(e)) connect();
        }}
      />
    </Dialog>
  );
}
