// 纯展示二维码组件：用矢量路径直接渲染，亮暗主题下均保持白底黑码确保手机扫码清晰。

import { create as createQr } from "qrcode";
import { useMemo } from "react";
import styles from "./QrCode.module.css";

interface QrSvgData {
  size: number;
  path: string;
}

function buildQrPath(value: string): QrSvgData | null {
  if (!value) return null;
  try {
    const qr = createQr(value, { errorCorrectionLevel: "M" });
    const size = qr.modules.size;
    const data = qr.modules.data;
    const cmds: string[] = [];
    for (let y = 0; y < size; y += 1) {
      for (let x = 0; x < size; x += 1) {
        if (data[y * size + x]) {
          cmds.push(`M${x} ${y}h1v1h-1z`);
        }
      }
    }
    return { size, path: cmds.join("") };
  } catch {
    return null;
  }
}

export function QrCode(props: { value: string; label?: string }) {
  const qr = useMemo(() => buildQrPath(props.value), [props.value]);
  if (!qr) return null;
  return (
    <div className={styles.box} role="img" aria-label={props.label ?? "二维码"}>
      <svg
        className={styles.svg}
        viewBox={`0 0 ${qr.size} ${qr.size}`}
        xmlns="http://www.w3.org/2000/svg"
      >
        <path className={styles.fg} d={qr.path} />
      </svg>
    </div>
  );
}
