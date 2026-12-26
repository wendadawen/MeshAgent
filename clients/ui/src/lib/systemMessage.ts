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

// 非贪婪匹配标题，避免单行正文出现多个 task_id 时吞并真实标题并反转状态。
const BG_TASK_HEAD_RE =
  /^\[后台任务完成\] 「(.+?)」（task_id: ([^）]+)），状态：(成功|失败)（退出码 ([^）]+)），耗时 ([^。\r\n]+)。/;
const TIMER_RE = /^\[定时唤醒\] 「(.+?)」（task_id: ([^）]+)）已到点：(?:\r?\n)?([\s\S]*)$/;
const OVERDUE_TIMER_RE =
  /^\[定时唤醒·已逾期\] 「(.+?)」（task_id: ([^）]+)）原定时间已过（逾期 ([^）]+)），现补发一次唤醒：(?:\r?\n)?([\s\S]*)$/;

const TAIL_FENCE_HEAD_RE = /^\r?\n最近输出：\r?\n```[ \t]*\r?\n/;
const EMPTY_TAIL_FENCE_RE = /^\r?\n最近输出：\r?\n```[ \t]*```[ \t]*\r?\n?$/;

/** 解析后台任务与定时唤醒系统消息；普通用户消息在首字符阶段 O(1) 返回 null。 */
export function parseSystemWakeMessage(text: string): SystemWakeMessage | null {
  if (!text.startsWith("[")) return null;

  if (text.startsWith(BG_TASK_PREFIX)) {
    const m = BG_TASK_HEAD_RE.exec(text);
    if (!m) return null;
    const [, title, taskId, stateText, exitCode, duration] = m;
    if (!title || !taskId || !stateText || !exitCode || !duration) return null;
    const rest = text.slice(m[0].length);
    let detail = "";
    const tailMatch = TAIL_FENCE_HEAD_RE.exec(rest);
    if (tailMatch) {
      // 兼容尾随换行、CRLF、空围栏与闭合围栏前的额外空白。
      const inner = rest.slice(tailMatch[0].length).replace(/\s+$/, "");
      detail = inner === "```" ? "" : inner.replace(/\r?\n```$/, "").trimEnd();
    } else if (EMPTY_TAIL_FENCE_RE.test(rest)) {
      detail = "";
    } else if (rest.trim()) {
      detail = rest.trim();
    }
    const ok = stateText === "成功";
    const statusLabel = ok
      ? `成功 · ${duration}`
      : exitCode === "未知"
        ? `失败 · ${duration}`
        : `失败 (${exitCode}) · ${duration}`;
    return {
      kind: "bg_task",
      kindLabel: "后台任务",
      title,
      taskId,
      tone: ok ? "ok" : "error",
      statusLabel,
      detailLabel: "最近输出",
      detail,
    };
  }

  if (text.startsWith(TIMER_PREFIX)) {
    const m = TIMER_RE.exec(text);
    if (!m) return null;
    const [, title, taskId, body] = m;
    if (!title || !taskId) return null;
    return {
      kind: "timer",
      kindLabel: "定时唤醒",
      title,
      taskId,
      tone: "info",
      statusLabel: "已到点",
      detailLabel: "唤醒内容",
      detail: (body ?? "").trim(),
    };
  }

  if (text.startsWith(OVERDUE_TIMER_PREFIX)) {
    const m = OVERDUE_TIMER_RE.exec(text);
    if (!m) return null;
    const [, title, taskId, delay, body] = m;
    if (!title || !taskId || !delay) return null;
    return {
      kind: "timer",
      kindLabel: "定时唤醒",
      title,
      taskId,
      tone: "warn",
      statusLabel: `已逾期 ${delay}`,
      detailLabel: "唤醒内容",
      detail: (body ?? "").trim(),
    };
  }

  return null;
}
