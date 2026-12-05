// 纯展示线性 SVG 图标集（1.5px 描边）与 4 家厂商识别微标。

import type { ReactNode } from "react";
import type { ProviderKind } from "../protocol";
import styles from "./Icon.module.css";

export type IconName =
  | "plus"
  | "compose"
  | "search"
  | "sidebar"
  | "chevR"
  | "chevD"
  | "updown"
  | "up"
  | "down"
  | "stop"
  | "queue"
  | "steer"
  | "terminal"
  | "file"
  | "image"
  | "edit"
  | "check"
  | "x"
  | "copy"
  | "folder"
  | "back"
  | "server"
  | "shield"
  | "bolt"
  | "spark"
  | "archive"
  | "restore"
  | "alert"
  | "spin"
  | "help"
  | "gear"
  | "power"
  | "link"
  | "inbox"
  | "more"
  | "sun"
  | "moon"
  | "monitor"
  | "refresh"
  | "trash"
  | "pin"
  | "panelR"
  | "info"
  | "sliders"
  | "cpu"
  | "phone";

const PATHS: Record<IconName, ReactNode> = {
  plus: <path d="M12 5v14M5 12h14" />,
  compose: (
    <>
      <path d="M12 4.5H6.5a2 2 0 0 0-2 2v11a2 2 0 0 0 2 2h11a2 2 0 0 0 2-2V12" />
      <path d="M17.5 4.5l2 2-7.5 7.5-2.8.8.8-2.8z" />
    </>
  ),
  search: (
    <>
      <circle cx="11" cy="11" r="6.5" />
      <path d="M20 20l-4.2-4.2" />
    </>
  ),
  sidebar: (
    <>
      <rect x="3" y="4" width="18" height="16" rx="2.5" />
      <path d="M9.5 4v16" />
    </>
  ),
  chevR: <path d="M9.5 6l6 6-6 6" />,
  chevD: <path d="M7 10l5 5 5-5" />,
  updown: <path d="M8 9.5l4-4 4 4M8 14.5l4 4 4-4" />,
  up: <path d="M12 19V5.5M6.5 11L12 5.5 17.5 11" />,
  down: <path d="M12 5v13.5M6.5 13L12 18.5 17.5 13" />,
  stop: <rect x="7" y="7" width="10" height="10" rx="2" />,
  queue: <path d="M4 6.5h12M4 12h12M4 17.5h7M18 14.5v6M15 17.5h6" />,
  steer: (
    <>
      <path d="M5 4.5v6a4 4 0 0 0 4 4h10.5" />
      <path d="M15.5 10.5l4 4-4 4" />
    </>
  ),
  terminal: (
    <>
      <rect x="3" y="4.5" width="18" height="15" rx="2.5" />
      <path d="M7.5 9.5l3 2.5-3 2.5M13 15h3.5" />
    </>
  ),
  file: (
    <>
      <path d="M14 3.5H7.5a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2h9a2 2 0 0 0 2-2V8z" />
      <path d="M14 3.5V8h4.5" />
    </>
  ),
  image: (
    <>
      <rect x="3.5" y="4.5" width="17" height="15" rx="2.5" />
      <circle cx="9" cy="10" r="1.6" />
      <path d="M20.5 16l-5-5-8.5 8.5" />
    </>
  ),
  edit: (
    <>
      <path d="M4.5 19.5h3.8L19 8.8 15.2 5 4.5 15.7z" />
      <path d="M13.3 6.9l3.8 3.8" />
    </>
  ),
  check: <path d="M5 12.5l4.5 4.5L19 7.5" />,
  x: <path d="M6.5 6.5l11 11M17.5 6.5l-11 11" />,
  copy: (
    <>
      <rect x="8.5" y="8.5" width="11" height="11" rx="2" />
      <path d="M15.5 8.5V6.5a2 2 0 0 0-2-2h-7a2 2 0 0 0-2 2v7a2 2 0 0 0 2 2h2" />
    </>
  ),
  folder: <path d="M3.5 7.5a2 2 0 0 1 2-2h3.8l2 2h7.2a2 2 0 0 1 2 2v7.5a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z" />,
  back: <path d="M19 12H5.5M11 6l-6 6 6 6" />,
  server: (
    <>
      <rect x="4" y="4" width="16" height="7" rx="2" />
      <rect x="4" y="13" width="16" height="7" rx="2" />
      <path d="M8 7.5h.01M8 16.5h.01" />
    </>
  ),
  shield: <path d="M12 3.5l7 2.8v5.4c0 4.4-3 7.6-7 8.8-4-1.2-7-4.4-7-8.8V6.3z" />,
  bolt: <path d="M13 3.5L5.5 13.5H11l-1 7 7.5-10H12z" />,
  spark: (
    <path d="M12 4v3.5M12 16.5V20M4 12h3.5M16.5 12H20M6.6 6.6l2.3 2.3M15.1 15.1l2.3 2.3M6.6 17.4l2.3-2.3M15.1 8.9l2.3-2.3" />
  ),
  archive: (
    <>
      <rect x="3.5" y="4.5" width="17" height="4" rx="1" />
      <path d="M5.5 8.5v9a2 2 0 0 0 2 2h9a2 2 0 0 0 2-2v-9M10 12.5h4" />
    </>
  ),
  restore: (
    <>
      <path d="M4 12a8 8 0 1 0 2.4-5.7" />
      <path d="M4 4.5v4.5h4.5" />
    </>
  ),
  alert: (
    <>
      <path d="M12 9.5v4M12 16.8v.2" />
      <path d="M10.3 4.5L3 17.5a2 2 0 0 0 1.7 3h14.6a2 2 0 0 0 1.7-3L13.7 4.5a2 2 0 0 0-3.4 0z" />
    </>
  ),
  spin: <path d="M12 3.5a8.5 8.5 0 1 0 8.5 8.5" />,
  help: (
    <>
      <circle cx="12" cy="12" r="8.5" />
      <path d="M9.7 9.5a2.4 2.4 0 0 1 4.7.7c0 1.6-2.4 2-2.4 3.5M12 16.9v.1" />
    </>
  ),
  gear: (
    <>
      <circle cx="12" cy="12" r="2.8" />
      <path d="M19.2 14.6l1.3 1-1.8 3.1-1.6-.5a7.5 7.5 0 0 1-2.2 1.3l-.3 1.6h-3.6l-.3-1.6a7.5 7.5 0 0 1-2.2-1.3l-1.6.5-1.8-3.1 1.3-1a7.6 7.6 0 0 1 0-2.6l-1.3-1 1.8-3.1 1.6.5a7.5 7.5 0 0 1 2.2-1.3l.3-1.6h3.6l.3 1.6a7.5 7.5 0 0 1 2.2 1.3l1.6-.5 1.8 3.1-1.3 1a7.6 7.6 0 0 1 0 2.6z" />
    </>
  ),
  power: (
    <>
      <path d="M12 3v8" />
      <path d="M6.3 6.8a8 8 0 1 0 11.4 0" />
    </>
  ),
  link: (
    <>
      <path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1" />
      <path d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1" />
    </>
  ),
  inbox: (
    <>
      <path d="M4 13.5l2.5-8h11l2.5 8v5a1.5 1.5 0 0 1-1.5 1.5h-13A1.5 1.5 0 0 1 4 18.5z" />
      <path d="M4 13.5h4.5l1 2h5l1-2H20" />
    </>
  ),
  more: (
    <>
      <circle cx="5.5" cy="12" r="1.2" fill="currentColor" stroke="none" />
      <circle cx="12" cy="12" r="1.2" fill="currentColor" stroke="none" />
      <circle cx="18.5" cy="12" r="1.2" fill="currentColor" stroke="none" />
    </>
  ),
  sun: (
    <>
      <circle cx="12" cy="12" r="4" />
      <path d="M12 3v2M12 19v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M3 12h2M19 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" />
    </>
  ),
  moon: <path d="M20 14.5A8 8 0 1 1 9.5 4a6.5 6.5 0 0 0 10.5 10.5z" />,
  monitor: (
    <>
      <rect x="3" y="4.5" width="18" height="12" rx="2" />
      <path d="M8.5 20h7M12 16.5V20" />
    </>
  ),
  refresh: (
    <>
      <path d="M19.5 12a7.5 7.5 0 1 1-2.2-5.3" />
      <path d="M19.5 4.5v4h-4" />
    </>
  ),
  trash: <path d="M4.5 7h15M9.5 7V4.5h5V7M6.5 7l1 12.5h9l1-12.5" />,
  pin: (
    <>
      <path d="M14.5 3.8l5.7 5.7-2.7 1-3.6 3.6-.4 3.9-1.4 1.4-6.6-6.6 1.4-1.4 3.9-.4 3.6-3.6z" />
      <path d="M8.2 15.8L3.8 20.2" />
    </>
  ),
  panelR: (
    <>
      <rect x="3" y="4" width="18" height="16" rx="2.5" />
      <path d="M14.5 4v16" />
    </>
  ),
  info: (
    <>
      <circle cx="12" cy="12" r="8.5" />
      <path d="M12 11v5M12 8v.2" />
    </>
  ),
  sliders: (
    <>
      <path d="M4 7h10M18 7h2M4 17h4M12 17h8" />
      <circle cx="16" cy="7" r="2" />
      <circle cx="10" cy="17" r="2" />
    </>
  ),
  cpu: (
    <>
      <rect x="6.5" y="6.5" width="11" height="11" rx="2" />
      <path d="M9.5 3v3.5M14.5 3v3.5M9.5 17.5V21M14.5 17.5V21M3 9.5h3.5M3 14.5h3.5M17.5 9.5H21M17.5 14.5H21" />
    </>
  ),
  phone: (
    <>
      <rect x="7" y="3" width="10" height="18" rx="2.5" />
      <path d="M11 17.8h2" />
    </>
  ),
};

