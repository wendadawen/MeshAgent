// 自动化输入可能要求原生焦点。仅在主界面持有焦点时，将目标页从窗口移出至输入回执。
import type { BrowserWindow, WebContentsView } from "electron";

export class PageWork {
  attached = true;
  private disposed = false;
  private inputs = 0;
  private commands = 0;

  constructor(private readonly view: WebContentsView, private readonly win: BrowserWindow) {}

  begin(method: string): () => void {
    if (++this.commands === 1) this.view.webContents.setBackgroundThrottling(false);
    const input = (method.startsWith("Input.") || method === "DOM.focus") &&
      !this.win.isDestroyed() && (!this.attached || this.win.webContents.isFocused());
    if (input && this.inputs++ === 0) {
      this.win.contentView.removeChildView(this.view);
      this.attached = false;
    }
    return () => {
      if (this.disposed || this.win.isDestroyed() || this.view.webContents.isDestroyed()) return;
      if (--this.commands === 0) this.view.webContents.setBackgroundThrottling(true);
      if (input && --this.inputs === 0) {
        this.win.contentView.addChildView(this.view);
        this.attached = true;
      }
    };
  }

  dispose(): void {
    this.disposed = true;
  }
}
