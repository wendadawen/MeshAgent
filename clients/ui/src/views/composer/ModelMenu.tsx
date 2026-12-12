// 会话模型选择。跨 Agent 切换先选好目标配置，确认后一次提交。

import { useEffect, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, Segmented, Switch } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { MenuSep, Popover } from "../../components/overlays";
import { setModel, switchSessionAgent } from "../../state/actions";
import { formatContextTier, modelParams, VENDOR_NAME } from "../../state/format";
import { filterVisibleModels, useVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ModelInfo, ProviderKind, Session } from "../../state/types";
import styles from "./Composer.module.css";

const MODEL_SEARCH_THRESHOLD = 8;

type Selection = Pick<Session, "model" | "effort" | "fast" | "thinking" | "context_tier">;
export type AgentSelection = Selection & { provider: ProviderKind };

export function selectModel(model: ModelInfo, prior?: Selection): Selection {
  const tier = prior?.context_tier;
  return {
    model: model.id,
    effort:
      prior?.effort && model.efforts.includes(prior.effort) ? prior.effort : model.default_effort,
    fast: model.supports_fast && (prior?.fast ?? false),
    thinking: model.supports_thinking && (prior?.thinking ?? model.default_thinking),
    context_tier:
      tier && model.context_tiers?.includes(tier) ? tier : (model.default_context_tier ?? null),
  };
}

