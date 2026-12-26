// 用配对码或扫码添加 Hub 的弹窗。

import { lazy, Suspense, useState } from "react";
import { Icon } from "../../components/Icon";
import { useSubmitLock } from "../../components/asyncHooks";
import { Button, TextInput } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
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
  const [scanning, setScanning] = useState(Boolean(props.initialScan && canScan));
  const ime = useCompositionGuard();
  const { busy, busyRef, mountedRef, run } = useSubmitLock();

  const requestClose = () => {
    if (busyRef.current) return;
    closeDialog();
  };

  useModalBack(() => {
    if (scanning) setScanning(false);
    else requestClose();
  });

  const connectWith = (raw: string) => {
    if (busyRef.current) return;
    if (!raw.trim()) {
      setError("请输入配对码");
      return;
    }
    setError("");
    const prevHubIds = new Set(useMesh.getState().hubs.map((h) => h.hubId));
    run(async () => {
      const added = await addHub(raw);
      const pairedNewHub = useMesh.getState().hubs.some((h) => !prevHubIds.has(h.hubId));
      if (!mountedRef.current) return;
      if (added || pairedNewHub) {
        // 配对已落盘（一次性配对码已作废），即使首次连接失败也关闭弹窗避免停留在废码上。
        setCode("");
        closeDialog();
      }
    });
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
          value={code}
          placeholder="输入 ma1-… 配对码"
          onChange={(e) => {
            setCode(e.target.value);
            if (error) setError("");
          }}
          onCompositionStart={ime.onCompositionStart}
          onCompositionEnd={ime.onCompositionEnd}
          onKeyDown={(e) => {
            if (ime.shouldIgnoreKeyDown(e)) {
              if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
              }
              return;
            }
            if (e.key === "Enter") {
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
