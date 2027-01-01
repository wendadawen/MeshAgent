// 全屏二维码扫描纯展示组件：仅通过回调与上层交互，退后台即时释放摄像头并做解码帧率节流。

import jsQR from "jsqr";
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Button } from "./controls";
import { Icon } from "./Icon";
import { registerEscapeHandler, useFocusTrap, useRegisterOverlayMask } from "./overlays";
import styles from "./QrScanner.module.css";

/** 二维码解码节流间隔（ms，约 5.5 FPS），降低移动端画布读回与 CPU/电耗占用。 */
const SCAN_INTERVAL_MS = 180;

export function QrScanner(props: {
  prepareCamera?: () => Promise<boolean>;
  onScanned: (code: string) => void;
  onClose: () => void;
}) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  useFocusTrap(dialogRef, true);
  useRegisterOverlayMask(true);
  const onScannedRef = useRef(props.onScanned);
  const prepareRef = useRef(props.prepareCamera);
  const onCloseRef = useRef(props.onClose);
  onScannedRef.current = props.onScanned;
  prepareRef.current = props.prepareCamera;
  onCloseRef.current = props.onClose;
  const [hint, setHint] = useState("对准配对二维码");
  const [error, setError] = useState<string | null>(null);
  const [retrySeq, setRetrySeq] = useState(0);

  const handleRetry = () => {
    setError(null);
    setHint("对准配对二维码");
    setRetrySeq((n) => n + 1);
  };

  useEffect(() => {
    return registerEscapeHandler(() => {
      onCloseRef.current();
      return true;
    }, 3);
  }, []);

  useEffect(() => {
    let mounted = true;
    let scanned = false;
    let failed = false;
    let permissionDenied = false;
    let starting = false;
    let runSeq = 0;
    let stream: MediaStream | null = null;
    let attachedVideo: HTMLVideoElement | null = null;
    let rafId = 0;
    let lastScanAt = -SCAN_INTERVAL_MS;

    const releaseCamera = () => {
      if (stream) {
        stream.getTracks().forEach((track) => track.stop());
        stream = null;
      }
      const video = attachedVideo ?? videoRef.current;
      if (video && video.srcObject !== null) {
        video.srcObject = null;
      }
      attachedVideo = null;
    };

    const stopScanner = () => {
      runSeq += 1;
      starting = false;
      if (rafId) {
        window.cancelAnimationFrame(rafId);
        rafId = 0;
      }
      releaseCamera();
    };

    function tick(now: number) {
      if (!mounted || scanned || document.visibilityState === "hidden") {
        rafId = 0;
        return;
      }
      if (now - lastScanAt >= SCAN_INTERVAL_MS) {
        lastScanAt = now;
        const video = videoRef.current;
        const canvas = canvasRef.current;
        if (
          video &&
          canvas &&
          video.readyState === video.HAVE_ENOUGH_DATA &&
          video.videoWidth > 0 &&
          video.videoHeight > 0
        ) {
          const width = Math.min(video.videoWidth, 640);
          const height = Math.max(1, Math.round((video.videoHeight / video.videoWidth) * width));
          if (canvas.width !== width || canvas.height !== height) {
            canvas.width = width;
            canvas.height = height;
          }
          try {
            const ctx = canvas.getContext("2d", { willReadFrequently: true });
            if (ctx) {
              ctx.drawImage(video, 0, 0, width, height);
              const image = ctx.getImageData(0, 0, width, height);
              const found = jsQR(image.data, image.width, image.height, {
                inversionAttempts: "dontInvert",
              });
              if (found?.data) {
                const text = found.data.trim();
                if (text.startsWith("ma1-")) {
                  scanned = true;
                  stopScanner();
                  navigator.vibrate?.(30);
                  onScannedRef.current(text);
                  return;
                }
                setHint("无效配对码，需以 ma1- 开头");
              }
            }
          } catch {
            // 单帧绘制或解码异常不影响后续扫码帧循环。
          }
        }
      }
      rafId = window.requestAnimationFrame(tick);
    }

    async function startScanner() {
      if (
        !mounted ||
        scanned ||
        failed ||
        starting ||
        stream ||
        document.visibilityState === "hidden"
      ) {
        return;
      }
      starting = true;
      const mySeq = (runSeq += 1);
      const isCurrent = () => mounted && !scanned && mySeq === runSeq;
      let myStream: MediaStream | null = null;
      const stopMyStream = () => {
        if (!myStream) return;
        myStream.getTracks().forEach((track) => track.stop());
        if (stream === myStream) stream = null;
        myStream = null;
      };
      try {
        if (prepareRef.current) {
          const granted = await prepareRef.current();
          if (!isCurrent()) return;
          if (!granted) {
            failed = true;
            permissionDenied = true;
            setError("未授予相机权限");
            return;
          }
        }
        if (!navigator.mediaDevices?.getUserMedia) {
          failed = true;
          setError("当前环境不支持扫码");
          return;
        }
        const nextStream = await navigator.mediaDevices.getUserMedia({
          video: { facingMode: { ideal: "environment" } },
          audio: false,
        });
        myStream = nextStream;
        if (!isCurrent()) {
          stopMyStream();
          return;
        }
        stream = myStream;
        const video = videoRef.current;
        if (!video) {
          releaseCamera();
          myStream = null;
          return;
        }
        attachedVideo = video;
        video.srcObject = stream;
        await video.play();
        if (!isCurrent()) {
          stopMyStream();
          return;
        }
        lastScanAt = -SCAN_INTERVAL_MS;
        rafId = window.requestAnimationFrame(tick);
      } catch (err) {
        stopMyStream();
        if (!isCurrent()) return;
        releaseCamera();
        failed = true;
        const errName =
          err && typeof err === "object" && "name" in err && typeof err.name === "string"
            ? err.name
            : "";
        const errMsg = err instanceof Error ? err.message : String(err);
        const combined = `${errName} ${errMsg}`;
        const isDenied = /NotAllowedError|PermissionDeniedError|denied|permission/i.test(combined);
        if (isDenied) permissionDenied = true;
        const hintMsg = isDenied
          ? "未获得摄像头权限"
          : /NotFoundError|DevicesNotFoundError|notfound|device/i.test(combined)
            ? "未检测到可用摄像头"
            : "摄像头启动失败";
        setError(hintMsg);
      } finally {
        if (mySeq === runSeq) starting = false;
      }
    }

    const onVisibilityChange = () => {
      if (document.visibilityState === "hidden") {
        stopScanner();
      } else if (mounted && !scanned && !stream && !starting) {
        if (failed) {
          // 权限已被明确拒绝时不再在切回前台时自动重复弹窗索权，交由用户显式点击重试。
          if (permissionDenied) return;
          failed = false;
          setError(null);
          setHint("对准配对二维码");
          setRetrySeq((n) => n + 1);
        } else {
          void startScanner();
        }
      }
    };

    document.addEventListener("visibilitychange", onVisibilityChange);
    window.addEventListener("pagehide", stopScanner);
    void startScanner();
    return () => {
      mounted = false;
      document.removeEventListener("visibilitychange", onVisibilityChange);
      window.removeEventListener("pagehide", stopScanner);
      stopScanner();
    };
  }, [retrySeq]);

  return createPortal(
    <div
      ref={dialogRef}
      tabIndex={-1}
      className={styles.overlay}
      role="dialog"
      aria-modal="true"
      aria-label="扫码配对"
    >
      <div className={styles.topbar}>
        <button
          type="button"
          className={styles.closeBtn}
          aria-label="关闭扫码"
          onClick={props.onClose}
        >
          <Icon name="x" size={18} />
        </button>
        <div className={styles.title}>扫码配对</div>
      </div>
      <div className={styles.stage}>
        {error ? (
          <div className={styles.errorBox}>
            <h3>无法调用摄像头</h3>
            <p>{error}</p>
            <div className={styles.errorActs}>
              <Button onClick={handleRetry}>重试</Button>
              <Button variant="primary" onClick={props.onClose}>
                返回粘贴配对码
              </Button>
            </div>
          </div>
        ) : (
          <>
            <video ref={videoRef} className={styles.video} playsInline muted />
            <canvas ref={canvasRef} className={styles.hiddenCanvas} />
            <div className={styles.frame} />
            <div className={styles.hintWrap}>
              <span className={styles.hintPill}>{hint}</span>
            </div>
          </>
        )}
      </div>
    </div>,
    document.body,
  );
}
