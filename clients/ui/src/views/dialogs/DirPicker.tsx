// 目录选择：最近项目芯片 + 以 ~ 开头的可点击面包屑 + 子目录列表 + 已选路径。

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { errorText } from "../../state/errors";
import { baseName, homePath } from "../../lib/format";
import { listDirs, type DirListing } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import { FilterInput } from "../../components/FilterInput";
import layout from "../../components/layout.module.css";
import styles from "./Dialogs.module.css";

export function DirPicker(props: {
  initial: string | null;
  selected: string | null;
  onChange: (dir: string | null) => void;
}) {
  const { onChange, selected } = props;
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const [listing, setListing] = useState<DirListing | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const sessions = useMesh((s) => s.sessions);
  const recent = useMemo(
    () =>
      [...new Set(sessions.filter((s) => s.cwd && !s.parent_id).map((s) => s.cwd ?? ""))].slice(
        0,
        4,
      ),
    [sessions],
  );

  const reqIdRef = useRef(0);
  const crumbRef = useRef<HTMLSpanElement | null>(null);
  const filterInputRef = useRef<HTMLInputElement | null>(null);
  const lastPathRef = useRef<string | null>(props.initial);
  const pendingTargetRef = useRef<{ path: string | null; initial: boolean } | null>(null);
  const didInitRef = useRef(false);
  const prevScopeRef = useRef({ hubId, initial: props.initial });
  const listingRef = useRef<DirListing | null>(listing);
  listingRef.current = listing;
  const connectedRef = useRef(connected);
  connectedRef.current = connected;
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;

  const enter = useCallback(async function load(
    path: string | null,
    initial = false,
    after?: string,
  ): Promise<void> {
    // 离线时不发起请求，也不清空当前已选目录以免打断用户草稿。
    if (!connectedRef.current) return;
    lastPathRef.current = path;
    pendingTargetRef.current = { path, initial };
    const reqId = ++reqIdRef.current;
    const epoch = currentHubEpoch();
    const originHubId = useMesh.getState().hubId;
    const stillValid = () =>
      reqId === reqIdRef.current && isHubEpoch(epoch) && useMesh.getState().hubId === originHubId;
    // 切换中、加载失败或退回主目录时，不能沿用上一次的项目。
    if (!after) {
      onChangeRef.current(null);
      setFilter("");
    }
    setError(null);
    setLoading(true);
    try {
      const next = after ? await listDirs(path, after) : await listDirs(path);
      if (!stillValid()) return;
      pendingTargetRef.current = null;
      setListing((prev) =>
        after && prev?.current === next.current
          ? { ...next, entries: [...prev.entries, ...next.entries] }
          : next,
      );
      if (path && !next.selection_error) {
        onChangeRef.current(next.current);
      }
    } catch (err) {
      if (!stillValid()) return;
      if (initial && path) return load(null);
      pendingTargetRef.current = null;
      setError(errorText(err));
    } finally {
      if (stillValid()) setLoading(false);
    }
  }, []);

  useEffect(() => {
    const scopeChanged =
      !didInitRef.current ||
      prevScopeRef.current.hubId !== hubId ||
      prevScopeRef.current.initial !== props.initial;
    didInitRef.current = true;
    prevScopeRef.current = { hubId, initial: props.initial };
    if (scopeChanged) {
      reqIdRef.current += 1;
      lastPathRef.current = props.initial;
      pendingTargetRef.current = null;
      setListing(null);
      setError(null);
      setLoading(false);
      if (connected) {
        void enter(props.initial, true);
      } else {
        onChangeRef.current(null);
      }
      return;
    }
    if (!connected) {
      reqIdRef.current += 1;
      setLoading(false);
      return;
    }
    const pending = pendingTargetRef.current;
    if (pending) {
      void enter(pending.path, pending.initial);
    } else if (!listingRef.current) {
      void enter(lastPathRef.current, lastPathRef.current === props.initial);
    }
  }, [enter, hubId, props.initial, connected]);

  useEffect(
    () => () => {
      reqIdRef.current += 1;
    },
    [],
  );

  const crumbs = useMemo(() => {
    if (!listing) return [];
    const cur = listing.current;
    // 兼容 macOS (/Users/x)、Linux (/home/x) 与 Windows (C:\Users\x / C:\...) 路径面包屑。
    const winRoot = cur.match(/^[A-Za-z]:[\\/]?/)?.[0];
    if (winRoot) {
      const sep = winRoot.endsWith("\\")
        ? "\\"
        : winRoot.endsWith("/")
          ? "/"
          : cur.includes("\\")
            ? "\\"
            : "/";
      const drive = winRoot.slice(0, 2);
      const winHome = cur.match(/^[A-Za-z]:[\\/]Users[\\/][^\\/]+/i)?.[0];
      if (winHome) {
        let acc = winHome;
        const parts = cur
          .slice(winHome.length)
          .split(/[\\/]+/)
          .filter(Boolean)
          .map((part) => {
            acc = `${acc}${sep}${part}`;
            return { label: part, path: acc };
          });
        return [{ label: "~", path: winHome }, ...parts];
      }
      const rootPath = `${drive}${sep}`;
      let acc = drive;
      const parts = cur
        .slice(winRoot.length)
        .split(/[\\/]+/)
        .filter(Boolean)
        .map((part) => {
          acc = `${acc}${sep}${part}`;
          return { label: part, path: acc };
        });
      return [{ label: drive, path: rootPath }, ...parts];
    }
    const home = cur.match(/^\/(?:Users|home)\/[^/]+/)?.[0] ?? "";
    let base = home;
    const rest = cur
      .slice(home.length)
      .split("/")
      .filter(Boolean)
      .map((part) => {
        base = `${base}/${part}`;
        return { label: part, path: base };
      });
    if (home) return [{ label: "~", path: home }, ...rest];
    return [{ label: "/", path: "/" }, ...rest];
  }, [listing]);

  const trimmedFilter = filter.trim();
  const isJumpPath =
    trimmedFilter.startsWith("/") ||
    trimmedFilter.startsWith("~") ||
    /^[A-Za-z]:[\\/]/.test(trimmedFilter);

  const visibleEntries = useMemo(() => {
    const entries = listing?.entries ?? [];
    if (!trimmedFilter || isJumpPath) return entries;
    const tokens = trimmedFilter.toLowerCase().split(/\s+/).filter(Boolean);
    return entries.filter((e) => {
      const name = e.name.toLowerCase();
      return tokens.every((t) => name.includes(t));
    });
  }, [listing?.entries, trimmedFilter, isJumpPath]);

  const navDisabled = !connected || loading;

  // 每次目录切换后自动滚至面包屑末尾，始终露出当前目录名并支持右划回看祖先路径。
  useLayoutEffect(() => {
    const el = crumbRef.current;
    if (el) el.scrollLeft = el.scrollWidth;
  }, [listing?.current]);

  const footNote =
    !connected && !listing
      ? "等待连接…"
      : loading
        ? "读取中…"
        : listing?.selection_error
          ? listing.selection_error.includes("数据目录")
            ? "请进入子目录"
            : listing.selection_error
          : null;

  return (
    <>
      {recent.length > 0 ? (
        <div className={styles.recentWrap}>
          <div className={styles.recent}>
            {recent.map((dir) => (
              <button
                key={dir}
                type="button"
                disabled={navDisabled}
                title={dir}
                className={
                  selected === dir
                    ? `${styles.recentChip} ${styles.recentChipOn}`
                    : styles.recentChip
                }
                onClick={() => void enter(dir)}
              >
                <Icon name="folder" size={12} />
                <span>{baseName(dir)}</span>
              </button>
            ))}
          </div>
        </div>
      ) : null}
      <div className={styles.fs}>
        <div className={styles.fsBar}>
          <IconButton
            title="上级"
            disabled={navDisabled || !listing?.parent}
            onClick={() => void enter(listing?.parent ?? null)}
          >
            <Icon name="back" size={15} />
          </IconButton>
          <span ref={crumbRef} className={styles.crumb}>
            {crumbs.map((c, i) => (
              <span key={c.path}>
                {i > 0 ? <span className={styles.crumbSep}>/</span> : null}
                <button type="button" disabled={navDisabled} onClick={() => void enter(c.path)}>
                  {c.label}
                </button>
              </span>
            ))}
          </span>
        </div>
        <FilterInput
          variant="bar"
          inputRef={filterInputRef}
          value={filter}
          placeholder="筛选或输入路径…"
          clearLabel="清空目录筛选"
          onChange={setFilter}
          onKeyDown={(e) => {
            if (isComposing(e) || e.key !== "Enter" || navDisabled) return;
            if (isJumpPath) {
              e.preventDefault();
              void enter(trimmedFilter);
            } else if (visibleEntries.length === 1 && visibleEntries[0]) {
              e.preventDefault();
              void enter(visibleEntries[0].path);
            }
          }}
          trailing={
            isJumpPath ? (
              <Button size="xs" disabled={navDisabled} onClick={() => void enter(trimmedFilter)}>
                跳转
              </Button>
            ) : undefined
          }
        />
        <div className={styles.fsList}>
          {!connected && !listing ? (
            <div className={layout.menuEmpty}>等待连接 Hub…</div>
          ) : loading && !listing ? (
            <div className={layout.menuEmpty}>读取中…</div>
          ) : error ? (
            <div className={styles.fsError} role="alert">
              <span>{error}</span>
              <Button
                size="xs"
                disabled={navDisabled}
                onClick={() => void enter(lastPathRef.current, false)}
              >
                重试
              </Button>
            </div>
          ) : null}
          {!loading && listing && listing.entries.length === 0 ? (
            <div className={layout.menuEmpty}>无子目录</div>
          ) : !loading && listing && !listing.next && visibleEntries.length === 0 ? (
            <div className={layout.menuEmpty}>无匹配目录</div>
          ) : null}
          {visibleEntries.map((e) => (
            <button
              key={e.path}
              type="button"
              disabled={navDisabled}
              className={styles.fsRow}
              onClick={() => void enter(e.path)}
            >
              <Icon name="folder" size={15} className={styles.muted} />
              <span>{e.name}</span>
              <Icon name="chevR" size={13} className={styles.muted} />
            </button>
          ))}
          {listing?.next ? (
            <button
              type="button"
              className={styles.fsRow}
              disabled={navDisabled}
              onClick={() => void enter(listing.current, false, listing.next)}
            >
              加载更多
            </button>
          ) : null}
        </div>
        {selected || footNote ? (
          <div className={styles.fsFoot}>
            {selected ? (
              <>
                <Icon name="check" size={13} className={styles.ok} />
                <span className={styles.mono}>{homePath(selected)}</span>
              </>
            ) : (
              <span>{footNote}</span>
            )}
          </div>
        ) : null}
      </div>
    </>
  );
}
