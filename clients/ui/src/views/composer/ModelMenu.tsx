// 会话模型选择。跨 Agent 切换先选好目标配置，确认后一次提交。

import { useEffect, useId, useMemo, useRef, useState, type KeyboardEvent } from "react";
import { Icon } from "../../components/Icon";
import { useSubmitLock } from "../../components/asyncHooks";
import { Button, IconButton, Segmented, Switch } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { MenuSep, Popover, useNarrowSheet } from "../../components/overlays";
import { setModel, switchSessionAgent } from "../../state/actions";
import { refreshProviders } from "../../state/hubActions";
import { formatContextTier, modelParams, VENDOR_NAME } from "../../lib/format";
import {
  type AgentModelSelection,
  type ModelSelection,
  filterVisibleModels,
  prefToSelection,
  resolveProviderModel,
  selectModel,
} from "../../state/modelPrefs";
import { usePendingModel } from "../../state/modelSwitch";
import { useVisibleModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { ModelPref } from "../../protocol";
import type { ProviderKind, Session } from "../../state/types";
import layout from "../../components/layout.module.css";
import styles from "./ModelMenu.module.css";

const MODEL_SEARCH_THRESHOLD = 8;

type Selection = ModelSelection;
export type AgentSelection = AgentModelSelection;
/** 各 Agent 上次用的模型；新建草稿与已有会话共用。 */
export type AgentModelMemory = Partial<Record<ProviderKind, ModelPref | ModelSelection>>;

export function ModelMenu({
  session,
  busy,
  onChoose,
  onClose,
  ask,
  askDisabled,
  onAskChange,
}: {
  session: AgentSelection & Pick<Session, "id"> & { agent_models?: AgentModelMemory };
  busy: boolean;
  onChoose?: (next: AgentSelection) => void;
  onClose?: () => void;
  ask?: boolean;
  askDisabled?: boolean;
  onAskChange?: (ask: boolean) => void;
}) {
  const providers = useMesh((s) => s.providers);
  const modelPrefs = useMesh((s) => s.modelPrefs);
  const connected = useMesh((s) => s.connection.state === "connected");
  const offlineLock = !connected;
  const [draft, setDraft] = useState<AgentSelection | null>(null);
  const { busy: submitting, busyRef: submittingRef, mountedRef, run: runSubmit } = useSubmitLock();
  const { busy: refreshing, run: runRefresh } = useSubmitLock();
  const asSheet = useNarrowSheet(true);
  const [query, setQuery] = useState("");
  const ime = useCompositionGuard();
  const pending = usePendingModel(onChoose ? null : session.id);
  const activeSession = useMemo(
    () => (pending ? { ...session, ...pending } : session),
    [session, pending],
  );
  const choice = draft ?? activeSession;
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

  const tablistId = useId();
  const tabRefs = useRef<Map<ProviderKind, HTMLButtonElement>>(new Map());
  const availableProviders = useMemo(() => providers.filter((p) => p.available), [providers]);
  const showAgentTabs = availableProviders.length > 1;
  const isProviderDisabled = (p: (typeof providers)[number]) => {
    if (submitting || offlineLock) return true;
    if (p.kind === session.provider) return false;
    return (
      filterVisibleModels(p.models, undefined, {
        hiddenIds: modelPrefs.hidden_models?.[p.kind],
        pinnedIds: modelPrefs.pinned_models?.[p.kind],
      }).length === 0
    );
  };
  const draftProviderInfo = draft
    ? availableProviders.find((entry) => entry.kind === draft.provider)
    : undefined;
  const draftProviderAvailable = Boolean(
    draftProviderInfo && !isProviderDisabled(draftProviderInfo),
  );

  // 跨厂商草稿期间若目标模型被服务端下线且厂商仍可用，自动回退至该厂商可用默认模型。
  useEffect(() => {
    if (!draft || !draftProviderInfo || current) return;
    if (models.length === 0) return;
    const { selection, model: fallback } = resolveProviderModel(draftProviderInfo, models, draft);
    if (!fallback) return;
    setDraft({ provider: draft.provider, ...selection });
  }, [draft, draftProviderInfo, current, models]);

  const update = (change: Partial<Selection>) => {
    if (submittingRef.current || submitting || offlineLock) return;
    if (draft) {
      const merged = { ...draft, ...change };
      const targetModel = models.find((m) => m.id === merged.model) ?? current;
      const clamped = targetModel ? selectModel(targetModel, merged) : merged;
      setDraft({ provider: draft.provider, ...clamped });
    } else {
      const merged = { ...activeSession, ...change };
      const targetModel = models.find((m) => m.id === merged.model) ?? current;
      const clamped = targetModel ? selectModel(targetModel, merged) : merged;
      if (onChoose) onChoose({ provider: activeSession.provider, ...clamped });
      else
        void setModel(
          session.id,
          clamped.model,
          clamped.effort,
          clamped.fast,
          clamped.thinking,
          clamped.context_tier,
        );
    }
  };

  const chooseAgent = (provider: ProviderKind) => {
    if (submittingRef.current || submitting || offlineLock) return;
    setQuery("");
    if (provider === choice.provider) return;
    if (provider === session.provider) {
      setDraft(null);
      return;
    }
    const info = providers.find((entry) => entry.kind === provider);
    const available = filterVisibleModels(info?.models ?? [], undefined, {
      hiddenIds: modelPrefs.hidden_models?.[provider],
      pinnedIds: modelPrefs.pinned_models?.[provider],
    });
    const saved = session.agent_models?.[provider];
    const pref = saved ?? modelPrefs.by_provider[provider];
    const prior = pref ? prefToSelection(pref) : undefined;
    const { selection } = resolveProviderModel(info, available, prior);
    // 新建会话还没有上下文，点标签直接生效；已有会话要确认后才切换。
    if (onChoose) onChoose({ provider, ...selection });
    else setDraft({ provider, ...selection });
  };

  const onTabKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (offlineLock) return;
    if (e.key !== "ArrowRight" && e.key !== "ArrowLeft" && e.key !== "Home" && e.key !== "End") {
      return;
    }
    const enabled = availableProviders.filter((p) => !isProviderDisabled(p));
    if (enabled.length === 0) return;
    const curIdx = enabled.findIndex((p) => p.kind === choice.provider);
    let nextIdx = curIdx < 0 ? 0 : curIdx;
    if (e.key === "ArrowRight") nextIdx = (nextIdx + 1) % enabled.length;
    else if (e.key === "ArrowLeft") nextIdx = (nextIdx - 1 + enabled.length) % enabled.length;
    else if (e.key === "Home") nextIdx = 0;
    else nextIdx = enabled.length - 1;
    const target = enabled[nextIdx];
    if (!target) return;
    e.preventDefault();
    chooseAgent(target.kind);
    tabRefs.current.get(target.kind)?.focus({ preventScroll: true });
  };

  const confirm = () => {
    if (
      !draft ||
      !draftProviderAvailable ||
      !current ||
      busy ||
      submittingRef.current ||
      offlineLock
    )
      return;
    const target = draft;
    runSubmit(async () => {
      const ok = await switchSessionAgent({
        sessionId: session.id,
        provider: target.provider,
        model: target.model,
        effort: target.effort,
        fast: target.fast,
        thinking: target.thinking,
        contextTier: target.context_tier,
      });
      if (ok && mountedRef.current) {
        setDraft(null);
        onClose?.();
      }
    });
  };

  const panelId = `${tablistId}-panel`;
  const activeTabId = `${tablistId}-tab-${choice.provider}`;

  return (
    <Popover
      placement="above-start"
      mobileSheet
      sheetTitle="选择模型"
      onDismiss={onClose}
      className={styles.mpop}
    >
      <div className={styles.mhead}>
        {showAgentTabs ? (
          <div
            className={styles.agents}
            role="tablist"
            aria-label="选择 Agent"
            onKeyDown={onTabKeyDown}
          >
            {availableProviders.map((p) => {
              const tabId = `${tablistId}-tab-${p.kind}`;
              const selected = choice.provider === p.kind;
              return (
                <button
                  key={p.kind}
                  id={tabId}
                  ref={(el) => {
                    if (el) tabRefs.current.set(p.kind, el);
                    else tabRefs.current.delete(p.kind);
                  }}
                  type="button"
                  role="tab"
                  tabIndex={selected ? 0 : -1}
                  aria-selected={selected}
                  aria-controls={panelId}
                  disabled={isProviderDisabled(p)}
                  onClick={() => chooseAgent(p.kind)}
                >
                  {VENDOR_NAME[p.kind]}
                </button>
              );
            })}
          </div>
        ) : (
          <span className={styles.agents}>{VENDOR_NAME[choice.provider]}</span>
        )}
        <IconButton
          size="sm"
          title={refreshing ? "刷新中…" : "刷新模型"}
          disabled={refreshing || offlineLock}
          onClick={() => runRefresh(refreshProviders)}
        >
          <Icon name="refresh" size={13} spin={refreshing} />
        </IconButton>
      </div>
      <div
        id={showAgentTabs ? panelId : undefined}
        className={styles.mpanel}
        role={showAgentTabs ? "tabpanel" : undefined}
        aria-labelledby={showAgentTabs ? activeTabId : undefined}
      >
        {showSearch ? (
          <div className={styles.msearch}>
            <Icon name="search" size={13} />
            <input
              type="text"
              value={query}
              placeholder="搜索模型…"
              aria-label="搜索模型"
              onChange={(event) => setQuery(event.target.value)}
              onCompositionStart={ime.onCompositionStart}
              onCompositionEnd={ime.onCompositionEnd}
              onKeyDown={(event) => {
                if (ime.shouldIgnoreKeyDown(event)) {
                  if (event.key === "Escape") {
                    event.preventDefault();
                    event.stopPropagation();
                  }
                  return;
                }
                if (event.key === "Escape" && query) {
                  event.preventDefault();
                  event.stopPropagation();
                  setQuery("");
                }
              }}
            />
            {query ? (
              <button
                type="button"
                className={layout.clearIconBtn}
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
            <div className={layout.menuEmpty}>无匹配模型</div>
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
                  disabled={submitting || offlineLock}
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
                  <span className={layout.menuMeta}>{meta.join(" · ")}</span>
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
                disabled={submitting || offlineLock}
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
                disabled={submitting || offlineLock}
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
              disabled={submitting || offlineLock}
              onChange={(thinking) => update({ thinking })}
            />
          </div>
        ) : null}
        {current?.supports_fast ? (
          <div className={styles.mopt}>
            Fast
            <Switch
              on={choice.fast}
              label="Fast"
              disabled={submitting || offlineLock}
              onChange={(fast) => update({ fast })}
            />
          </div>
        ) : null}
      </div>
      {asSheet && onAskChange ? (
        <div className={styles.mopt}>
          需审批
          <Switch
            on={Boolean(ask)}
            label="需审批"
            disabled={askDisabled}
            onChange={(next) => onAskChange(next)}
          />
        </div>
      ) : null}
      <div
        className={
          draft
            ? `${styles.mfoot} ${styles.mfootConfirm}`
            : busy
              ? styles.mfoot
              : `${styles.mfoot} ${styles.mfootIdle}`
        }
      >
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
            disabled={busy || submitting || offlineLock || !current || !draftProviderAvailable}
            onClick={() => void confirm()}
          >
            {offlineLock
              ? "离线不可切换"
              : !draftProviderAvailable
                ? "厂商不可用"
                : !current
                  ? "模型已下线"
                  : busy
                    ? "空闲后可切换"
                    : submitting
                      ? "切换中…"
                      : "确认切换"}
          </Button>
        ) : busy ? (
          <span>下一轮生效</span>
        ) : null}
      </div>
    </Popover>
  );
}
