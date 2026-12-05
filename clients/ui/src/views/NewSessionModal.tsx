// 新建会话：厂商、模型、目录、权限，或从本机终端导入。

import { useEffect, useState } from "react";
import { Button } from "../components/Button";
import { Overlay } from "../components/Overlay";
import { messageOf, type MeshController, type ProviderKind } from "../state/types";
import styles from "./NewSessionModal.module.css";

type DirState = Awaited<ReturnType<MeshController["listDirs"]>>;
type TerminalRow = Awaited<ReturnType<MeshController["listTerminal"]>>[number];

export function NewSessionModal(props: { store: MeshController; onClose: () => void; onCreated: () => void }) {
  const { store } = props;
  const { listDirs, listTerminal, createSession, importTerminal } = store;
  const [tab, setTab] = useState<"new" | "import">("new");
  const [provider, setProvider] = useState<ProviderKind>("cursor");
  const [model, setModel] = useState("grok-4.7-medium");
  const [permission, setPermission] = useState<"auto" | "ask">("auto");
  const [title, setTitle] = useState("");
  const [dirs, setDirs] = useState<DirState | null>(null);
  const [rows, setRows] = useState<TerminalRow[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const info = store.providers.find((item) => item.kind === provider);
  const defaultModel = info?.default_model ?? null;
  const models = info?.models ?? [];

  useEffect(() => {
    if (defaultModel) setModel(defaultModel);
  }, [provider, defaultModel]);

  useEffect(() => {
    let stale = false;
    void listDirs(null).then((next) => {
      if (!stale) setDirs(next);
    }).catch((err: unknown) => {
      if (!stale) setError(messageOf(err));
    });
    return () => {
      stale = true;
    };
  }, [listDirs]);

  useEffect(() => {
    if (tab !== "import") return undefined;
    let stale = false;
    void listTerminal(provider).then((next) => {
      if (!stale) setRows(next);
    }).catch((err: unknown) => {
      if (!stale) setError(messageOf(err));
    });
    return () => {
      stale = true;
    };
  }, [listTerminal, tab, provider]);

  const enter = (path: string | null) => {
    setError(null);
    void listDirs(path).then(setDirs).catch((err: unknown) => setError(messageOf(err)));
  };

  const create = () => {
    if (!dirs) return;
    setBusy(true);
    void createSession({
      provider,
      model,
      cwd: dirs.current,
      permission,
      title: title.trim() || null,
    }).then(() => {
      props.onCreated();
      props.onClose();
    }).catch((err: unknown) => setError(messageOf(err))).finally(() => setBusy(false));
  };

  const importRow = (row: TerminalRow) => {
    setBusy(true);
    void importTerminal(provider, row.external_id, row.cwd, row.title).then(() => {
      props.onCreated();
      props.onClose();
    }).catch((err: unknown) => setError(messageOf(err))).finally(() => setBusy(false));
  };

  return (
    <Overlay title={tab === "new" ? "新会话" : "导入终端"} onClose={props.onClose}>
      <div className={styles.tabs}>
        <button type="button" className={tab === "new" ? styles.tabOn : styles.tab} onClick={() => setTab("new")}>新建</button>
        <button type="button" className={tab === "import" ? styles.tabOn : styles.tab} onClick={() => setTab("import")}>从终端导入</button>
      </div>
      <label className={styles.field}>
        <span>厂商</span>
        <select className={styles.control} value={provider} onChange={(event) => setProvider(event.target.value as ProviderKind)}>
          {(store.providers.length > 0 ? store.providers : [{ kind: "cursor" as const, label: "Cursor" }, { kind: "mock" as const, label: "Mock" }]).map((item) => (
            <option key={item.kind} value={item.kind}>{item.label}</option>
          ))}
        </select>
      </label>
      {tab === "new" ? (
        <>
          <label className={styles.field}>
            <span>模型</span>
            <select className={styles.control} value={model} onChange={(event) => setModel(event.target.value)}>
              {(models.length > 0 ? models : [{ id: model, label: model }]).map((item) => (
                <option key={item.id} value={item.id}>{item.label}</option>
              ))}
            </select>
          </label>
          <label className={styles.field}>
            <span>标题</span>
            <input className={styles.control} value={title} placeholder="可选" onChange={(event) => setTitle(event.target.value)} />
          </label>
          <div className={styles.field}>
            <span>权限</span>
            <div className={styles.tabs}>
              <button type="button" className={permission === "auto" ? styles.tabOn : styles.tab} onClick={() => setPermission("auto")}>全自动</button>
              <button type="button" className={permission === "ask" ? styles.tabOn : styles.tab} onClick={() => setPermission("ask")}>需审批</button>
            </div>
          </div>
          <div className={styles.field}>
            <span>目录</span>
            <div className={styles.path}>{dirs?.current ?? "读取中"}</div>
            <div className={styles.dirActions}>
              <Button variant="ghost" disabled={!dirs?.parent} onClick={() => enter(dirs?.parent ?? null)}>上级</Button>
            </div>
            <div className={styles.entries}>
              {(dirs?.entries ?? []).map((entry) => (
                <button key={entry.path} type="button" className={styles.entry} onClick={() => enter(entry.path)}>{entry.name}</button>
              ))}
            </div>
          </div>
          {error ? <p className={styles.error}>{error}</p> : null}
          <div className={styles.footer}>
            <Button variant="primary" disabled={busy || !dirs} onClick={create}>创建</Button>
          </div>
        </>
      ) : (
        <div className={styles.entries}>
          {rows.length === 0 ? <p className={styles.muted}>没有可导入的终端会话</p> : null}
          {rows.map((row) => (
            <button key={row.external_id} type="button" className={styles.entry} disabled={busy} onClick={() => importRow(row)}>
              <strong>{row.title}</strong>
              <span className={styles.muted}>{row.cwd}</span>
            </button>
          ))}
          {error ? <p className={styles.error}>{error}</p> : null}
        </div>
      )}
    </Overlay>
  );
}
