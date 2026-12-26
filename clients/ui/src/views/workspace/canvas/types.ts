// 隔离画布与主界面之间只传递可序列化数据及受控交互编号。

export type CanvasInput =
  string | number | boolean | null | { eventType: "mouse" | "keyboard" | "focus"; key?: string };

export type CanvasRequest =
  | { type: "load"; source: string; data: string; localState: string; theme: "light" | "dark" }
  | { type: "event"; id: string; value: CanvasInput }
  | { type: "theme"; theme: "light" | "dark" };

export type CanvasReply = { type: "render"; payload: string } | { type: "error"; message: string };

export interface CanvasNode {
  marker: "mesh-canvas-node";
  type: string;
  props: Record<string, unknown>;
}

export function array(value: unknown): unknown[] {
  return Array.isArray(value) ? value : [];
}

export function text(value: unknown): string {
  return typeof value === "string" || typeof value === "number" ? String(value) : "";
}

export function recordOf(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

export function isCanvasNode(value: unknown): value is CanvasNode {
  const node = recordOf(value);
  return (
    node.marker === "mesh-canvas-node" &&
    typeof node.type === "string" &&
    node.props !== null &&
    typeof node.props === "object" &&
    !Array.isArray(node.props)
  );
}

export function eventId(value: unknown): string | null {
  const id = recordOf(value).event;
  return typeof id === "string" && /^\d{1,12}$/.test(id) ? id : null;
}

export function parseCanvasReply(raw: string) {
  if (raw.length > 4_000_000) throw new Error("画布内容超出预览上限");
  const parsed: unknown = JSON.parse(raw);
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("画布返回的数据格式无效");
  }
  const data = parsed as Record<string, unknown>;
  if (!("tree" in data)) {
    throw new Error("画布返回的数据缺少内容");
  }
  let count = 0;
  const inspect = (value: unknown, depth: number) => {
    if (++count > 80_000 || depth > 80) throw new Error("画布内容超出预览上限");
    if (value && typeof value === "object") {
      for (const child of Object.values(value)) inspect(child, depth + 1);
    }
  };
  inspect(data, 0);
  return {
    tree: data.tree,
    view: Array.isArray(data.view) ? data.view.map(recordOf) : [],
    state: typeof data.state === "string" ? data.state : "",
  };
}
