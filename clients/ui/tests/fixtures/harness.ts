// 多 Hub 有状态假桥夹具：统一维护 Hub 列表、连接状态机、指令记录、延迟建连与事件推送。

import type { BridgeCapabilities, HubConnectionState, HubEntry } from "../../src/bridge/interface";
import type {
  Command,
  Event,
  HubSettings,
  LinkInfo,
  ProviderInfo,
  Reply,
  Session,
} from "../../src/protocol";
import {
  createTestBridge,
  defaultHubReply,
  testConnectedState,
  testHub,
  type TestBridgeOverrides,
} from "./bridge";
import { deferred, type Deferred } from "./domain";

export interface MultiHubHarnessOptions {
  hubs: HubEntry[];
  sessionsByHub?: Record<string, Session[]>;
  providers?: ProviderInfo[];
  providersByHub?: Record<string, ProviderInfo[]>;
  links?: LinkInfo[];
  linksByHub?: Record<string, LinkInfo[]>;
  settingsByHub?: Record<string, Partial<HubSettings>>;
  initialStates?: Record<string, HubConnectionState>;
  /** 设为 true 时为每台 Hub 预置 connected 状态，否则默认从 disconnected 起按 connect 推进。 */
  defaultConnected?: boolean;
  /** 自定义 connect 时生成的已连接状态（默认 latencyMs: 3）。 */
  connectState?: (hubId: string, entry: HubEntry) => HubConnectionState;
  /** 这些 hubId 的 connect 将挂起，直到调用 finishConnect(hubId)。 */
  deferConnectFor?: Set<string>;
  /** 完全接管 connect 行为（如自定义延迟/错误/外部状态）。 */
  onConnect?: (hubId: string, entry: HubEntry | undefined) => Promise<void> | void;
  /** disconnect 时是否广播 disconnected 事件，默认 true。 */
  emitDisconnect?: boolean;
  onDisconnect?: (hubId: string) => void;
  pairHub?: (code: string) => Promise<HubEntry> | HubEntry;
  onRemoveHub?: (hubId: string) => Promise<void> | void;
  onUpdateHubNetwork?: (
    hubId: string,
    patch: { relayUrl?: string | null; networkMode?: HubEntry["networkMode"] },
  ) => Promise<HubEntry> | HubEntry;
  onInvoke?: (
    hubId: string,
    command: Command,
    ctx: { entry: HubEntry | undefined; defaultReply: () => Reply },
  ) => Promise<Reply | undefined> | Reply | undefined;
  capabilities?: Partial<BridgeCapabilities>;
  bridge?: TestBridgeOverrides;
}

