// 工作区「文件」标签页：目录树浏览、文件名/内容检索、行号预览及点击行号引用插入主输入框。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { insertToComposer } from "../../state/side";
import { toast } from "../../state/store";
import type { FileContent, FileEntry, FileSearchMatch, Session } from "../../state/types";
import { listWorkspaceFiles, readWorkspaceFile, searchWorkspaceFiles } from "../../state/workspace";
import styles from "./FilesTab.module.css";

function formatBytes(size: number): string {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MB`;
}

export function FilesTab(props: { session: Session }) {
  const { session } = props;
  const [tree, setTree] = useState<Record<string, FileEntry[]>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [loadingDir, setLoadingDir] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [contentMode, setContentMode] = useState(false);
  const [matches, setMatches] = useState<FileSearchMatch[] | null>(null);
  const [searching, setSearching] = useState(false);
  const [preview, setPreview] = useState<FileContent | null>(null);
  const [highlightLine, setHighlightLine] = useState<number | null>(null);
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
      setLoadingDir(rel);
      try {
        const res = await listWorkspaceFiles(session.id, rel || null);
        if (!mountedRef.current) return;
        setTree((prev) => ({ ...prev, [rel]: res.entries }));
      } catch (err) {
        if (mountedRef.current) reportError(err);
      } finally {
        if (mountedRef.current) setLoadingDir((cur) => (cur === rel ? null : cur));
      }
    },
    [session.id],
  );

  useEffect(() => {
    setTree({});
    setExpanded({});
    setMatches(null);
    setPreview(null);
    setHighlightLine(null);
    setQuery("");
    void loadDir("");
  }, [session.id, loadDir]);

  const toggleDir = (path: string) => {
    const next = !expanded[path];
    setExpanded((prev) => ({ ...prev, [path]: next }));
    if (next && !tree[path]) {
      void loadDir(path);
    }
  };

  const openFile = async (path: string, line: number | null = null) => {
    const seq = (fileReqRef.current += 1);
    setLoadingFile(true);
    setHighlightLine(line);
    try {
      const file = await readWorkspaceFile(session.id, path);
      if (!mountedRef.current || fileReqRef.current !== seq) return;
      setPreview(file);
    } catch (err) {
      if (mountedRef.current && fileReqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && fileReqRef.current === seq) setLoadingFile(false);
    }
  };

  const runSearch = async (e?: React.FormEvent) => {
    e?.preventDefault();
    const q = query.trim();
    const seq = (searchReqRef.current += 1);
    if (!q) {
      setMatches(null);
      return;
    }
    setSearching(true);
    try {
      const list = await searchWorkspaceFiles(session.id, q, contentMode);
      if (!mountedRef.current || searchReqRef.current !== seq) return;
      setMatches(list);
    } catch (err) {
      if (mountedRef.current && searchReqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && searchReqRef.current === seq) setSearching(false);
    }
  };

  const cite = (ref: string) => {
    insertToComposer(session.id, `\`${ref}\` `);
    toast(`已插入引用 ${ref}`);
  };

  const renderNodes = (dir: string, depth: number) => {
    const list = tree[dir];
    if (!list) return null;
    if (list.length === 0 && depth === 0) {
      return <div className={styles.empty}>目录为空</div>;
    }
    return list.map((entry) => {
      const isOpen = Boolean(expanded[entry.path]);
      return (
        <div key={entry.path}>
          <button
            type="button"
            className={
              preview?.path === entry.path ? `${styles.row} ${styles.rowActive}` : styles.row
            }
            data-depth={Math.min(depth, 6)}
            onClick={() => (entry.is_dir ? toggleDir(entry.path) : void openFile(entry.path))}
          >
            <span className={styles.caret}>
              {entry.is_dir ? <Icon name={isOpen ? "chevD" : "chevR"} size={12} /> : null}
            </span>
            <Icon name={entry.is_dir ? "folder" : "file"} size={14} />
            <span className={styles.name}>{entry.name}</span>
            {!entry.is_dir ? <span className={styles.size}>{formatBytes(entry.size)}</span> : null}
          </button>
          {entry.is_dir && isOpen ? renderNodes(entry.path, depth + 1) : null}
        </div>
      );
    });
  };

  if (preview) {
    const lines = preview.binary ? [] : preview.content.split(/\r?\n/);
    return (
      <div className={styles.root}>
        <div className={styles.previewHead}>
          <IconButton title="返回文件树" onClick={() => setPreview(null)}>
            <Icon name="back" size={14} />
          </IconButton>
          <span className={styles.previewPath} title={preview.path}>
            {preview.path}
          </span>
          <Button size="xs" onClick={() => cite(preview.path)}>
            引用文件
          </Button>
        </div>
        <div className={styles.previewHint}>
          点击左侧行号可快速插入 <code>path:L行号</code> 引用到主输入框
          {preview.truncated ? "（文件较大，已截断前 256 KB）" : ""}
        </div>
        {preview.binary ? (
          <div className={styles.empty}>
            二进制文件（{formatBytes(preview.size)}），不支持文本预览
          </div>
        ) : (
          <div className={styles.codeWrap}>
            {lines.map((line, idx) => {
              const no = idx + 1;
              const isHi = highlightLine === no;
              return (
                <div
                  key={no}
                  className={isHi ? `${styles.codeLine} ${styles.codeLineHi}` : styles.codeLine}
                >
                  <button
                    type="button"
                    className={styles.lineNo}
                    title={`引用 ${preview.path}:L${no}`}
                    onClick={() => cite(`${preview.path}:L${no}`)}
                  >
                    {no}
                  </button>
                  <span className={styles.lineText}>{line || " "}</span>
                </div>
              );
            })}
          </div>
        )}
      </div>
    );
  }

  return (
    <div className={styles.root}>
      <form className={styles.toolbar} onSubmit={(e) => void runSearch(e)}>
        <label className={styles.search}>
          <Icon name="search" size={13} />
          <input
            value={query}
            onChange={(e) => {
              const next = e.target.value;
              setQuery(next);
              if (!next.trim()) setMatches(null);
            }}
            placeholder={contentMode ? "搜索文件内容…" : "搜索文件名…"}
            autoComplete="off"
          />
          {query ? (
            <button
              type="button"
              className={styles.clearBtn}
              aria-label="清空搜索"
              onClick={() => {
                setQuery("");
                setMatches(null);
              }}
            >
              <Icon name="x" size={12} />
            </button>
          ) : null}
        </label>
        <button
          type="button"
          className={contentMode ? `${styles.modeBtn} ${styles.modeOn}` : styles.modeBtn}
          onClick={() => setContentMode((v) => !v)}
          title="切换文件名 / 文件内容搜索"
        >
          {contentMode ? "内容" : "文件名"}
        </button>
        <IconButton title="刷新目录" onClick={() => void loadDir("")}>
          <Icon name="refresh" size={14} spin={loadingDir === ""} />
        </IconButton>
      </form>

      <div className={styles.list}>
        {loadingFile ? <div className={styles.empty}>正在读取文件…</div> : null}
        {searching ? (
          <div className={styles.empty}>正在搜索…</div>
        ) : matches ? (
          matches.length === 0 ? (
            <div className={styles.empty}>未找到匹配项</div>
          ) : (
            matches.map((m, idx) => (
              <button
                key={`${m.path}:${m.line ?? 0}:${idx}`}
                type="button"
                className={styles.matchRow}
                onClick={() => void openFile(m.path, m.line)}
              >
                <span className={styles.matchPath}>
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
