// 模型弹层：当前 Agent 可用的模型、推理强度、Thinking 与 Fast 开关；底部支持空闲时跨 Agent 切换。

import { useEffect, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, Segmented, Switch } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { MenuSep, MenuTitle, Popover } from "../../components/overlays";
import { compact, setModel, switchSessionAgent } from "../../state/actions";
import { formatContextTier, modelParams, tokens, VENDOR_NAME } from "../../state/format";
import { filterVisibleModels, useVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ModelInfo, ProviderKind, Session } from "../../state/types";
import styles from "./Composer.module.css";

const LARGE_HANDOFF_TOKENS = 160_000;
const MODEL_SEARCH_THRESHOLD = 8;

export function ModelMenu(props: { session: Session; busy: boolean }) {
  const { session } = props;
  const providers = useMesh((s) => s.providers);
  const enabledModels = useMesh((s) => s.enabledModels);
  const models = useVisibleModels(session.provider, session.model);
  const current = models.find((m) => m.id === session.model) ?? null;
  const [switching, setSwitching] = useState(false);
  const [busyTarget, setBusyTarget] = useState<ProviderKind | null>(null);
  const [confirmTarget, setConfirmTarget] = useState<ProviderKind | null>(null);
  const [query, setQuery] = useState("");

  useEffect(() => {
    setQuery("");
  }, [session.provider, switching]);

  const showSearch = models.length >= MODEL_SEARCH_THRESHOLD;
  const filteredModels = useMemo(() => {
    const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (!showSearch || tokens.length === 0) return models;
    return models.filter((m) => {
      const hay = `${m.label} ${m.id}`.toLowerCase();
      return tokens.every((tok) => hay.includes(tok));
    });
  }, [models, query, showSearch]);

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
    const tiers = m.context_tiers ?? [];
    const contextTier =
      tiers.length === 0
        ? null
        : session.context_tier && tiers.includes(session.context_tier)
          ? session.context_tier
          : (m.default_context_tier ?? null);
    void setModel(m.id, effort, session.fast && m.supports_fast, thinking, contextTier);
  };

  const executeSwitch = async (provider: ProviderKind) => {
    setConfirmTarget(null);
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
        contextTier: defaultInfo?.default_context_tier ?? null,
      });
      if (ok) setSwitching(false);
    } finally {
      setBusyTarget(null);
    }
  };

  const switchTo = (provider: ProviderKind) => {
    if (busyTarget !== null) return;
    if (provider === session.provider) {
      setSwitching(false);
      setConfirmTarget(null);
      return;
    }
    if ((session.context_used ?? 0) >= LARGE_HANDOFF_TOKENS) {
      setConfirmTarget(provider);
      return;
    }
    void executeSwitch(provider);
  };

  const availableProviders = providers.filter((p) => p.available);

  return (
    <Popover placement="above-start" className={styles.mpop}>
      <MenuTitle>{VENDOR_NAME[session.provider]}</MenuTitle>
      {switching ? (
        confirmTarget ? (
          <div className={styles.mwarn}>
            <div className={styles.mwarnText}>
              当前上下文约 {tokens(session.context_used ?? 0)}，完整转接给{" "}
              {VENDOR_NAME[confirmTarget]} 可能超出其上限。
            </div>
            <div className={styles.mwarnActions}>
              <Button
                size="xs"
                onClick={() => {
                  setConfirmTarget(null);
                  setSwitching(false);
                  void compact();
                }}
              >
                先压缩
              </Button>
              <Button size="xs" variant="primary" onClick={() => void executeSwitch(confirmTarget)}>
                仍完整转接
              </Button>
            </div>
          </div>
        ) : (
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
                  onClick={() => switchTo(p.kind)}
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
        )
      ) : (
        <>
          {showSearch ? (
            <div className={styles.msearch}>
              <Icon name="search" size={13} />
              <input
                type="text"
                value={query}
                placeholder="搜索模型…"
                aria-label="搜索模型"
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape" && !isComposing(e) && query) {
                    e.preventDefault();
                    e.stopPropagation();
                    setQuery("");
                  }
                }}
              />
              {query ? (
                <button
                  type="button"
                  className={styles.msearchClear}
                  aria-label="清空搜索"
                  onClick={() => setQuery("")}
                >
                  <Icon name="x" size={12} />
                </button>
              ) : null}
            </div>
          ) : null}
          <div className={styles.mlist}>
            {filteredModels.length === 0 ? (
              <div className={styles.mempty}>无匹配模型</div>
            ) : (
              filteredModels.map((m) => {
                const tiers = m.context_tiers ?? [];
                const metaParts = [
                  tiers.length === 1 ? formatContextTier(tiers[0]) : "",
                  m.supports_image ? "" : "不收图片",
                ].filter(Boolean);
                return (
                  <button key={m.id} type="button" className={styles.mrow} onClick={() => pick(m)}>
                    <span className={styles.mname}>{m.label}</span>
                    <span className={styles.mmeta}>{metaParts.join(" · ")}</span>
                    <span className={styles.mcheck}>
                      {m.id === session.model ? <Icon name="check" size={14} /> : null}
                    </span>
                  </button>
                );
              })
            )}
          </div>
        </>
      )}
      {!switching && current && (current.context_tiers?.length ?? 0) > 1 ? (
        <>
          <MenuSep />
          <div className={styles.moptCol}>
            <span>上下文窗口</span>
            <Segmented
              value={session.context_tier ?? current.default_context_tier ?? ""}
              options={(current.context_tiers ?? []).map((t) => [t, formatContextTier(t)] as const)}
              onChange={(t) =>
                void setModel(session.model, session.effort, session.fast, session.thinking, t)
              }
            />
          </div>
        </>
      ) : null}
      {!switching && current && current.efforts.length > 1 ? (
        <>
          <MenuSep />
          <div className={styles.moptCol}>
            <span>推理强度</span>
            <Segmented
              value={session.effort ?? current.default_effort ?? ""}
              options={current.efforts.map((e) => [e, e] as const)}
              onChange={(e) =>
                void setModel(
                  session.model,
                  e,
                  session.fast,
                  session.thinking,
                  session.context_tier,
                )
              }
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
            onChange={(on) =>
              void setModel(session.model, session.effort, session.fast, on, session.context_tier)
            }
          />
        </div>
      ) : null}
      {!switching && current?.supports_fast ? (
        <div className={styles.mopt}>
          Fast
          <Switch
            on={session.fast}
            label="Fast"
            onChange={(on) =>
              void setModel(
                session.model,
                session.effort,
                on,
                session.thinking,
                session.context_tier,
              )
            }
          />
        </div>
      ) : null}
      <div className={styles.mfoot}>
        <span className={styles.mparams}>
          {modelParams(
            session.model,
            session.effort,
            session.fast,
            session.thinking,
            session.context_tier,
          )}
        </span>
        {props.busy ? (
          <span>下一轮生效</span>
        ) : (
          <Button
            size="xs"
            disabled={busyTarget !== null}
            onClick={() => {
              setConfirmTarget(null);
              setSwitching((v) => !v);
            }}
          >
            {busyTarget !== null ? "切换中…" : switching ? "返回选模型" : "切换 Agent"}
          </Button>
        )}
      </div>
    </Popover>
  );
}
