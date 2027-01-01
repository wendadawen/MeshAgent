// 首屏确认与实际导航绑定。迟到的启动解析、页面通知和旧核心回执均不能确认下一次加载。
import type { BrowserWindow } from "electron";
import type { DesktopCoreClient } from "./coreClient.js";
import {
  clearActiveUiFileFallback,
  createUiConfirmWatchdog,
  resolveInitialUiFromCore,
  UI_CONFIRM_WATCHDOG_MS,
  type ActiveUiState,
  type InitialUiBundleDto,
} from "./uiBundle.js";

export class UiNavigation {
  active: ActiveUiState;
  private sequence = 0;
  private url = "";
  private readonly watchdog = createUiConfirmWatchdog(UI_CONFIRM_WATCHDOG_MS, () => this.rollback(true));

  constructor(
    private readonly data: string,
    private readonly bundled: string,
    private readonly entry: string,
    private readonly core: () => DesktopCoreClient | null,
    private readonly window: () => BrowserWindow | null,
  ) {
    this.active = resolveInitialUiFromCore(data,bundled,null);
  }

  sync() {
    void this.core()?.invoke("mesh_select_ui", {...this.active}).catch(() => undefined);
  }

  select(next: ActiveUiState) {
    this.watchdog.disarm();
    this.url = "";
    this.active = next;
    this.sync();
  }

  async load() {
    const win = this.window();
    if (!win || win.isDestroyed()) return;
    const url = new URL(this.entry);
    if (this.active.usingBundle) url.searchParams.set("boot",String(++this.sequence));
    this.url = url.href;
    if (!this.active.confirmed) this.watchdog.arm();
    await win.loadURL(this.url);
  }

  async ready(url: string) {
    const {version,confirmed} = this.active;
    const core = this.core();
    if (!core || !version || confirmed || !url || this.url !== url) return;
    const ok = await core.invoke<boolean>("mesh_ui_ready",{version}).catch(()=>false);
    if (!ok || core !== this.core() || this.url !== url) return;
    this.active.confirmed = true;
    this.watchdog.disarm();
  }

  reload(candidate: InitialUiBundleDto | null) {
    const win = this.window();
    if (!win || win.isDestroyed()) return;
    const next = resolveInitialUiFromCore(this.data,this.bundled,candidate);
    this.select(next);
    void win.webContents.session.clearCache().catch(()=>undefined).then(()=>{
      return this.active === next ? this.load() : undefined;
    }).catch(()=>this.rollback(true));
  }

  rollback(reload: boolean) {
    if (!this.window() || this.active.confirmed) return;
    clearActiveUiFileFallback(this.data);
    void this.core()?.invoke("mesh_rollback_ui_bundle").catch(()=>undefined);
    if (reload) this.reload(null);
    else this.select(resolveInitialUiFromCore(this.data,this.bundled,null));
  }
}
