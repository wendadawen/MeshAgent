// Canvas SDK 的宿主动作统一沿既有工作区链接与会话操作走。
import { selectSession } from "./actions";
import { errorLine, toError } from "./errors";
import { handleMarkdownLink } from "./linkRouter";
import { toast, useMesh } from "./store";
import { openDialog } from "./ui";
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

export function handleCanvasAction(
  sessionId: string,
  path: string,
  action: Record<string, unknown>,
) {
  if (action.type === "openFile" && typeof action.path === "string") {
    // SDK 文件动作的相对路径以项目根目录为基准。
    const selection = action.selection;
    const line =
      selection && typeof selection === "object" && "startLineNumber" in selection
        ? selection.startLineNumber
        : null;
    handleMarkdownLink(
      sessionId,
      action.path + (typeof line === "number" && line > 0 ? `#L${line}` : ""),
    );
    return;
  }
  if (action.type === "openAgent" && typeof action.agentId === "string") {
    const target = useMesh
      .getState()
      .sessions.find(
        (session) => session.id === action.agentId || session.external_id === action.agentId,
      );
    if (target) selectSession(target.id);
    else toast("该会话尚未载入 MeshAgent", "alert", "", "error");
    return;
  }
  if (action.type === "newComposerChat") {
    const session = useMesh.getState().sessions.find((item) => item.id === sessionId);
    openDialog({
      kind: "new",
      dir: session?.cwd || null,
      noDir: !session?.cwd,
      initialDraft: [
        `请参考画布：${path}`,
        typeof action.userPrompt === "string" ? action.userPrompt.slice(0, 32000) : "",
      ]
        .filter(Boolean)
        .join("\n\n"),
    });
    return;
  }
  if (Object.keys(action).length) toast("当前画布动作暂不支持", "alert", "", "error");
}
