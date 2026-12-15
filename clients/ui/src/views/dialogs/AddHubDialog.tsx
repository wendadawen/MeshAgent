// 用配对码或扫码添加 Hub 的弹窗。

import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, TextInput } from "../../components/controls";
import { isPlainEnter } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { useMesh } from "../../state/store";
import { capabilities, requestCamera } from "../../state/connection";
import { addHub } from "../../state/hubActions";
import { closeDialog } from "../../state/ui";
import { useModalBack } from "../hooks";
import styles from "./Dialogs.module.css";

const QrScanner = lazy(() =>
  import("../../components/QrScanner").then((m) => ({ default: m.QrScanner })),
);

export function Dialogs() {
  const dialog = useMesh((s) => s.dialog);
  return dialog ? <AddHubDialog initialScan={dialog.scan} /> : null;
}

export function AddHubDialog(props: { initialScan?: boolean }) {
  const canScan = capabilities().canScanQr;
  const [code, setCode] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [scanning, setScanning] = useState(Boolean(props.initialScan && canScan));
  const busyRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const requestClose = () => {
    if (busyRef.current) return;
    closeDialog();
  };

  useModalBack(() => {
    if (scanning) setScanning(false);
    else requestClose();
  });

  const connectWith = async (raw: string) => {
    if (busyRef.current) return;
    if (!raw.trim()) {
      setError("请输入配对码");
      return;
    }
    busyRef.current = true;
    setError("");
    setBusy(true);
    try {
      const added = await addHub(raw);
      if (!mountedRef.current) return;
      if (added) closeDialog();
    } finally {
      busyRef.current = false;
      if (mountedRef.current) setBusy(false);
    }
  };

  if (scanning) {
    return (
      <Suspense
        fallback={<div role="dialog" aria-label="扫码配对" data-fullscreen-overlay="true" />}
      >
        <QrScanner
          prepareCamera={requestCamera}
          onClose={() => setScanning(false)}
          onScanned={(scanned) => {
            setScanning(false);
            setCode(scanned);
            void connectWith(scanned);
          }}
        />
      </Suspense>
    );
  }

  return (
    <Dialog
      title="添加 Hub"
      narrow
      onClose={requestClose}
      footer={
        <>
          <Button disabled={busy} onClick={requestClose}>
            取消
          </Button>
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
          disabled={busy}
          className={styles.full}
          value={code}
          placeholder="输入 ma1-… 配对码"
          onChange={(e) => {
            setCode(e.target.value);
            if (error) setError("");
          }}
          onKeyDown={(e) => {
            if (isPlainEnter(e)) {
              e.preventDefault();
              void connectWith(code);
            }
          }}
        />
        {canScan ? (
          <Button disabled={busy} onClick={() => setScanning(true)}>
            <Icon name="scan" size={14} />
            扫码
          </Button>
        ) : null}
      </div>
      {error ? (
        <div className={styles.fieldErr} role="alert">
          {error}
        </div>
      ) : null}
    </Dialog>
  );
}
