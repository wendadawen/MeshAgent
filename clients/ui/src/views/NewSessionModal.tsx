// 新建会话弹窗（1:1 对齐 docs/prototype/meshagent.html：Agent 协议卡片、.mlist 模型行、强度/快速开关、最近目录与面包屑）。

import { useEffect, useMemo, useState } from "react";
import { Button } from "../components/Button";
import { Icon, VENDOR_LABELS, VendorBadge } from "../components/Icon";
import { EFFORT_LABELS, formatLimit } from "../components/ModelPopover";
import { Overlay } from "../components/Overlay";
import { folderName, shortPath } from "../state/prefs";
import { messageOf, type MeshController, type ProviderKind } from "../state/types";
import styles from "./NewSessionModal.module.css";

type DirState = Awaited<ReturnType<MeshController["listDirs"]>>;

const PROTO_BADGE: Record<ProviderKind, string> = {
  cursor: "ACP",
  agy: "ACP",
  codex: "JSON-RPC",
  claude: "Stream",
  mock: "Mock",
};

export function NewSessionModal(props: {
  store: MeshController;
  initialCwd: string | null;
  onClose: () => void;
  onCreated: () => void;
}) {
  const { store } = props;
  const { listDirs, createSession, lastPreset } = store;

  const [provider, setProvider] = useState<ProviderKind>(lastPreset.provider);
  const [model, setModel] = useState(lastPreset.model);
  const [effort, setEffort] = useState<string | null>(lastPreset.effort);
  const [fast, setFast] = useState(lastPreset.fast);
  const [permission, setPermission] = useState<"auto" | "ask">(lastPreset.permission);
  const [noDir, setNoDir] = useState(false);
  const [dirs, setDirs] = useState<DirState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const info = store.providers.find((item) => item.kind === provider) ?? null;
  const models = info?.models ?? [];
  const activeModel = models.find((m) => m.id === model) ?? models[0] ?? null;

  const recentDirs = useMemo(() => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const s of store.sessions) {
      if (s.cwd && !seen.has(s.cwd)) {
        seen.add(s.cwd);
        out.push(s.cwd);
        if (out.length >= 4) break;
      }
    }
    return out;
  }, [store.sessions]);

  useEffect(() => {
    if (!info) return;
    if (!models.some((m) => m.id === model)) {
      const next = models.find((m) => m.id === info.default_model) ?? models[0] ?? null;
      if (next) {
        setModel(next.id);
        setEffort(next.default_effort);
        setFast(false);
      }
    }
  }, [info, models, model]);

  useEffect(() => {
    let stale = false;
    void listDirs(props.initialCwd)
      .then((next) => { if (!stale) setDirs(next); })
      .catch((err: unknown) => { if (!stale) setError(messageOf(err)); });
    return () => { stale = true; };
  }, [listDirs, props.initialCwd]);

  const enterDir = (path: string | null) => {
    setError(null);
    void listDirs(path)
      .then(setDirs)
      .catch((err: unknown) => setError(messageOf(err)));
  };

  const crumbs = useMemo(() => {
    if (!dirs?.current) return [];
    const raw = dirs.current.split("/").filter(Boolean);
    return raw.map((part, idx) => ({
      label: part,
      path: `/${raw.slice(0, idx + 1).join("/")}`,
    }));
  }, [dirs]);

  const create = () => {
    if (!noDir && !dirs) return;
    setBusy(true);
    setError(null);
    void createSession({
      provider,
      model: activeModel?.id ?? model,
      effort: activeModel && activeModel.efforts.length > 0 ? effort : null,
      fast: Boolean(activeModel?.supports_fast && fast),
      cwd: noDir ? null : (dirs?.current ?? null),
      permission,
      title: null,
    })
      .then(() => {
        props.onCreated();
        props.onClose();
      })
      .catch((err: unknown) => setError(messageOf(err)))
      .finally(() => setBusy(false));
  };

  return (
    <Overlay
      title="新建会话"
      onClose={props.onClose}
      footer={
        <>
          <Button variant="ghost" onClick={props.onClose}>取消</Button>
          <Button variant="primary" disabled={busy || (!noDir && !dirs)} onClick={create}>
            {busy ? "创建中…" : "创建"}
          </Button>
        </>
      }
    >
      <div className={styles.fl}>Agent</div>
      <div className={styles.vgrid}>
        {store.providers.map((item) => (
          <button
            key={item.kind}
            type="button"
            disabled={!item.available}
            className={provider === item.kind ? `${styles.vcard} ${styles.vcardOn}` : styles.vcard}
            onClick={() => setProvider(item.kind)}
          >
            <VendorBadge kind={item.kind} size="md" />
            <div className={styles.vinfo}>
              <span className={styles.vname}>{VENDOR_LABELS[item.kind]}</span>
              <span className={styles.vmeta}>
                <i className={item.available ? styles.okDot : styles.offDot} />
                <span>{item.available ? (item.version ?? "可用") : "未安装"}</span>
              </span>
            </div>
            <span className={styles.proto}>{PROTO_BADGE[item.kind]}</span>
          </button>
        ))}
      </div>

      {models.length > 0 ? (
        <>
          <div className={styles.fl}>模型</div>
          <div className={styles.mlist}>
            {models.map((item) => (
              <button
                key={item.id}
                type="button"
                className={model === item.id ? `${styles.mrow} ${styles.mrowOn}` : styles.mrow}
                onClick={() => {
                  setModel(item.id);
                  setEffort(item.default_effort);
                  if (!item.supports_fast) setFast(false);
                }}
              >
                <span className={styles.mn}>{item.label}</span>
                <span className={styles.spacer} />
                {!item.supports_image ? <span className={styles.tag}>不收图片</span> : null}
                <span className={styles.mc}>{formatLimit(item.context_limit)}</span>
                <span className={styles.ck}>{model === item.id ? <Icon name="check" size={14} /> : null}</span>
              </button>
            ))}
          </div>

          {activeModel && activeModel.efforts.length > 1 ? (
            <div className={styles.fl}>
              <span>推理强度</span>
              <span className={styles.spacer} />
              <div className={styles.seg}>
                {activeModel.efforts.map((eff) => (
                  <button
                    key={eff}
                    type="button"
                    className={effort === eff ? styles.segOn : styles.segBtn}
                    onClick={() => setEffort(eff)}
                  >
                    {EFFORT_LABELS[eff] ?? eff}
                  </button>
                ))}
              </div>
            </div>
          ) : null}

          {activeModel?.supports_fast ? (
            <div className={styles.fl}>
              <span>快速档</span>
              <span className={styles.spacer} />
              <button
                type="button"
                role="switch"
                aria-checked={fast}
                className={fast ? `${styles.sw} ${styles.swOn}` : styles.sw}
                onClick={() => setFast((v) => !v)}
              />
            </div>
          ) : null}
        </>
      ) : null}

      <div className={styles.fl}>
        <span>项目目录</span><span className={styles.spacer} />
        <div className={styles.seg}>
          <button type="button" className={!noDir ? styles.segOn : styles.segBtn} onClick={() => setNoDir(false)}>选择</button>
          <button type="button" className={noDir ? styles.segOn : styles.segBtn} onClick={() => setNoDir(true)}>不选</button>
        </div>
      </div>

      {!noDir ? (
        <>
          {recentDirs.length > 0 ? (
            <div className={styles.rec}>
              {recentDirs.map((dir) => (
                <button
                  key={dir}
                  type="button"
                  className={dirs?.current === dir ? `${styles.recChip} ${styles.recOn}` : styles.recChip}
                  title={dir}
                  onClick={() => enterDir(dir)}
                >
                  <Icon name="folder" size={13} />
                  <span>{folderName(dir)}</span>
                </button>
              ))}
            </div>
          ) : null}

          <div className={styles.fs}>
            <div className={styles.fsBar}>
              <button
                type="button"
                className={styles.ib}
                disabled={!dirs?.parent}
                title="上级"
                onClick={() => enterDir(dirs?.parent ?? null)}
              >
                <Icon name="back" size={15} />
              </button>
              <div className={styles.crumb}>
                {crumbs.map((c, idx) => (
                  <span key={c.path} className={styles.crumbPart}>
                    {idx > 0 ? <span className={styles.slash}>/</span> : null}
                    <button type="button" onClick={() => enterDir(c.path)}>
                      {c.label}
                    </button>
                  </span>
                ))}
              </div>
            </div>
            <div className={styles.fsList}>
              {(dirs?.entries ?? []).length === 0 ? (
                <div className={styles.fsEmpty}>无子目录</div>
              ) : (
                (dirs?.entries ?? []).map((entry) => (
                  <button key={entry.path} type="button" className={styles.fsRow} onClick={() => enterDir(entry.path)}>
                    <Icon name="folder" size={15} className={styles.folderIco} />
                    <span>{entry.name}</span>
                    <Icon name="chevR" size={13} className={styles.chevIco} />
                  </button>
                ))
              )}
            </div>
            <div className={styles.fsFoot}>
              <Icon name="check" size={13} className={styles.okIco} />
              <span className={styles.mono}>{dirs ? shortPath(dirs.current) : "读取中…"}</span>
            </div>
          </div>
        </>
      ) : null}

      <div className={styles.fl}>
        <span>权限</span>
        <span className={styles.spacer} />
        <div className={styles.seg}>
          <button type="button" className={permission === "auto" ? styles.segOn : styles.segBtn} onClick={() => setPermission("auto")}>
            全自动
          </button>
          <button type="button" className={permission === "ask" ? styles.segOn : styles.segBtn} onClick={() => setPermission("ask")}>
            需审批
          </button>
        </div>
      </div>

      {error ? <p className={styles.error}>{error}</p> : null}
    </Overlay>
  );
}
