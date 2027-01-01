// 全局界面异常隔离边界：兜住任意子页渲染错误，避免单个局部异常导致整屏白屏。

import { Component, type ErrorInfo, type ReactNode } from "react";
import { ERROR_MESSAGES } from "../protocol";
import { Button } from "./controls";
import styles from "./layout.module.css";

interface Props {
  children: ReactNode;
  /** 仅在已进入错误态且 resetKey 变化时自动脱离错误态，避免正常态切换视图时整树卸载重挂载。 */
  resetKey?: string | number | null;
  onReset?: () => void;
}

interface State {
  hasError: boolean;
  error: unknown;
  prevResetKey: string | number | null | undefined;
}

function readStringProp(target: object, key: string): string | null {
  try {
    const val = (target as Record<string, unknown>)[key];
    return typeof val === "string" ? val : null;
  } catch {
    return null;
  }
}

function safeFormatObject(error: object): string {
  const seen = new WeakSet<object>();
  try {
    const json = JSON.stringify(error, (_key, value: unknown) => {
      if (typeof value === "bigint") return value.toString();
      if (typeof value === "symbol") return value.toString();
      if (typeof value === "object" && value !== null) {
        if (seen.has(value)) return "[循环引用]";
        seen.add(value);
      }
      return value;
    });
    if (json && json !== "{}") return json;
  } catch {
    // 含抛错 getter 或不可序列化属性时回退安全摘要，避免触发二次异常
  }
  try {
    const raw = Object.prototype.toString.call(error);
    if (raw && raw !== "[object Object]") return raw;
  } catch {
    // 忽略 toStringTag getter 异常
  }
  return "未知渲染错误";
}

/** 安全格式化任意抛出值（兼容无原型/循环对象、抛错 getter 与协议 ErrorPayload）。 */
export function formatBoundaryError(error: unknown): string {
  if (error === null || error === undefined) return "未知渲染错误";
  if (typeof error === "string") return error.trim() || "未知渲染错误";
  if (typeof error === "number" || typeof error === "boolean" || typeof error === "bigint") {
    return String(error);
  }
  if (typeof error === "symbol") return error.toString();
  if (typeof error === "function") return error.name ? `[Function: ${error.name}]` : "未知渲染错误";
  if (typeof error !== "object") return "未知渲染错误";

  try {
    if (error instanceof Error) {
      const msg = readStringProp(error, "message")?.trim();
      if (msg) return msg;
      const name = readStringProp(error, "name")?.trim();
      if (name) return name;
      return "未知渲染错误";
    }
  } catch {
    // instanceof 或 Symbol.hasInstance 可能抛错，继续走通用对象分支
  }

  const code = readStringProp(error, "code");
  const detail = readStringProp(error, "detail");
  if (code !== null && Object.hasOwn(ERROR_MESSAGES, code)) {
    const title = ERROR_MESSAGES[code as keyof typeof ERROR_MESSAGES];
    const trimmedDetail = detail?.trim() ?? "";
    return trimmedDetail ? `${title}：${trimmedDetail}` : title;
  }

  const message = readStringProp(error, "message")?.trim();
  if (message) return message;

  return safeFormatObject(error);
}

export class ErrorBoundary extends Component<Props, State> {
  state: State = { hasError: false, error: null, prevResetKey: this.props.resetKey };

  static getDerivedStateFromProps(props: Props, state: State): Partial<State> | null {
    if (props.resetKey !== state.prevResetKey) {
      return state.hasError
        ? { hasError: false, error: null, prevResetKey: props.resetKey }
        : { prevResetKey: props.resetKey };
    }
    return null;
  }

  static getDerivedStateFromError(error: unknown): Partial<State> {
    return { hasError: true, error };
  }

  componentDidCatch(error: unknown, info: ErrorInfo) {
    console.error("[MeshAgent] 界面渲染异常:", error, info.componentStack);
  }

  private reset = () => {
    this.setState({ hasError: false, error: null });
    this.props.onReset?.();
  };

  render() {
    if (!this.state.hasError) return this.props.children;
    return (
      <div className={styles.errWrap} role="alert">
        <div className={styles.errCard}>
          <h2 className={styles.errTitle}>当前页面遇到异常</h2>
          <p className={styles.errDetail}>{formatBoundaryError(this.state.error)}</p>
          <div className={styles.errActions}>
            <Button variant="primary" size="sm" onClick={this.reset}>
              重试恢复
            </Button>
            <Button size="sm" onClick={() => window.location.reload()}>
              重新加载
            </Button>
          </div>
        </div>
      </div>
    );
  }
}
