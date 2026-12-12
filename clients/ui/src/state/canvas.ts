// 读取画布配套的只读 JSON 数据文件；画布仅用于展示与本地交互，不向宿主派发动作。
import { errorLine, toError } from "./errors";
import { readWorkspaceFile } from "./workspace";

export async function loadCanvasData(sessionId: string, path: string): Promise<string> {
  try {
    const data = await readWorkspaceFile(
      sessionId,
      path.replace(/\.canvas\.tsx$/i, ".canvas.data.json"),
    );
    if (data.truncated || data.binary) throw new Error("画布数据文件无法完整读取");
    const parsed: unknown = JSON.parse(data.content);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error("画布数据格式无效");
    }
    return data.content;
  } catch (err) {
    const error = toError(err);
    if (error.code === "not_found" || error.code === "path_not_found") return "{}";
    throw new Error(errorLine(err));
  }
}
