// 用配对码或扫码添加 Hub 的弹窗。

import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { useMountedRef } from "../../components/asyncHooks";
import { Button, TextInput } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { Dialog } from "../../components/overlays";
import { toast, useMesh } from "../../state/store";
import {
  capabilities,
  currentHubEpoch,
  refreshLocalHub,
  requestCamera,
} from "../../state/connection";
import { addHub, connectLocalHub } from "../../state/hubActions";
import { closeDialog } from "../../state/ui";
import { useModalBack } from "../hooks";
import styles from "./Dialogs.module.css";

const QrScanner = lazy(() =>
  import("../../components/QrScanner").then((m) => ({ default: m.QrScanner })),
);

const ZERO_WIDTH_RE = /[\u200B-\u200D\uFEFF]/g;
const PAIR_CODE_RE = /^ma1-\S+$/;
const PAIR_TIMEOUT_MS = 20_000;

function sanitizePairingCode(raw: string): string {
  return raw.replace(ZERO_WIDTH_RE, "").trim();
}

export function Dialogs() {
  const dialog = useMesh((s) => s.dialog);
  return dialog ? <AddHubDialog initialScan={dialog.scan} /> : null;
}

export function AddHubDialog(props: { initialScan?: boolean }) {
  const canScan = capabilities().canScanQr;
  const localHub = useMesh((s) => s.localHub);
  const hubs = useMesh((s) => s.hubs);
  const localNodeId = localHub.nodeId ?? null;
  const showQuickConnect =
    capabilities().canStartLocalHub &&
    localHub.running &&
    Boolean(localHub.canQuickConnect) &&
    Boolean(localNodeId) &&
    !hubs.some((h) => h.hubId === localNodeId);
  const [code, setCode] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [scanning, setScanning] = useState(Boolean(props.initialScan && canScan));
  const ime = useCompositionGuard();
  const mountedRef = useMountedRef();
  const busyRef = useRef(false);
  const attemptSeqRef = useRef(0);
  const timeoutRef = useRef<number | null>(null);

  const clearPairTimer = () => {
    if (timeoutRef.current !== null) {
      window.clearTimeout(timeoutRef.current);
      timeoutRef.current = null;
    }
  };

  useEffect(() => {
    if (capabilities().canStartLocalHub) void refreshLocalHub();
  }, []);

  useEffect(
    () => () => {
      attemptSeqRef.current += 1;
      busyRef.current = false;
      clearPairTimer();
    },
    [],
  );

  const abortAndClose = () => {
    attemptSeqRef.current += 1;
    busyRef.current = false;
    clearPairTimer();
    if (mountedRef.current) setBusy(false);
    closeDialog();
  };

  useModalBack(() => {
    if (scanning) setScanning(false);
    else abortAndClose();
  });

  const runPairAttempt = (task: () => Promise<boolean>, fallbackError: string) => {
    setError("");
    const prevState = useMesh.getState();
    const prevHubId = prevState.hubId;
    const prevHubs = prevState.hubs;
    const prevHubIds = new Set(prevHubs.map((h) => h.hubId));
    const prevToastIds = new Set(prevState.toasts.map((t) => t.id));
    const prevEpoch = currentHubEpoch();
    const seq = (attemptSeqRef.current += 1);
    busyRef.current = true;
    setBusy(true);
    clearPairTimer();
    timeoutRef.current = window.setTimeout(() => {
      timeoutRef.current = null;
      if (!mountedRef.current || attemptSeqRef.current !== seq) return;
      attemptSeqRef.current += 1;
      busyRef.current = false;
      setBusy(false);
      setError("配对超时，请检查配对码与网络后重试");
    }, PAIR_TIMEOUT_MS);

    void task().then(
      (added) => {
        if (!mountedRef.current || attemptSeqRef.current !== seq) return;
        clearPairTimer();
        busyRef.current = false;
        setBusy(false);
        const nextState = useMesh.getState();
        const pairedNewHub = nextState.hubs.find((h) => !prevHubIds.has(h.hubId));
        const hubListUpdated =
          nextState.hubs !== prevHubs && nextState.hubs.some((h) => prevHubIds.has(h.hubId));
        const enteredConnect = currentHubEpoch() !== prevEpoch;
        if (added || pairedNewHub || hubListUpdated || enteredConnect) {
          // 配对已落盘（一次性配对码已作废），重配对或首次连接失败也关闭弹窗避免停留在废码上。
          if (pairedNewHub && prevHubId && nextState.hubId === prevHubId) {
            toast(`已添加「${pairedNewHub.name}」，可在 Hub 列表中切换`);
          }
          setCode("");
          closeDialog();
          return;
        }
        const errToast = [...nextState.toasts]
          .reverse()
          .find((t) => t.tone === "error" && !prevToastIds.has(t.id));
        const message = errToast
          ? errToast.detail
            ? `${errToast.text}：${errToast.detail}`
            : errToast.text
          : fallbackError;
        setError(message);
      },
      () => {
        if (!mountedRef.current || attemptSeqRef.current !== seq) return;
        clearPairTimer();
        busyRef.current = false;
        setBusy(false);
        setError(fallbackError);
      },
    );
  };

  const connectWith = (raw: string) => {
    if (busyRef.current) return;
    const clean = sanitizePairingCode(raw);
    if (!clean) {
      setError("请输入配对码");
      return;
    }
    if (!PAIR_CODE_RE.test(clean)) {
      setError("无效配对码，需以 ma1- 开头");
      return;
    }
    runPairAttempt(() => addHub(clean), "配对失败，请检查配对码后重试");
  };

  const quickConnectLocal = () => {
    if (busyRef.current) return;
    runPairAttempt(connectLocalHub, "连接本机 Hub 失败，请重试");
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
      onClose={abortAndClose}
      footer={
        <>
          <Button disabled={busy} onClick={abortAndClose}>
            取消
          </Button>
          <Button variant="primary" disabled={busy} onClick={() => void connectWith(code)}>
            {busy ? "连接中…" : "连接"}
          </Button>
        </>
      }
    >
      {showQuickConnect ? (
        <div className={styles.quickCard}>
          <div className={styles.quickMeta}>
            <div className={styles.quickTitle}>检测到本机 Hub</div>
            <div className={styles.quickDesc}>免输入配对码，直接通过本机回环安全接入</div>
          </div>
          <Button variant="primary" disabled={busy} onClick={quickConnectLocal}>
            {busy ? "连接中…" : "连接本机 Hub"}
          </Button>
        </div>
      ) : null}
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