/** 创建支持多 Hub 切换、连接状态机、指令录制与默认回包回落的有状态测试桥。 */
export function createMultiHubHarness(opts: MultiHubHarnessOptions) {
  let hubs = [...opts.hubs];
  let seq = 0;
  const states = new Map<string, HubConnectionState>(
    hubs.map((h) => [
      h.hubId,
      opts.initialStates?.[h.hubId] ??
        (opts.defaultConnected
          ? (opts.connectState?.(h.hubId, h) ?? testConnectedState(h.hubId, h.name))
          : { state: "disconnected", reason: null }),
    ]),
  );
  const invoked: Array<{ hubId: string; command: Command }> = [];
  const connectCalls: string[] = [];
  const connectDeferred = new Map<string, Deferred<void>>();
  const findHub = (hubId: string) => hubs.find((h) => h.hubId === hubId);
  const makeConnected = (hubId: string, entry: HubEntry): HubConnectionState =>
    opts.connectState?.(hubId, entry) ?? testConnectedState(hubId, entry.name);

  const { bridge, emit, listeners } = createTestBridge({
    ...opts.bridge,
    capabilities: { ...opts.bridge?.capabilities, ...opts.capabilities },
    listHubs: opts.bridge?.listHubs ?? (async () => [...hubs]),
    pairHub:
      opts.bridge?.pairHub ??
      (async (code) => {
        const entry = opts.pairHub ? await opts.pairHub(code) : testHub(code, code);
        if (!hubs.some((h) => h.hubId === entry.hubId)) hubs = [...hubs, entry];
        return entry;
      }),
    removeHub:
      opts.bridge?.removeHub ??
      (async (hubId) => {
        hubs = hubs.filter((h) => h.hubId !== hubId);
        states.set(hubId, { state: "disconnected", reason: null });
        await opts.onRemoveHub?.(hubId);
      }),
    updateHubNetwork:
      opts.bridge?.updateHubNetwork ??
      (async (hubId, patch) => {
        if (opts.onUpdateHubNetwork) return opts.onUpdateHubNetwork(hubId, patch);
        const current = findHub(hubId) ?? testHub(hubId, hubId);
        const next: HubEntry = {
          ...current,
          relayUrl: patch.relayUrl !== undefined ? patch.relayUrl : current.relayUrl,
          networkMode: patch.networkMode ?? current.networkMode,
        };
        hubs = hubs.map((h) => (h.hubId === hubId ? next : h));
        return next;
      }),
    connect:
      opts.bridge?.connect ??
      (async (hubId) => {
        connectCalls.push(hubId);
        const entry = findHub(hubId);
        if (opts.onConnect) {
          await opts.onConnect(hubId, entry);
          return;
        }
        if (!entry) throw new Error("hub_removed");
        if (opts.deferConnectFor?.has(hubId)) {
          const d = deferred<void>();
          connectDeferred.set(hubId, d);
          states.set(hubId, { state: "connecting" });
          await d.promise;
          return;
        }
        const existing = states.get(hubId);
        const next =
          opts.connectState || existing?.state !== "connected"
            ? makeConnected(hubId, entry)
            : existing;
        states.set(hubId, next);
        emit({ kind: "state_changed", hubId, connection: next });
      }),
    disconnect:
      opts.bridge?.disconnect ??
      (async (hubId) => {
        const next: HubConnectionState = { state: "disconnected", reason: null };
        states.set(hubId, next);
        opts.onDisconnect?.(hubId);
        if (opts.emitDisconnect ?? true) {
          emit({ kind: "state_changed", hubId, connection: next });
        }
      }),
    getHubState:
      opts.bridge?.getHubState ??
      (async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null }),
    invoke:
      opts.bridge?.invoke ??
      ((hubId, command): Promise<Reply> => {
        invoked.push({ hubId, command });
        const entry = findHub(hubId);
        const defaultReply = () =>
          defaultHubReply(command, {
            name: entry?.name ?? hubId,
            sessions: opts.sessionsByHub?.[hubId] ?? [],
            providers: opts.providersByHub?.[hubId] ?? opts.providers,
            links: opts.linksByHub?.[hubId] ?? opts.links,
            settings: opts.settingsByHub?.[hubId],
          });
        const custom = opts.onInvoke?.(hubId, command, { entry, defaultReply });
        if (custom === undefined) return Promise.resolve(defaultReply());
        return custom instanceof Promise
          ? custom.then((r) => (r !== undefined ? r : defaultReply()))
          : Promise.resolve(custom);
      }),
  });

  const setState = (hubId: string, connection: HubConnectionState) => {
    states.set(hubId, connection);
    emit({ kind: "state_changed", hubId, connection });
  };

  const finishConnect = (hubId: string, connection?: HubConnectionState) => {
    const entry = findHub(hubId);
    if (!entry && !connection) return;
    const next = connection ?? makeConnected(hubId, entry!);
    states.set(hubId, next);
    connectDeferred.get(hubId)?.resolve();
    emit({ kind: "state_changed", hubId, connection: next });
  };

  const emitEnvelope = (hubId: string, session_id: string | null, event: Event) => {
    seq += 1;
    emit({
      kind: "envelope",
      hubId,
      envelope: { seq, ts: Date.now(), session_id, event },
    });
  };

  return {
    bridge,
    emit,
    listeners,
    states,
    invoked,
    connectCalls,
    findHub,
    getHubs: () => hubs,
    setHubs: (next: HubEntry[]) => {
      hubs = next;
    },
    setState,
    finishConnect,
    emitEnvelope,
  };
}
