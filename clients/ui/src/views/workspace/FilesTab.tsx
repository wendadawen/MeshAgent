// 工作区「文件」标签页：Symbols 文件类型图标目录树、搜索、多格式渲染预览与点击行号引用。

import { DefaultFolderOpenedIcon, FileIcon, FolderIcon } from "@react-symbols/icons/utils";
import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { toast } from "../../state/store";
import type { FileContent, FileEntry, FileSearchMatch, Session } from "../../state/types";
import { insertToComposer } from "../../state/ui";
import { listWorkspaceFiles, readWorkspaceFile, searchWorkspaceFiles } from "../../state/workspace";
import { FilePreviewPane } from "./filePreview";
import styles from "./FilesTab.module.css";

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export function FilesTab(props: { session: Session }) {
  const { session } = props;
  const [tree, setTree] = useState<Record<string, FileEntry[]>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [loadingDir, setLoadingDir] = useState<Record<string, boolean>>({});
  const [query, setQuery] = useState("");
  const [contentMode, setContentMode] = useState(false);
  const [matches, setMatches] = useState<FileSearchMatch[] | null>(null);
  const [searching, setSearching] = useState(false);
  const [preview, setPreview] = useState<FileContent | null>(null);
  const [loadingFile, setLoadingFile] = useState(false);
  const mountedRef = useRef(true);
  const fileReqRef = useRef(0);
  const searchReqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadDir = useCallback(
    async (rel: string) => {
      setLoadingDir((prev) => ({ ...prev, [rel]: true }));
      try {
        const res = await listWorkspaceFiles(session.id, rel || null);
        if (!mountedRef.current) return;
        setTree((prev) => ({ ...prev, [rel]: res.entries }));
      } catch (err) {
        if (mountedRef.current) reportError(err);
      } finally {
        if (mountedRef.current) setLoadingDir((prev) => ({ ...prev, [rel]: false }));
      }
    },
    [session.id],
  );

  useEffect(() => {
    setTree({});
    setExpanded({});
    setPreview(null);
    setMatches(null);
    setQuery("");
    void loadDir("");
  }, [loadDir]);

  useEffect(() => {
    const q = query.trim();
    if (!q) {
      searchReqRef.current += 1;
      setMatches(null);
      setSearching(false);
      return;
    }
    const seq = (searchReqRef.current += 1);
    const timer = window.setTimeout(() => {
      setSearching(true);
      void searchWorkspaceFiles(session.id, q, contentMode)
        .then((res) => {
          if (mountedRef.current && searchReqRef.current === seq) setMatches(res);
        })
        .catch((err) => {
          if (mountedRef.current && searchReqRef.current === seq) reportError(err);
        })
        .finally(() => {
          if (mountedRef.current && searchReqRef.current === seq) setSearching(false);
        });
    }, 220);
    return () => window.clearTimeout(timer);
  }, [query, contentMode, session.id]);

  const toggleDir = (entry: FileEntry) => {
    const next = !expanded[entry.path];
    setExpanded((prev) => ({ ...prev, [entry.path]: next }));
    if (next && !tree[entry.path]) void loadDir(entry.path);
  };

  const openFile = async (rel: string) => {
    const seq = (fileReqRef.current += 1);
    setLoadingFile(true);
    try {
      const file = await readWorkspaceFile(session.id, rel);
      if (mountedRef.current && fileReqRef.current === seq) setPreview(file);
    } catch (err) {
      if (mountedRef.current && fileReqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && fileReqRef.current === seq) setLoadingFile(false);
    }
  };

  const quotePath = (ref: string) => {
    insertToComposer(session.id, ref);
    toast(`已插入引用 ${ref}`);
  };

  const renderNodes = (rel: string, depth: number) => {
    const entries = tree[rel];
    if (!entries) return null;
    if (entries.length === 0 && depth === 0) {
      return <div className={styles.empty}>目录为空</div>;
    }
    return entries.map((entry) => {
      const open = Boolean(expanded[entry.path]);
      const busy = Boolean(loadingDir[entry.path]);
      const d = Math.min(depth, 6);
      return (
        <div key={entry.path}>
          <button
            type="button"
            className={
              preview?.path === entry.path ? `${styles.row} ${styles.rowActive}` : styles.row
            }
            data-depth={d}
            onClick={() => (entry.is_dir ? toggleDir(entry) : void openFile(entry.path))}
          >
            {entry.is_dir ? (
              <span className={styles.caret}>
                <Icon name={open ? "chevD" : "chevR"} size={12} />
              </span>
            ) : (
              <span className={styles.caret} />
            )}
            <span className={styles.fileIco}>
              {entry.is_dir ? (
                open ? (
                  <DefaultFolderOpenedIcon width={16} height={16} />
                ) : (
                  <FolderIcon folderName={entry.name} width={16} height={16} />
                )
              ) : (
                <FileIcon fileName={entry.name} autoAssign width={16} height={16} />
              )}
            </span>
            <span className={styles.name}>{entry.name}</span>
            {entry.is_dir && busy ? <span className={styles.size}>…</span> : null}
            {!entry.is_dir ? <span className={styles.size}>{formatBytes(entry.size)}</span> : null}
          </button>
          {entry.is_dir && open ? renderNodes(entry.path, depth + 1) : null}
        </div>
      );
    });
  };

  if (preview) {
    return (
      <FilePreviewPane
        key={preview.path}
        file={preview}
        onBack={() => setPreview(null)}
        onQuote={quotePath}
      />
    );
  }

  return (
    <div className={styles.root}>
      <div className={styles.toolbar}>
        <div className={styles.search}>
          <Icon name="search" size={14} />
          <input
            value={query}
            placeholder={contentMode ? "搜索文件内容…" : "搜索文件名…"}
            onChange={(e) => setQuery(e.target.value)}
          />
          {query ? (
            <button
              type="button"
              className={styles.clearBtn}
              aria-label="清空搜索"
              onClick={() => setQuery("")}
            >
              <Icon name="x" size={12} />
            </button>
          ) : null}
        </div>
        <button
          type="button"
          className={contentMode ? `${styles.modeBtn} ${styles.modeOn}` : styles.modeBtn}
          title="切换文件名 / 文件内容搜索"
          onClick={() => setContentMode((v) => !v)}
        >
          {contentMode ? "内容" : "文件名"}
        </button>
        <IconButton title="刷新目录" onClick={() => void loadDir("")}>
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>

      <div className={styles.list}>
        {loadingFile ? <div className={styles.empty}>正在读取文件…</div> : null}
        {searching ? (
          <div className={styles.empty}>正在搜索…</div>
        ) : matches ? (
          matches.length === 0 ? (
            <div className={styles.empty}>未找到匹配项</div>
          ) : (
            matches.map((m, i) => (
              <button
                key={`${m.path}-${m.line ?? 0}-${i}`}
                type="button"
                className={styles.matchRow}
                onClick={() => void openFile(m.path)}
              >
                <span className={styles.matchPath}>
                  <span className={styles.fileIco}>
                    <FileIcon
                      fileName={m.path.split("/").pop() ?? m.path}
                      autoAssign
                      width={14}
                      height={14}
                    />
                  </span>
                  {m.path}
                  {m.line ? `:L${m.line}` : ""}
                </span>
                {m.preview ? <span className={styles.matchPreview}>{m.preview}</span> : null}
              </button>
            ))
          )
        ) : (
          renderNodes("", 0)
        )}
      </div>
    </div>
  );
}
