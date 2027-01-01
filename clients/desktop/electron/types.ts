// Electron 桌面端主进程与预加载脚本共享的强类型契约。

export interface DesktopBrowserTab {
  crashed: boolean;
  id: string;
  sessionId: string | null;
  title: string;
  url: string;
  loading: boolean;
  canGoBack: boolean;
  canGoForward: boolean;
}

export interface DesktopBrowserState {
  tabs: DesktopBrowserTab[];
  activeId: string | null;
  activeSessionId: string | null;
  activeBySession: Record<string, string>;
  visible: boolean;
}

export interface DesktopBrowserBounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

export type DesktopNavAction = "back" | "forward" | "reload";

export interface NotifyTarget {
  hubId: string;
  sessionId?: string;
  kind: "done" | "failed" | "approval" | "question";
  turnId?: string;
  requestId?: string;
}

export interface ErrorPayload {
  code: string;
  detail: string;
}

export interface PreviewResponseDto {
  status: number;
  content_type: string;
  csp: string | null;
  cache_control: string | null;
  x_content_type_options: string | null;
  body_base64: string;
}

export type HostEvent =
  | { event: "bridge"; payload: Record<string, unknown> }
  | {
      event: "notify_show";
      id: string;
      title: string;
      body: string;
      silent: boolean;
      target?: NotifyTarget;
    }
  | { event: "notify_dismiss"; ids: string[] }
  | { event: "app_relaunch"; app_path: string }
  | { event: "ui_reload"; version: string; ui_dist_dir: string };

export interface CoreResponseFrame {
  type: "response";
  id: number;
  ok: boolean;
  result?: unknown;
  error?: ErrorPayload;
}

export type CoreEventFrame = { type: "event" } & HostEvent;

export type CoreOutboundFrame = CoreResponseFrame | CoreEventFrame;
