// 全屏二维码扫描纯展示组件：仅通过回调与上层交互，不直接依赖状态层或通信桥。

import jsQR from "jsqr";
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Button } from "./controls";
import { Icon } from "./Icon";
import { registerEscapeHandler, useFocusTrap } from "./overlays";
import styles from "./QrScanner.module.css";

export function QrScanner(props: {
  prepareCamera?: () => Promise<boolean>;
  onScanned: (code: string) => void;
  onClose: () => void;
}) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  useFocusTrap(dialogRef, true);
  const onScannedRef = useRef(props.onScanned);
  const prepareRef = useRef(props.prepareCamera);
  const onCloseRef = useRef(props.onClose);
  onScannedRef.current = props.onScanned;
  prepareRef.current = props.prepareCamera;
  onCloseRef.current = props.onClose;
  const [hint, setHint] = useState("对准配对二维码");
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    return registerEscapeHandler(() => {
      onCloseRef.current();
      return true;
    }, 3);
  }, []);

  useEffect(() => {
    let active = true;
    let stream: MediaStream | null = null;
    let attachedVideo: HTMLVideoElement | null = null;
    let rafId = 0;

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

    async function start() {
      try {
        if (prepareRef.current) {
          const granted = await prepareRef.current();
          if (!active) return;
          if (!granted) {
            setError("未授予相机权限，请前往系统设置开启或手动粘贴配对码。");
            return;
          }
        }
        if (!navigator.mediaDevices?.getUserMedia) {
          setError("当前环境不支持扫码，请返回手动粘贴配对码。");
          return;
        }
        stream = await navigator.mediaDevices.getUserMedia({
          video: { facingMode: { ideal: "environment" } },
          audio: false,
        });
        if (!active) {
          releaseCamera();
          return;
        }
        const video = videoRef.current;
        if (!video) {
          releaseCamera();
          return;
        }
        attachedVideo = video;
        video.srcObject = stream;
        await video.play();
        if (!active) {
          releaseCamera();
          return;
        }
        tick();
      } catch (err) {
        releaseCamera();
        if (!active) return;
        const raw = err instanceof Error ? err.message : String(err);
        const hintMsg = /denied|permission/i.test(raw)
          ? "未获得摄像头权限"
          : /notfound|device/i.test(raw)
            ? "未检测到可用摄像头"
            : "摄像头启动失败";
        setError(`${hintMsg}，请返回手动粘贴配对码。`);
      }
    }

    function tick() {
      if (!active) return;
      const video = videoRef.current;
      const canvas = canvasRef.current;
      if (video && canvas && video.readyState === video.HAVE_ENOUGH_DATA && video.videoWidth > 0) {
        const width = Math.min(video.videoWidth, 640);
        const height = Math.round((video.videoHeight / video.videoWidth) * width);
        if (canvas.width !== width || canvas.height !== height) {
          canvas.width = width;
          canvas.height = height;
        }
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
              active = false;
              releaseCamera();
              navigator.vibrate?.(30);
              onScannedRef.current(text);
              return;
            }
            setHint("无效配对码，需以 ma1- 开头");
          }
        }
      }
      rafId = window.requestAnimationFrame(tick);
    }

    void start();
    return () => {
      active = false;
      window.cancelAnimationFrame(rafId);
      releaseCamera();
    };
  }, []);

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
            <Button variant="primary" onClick={props.onClose}>
              返回粘贴配对码
            </Button>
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
