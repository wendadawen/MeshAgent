// 系统自动唤醒消息解析：将后台任务完成与定时唤醒的结构化文本解析为紧凑折叠卡片数据，零协议变更兼容全部历史会话。

export type SystemWakeTone = "ok" | "error" | "warn" | "info";

export interface SystemWakeMessage {
  kind: "bg_task" | "timer";
  kindLabel: string;
  title: string;
  taskId: string;
  tone: SystemWakeTone;
  statusLabel: string;
  detailLabel: string;
  detail: string;
}

const BG_TASK_PREFIX = "[后台任务完成] ";
const TIMER_PREFIX = "[定时唤醒] ";
const OVERDUE_TIMER_PREFIX = "[定时唤醒·已逾期] ";

const hasNewline = (s: string): boolean => s.includes("\n") || s.includes("\r");

/** 从指定位置提取单个 `「title」（task_id: id）` 头部，纯 indexOf 线性扫描杜绝 ReDoS 与跨行注入。 */
function parseHeadToken(
  text: string,
  prefixLen: number,
): { title: string; taskId: string; afterIdx: number } | null {
  if (text[prefixLen] !== "「") return null;
  const titleStart = prefixLen + 1;
  const sep = "」（task_id: ";
  const sepIdx = text.indexOf(sep, titleStart);
  if (sepIdx <= titleStart) return null;
  const title = text.slice(titleStart, sepIdx);
  if (!title || hasNewline(title)) return null;
  const idStart = sepIdx + sep.length;
  const idEnd = text.indexOf("）", idStart);
  if (idEnd <= idStart) return null;
  const taskId = text.slice(idStart, idEnd);
  if (!taskId || hasNewline(taskId)) return null;
  return { title, taskId, afterIdx: idEnd + 1 };
}

function parseBgTailDetail(rest: string): string {
  const headerRe = /^(?:[ \t]*\r?\n)+最近输出：(?:[ \t]*\r?\n)+/;
  const header = headerRe.exec(rest);
  if (!header) return rest.trim();
  const afterHeader = rest.slice(header[0].length);
  const fenceOpen = /^```[A-Za-z0-9_-]*[ \t]*(?:\r?\n|$)/.exec(afterHeader);
  if (!fenceOpen) {
    if (/^```[ \t]*```[ \t]*\r?\n?$/.test(afterHeader)) return "";
    return afterHeader.trim();
  }
  const inner = afterHeader.slice(fenceOpen[0].length).replace(/[ \t\r\n]+$/, "");
  if (!inner || inner === "```") return "";
  const lines = inner.split(/\r?\n/);
  if (lines.length > 0 && lines[lines.length - 1]!.trim() === "```") {
    lines.pop();
    return lines.join("\n").trimEnd();
  }
  // 未闭合围栏保持原文，不误截内容。
  return inner;
}

/** 解析后台任务与定时唤醒系统消息；普通用户消息与超长输入均保持 O(n) 线性耗时。 */
export function parseSystemWakeMessage(text: string): SystemWakeMessage | null {
  if (!text.startsWith("[")) return null;

  if (text.startsWith(BG_TASK_PREFIX)) {
    const head = parseHeadToken(text, BG_TASK_PREFIX.length);
    if (!head) return null;
    const stateSep = "，状态：";
    if (!text.startsWith(stateSep, head.afterIdx)) return null;
    const stateStart = head.afterIdx + stateSep.length;
    const stateText = text.startsWith("成功", stateStart)
      ? "成功"
      : text.startsWith("失败", stateStart)
        ? "失败"
        : null;
    if (!stateText) return null;
    const exitSep = "（退出码 ";
    const exitPrefixIdx = stateStart + stateText.length;
    if (!text.startsWith(exitSep, exitPrefixIdx)) return null;
    const exitStart = exitPrefixIdx + exitSep.length;
    const durSep = "），耗时 ";
    const exitEnd = text.indexOf(durSep, exitStart);
    if (exitEnd <= exitStart) return null;
    const exitCode = text.slice(exitStart, exitEnd);
    if (!exitCode || hasNewline(exitCode)) return null;
    const durStart = exitEnd + durSep.length;
    const durEnd = text.indexOf("。", durStart);
    if (durEnd <= durStart) return null;
    const duration = text.slice(durStart, durEnd);
    if (!duration || hasNewline(duration)) return null;

    const rest = text.slice(durEnd + 1);
    const ok = stateText === "成功";
    const statusLabel = ok
      ? `成功 · ${duration}`
      : exitCode === "未知"
        ? `失败 · ${duration}`
        : `失败 (${exitCode}) · ${duration}`;
    return {
      kind: "bg_task",
      kindLabel: "后台任务",
      title: head.title,
      taskId: head.taskId,
      tone: ok ? "ok" : "error",
      statusLabel,
      detailLabel: "最近输出",
      detail: parseBgTailDetail(rest),
    };
  }

  if (text.startsWith(TIMER_PREFIX)) {
    const head = parseHeadToken(text, TIMER_PREFIX.length);
    if (!head) return null;
    const sep = "已到点：";
    if (!text.startsWith(sep, head.afterIdx)) return null;
    let bodyStart = head.afterIdx + sep.length;
    if (text.startsWith("\r\n", bodyStart)) bodyStart += 2;
    else if (text.startsWith("\n", bodyStart)) bodyStart += 1;
    return {
      kind: "timer",
      kindLabel: "定时唤醒",
      title: head.title,
      taskId: head.taskId,
      tone: "info",
      statusLabel: "已到点",
      detailLabel: "唤醒内容",
      detail: text.slice(bodyStart).trim(),
    };
  }

  if (text.startsWith(OVERDUE_TIMER_PREFIX)) {
    const head = parseHeadToken(text, OVERDUE_TIMER_PREFIX.length);
    if (!head) return null;
    const delaySep = "原定时间已过（逾期 ";
    if (!text.startsWith(delaySep, head.afterIdx)) return null;
    const delayStart = head.afterIdx + delaySep.length;
    const tailSep = "），现补发一次唤醒：";
    const delayEnd = text.indexOf(tailSep, delayStart);
    if (delayEnd <= delayStart) return null;
    const delay = text.slice(delayStart, delayEnd);
    if (!delay || hasNewline(delay)) return null;
    let bodyStart = delayEnd + tailSep.length;
    if (text.startsWith("\r\n", bodyStart)) bodyStart += 2;
    else if (text.startsWith("\n", bodyStart)) bodyStart += 1;
    return {
      kind: "timer",
      kindLabel: "定时唤醒",
      title: head.title,
      taskId: head.taskId,
      tone: "warn",
      statusLabel: `已逾期 ${delay}`,
      detailLabel: "唤醒内容",
      detail: text.slice(bodyStart).trim(),
    };
  }

  return null;
}
