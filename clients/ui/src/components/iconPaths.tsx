// 1.5px 线性图标的路径数据（24×24 网格）与三家真实 CLI 厂商图形（含测试用 Mock）。

import type { ReactNode } from "react";
import type { ProviderKind } from "../protocol";

export const ICONS = {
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
  panelR: (
    <>
      <rect x="3" y="4" width="18" height="16" rx="2.5" />
      <path d="M14.5 4v16" />
    </>
  ),
  chevR: <path d="M9.5 6l6 6-6 6" />,
  chevD: <path d="M7 10l5 5 5-5" />,
  updown: <path d="M8 9.5l4-4 4 4M8 14.5l4 4 4-4" />,
  up: <path d="M12 19V5.5M6.5 11L12 5.5 17.5 11" />,
  down: <path d="M12 5v13.5M6.5 13L12 18.5 17.5 13" />,
  back: <path d="M19 12H5.5M11 6l-6 6 6 6" />,
  forward: <path d="M5 12h13.5M13 6l6 6-6 6" />,
  external: (
    <>
      <path d="M14 4h6v6M10 14L20 4" />
      <path d="M19 13v5a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h5" />
    </>
  ),
  stop: <rect x="7" y="7" width="10" height="10" rx="2" />,
  queue: <path d="M4 6.5h12M4 12h12M4 17.5h7M18 14.5v6M15 17.5h6" />,
  inter: (
    <>
      <path d="M5 4.5v6a4 4 0 0 0 4 4h10.5" />
      <path d="M15.5 10.5l4 4-4 4" />
    </>
  ),
  keyboard: (
    <>
      <rect x="2.5" y="5.5" width="19" height="13" rx="2.5" />
      <path d="M6.5 9.5h.01M10 9.5h.01M13.5 9.5h.01M17 9.5h.01M6.5 12.5h.01M17 12.5h.01M8.5 15h7" />
    </>
  ),
  image: (
    <>
      <rect x="3.5" y="4.5" width="17" height="15" rx="2.5" />
      <circle cx="9" cy="10" r="1.6" />
      <path d="M20.5 16l-5-5-8.5 8.5" />
    </>
  ),
  check: <path d="M5 12.5l4.5 4.5L19 7.5" />,
  x: <path d="M6.5 6.5l11 11M17.5 6.5l-11 11" />,
  scan: (
    <path d="M4 8V6a2 2 0 0 1 2-2h2M16 4h2a2 2 0 0 1 2 2v2M20 16v2a2 2 0 0 1-2 2h-2M8 20H6a2 2 0 0 1-2-2v-2M7 12h10" />
  ),
  copy: (
    <>
      <rect x="8.5" y="8.5" width="11" height="11" rx="2" />
      <path d="M15.5 8.5V6.5a2 2 0 0 0-2-2h-7a2 2 0 0 0-2 2v7a2 2 0 0 0 2 2h2" />
    </>
  ),
  folder: (
    <path d="M3.5 7.5a2 2 0 0 1 2-2h3.8l2 2h7.2a2 2 0 0 1 2 2v7.5a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z" />
  ),
  file: (
    <>
      <path d="M6.5 3.5h7l4 4v13a1.5 1.5 0 0 1-1.5 1.5h-9.5A1.5 1.5 0 0 1 5 20.5V5a1.5 1.5 0 0 1 1.5-1.5z" />
      <path d="M13.5 3.5V8H18" />
    </>
  ),
  monitor: (
    <>
      <rect x="3" y="4.5" width="18" height="12" rx="2" />
      <path d="M8.5 20h7M12 16.5V20" />
    </>
  ),
  phone: (
    <>
      <rect x="7" y="3" width="10" height="18" rx="2.5" />
      <path d="M11 17.8h2" />
    </>
  ),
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
  pin: (
    <>
      <path d="M14.5 3.8l5.7 5.7-2.7 1-3.6 3.6-.4 3.9-1.4 1.4-6.6-6.6 1.4-1.4 3.9-.4 3.6-3.6z" />
      <path d="M8.2 15.8L3.8 20.2" />
    </>
  ),
  grip: (
    <>
      <circle cx="9" cy="6.5" r="0.9" />
      <circle cx="15" cy="6.5" r="0.9" />
      <circle cx="9" cy="12" r="0.9" />
      <circle cx="15" cy="12" r="0.9" />
      <circle cx="9" cy="17.5" r="0.9" />
      <circle cx="15" cy="17.5" r="0.9" />
    </>
  ),
  alert: (
    <>
      <path d="M12 9.5v4M12 16.8v.2" />
      <path d="M10.3 4.5L3 17.5a2 2 0 0 0 1.7 3h14.6a2 2 0 0 0 1.7-3L13.7 4.5a2 2 0 0 0-3.4 0z" />
    </>
  ),
  cpu: (
    <>
      <rect x="6.5" y="6.5" width="11" height="11" rx="2" />
      <path d="M9.5 3v3.5M14.5 3v3.5M9.5 17.5V21M14.5 17.5V21M3 9.5h3.5M3 14.5h3.5M17.5 9.5H21M17.5 14.5H21" />
    </>
  ),
  spin: <path d="M12 3.5a8.5 8.5 0 1 0 8.5 8.5" />,
  info: (
    <>
      <circle cx="12" cy="12" r="8.5" />
      <path d="M12 11v5M12 8v.2" />
    </>
  ),
  clock: (
    <>
      <circle cx="12" cy="12" r="8.5" />
      <path d="M12 7.5v4.5l3 2" />
    </>
  ),
  help: (
    <>
      <circle cx="12" cy="12" r="8.5" />
      <path d="M9.7 9.5a2.4 2.4 0 0 1 4.7.7c0 1.6-2.4 2-2.4 3.5M12 16.9v.1" />
    </>
  ),
  more: (
    <>
      <circle cx="5.5" cy="12" r="1.4" fill="currentColor" stroke="none" />
      <circle cx="12" cy="12" r="1.4" fill="currentColor" stroke="none" />
      <circle cx="18.5" cy="12" r="1.4" fill="currentColor" stroke="none" />
    </>
  ),
  trash: <path d="M4.5 7h15M9.5 7V4.5h5V7M6.5 7l1 12.5h9l1-12.5" />,
  gear: (
    <>
      <circle cx="12" cy="12" r="2.8" />
      <path d="M19.2 14.6l1.3 1-1.8 3.1-1.6-.5a7.5 7.5 0 0 1-2.2 1.3l-.3 1.6h-3.6l-.3-1.6a7.5 7.5 0 0 1-2.2-1.3l-1.6.5-1.8-3.1 1.3-1a7.6 7.6 0 0 1 0-2.6l-1.3-1 1.8-3.1 1.6.5a7.5 7.5 0 0 1 2.2-1.3l.3-1.6h3.6l.3 1.6a7.5 7.5 0 0 1 2.2 1.3l1.6-.5 1.8 3.1-1.3 1a7.6 7.6 0 0 1 0 2.6z" />
    </>
  ),
  sliders: (
    <>
      <path d="M4 7h10M18 7h2M4 17h4M12 17h8" />
      <circle cx="16" cy="7" r="2" />
      <circle cx="10" cy="17" r="2" />
    </>
  ),
  power: (
    <>
      <path d="M12 3v8" />
      <path d="M6.3 6.8a8 8 0 1 0 11.4 0" />
    </>
  ),
  plug: <path d="M9 3.5v4M15 3.5v4M6.5 7.5h11v3a5.5 5.5 0 0 1-11 0zM12 16v4.5" />,
  bell: (
    <>
      <path d="M6 16.5V11a6 6 0 0 1 12 0v5.5l1.5 1.5h-15z" />
      <path d="M10 20.5h4" />
    </>
  ),
  globe: (
    <>
      <circle cx="12" cy="12" r="8.5" />
      <path d="M3.5 12h17M12 3.5c2.5 2.6 3.5 5.4 3.5 8.5s-1 5.9-3.5 8.5c-2.5-2.6-3.5-5.4-3.5-8.5s1-5.9 3.5-8.5z" />
    </>
  ),
  refresh: (
    <>
      <path d="M19.5 12a7.5 7.5 0 1 1-2.2-5.3" />
      <path d="M19.5 4.5v4h-4" />
    </>
  ),
  branch: (
    <>
      <circle cx="7" cy="5.5" r="2" />
      <circle cx="7" cy="18.5" r="2" />
      <circle cx="17" cy="8" r="2" />
      <path d="M7 7.5v9M17 10c0 4-10 3-10 6.5" />
    </>
  ),
  inbox: (
    <>
      <path d="M4 13.5l2.5-8h11l2.5 8v5a1.5 1.5 0 0 1-1.5 1.5h-13A1.5 1.5 0 0 1 4 18.5z" />
      <path d="M4 13.5h4.5l1 2h5l1-2H20" />
    </>
  ),
  download: <path d="M12 4v11M7 10.5l5 5 5-5M5 19.5h14" />,
  maximize: <path d="M9 4H4v5M15 4h5v5M20 15v5h-5M4 15v5h5" />,
  collapseAll: (
    <>
      <path d="M8 5l4 4 4-4" />
      <path d="M8 19l4-4 4 4" />
      <path d="M5 12h14" />
    </>
  ),
  eye: (
    <>
      <path d="M2.5 12s3.5-6 9.5-6 9.5 6 9.5 6-3.5 6-9.5 6-9.5-6-9.5-6z" />
      <circle cx="12" cy="12" r="2.8" />
    </>
  ),
  eyeOff: (
    <>
      <path d="M3 3l18 18" />
      <path d="M10.6 6.2A9.8 9.8 0 0 1 12 6c6 0 9.5 6 9.5 6a16.8 16.8 0 0 1-3.3 4" />
      <path d="M6.4 6.9C4 8.7 2.5 12 2.5 12s3.5 6 9.5 6c1.5 0 2.8-.3 4-.9" />
    </>
  ),
  wrap: <path d="M4 7h16M4 12h12a3 3 0 1 1 0 6h-3M15 16l-2 2 2 2M4 17h5" />,
  outline: (
    <>
      <path d="M9 6h11M9 12h11M9 18h11" />
      <circle cx="5" cy="6" r="1.2" fill="currentColor" stroke="none" />
      <circle cx="5" cy="12" r="1.2" fill="currentColor" stroke="none" />
      <circle cx="5" cy="18" r="1.2" fill="currentColor" stroke="none" />
    </>
  ),
  split: (
    <>
      <rect x="3" y="4.5" width="18" height="15" rx="2.5" />
      <path d="M12 4.5v15" />
    </>
  ),
  diff: (
    <>
      <rect x="4" y="3.5" width="16" height="17" rx="2" />
      <path d="M12 7.5v5M9.5 10h5M9.5 16h5" />
    </>
  ),
} satisfies Record<string, ReactNode>;

