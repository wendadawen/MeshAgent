import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import fs from "node:fs";
import {registerHooks} from "node:module";
import os from "node:os";
import path from "node:path";
import test from "node:test";

const stub = source => "data:text/javascript," + encodeURIComponent(source);
const electron = stub(`
  export const {app, BrowserWindow, screen}=globalThis.shell;
  export const protocol={registerSchemesAsPrivileged(){}}, powerMonitor={on(){}},dialog={},Notification={};
`);
const stubs = {
  electron,
  "./browserManager.js":stub("export class BrowserTabManager {}"),
  "./mainShell.js":stub("export function installApplicationMenu(){} export function installMainWindowNavGuards(){} export function installMainWindowContextMenu(){} export function registerDesktopProtocols(){} export function startCdpIsolationInBackground(){} export function createDesktopNetworkWatcher(){return null} export function scheduleRelaunchAndQuit(){}"),
  "./ipcGuard.js":stub("export const APP_SCHEME='meshagent';export function registerDesktopIpcHandlers(){}"),
  "./remoteSnapshot.js":stub("export function closeSnapshotCdpPool(){}"),
  "./browserSecurity.js":stub("export class BlockedPortRegistry {}"),
  "./coreClient.js":stub(`
    export function resolveCorePaths(){return {appDataDir:globalThis.shell.dir,appCacheDir:globalThis.shell.dir}}
    export class DesktopCoreClient {
      onEvent(){} onUnexpectedExit(){}
      async invoke(){return null}
      async shutdown(){globalThis.shell.events.push("shutdown")}
    }`),
};

test("多屏窗口可达，首帧前关闭不再显示，退出等待页面保存",async t=>{
  t.mock.timers.enable({apis:["setTimeout"]});
  // 桌面端只发 Mac：关窗只隐藏是 Mac 的行为，CI 在 Linux 上也按它验证。
  t.mock.property(process,"platform","darwin");
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),"mesh-window-"));
  const events=[];
  const app=Object.assign(new EventEmitter(),{
    getPath:()=>dir, getAppPath:()=>dir, isPackaged:true, whenReady:async()=>{},
    commandLine:{appendSwitch(){}}, setName(){},requestSingleInstanceLock:()=>true,
    exit:()=>events.push("exit"),quit:()=>events.push("quit"),
  });
  let win;
  class BrowserWindow extends EventEmitter{
    webContents=Object.assign(new EventEmitter(),{send(){}});
    constructor(){super();win=this}
    isDestroyed(){return false}
    isFullScreen(){return false}
    isMinimized(){return false}
    maximize(){events.push("maximize")}
    async loadURL(){events.push("load")}
    hide(){events.push("hide")}
    focus(){}
    show(){events.push("show")}
    close(){events.push("pagehide");this.emit("closed")}
  }
  const primary={workArea:{x:0,y:0,width:1280,height:800}};
  const screen=Object.assign(new EventEmitter(),{getPrimaryDisplay:()=>primary,getAllDisplays:()=>[primary]});
  globalThis.shell={app,BrowserWindow,screen,dir,events};
  const hooks=registerHooks({resolve(name,ctx,next){
    return stubs[name]?{url:stubs[name],shortCircuit:true}:next(name,ctx);
  }});
  t.after(()=>{hooks.deregister();delete globalThis.shell;fs.rmSync(dir,{recursive:true,force:true})});
  fs.writeFileSync(path.join(dir,"window-state.json"),JSON.stringify({x:100,y:-830,width:2400,height:1400,maximized:true}));
  const {WindowStateStore}=await import("../../dist-electron/windowState.js");
  const bounds=new WindowStateStore(dir).initialOptions();
  await import("../../dist-electron/main.js");
  await new Promise(resolve=>setImmediate(resolve));
  const startup=events.slice();
  win.emit("close",{preventDefault(){}});
  win.emit("ready-to-show");
  const closed=events.slice();
  app.emit("activate");
  app.emit("before-quit",{preventDefault(){}});
  await new Promise(resolve=>setImmediate(resolve));
  assert.deepEqual(startup,["load"]);
  assert.deepEqual(closed,["load","hide"]);
  assert.deepEqual(events,["load","hide","maximize","show","pagehide","shutdown","quit"]);
  assert.deepEqual([bounds.x,bounds.y,bounds.width,bounds.height],[0,0,1280,800]);
});
