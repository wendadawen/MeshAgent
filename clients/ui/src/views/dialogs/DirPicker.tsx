// 目录选择：最近项目芯片 + 以 ~ 开头的可点击面包屑 + 子目录列表 + 已选路径。

import { useEffect, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { errorText } from "../../state/errors";
import { baseName, homePath } from "../../state/format";
import { listDirs, type DirListing } from "../../state/hubActions";
import { useMesh } from "../../state/store";
import styles from "./Dialogs.module.css";

export function DirPicker(props: {
  initial: string | null;
  onChange: (dir: string | null) => void;
}) {
  const { onChange } = props;
  const [listing, setListing] = useState<DirListing | null>(null);
  const [error, setError] = useState<string | null>(null);
  const sessions = useMesh((s) => s.sessions);
  const recent = useMemo(
    () =>
      [...new Set(sessions.filter((s) => s.cwd && !s.parent_id).map((s) => s.cwd ?? ""))].slice(
        0,
        4,
      ),
    [sessions],
  );

  const enter = (path: string | null) => {
    setError(null);
    listDirs(path)
      .then((next) => {
        setListing(next);
        onChange(next.current);
      })
      .catch((err: unknown) => setError(errorText(err)));
  };

  useEffect(() => {
    listDirs(props.initial)
      .catch(() => listDirs(null))
      .then((next) => {
        setListing(next);
        onChange(next.current);
      })
      .catch((err: unknown) => setError(errorText(err)));
  }, [props.initial, onChange]);

  const crumbs = useMemo(() => {
    if (!listing) return [];
    const home = listing.current.match(/^\/Users\/[^/]+/)?.[0] ?? "";
    let base = home;
    const rest = listing.current
      .slice(home.length)
      .split("/")
      .filter(Boolean)
      .map((part) => {
        base = `${base}/${part}`;
        return { label: part, path: base };
      });
    return home ? [{ label: "~", path: home }, ...rest] : rest;
  }, [listing]);

  return (
    <>
      {recent.length > 0 ? (
        <div className={styles.recent}>
          {recent.map((dir) => (
            <button
              key={dir}
              type="button"
              title={dir}
              className={
                listing?.current === dir ? `${styles.recentChip} ${styles.on}` : styles.recentChip
              }
              onClick={() => enter(dir)}
            >
              <Icon name="folder" size={13} />
              {baseName(dir)}
            </button>
          ))}
        </div>
      ) : null}
      <div className={styles.fs}>
        <div className={styles.fsBar}>
          <IconButton
            title="上级"
            disabled={!listing?.parent}
            onClick={() => enter(listing?.parent ?? null)}
          >
            <Icon name="back" size={15} />
          </IconButton>
          <span className={styles.crumb}>
            {crumbs.map((c, i) => (
              <span key={c.path}>
                {i > 0 ? <span className={styles.crumbSep}>/</span> : null}
                <button type="button" onClick={() => enter(c.path)}>
                  {c.label}
                </button>
              </span>
            ))}
          </span>
        </div>
        <div className={styles.fsList}>
          {error ? <div className={styles.fsEmpty}>{error}</div> : null}
          {listing && listing.entries.length === 0 ? (
            <div className={styles.fsEmpty}>无子目录</div>
          ) : null}
          {listing?.entries.map((e) => (
            <button
              key={e.path}
              type="button"
              className={styles.fsRow}
              onClick={() => enter(e.path)}
            >
              <Icon name="folder" size={15} className={styles.muted} />
              <span>{e.name}</span>
              <Icon name="chevR" size={13} className={styles.muted} />
            </button>
          ))}
        </div>
        <div className={styles.fsFoot}>
          <Icon name="check" size={13} className={styles.ok} />
          <span className={styles.mono}>{listing ? homePath(listing.current) : "读取中…"}</span>
        </div>
      </div>
    </>
  );
}
