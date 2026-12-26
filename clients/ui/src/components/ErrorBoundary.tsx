// 全局界面异常隔离边界：兜住任意子页渲染错误，避免单个局部异常导致整屏白屏。

import { Component, type ErrorInfo, type ReactNode } from "react";
import { Button } from "./controls";
import styles from "./ErrorBoundary.module.css";

interface Props {
  children: ReactNode;
  onReset?: () => void;
}

interface State {
  hasError: boolean;
  error: unknown;
}

/** 安全格式化任意抛出值（兼容 Error、字符串、空值、数字与对象），避免渲染期二次崩屏或丢失原文。 */
function formatBoundaryError(error: unknown): string {
  if (error instanceof Error) return error.message || error.name || "未知渲染错误";
  if (typeof error === "string") return error.trim() || "未知渲染错误";
  if (error === null || error === undefined) return "未知渲染错误";
  if (typeof error === "number" || typeof error === "boolean" || typeof error === "bigint") {
    return String(error);
  }
  if (typeof error === "object" && "message" in error && typeof error.message === "string") {
    return error.message.trim() || "未知渲染错误";
  }
  try {
    return JSON.stringify(error) || "未知渲染错误";
  } catch {
    return String(error) || "未知渲染错误";
  }
}

export class ErrorBoundary extends Component<Props, State> {
  state: State = { hasError: false, error: null };

  static getDerivedStateFromError(error: unknown): State {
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
      <div className={styles.wrap} role="alert">
        <div className={styles.card}>
          <h2 className={styles.title}>当前页面遇到异常</h2>
          <p className={styles.detail}>{formatBoundaryError(this.state.error)}</p>
          <div className={styles.actions}>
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