export type IconName = keyof typeof ICONS;

export const VENDOR_GLYPHS: Record<ProviderKind, ReactNode> = {
  agy: (
    <path
      fill="currentColor"
      d="M12 2.6C9.45 2.6 8.05 5.8 6.45 10.65C5.25 14.3 4.05 17.15 2.65 18.85C1.9 19.75 2.55 21.15 3.7 21.15C4.55 21.15 5.45 20.65 6.45 19.75C8.55 17.85 9.65 14.65 12 14.65C14.35 14.65 15.45 17.85 17.55 19.75C18.55 20.65 19.45 21.15 20.3 21.15C21.45 21.15 22.1 19.75 21.35 18.85C19.95 17.15 18.75 14.3 17.55 10.65C15.95 5.8 14.55 2.6 12 2.6Z"
    />
  ),
  codex: (
    <g
      fill="none"
      stroke="currentColor"
      strokeWidth={2.2}
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <path d="M9.45 13.47 L9.45 7.15 A3.65 3.65 0 0 1 16.66 6.36" />
      <path d="M9.45 10.53 L14.93 7.37 A3.65 3.65 0 0 1 19.21 13.22" />
      <path d="M12 9.06 L17.48 12.22 A3.65 3.65 0 0 1 14.55 18.86" />
      <path d="M14.55 10.53 L14.55 16.85 A3.65 3.65 0 0 1 7.34 17.64" />
      <path d="M14.55 13.47 L9.07 16.63 A3.65 3.65 0 0 1 4.79 10.78" />
      <path d="M12 14.94 L6.52 11.78 A3.65 3.65 0 0 1 9.45 5.14" />
    </g>
  ),
  claude: (
    <g fill="currentColor" stroke="currentColor" strokeLinecap="round">
      <circle cx="12" cy="12" r="3.4" stroke="none" />
      <line x1="12" y1="12" x2="11.6" y2="2.93" strokeWidth={2.25} />
      <line x1="12" y1="12" x2="16.54" y2="5.75" strokeWidth={1.95} />
      <line x1="12" y1="12" x2="20.74" y2="9.57" strokeWidth={2.25} />
      <line x1="12" y1="12" x2="19.44" y2="14.06" strokeWidth={1.95} />
      <line x1="12" y1="12" x2="17.33" y2="19.34" strokeWidth={2.25} />
      <line x1="12" y1="12" x2="11.66" y2="19.72" strokeWidth={1.95} />
      <line x1="12" y1="12" x2="6.99" y2="19.57" strokeWidth={2.25} />
      <line x1="12" y1="12" x2="4.65" y2="14.39" strokeWidth={1.95} />
      <line x1="12" y1="12" x2="3.5" y2="8.82" strokeWidth={2.25} />
      <line x1="12" y1="12" x2="7.19" y2="5.95" strokeWidth={1.95} />
    </g>
  ),
  mock: (
    <g
      fill="none"
      stroke="currentColor"
      strokeWidth={2.4}
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      <circle cx="12" cy="12" r="8.4" />
      <path d="M9 12h6M12 9v6" />
    </g>
  ),
};
