// 全局界面异常隔离边界：兜住任意子页渲染错误，避免单个局部异常导致整屏白屏。

import { Component, type ErrorInfo, type ReactNode } from "react";
import { Button } from "./controls";
import styles from "./ErrorBoundary.module.css";

interface Props {
  children: ReactNode;
  onReset?: () => void;
}

interface State {
  error: Error | null;
}

export class ErrorBoundary extends Component<Props, State> {
  state: State = { error: null };

  static getDerivedStateFromError(error: Error): State {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("[MeshAgent] 界面渲染异常:", error, info.componentStack);
  }

  private reset = () => {
    this.setState({ error: null });
    this.props.onReset?.();
  };

  render() {
    if (!this.state.error) return this.props.children;
    return (
      <div className={styles.wrap} role="alert">
        <div className={styles.card}>
          <h2 className={styles.title}>当前页面遇到异常</h2>
          <p className={styles.detail}>{this.state.error.message || "未知渲染错误"}</p>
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
