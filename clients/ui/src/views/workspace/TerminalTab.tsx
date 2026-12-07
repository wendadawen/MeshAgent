// 工作区「终端」标签页：真实交互式 Hub PTY（xterm.js + 自适应尺寸 + 移动端快捷按键栏）。

import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { useCallback, useEffect, useRef, useState } from "react";
import { Button } from "../../components/controls";
import { reportError } from "../../state/errors";
import type { PanelTabItem, Session } from "../../state/types";
import { bindTabTerminal } from "../../state/ui";
import {
  createTerminal,
  listTerminals,
  onWorkspaceEvent,
  resizeTerminal,
  snapshotTerminal,
  writeTerminal,
} from "../../state/workspace";
import styles from "./TerminalTab.module.css";

function encodeBase64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

function decodeBase64Bytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) out[i] = bin.charCodeAt(i);
  return out;
}

function readXtermTheme() {
  if (typeof window === "undefined") return undefined;
  const cs = getComputedStyle(document.documentElement);
  const pick = (name: string) => cs.getPropertyValue(name).trim() || undefined;
  return {
    background: pick("--color-surface"),
    foreground: pick("--color-text"),
    cursor: pick("--color-accent"),
    selectionBackground: pick("--color-accent-soft"),
  };
}

const TOUCH_KEYS: readonly { label: string; seq: string }[] = [
  { label: "Esc", seq: "\x1b" },
  { label: "Tab", seq: "\t" },
  { label: "Ctrl+C", seq: "\x03" },
  { label: "Ctrl+D", seq: "\x04" },
  { label: "↑", seq: "\x1b[A" },
  { label: "↓", seq: "\x1b[B" },
  { label: "←", seq: "\x1b[D" },
  { label: "→", seq: "\x1b[C" },
];

export function TerminalTab(props: { session: Session; tab: PanelTabItem }) {
  const { session, tab } = props;
  const hostRef = useRef<HTMLDivElement>(null);
  const termIdRef = useRef<string | null>(tab.terminalId ?? null);
  const [termId, setTermId] = useState<string | null>(tab.terminalId ?? null);
  const [exited, setExited] = useState<{ code: number | null } | null>(null);
  const [booting, setBooting] = useState(true);
  const [relaunchSeq, setRelaunchSeq] = useState(0);

  const sendRaw = useCallback((text: string) => {
    const id = termIdRef.current;
    if (!id) return;
    void writeTerminal(id, encodeBase64(text)).catch(reportError);
  }, []);

  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    let cancelled = false;
    setBooting(true);
    setExited(null);

    const xterm = new Terminal({
      cursorBlink: true,
      fontSize: 12.5,
      fontFamily: "var(--font-mono)",
      scrollback: 3000,
      theme: readXtermTheme(),
    });
    const fit = new FitAddon();
    xterm.loadAddon(fit);
    try {
      xterm.open(el);
      fit.fit();
    } catch {
      // 测试环境（jsdom）无完整 canvas 上下文时静默降级。
    }

    const dataSub = xterm.onData((data) => {
      const id = termIdRef.current;
      if (!id) return;
      void writeTerminal(id, encodeBase64(data)).catch(reportError);
    });

    const offEvent = onWorkspaceEvent((env) => {
      const id = termIdRef.current;
      if (!id) return;
      if (env.event.type === "terminal_output" && env.event.terminal_id === id) {
        xterm.write(decodeBase64Bytes(env.event.data_base64));
      } else if (env.event.type === "terminal_exited" && env.event.terminal_id === id) {
        setExited({ code: env.event.exit_code });
      }
    });

    let resizeTimer: number | null = null;
    const syncSize = () => {
      try {
        fit.fit();
      } catch {
        return;
      }
      const id = termIdRef.current;
      if (!id) return;
      if (resizeTimer) window.clearTimeout(resizeTimer);
      resizeTimer = window.setTimeout(() => {
        void resizeTerminal(id, Math.max(20, xterm.cols), Math.max(6, xterm.rows)).catch(
          () => undefined,
        );
      }, 80);
    };

    const ro = typeof ResizeObserver !== "undefined" ? new ResizeObserver(() => syncSize()) : null;
    ro?.observe(el);

    void (async () => {
      try {
        let activeId = tab.terminalId ?? null;
        const existing = await listTerminals(session.id);
        if (activeId && !existing.some((t) => t.id === activeId)) {
          activeId = null;
        }
        // 默认标签页若尚未绑定终端，优先复用该会话已有的首个运行中终端（跨端续连）。
        if (!activeId && tab.id === "term") {
          const running = existing.find((t) => !t.exited);
          if (running) activeId = running.id;
        }
        if (!activeId) {
          const cols = Math.max(40, xterm.cols || 80);
          const rows = Math.max(12, xterm.rows || 24);
          const created = await createTerminal(session.id, cols, rows);
          activeId = created.id;
        }
        if (cancelled) return;
        termIdRef.current = activeId;
        setTermId(activeId);
        if (activeId !== tab.terminalId) {
          bindTabTerminal(session.id, tab.id, activeId);
        }
        const snap = await snapshotTerminal(activeId);
        if (cancelled) return;
        if (snap.data_base64) {
          xterm.write(decodeBase64Bytes(snap.data_base64));
        }
        if (snap.exited) {
          setExited({ code: snap.exit_code });
        }
        syncSize();
      } catch (err) {
        if (!cancelled) reportError(err);
      } finally {
        if (!cancelled) setBooting(false);
      }
    })();

    return () => {
      cancelled = true;
      if (resizeTimer) window.clearTimeout(resizeTimer);
      ro?.disconnect();
      offEvent();
      dataSub.dispose();
      xterm.dispose();
    };
    // 仅在会话、标签或用户手动重启时重建终端实例。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [session.id, tab.id, relaunchSeq]);

  const restart = () => {
    termIdRef.current = null;
    setTermId(null);
    bindTabTerminal(session.id, tab.id, undefined);
    setRelaunchSeq((v) => v + 1);
  };

  return (
    <div className={styles.root}>
      {exited ? (
        <div className={styles.banner}>
          <span>终端已退出（退出码 {exited.code ?? 0}）</span>
          <Button size="xs" onClick={restart}>
            重新启动
          </Button>
        </div>
      ) : null}
      <div className={styles.viewport} ref={hostRef} data-terminal-id={termId ?? ""} />
      {booting ? <div className={styles.bootHint}>正在连接 Hub 终端…</div> : null}
      <div className={styles.keybar}>
        {TOUCH_KEYS.map((k) => (
          <button
            key={k.label}
            type="button"
            className={styles.keyBtn}
            disabled={!termId || Boolean(exited)}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => sendRaw(k.seq)}
          >
            {k.label}
          </button>
        ))}
      </div>
    </div>
  );
}