export function ModelMenu({
  session,
  busy,
  onChoose,
  onClose,
}: {
  session: AgentSelection & Pick<Session, "id" | "agent_profiles">;
  busy: boolean;
  onChoose?: (next: AgentSelection) => void;
  onClose?: () => void;
}) {
  const providers = useMesh((s) => s.providers);
  const enabledModels = useMesh((s) => s.enabledModels);
  const [draft, setDraft] = useState<AgentSelection | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [query, setQuery] = useState("");
  const choice = draft ?? session;
  const models = useVisibleModels(choice.provider, choice.model);
  const current = models.find((model) => model.id === choice.model);
  const tiers = current?.context_tiers ?? [];

  useEffect(() => {
    setDraft(null);
    setQuery("");
  }, [session.id, session.provider]);

  const showSearch = models.length >= MODEL_SEARCH_THRESHOLD;
  const filteredModels = useMemo(() => {
    const terms = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (!showSearch || terms.length === 0) return models;
    return models.filter((model) => {
      const label = `${model.label} ${model.id}`.toLowerCase();
      return terms.every((term) => label.includes(term));
    });
  }, [models, query, showSearch]);

  const update = (change: Partial<Selection>) => {
    if (submitting) return;
    if (draft) {
      setDraft({ ...draft, ...change });
    } else {
      const next = { ...session, ...change };
      if (onChoose) onChoose(next);
      else
        void setModel(
          session.id,
          next.model,
          next.effort,
          next.fast,
          next.thinking,
          next.context_tier,
        );
    }
  };

  const chooseAgent = (provider: ProviderKind) => {
    setQuery("");
    if (provider === choice.provider) return;
    if (provider === session.provider) {
      setDraft(null);
      return;
    }
    const info = providers.find((entry) => entry.kind === provider);
    const available = filterVisibleModels(info?.models ?? [], enabledModels[provider]);
    const saved = session.agent_profiles?.find((profile) => profile.provider === provider);
    const model =
      available.find((entry) => entry.id === saved?.model) ??
      available.find((entry) => entry.id === info?.default_model) ??
      available[0];
    setDraft({
      provider,
      ...(model
        ? selectModel(model, model.id === saved?.model ? saved : undefined)
        : {
            model: info?.default_model ?? "default",
            effort: null,
            fast: false,
            thinking: false,
            context_tier: null,
          }),
    });
  };

  const confirm = async () => {
    if (!draft || busy || submitting) return;
    if (onChoose) {
      onChoose(draft);
      onClose?.();
      return;
    }
    setSubmitting(true);
    try {
      const ok = await switchSessionAgent({
        sessionId: session.id,
        provider: draft.provider,
        model: draft.model,
        effort: draft.effort,
        fast: draft.fast,
        thinking: draft.thinking,
        contextTier: draft.context_tier,
      });
      if (ok) {
        setDraft(null);
        onClose?.();
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Popover placement="above-start" className={styles.mpop}>
      <div className={styles.agents} role="tablist" aria-label="选择 Agent">
        {providers
          .filter((p) => p.available)
          .map((p) => (
            <button
              key={p.kind}
              type="button"
              role="tab"
              aria-selected={choice.provider === p.kind}
              disabled={
                submitting ||
                (p.models.length > 0 &&
                  !filterVisibleModels(p.models, enabledModels[p.kind]).length &&
                  p.kind !== session.provider)
              }
              onClick={() => chooseAgent(p.kind)}
            >
              {VENDOR_NAME[p.kind]}
            </button>
          ))}
      </div>
      <div role="tabpanel" aria-label={VENDOR_NAME[choice.provider]}>
        {showSearch ? (
          <div className={styles.msearch}>
            <Icon name="search" size={13} />
            <input
              type="text"
              value={query}
              placeholder="搜索模型…"
              aria-label="搜索模型"
              onChange={(event) => setQuery(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape" && !isComposing(event) && query) {
                  event.preventDefault();
                  event.stopPropagation();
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
            filteredModels.map((model) => {
              const modelTiers = model.context_tiers ?? [];
              const meta = [
                modelTiers.length === 1 ? formatContextTier(modelTiers[0]) : "",
                model.supports_image ? "" : "不收图片",
              ].filter(Boolean);
              return (
                <button
                  key={model.id}
                  type="button"
                  className={styles.mrow}
                  disabled={submitting}
                  onClick={() =>
                    update(
                      selectModel(model, {
                        ...choice,
                        thinking: current?.supports_thinking
                          ? choice.thinking
                          : model.default_thinking,
                      }),
                    )
                  }
                >
                  <span className={styles.mname}>{model.label}</span>
                  <span className={styles.mmeta}>{meta.join(" · ")}</span>
                  <span className={styles.mcheck}>
                    {model.id === choice.model ? <Icon name="check" size={14} /> : null}
                  </span>
                </button>
              );
            })
          )}
        </div>

        {current && tiers.length > 1 ? (
          <>
            <MenuSep />
            <div className={styles.moptCol}>
              <span>上下文窗口</span>
              <Segmented
                value={choice.context_tier ?? current.default_context_tier ?? ""}
                options={tiers.map((tier) => [tier, formatContextTier(tier)] as const)}
                onChange={(context_tier) => update({ context_tier })}
              />
            </div>
          </>
        ) : null}
        {current && current.efforts.length > 1 ? (
          <>
            <MenuSep />
            <div className={styles.moptCol}>
              <span>推理强度</span>
              <Segmented
                value={choice.effort ?? current.default_effort ?? ""}
                options={current.efforts.map((effort) => [effort, effort] as const)}
                onChange={(effort) => update({ effort })}
              />
            </div>
          </>
        ) : null}
        {current?.supports_thinking ? (
          <div className={styles.mopt}>
            Thinking
            <Switch
              on={choice.thinking}
              label="Thinking"
              onChange={(thinking) => update({ thinking })}
            />
          </div>
        ) : null}
        {current?.supports_fast ? (
          <div className={styles.mopt}>
            Fast
            <Switch on={choice.fast} label="Fast" onChange={(fast) => update({ fast })} />
          </div>
        ) : null}
      </div>
      <div className={styles.mfoot}>
        <span className={styles.mparams}>
          {modelParams(
            choice.model,
            choice.effort,
            choice.fast,
            choice.thinking,
            choice.context_tier,
          )}
        </span>
        {draft ? (
          <Button
            size="xs"
            variant="primary"
            disabled={busy || submitting || !current}
            onClick={() => void confirm()}
          >
            {busy ? "空闲后可切换" : submitting ? "切换中…" : onChoose ? "使用此模型" : "确认切换"}
          </Button>
        ) : busy ? (
          <span>下一轮生效</span>
        ) : null}
      </div>
    </Popover>
  );
}