const VENDOR_GLYPHS: Record<ProviderKind, ReactNode> = {
  cursor: <><path d="M12 2.8l8 4.6v9.2l-8 4.6-8-4.6V7.4z" /><path d="M4.4 7.6L12 12l7.6-4.4M12 12v8.9" /></>,
  agy: <><path d="M4.5 19L12 4.5 19.5 19" /><path d="M8.2 13.5h7.6" /></>,
  codex: <path d="M8.5 7.5L4 12l4.5 4.5M15.5 7.5L20 12l-4.5 4.5M13.5 5.5l-3 13" />,
  claude: <path d="M12 3.5v17M4.6 7.75l14.8 8.5M4.6 16.25l14.8-8.5" />,
  mock: <><circle cx="12" cy="12" r="7" /><path d="M9 12h6M12 9v6" /></>,
};

export const VENDOR_LABELS: Record<ProviderKind, string> = {
  cursor: "Cursor",
  agy: "Antigravity",
  codex: "Codex",
  claude: "Claude Code",
  mock: "Mock",
};

export function Icon(props: { name: IconName; size?: number; className?: string; spin?: boolean }) {
  const size = props.size ?? 16;
  const classes = [styles.ico, props.spin ? styles.spin : "", props.className ?? ""].filter(Boolean).join(" ");
  return (
    <svg className={classes} viewBox="0 0 24 24" width={size} height={size} aria-hidden="true">
      {PATHS[props.name]}
    </svg>
  );
}

export function VendorBadge(props: { kind: ProviderKind; size?: "xs" | "md" | "lg" }) {
  const size = props.size ?? "xs";
  const iconSize = size === "lg" ? 22 : size === "md" ? 16 : 10;
  return (
    <span className={`${styles.vm} ${styles[size]}`} data-vendor={props.kind} title={VENDOR_LABELS[props.kind]}>
      <svg className={styles.ico} viewBox="0 0 24 24" width={iconSize} height={iconSize} aria-hidden="true">
        {VENDOR_GLYPHS[props.kind]}
      </svg>
    </span>
  );
}
