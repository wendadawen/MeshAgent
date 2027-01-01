// 桌面端主窗口尺寸与位置持久化（支持多显示器安全钳位，防窗口落在已断开的外接屏上）。

import fs from "node:fs";
import path from "node:path";
import { screen, type BrowserWindow } from "electron";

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

function fitWindow(rect: SavedWindowState) {
  const {x,y} = rect;
  let area = screen.getPrimaryDisplay().workArea;
  let best = 0;
  if (x !== undefined && y !== undefined) {
    for (const {workArea: wa} of screen.getAllDisplays()) {
      const overlap = Math.max(0, Math.min(x+rect.width, wa.x+wa.width)-Math.max(x,wa.x))
        * Math.max(0,Math.min(y+rect.height,wa.y+wa.height)-Math.max(y,wa.y));
      if (overlap > best) {
        best = overlap;
        area = wa;
      }
    }
  }
  const width = Math.min(rect.width,area.width);
  const height = Math.min(rect.height,area.height);
  return {
    x: best && x !== undefined ? Math.max(area.x,Math.min(x,area.x+area.width-width)) : area.x+Math.round((area.width-width)/2),
    y: best && y !== undefined ? Math.max(area.y,Math.min(y,area.y+area.height-height)) : area.y+Math.round((area.height-height)/2),
    width, height,
    minWidth: Math.min(MIN_WIDTH,area.width),
    minHeight: Math.min(MIN_HEIGHT,area.height),
    maximized:Boolean(rect.maximized)
  };
}

export class WindowStateStore {
  private readonly filePath: string;
  private saveTimer: NodeJS.Timeout | null = null;
  private latest: SavedWindowState;

  constructor(appDataDir: string) {
    this.filePath = path.join(appDataDir, "window-state.json");
    this.latest = this.load();
  }

  initialOptions() {
    return fitWindow(this.latest);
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
    const recover = () => {
      if (win.isDestroyed() || win.isMaximized() || win.isFullScreen()) return;
      const {x,y,width,height,minWidth,minHeight}=fitWindow(win.getBounds());
      win.setMinimumSize(minWidth,minHeight);
      win.setBounds({x,y,width,height});
    };
    screen.on("display-removed",recover);
    win.once("closed",()=>screen.off("display-removed",recover));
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
