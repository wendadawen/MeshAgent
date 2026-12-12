// 单个 Hub 内跨端共享的模型偏好清洗、更新与安全回落（纯函数，不含权限、目录或草稿）。

import type {
  ModelInfo,
  ModelPref,
  ModelPrefs,
  ProviderInfo,
  ProviderKind,
  Session,
} from "./types";

export type ModelSelection = Pick<
  Session,
  "model" | "effort" | "fast" | "thinking" | "context_tier"
>;

export type AgentModelSelection = ModelSelection & { provider: ProviderKind };

export const EMPTY_MODEL_PREFS: ModelPrefs = { by_provider: {} };

const VALID_PROVIDERS = new Set<ProviderKind>(["cursor", "mock", "codex", "claude", "agy"]);

function isProviderKind(value: unknown): value is ProviderKind {
  return typeof value === "string" && VALID_PROVIDERS.has(value as ProviderKind);
}

/** 按用户自定义勾选过滤模型；未自定义时返回全部，并可强制保留当前会话正在使用的模型。 */
export function filterVisibleModels(
  models: ModelInfo[],
  enabledIds: string[] | undefined,
  alwaysKeepId?: string | null,
): ModelInfo[] {
  if (enabledIds === undefined) return models;
  return models.filter((m) => enabledIds.includes(m.id) || (alwaysKeepId && m.id === alwaysKeepId));
}

/** 按目标模型实际能力裁剪并回落参数，避免模型下线或能力变更后残留非法选项。 */
export function selectModel(model: ModelInfo, prior?: ModelSelection): ModelSelection {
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

export function cleanModelPref(raw: Partial<ModelPref> | null | undefined): ModelPref | null {
  if (!raw || typeof raw !== "object") return null;
  const model = typeof raw.model === "string" ? raw.model.trim() : "";
  if (!model) return null;
  const effort = typeof raw.effort === "string" ? raw.effort.trim() : "";
  const contextTier =
    typeof raw.context_tier === "string" ? raw.context_tier.trim().toLowerCase() : "";
  return {
    model,
    ...(effort ? { effort } : {}),
    fast: Boolean(raw.fast),
    thinking: Boolean(raw.thinking),
    ...(contextTier ? { context_tier: contextTier } : {}),
  };
}

/** 规范化来自 Hub 的模型偏好；兼容旧 Hub 缺省字段。 */
export function normalizeModelPrefs(raw: ModelPrefs | null | undefined): ModelPrefs {
  if (!raw || typeof raw !== "object") return EMPTY_MODEL_PREFS;
  const byProvider: ModelPrefs["by_provider"] = {};
  if (raw.by_provider && typeof raw.by_provider === "object") {
    for (const [key, value] of Object.entries(raw.by_provider)) {
      if (!isProviderKind(key)) continue;
      const cleaned = cleanModelPref(value);
      if (cleaned) byProvider[key] = cleaned;
    }
  }
  const lastProvider =
    isProviderKind(raw.last_provider) && byProvider[raw.last_provider]
      ? raw.last_provider
      : undefined;
  return lastProvider
    ? { last_provider: lastProvider, by_provider: byProvider }
    : { by_provider: byProvider };
}

export function toModelPref(input: {
  model: string;
  effort?: string | null;
  fast?: boolean;
  thinking?: boolean;
  context_tier?: string | null;
}): ModelPref | null {
  return cleanModelPref({
    model: input.model,
    effort: input.effort ?? undefined,
    fast: Boolean(input.fast),
    thinking: Boolean(input.thinking),
    context_tier: input.context_tier ?? undefined,
  });
}

export function rememberModelPref(
  current: ModelPrefs,
  provider: ProviderKind,
  pref: ModelPref | null,
): ModelPrefs {
  const cleaned = cleanModelPref(pref);
  if (!cleaned) return current;
  return {
    last_provider: provider,
    by_provider: {
      ...current.by_provider,
      [provider]: cleaned,
    },
  };
}

export function prefToSelection(pref: ModelPref): ModelSelection {
  return {
    model: pref.model,
    effort: pref.effort ?? null,
    fast: Boolean(pref.fast),
    thinking: Boolean(pref.thinking),
    context_tier: pref.context_tier ?? null,
  };
}

/** 在指定 Agent 的可见模型中匹配偏好，模型下线或被禁用时安全回落默认档位。 */
export function resolveProviderModel(
  info: ProviderInfo | undefined,
  visibleModels: ModelInfo[],
  prior?: ModelSelection,
): { model: ModelInfo | undefined; selection: ModelSelection } {
  const model =
    visibleModels.find((entry) => entry.id === prior?.model) ??
    visibleModels.find((entry) => entry.id === info?.default_model) ??
    visibleModels[0];
  if (!model) {
    return {
      model: undefined,
      selection: {
        model: info?.default_model ?? "default",
        effort: null,
        fast: false,
        thinking: false,
        context_tier: null,
      },
    };
  }
  return {
    model,
    selection: selectModel(model, prior?.model === model.id ? prior : undefined),
  };
}

/** 计算新建会话当前展示的 Agent 与模型：优先本草稿手选，其次当前 Hub 对应 Agent 偏好，最后回落默认。 */
export function resolveNewChatChoice(
  providers: ProviderInfo[],
  enabledModels: Partial<Record<ProviderKind, string[]>>,
  modelPrefs: ModelPrefs,
  selected: AgentModelSelection | null,
): { choice: AgentModelSelection; model: ModelInfo } | null {
  const choices = providers
    .filter((p) => p.available)
    .map((p) => ({ provider: p, models: filterVisibleModels(p.models, enabledModels[p.kind]) }))
    .filter((c) => c.models.length > 0);
  const preferred = selected?.provider ?? modelPrefs.last_provider;
  const available = choices.find((c) => c.provider.kind === preferred) ?? choices[0];
  if (!available) return null;
  const kind = available.provider.kind;
  const savedPref = modelPrefs.by_provider[kind];
  const prior =
    selected && selected.provider === kind
      ? selected
      : savedPref
        ? prefToSelection(savedPref)
        : undefined;
  const resolved = resolveProviderModel(available.provider, available.models, prior);
  if (!resolved.model) return null;
  return {
    choice: { provider: kind, ...resolved.selection },
    model: resolved.model,
  };
}
