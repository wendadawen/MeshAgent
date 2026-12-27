// 桌面端主窗口尺寸与位置持久化（支持多显示器安全钳位，防窗口落在已断开的外接屏上）。

import fs from "node:fs";
import path from "node:path";
import { screen, type BrowserWindow, type Rectangle } from "electron";

const DEFAULT_WIDTH = 1280;
const DEFAULT_HEIGHT = 820;
const MIN_WIDTH = 860;
const MIN_HEIGHT = 560;

interface SavedWindowState {
  x?: number;
  y?: number;
  width: number;
  height: number;
  maximized?: boolean;
}

function isRectVisible(rect: Rectangle): boolean {
  const displays = screen.getAllDisplays();
  return displays.some((d) => {
    const wa = d.workArea;
    const overlapW =
      Math.min(rect.x + rect.width, wa.x + wa.width) - Math.max(rect.x, wa.x);
    const overlapH =
      Math.min(rect.y + rect.height, wa.y + wa.height) - Math.max(rect.y, wa.y);
    return overlapW >= 120 && overlapH >= 120;
  });
}

export class WindowStateStore {
  private readonly filePath: string;
  private saveTimer: NodeJS.Timeout | null = null;
  private latest: SavedWindowState;

  constructor(appDataDir: string) {
    this.filePath = path.join(appDataDir, "window-state.json");
    this.latest = this.load();
  }

  initialOptions(): {
    x?: number;
    y?: number;
    width: number;
    height: number;
    maximized: boolean;
  } {
    const { x, y, width, height, maximized } = this.latest;
    if (
      typeof x === "number" &&
      typeof y === "number" &&
      isRectVisible({ x, y, width, height })
    ) {
      return { x, y, width, height, maximized: Boolean(maximized) };
    }
    return { width, height, maximized: Boolean(maximized) };
  }

  attach(win: BrowserWindow): void {
    const capture = () => {
      if (win.isDestroyed() || win.isFullScreen() || win.isMinimized()) return;
      const maximized = win.isMaximized();
      if (!maximized) {
        const b = win.getBounds();
        this.latest = {
          x: b.x,
          y: b.y,
          width: Math.max(MIN_WIDTH, b.width),
          height: Math.max(MIN_HEIGHT, b.height),
          maximized: false,
        };
      } else {
        this.latest = { ...this.latest, maximized: true };
      }
      this.scheduleSave();
    };
    win.on("resize", capture);
    win.on("move", capture);
    win.on("maximize", capture);
    win.on("unmaximize", capture);
  }

  flushNow(): void {
    if (this.saveTimer) {
      clearTimeout(this.saveTimer);
      this.saveTimer = null;
    }
    try {
      fs.mkdirSync(path.dirname(this.filePath), { recursive: true });
      const tmp = `${this.filePath}.tmp`;
      fs.writeFileSync(tmp, JSON.stringify(this.latest, null, 2), {
        mode: 0o600,
      });
      fs.renameSync(tmp, this.filePath);
    } catch {
      // 窗口位置持久化失败不影响应用正常使用
    }
  }

  private scheduleSave(): void {
    if (this.saveTimer) clearTimeout(this.saveTimer);
    this.saveTimer = setTimeout(() => {
      this.saveTimer = null;
      this.flushNow();
    }, 300);
  }

  private load(): SavedWindowState {
    try {
      const raw = JSON.parse(
        fs.readFileSync(this.filePath, "utf8"),
      ) as Partial<SavedWindowState>;
      const width =
        typeof raw.width === "number" && Number.isFinite(raw.width)
          ? Math.max(MIN_WIDTH, Math.round(raw.width))
          : DEFAULT_WIDTH;
      const height =
        typeof raw.height === "number" && Number.isFinite(raw.height)
          ? Math.max(MIN_HEIGHT, Math.round(raw.height))
          : DEFAULT_HEIGHT;
      return {
        x:
          typeof raw.x === "number" && Number.isFinite(raw.x)
            ? Math.round(raw.x)
            : undefined,
        y:
          typeof raw.y === "number" && Number.isFinite(raw.y)
            ? Math.round(raw.y)
            : undefined,
        width,
        height,
        maximized: Boolean(raw.maximized),
      };
    } catch {
      return { width: DEFAULT_WIDTH, height: DEFAULT_HEIGHT };
    }
  }
}
