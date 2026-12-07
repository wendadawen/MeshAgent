// 模型弹层：当前 Agent 可用的模型、推理强度、Thinking 与 Fast 开关；底部支持空闲时跨 Agent 切换。

import { useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, Segmented, Switch } from "../../components/controls";
import { MenuSep, MenuTitle, Popover } from "../../components/overlays";
import { setModel, switchSessionAgent } from "../../state/actions";
import { modelParams, VENDOR_NAME } from "../../state/format";
import { filterVisibleModels, useVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ModelInfo, ProviderKind, Session } from "../../state/types";
import styles from "./Composer.module.css";

export function ModelMenu(props: { session: Session; busy: boolean }) {
  const { session } = props;
  const providers = useMesh((s) => s.providers);
  const enabledModels = useMesh((s) => s.enabledModels);
  const models = useVisibleModels(session.provider, session.model);
  const current = models.find((m) => m.id === session.model) ?? null;
  const [switching, setSwitching] = useState(false);
  const [busyTarget, setBusyTarget] = useState<ProviderKind | null>(null);

  const pick = (m: ModelInfo) => {
    const effort =
      m.efforts.length === 0
        ? null
        : session.effort && m.efforts.includes(session.effort)
          ? session.effort
          : m.default_effort;
    const thinking = m.supports_thinking
      ? current?.supports_thinking
        ? session.thinking
        : m.default_thinking
      : false;
    void setModel(m.id, effort, session.fast && m.supports_fast, thinking);
  };

  const switchTo = async (provider: ProviderKind) => {
    if (busyTarget !== null) return;
    if (provider === session.provider) {
      setSwitching(false);
      return;
    }
    setBusyTarget(provider);
    try {
      const targetInfo = providers.find((p) => p.kind === provider);
      const visible = filterVisibleModels(targetInfo?.models ?? [], enabledModels[provider]);
      const defaultInfo =
        visible.find((m) => m.id === targetInfo?.default_model) ?? visible[0] ?? null;
      const defaultModel = defaultInfo?.id ?? targetInfo?.default_model ?? null;
      const ok = await switchSessionAgent({
        sessionId: session.id,
        provider,
        model: defaultModel,
        effort: defaultInfo?.default_effort ?? null,
        fast: false,
        thinking: defaultInfo?.default_thinking ?? false,
      });
      if (ok) setSwitching(false);
    } finally {
      setBusyTarget(null);
    }
  };

  const availableProviders = providers.filter((p) => p.available);

  return (
    <Popover placement="above-start" className={styles.mpop}>
      <MenuTitle>{VENDOR_NAME[session.provider]}</MenuTitle>
      {switching ? (
        <div className={styles.mlist}>
          {availableProviders.map((p) => {
            const active = p.kind === session.provider;
            const pending = busyTarget === p.kind;
            return (
              <button
                key={p.kind}
                type="button"
                className={styles.mrow}
                disabled={busyTarget !== null}
                onClick={() => void switchTo(p.kind)}
              >
                <span className={styles.mname}>{VENDOR_NAME[p.kind]}</span>
                <span className={styles.mcheck}>
                  {pending ? (
                    <Icon name="spin" size={14} spin />
                  ) : active ? (
                    <Icon name="check" size={14} />
                  ) : null}
                </span>
              </button>
            );
          })}
        </div>
      ) : (
        <div className={styles.mlist}>
          {models.map((m) => (
            <button key={m.id} type="button" className={styles.mrow} onClick={() => pick(m)}>
              <span className={styles.mname}>{m.label}</span>
              <span className={styles.mmeta}>{m.supports_image ? "" : "不收图片"}</span>
              <span className={styles.mcheck}>
                {m.id === session.model ? <Icon name="check" size={14} /> : null}
              </span>
            </button>
          ))}
        </div>
      )}
      {!switching && current && current.efforts.length > 1 ? (
        <>
          <MenuSep />
          <div className={styles.moptCol}>
            <span>推理强度</span>
            <Segmented
              value={session.effort ?? current.default_effort ?? ""}
              options={current.efforts.map((e) => [e, e] as const)}
              onChange={(e) => void setModel(session.model, e, session.fast, session.thinking)}
            />
          </div>
        </>
      ) : null}
      {!switching && current?.supports_thinking ? (
        <div className={styles.mopt}>
          Thinking
          <Switch
            on={session.thinking}
            label="Thinking"
            onChange={(on) => void setModel(session.model, session.effort, session.fast, on)}
          />
        </div>
      ) : null}
      {!switching && current?.supports_fast ? (
        <div className={styles.mopt}>
          Fast
          <Switch
            on={session.fast}
            label="Fast"
            onChange={(on) => void setModel(session.model, session.effort, on, session.thinking)}
          />
        </div>
      ) : null}
      <div className={styles.mfoot}>
        <span className={styles.mparams}>
          {modelParams(session.model, session.effort, session.fast, session.thinking)}
        </span>
        {props.busy ? (
          <span>下一轮生效</span>
        ) : (
          <Button size="xs" disabled={busyTarget !== null} onClick={() => setSwitching((v) => !v)}>
            {busyTarget !== null ? "切换中…" : switching ? "返回选模型" : "切换 Agent"}
          </Button>
        )}
      </div>
    </Popover>
  );
}
