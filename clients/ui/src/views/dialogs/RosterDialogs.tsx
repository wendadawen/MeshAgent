// 子会话编组编辑器与弹窗（第 4 期上线前显示空状态），以及用配对码/扫码添加 Hub 的弹窗。

import { useEffect, useState } from "react";
import { Icon } from "../../components/Icon";
import { QrScanner } from "../../components/QrScanner";
import { Button, PhaseTag, TextInput } from "../../components/controls";
import { isPlainEnter } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import { capabilities, requestCamera } from "../../state/connection";
import { titleOf } from "../../state/format";
import { addHub } from "../../state/hubActions";
import { useSession } from "../../state/selectors";
import { toast } from "../../state/store";
import { closeDialog } from "../../state/ui";
import styles from "./Dialogs.module.css";

export function RosterEditor() {
  return (
    <div className={styles.roster}>
      <div className={styles.rosterEmpty}>未配置，这个会话不会拉起子会话</div>
      <div className={styles.rosterFoot}>
        <PhaseTag phase={4} />
        <Button size="xs" disabled>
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
          <Button variant="primary" disabled>
            保存
          </Button>
        </>
      }
    >
      <div className={styles.label}>{titleOf(session)}</div>
      <RosterEditor />
    </Dialog>
  );
}

export function AddHubDialog(props: { initialScan?: boolean }) {
  const canScan = capabilities().canScanQr;
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(false);
  const [scanning, setScanning] = useState(Boolean(props.initialScan && canScan));

  useEffect(() => {
    if (!scanning) return;
    return registerBackHandler(() => {
      setScanning(false);
      return true;
    });
  }, [scanning]);

  const connectWith = async (raw: string) => {
    if (!raw.trim()) {
      toast("请输入配对码", "alert");
      return;
    }
    setBusy(true);
    const added = await addHub(raw);
    setBusy(false);
    if (added) closeDialog();
  };

  if (scanning) {
    return (
      <QrScanner
        prepareCamera={requestCamera}
        onClose={() => setScanning(false)}
        onScanned={(scanned) => {
          setScanning(false);
          setCode(scanned);
          void connectWith(scanned);
        }}
      />
    );
  }

  return (
    <Dialog
      title="添加 Hub"
      narrow
      onClose={closeDialog}
      footer={
        <>
          <Button onClick={closeDialog}>取消</Button>
          <Button variant="primary" disabled={busy} onClick={() => void connectWith(code)}>
            {busy ? "连接中…" : "连接"}
          </Button>
        </>
      }
    >
      <div className={styles.label}>配对码</div>
      <div className={styles.scanRow}>
        <TextInput
          grow
          autoFocus={!canScan}
          className={styles.full}
          value={code}
          placeholder="ma1-…（在该 Hub 的「Hub → Link」里生成）"
          onChange={(e) => setCode(e.target.value)}
          onKeyDown={(e) => {
            if (isPlainEnter(e)) void connectWith(code);
          }}
        />
        {canScan ? (
          <Button disabled={busy} onClick={() => setScanning(true)}>
            <Icon name="scan" size={14} />
            扫码
          </Button>
        ) : null}
      </div>
    </Dialog>
  );
}
