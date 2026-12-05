// 新建会话弹窗：4 家 Agent 卡片选择、模型/推理强度/快速档、可选目录（支持无项目）与权限。

import { useEffect, useState } from "react";
import { Button } from "../components/Button";
import { Icon, VENDOR_LABELS, VendorBadge } from "../components/Icon";
import { Overlay } from "../components/Overlay";
import { messageOf, type MeshController, type ProviderKind } from "../state/types";
import styles from "./NewSessionModal.module.css";

type DirState = Awaited<ReturnType<MeshController["listDirs"]>>;

const EFFORT_LABELS: Record<string, string> = {
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "极高",
  max: "最大",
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
  const [title, setTitle] = useState("");
  const [useDir, setUseDir] = useState(true);
  const [dirs, setDirs] = useState<DirState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const info = store.providers.find((item) => item.kind === provider) ?? null;
  const models = info?.models ?? [];
  const activeModel = models.find((m) => m.id === model) ?? models[0] ?? null;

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
      .then((next) => {
        if (!stale) setDirs(next);
      })
      .catch((err: unknown) => {
        if (!stale) setError(messageOf(err));
      });
    return () => {
      stale = true;
    };
  }, [listDirs, props.initialCwd]);

  const enterDir = (path: string | null) => {
    setError(null);
    void listDirs(path)
      .then(setDirs)
      .catch((err: unknown) => setError(messageOf(err)));
  };

  const create = () => {
    if (useDir && !dirs) return;
    setBusy(true);
    setError(null);
    void createSession({
      provider,
      model: activeModel?.id ?? model,
      effort: activeModel && activeModel.efforts.length > 0 ? effort : null,
      fast: Boolean(activeModel?.supports_fast && fast),
      cwd: useDir ? (dirs?.current ?? null) : null,
      permission,
      title: title.trim() || null,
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
          <Button variant="ghost" onClick={props.onClose}>
            取消
          </Button>
          <Button variant="primary" disabled={busy || (useDir && !dirs)} onClick={create}>
            {busy ? "创建中…" : "创建会话"}
          </Button>
        </>
      }
    >
      <div className={styles.label}>选择 Agent</div>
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
                <span>{item.available ? (item.version ?? "已就绪") : "未安装"}</span>
              </span>
            </div>
          </button>
        ))}
      </div>

      <div className={styles.label}>模型与推理</div>
      <div className={styles.mchips}>
        {models.map((item) => (
          <button
            key={item.id}
            type="button"
            className={model === item.id ? `${styles.mchip} ${styles.mchipOn}` : styles.mchip}
            onClick={() => {
              setModel(item.id);
              setEffort(item.default_effort);
              if (!item.supports_fast) setFast(false);
            }}
          >
            {item.label}
          </button>
        ))}
      </div>

      {activeModel && (activeModel.efforts.length > 0 || activeModel.supports_fast) ? (
        <div className={styles.rowInline}>
          {activeModel.efforts.length > 0 ? (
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
          ) : null}
          {activeModel.supports_fast ? (
            <button
              type="button"
              className={fast ? `${styles.fastBtn} ${styles.fastOn}` : styles.fastBtn}
              onClick={() => setFast((v) => !v)}
            >
              <Icon name="bolt" size={12} />
              <span>快速档</span>
            </button>
          ) : null}
        </div>
      ) : null}

      <div className={styles.rowInline}>
        <div className={styles.fieldHalf}>
          <div className={styles.label}>权限档位</div>
          <div className={styles.seg}>
            <button
              type="button"
              className={permission === "auto" ? styles.segOn : styles.segBtn}
              onClick={() => setPermission("auto")}
            >
              全自动
            </button>
            <button
              type="button"
              className={permission === "ask" ? styles.segOn : styles.segBtn}
              onClick={() => setPermission("ask")}
            >
              需审批
            </button>
          </div>
        </div>
        <div className={styles.fieldHalf}>
          <div className={styles.label}>标题（可选）</div>
          <input
            className={styles.titleInput}
            value={title}
            placeholder="默认取项目目录名"
            onChange={(event) => setTitle(event.target.value)}
          />
        </div>
      </div>

      <div className={styles.dirHeader}>
        <span className={styles.label}>项目目录</span>
        <button
          type="button"
          className={!useDir ? `${styles.noDirBtn} ${styles.noDirOn}` : styles.noDirBtn}
          onClick={() => setUseDir((v) => !v)}
        >
          {useDir ? "改为无项目" : "已选：无项目（点击选目录）"}
        </button>
      </div>

      {useDir ? (
        <div className={styles.fs}>
          <div className={styles.fsBar}>
            <Button variant="ghost" size="xs" disabled={!dirs?.parent} onClick={() => enterDir(dirs?.parent ?? null)}>
              <Icon name="back" size={13} />
              <span>上级</span>
            </Button>
            <span className={styles.fsPath} title={dirs?.current}>
              {dirs?.current ?? "读取中…"}
            </span>
          </div>
          <div className={styles.fsList}>
            {(dirs?.entries ?? []).length === 0 ? (
              <div className={styles.fsEmpty}>当前目录无子文件夹</div>
            ) : (
              (dirs?.entries ?? []).map((entry) => (
                <button key={entry.path} type="button" className={styles.fsRow} onClick={() => enterDir(entry.path)}>
                  <Icon name="folder" size={14} className={styles.folderIco} />
                  <span>{entry.name}</span>
                  <Icon name="chevR" size={13} className={styles.chevIco} />
                </button>
              ))
            )}
          </div>
        </div>
      ) : (
        <div className={styles.sandboxNote}>无项目会话会在侧栏归入「无项目」，并在 Hub 上分配独立沙箱工作区。</div>
      )}

      {error ? <p className={styles.error}>{error}</p> : null}
    </Overlay>
  );
}
