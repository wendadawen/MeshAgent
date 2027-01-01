// 原生输入会聚焦所在窗口，隐藏的子视图又没有可抓取的合成帧。
// 只在操作期间将目标页托管到不接收焦点、不显示的原生窗口。
import {
  BaseWindow,
  type BrowserWindow,
  type Rectangle,
  type WebContentsView,
} from "electron";

const hosts = new WeakMap<BrowserWindow, BaseWindow>();

function backgroundHost(win: BrowserWindow) {
  let host = hosts.get(win);
  if (!host || host.isDestroyed()) {
    host = new BaseWindow({ show: false, focusable: false });
    hosts.set(win, host);
    win.once("closed", () => {
      if (host && !host.isDestroyed()) host.destroy();
    });
  }
  return host;
}

export class PageWork {
  private disposed = false;
  private isolated = 0;
  private commands = 0;
  private panel: Rectangle | null = null;

  constructor(
    private readonly view: WebContentsView,
    private readonly win: BrowserWindow,
  ) {}

  get attached() {
    return this.isolated === 0;
  }

  layout(panel: Rectangle | null) {
    this.panel = panel;
    if (!this.attached) return;
    if (panel) this.view.setBounds(panel);
    this.view.setVisible(Boolean(panel));
  }

  begin(method: string): () => void {
    const wc = this.view.webContents;
    const input = method.startsWith("Input.") || method === "DOM.focus";
    const capture = method === "Page.captureScreenshot";
    const isolate =
      (input && (!this.attached || this.win.webContents.isFocused())) ||
      (capture && (!this.attached || !this.panel || !this.win.isVisible()));
    if (isolate && this.isolated++ === 0) {
      this.win.contentView.removeChildView(this.view);
      // 面板坐标可能超出隐藏窗口的范围，只沿用最后一个有效尺寸。
      const { width, height } = this.view.getBounds();
      this.view.setBounds({ x: 0, y: 0, width, height });
      backgroundHost(this.win).contentView.addChildView(this.view);
      this.view.setVisible(true);
    }
    if (++this.commands === 1) wc.setBackgroundThrottling(false);
    if (capture) wc.invalidate();
    return () => {
      if (this.disposed || this.win.isDestroyed() || wc.isDestroyed()) return;
      if (--this.commands === 0) wc.setBackgroundThrottling(true);
      if (isolate && --this.isolated === 0) {
        backgroundHost(this.win).contentView.removeChildView(this.view);
        this.layout(this.panel);
        this.win.contentView.addChildView(this.view);
      }
    };
  }

  dispose(): void {
    this.disposed = true;
    const host = hosts.get(this.win);
    if (!this.attached && host && !host.isDestroyed())
      host.contentView.removeChildView(this.view);
  }
}
