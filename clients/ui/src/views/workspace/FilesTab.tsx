// 工作区「文件」标签页：Symbols 文件类型图标目录树、搜索与多格式只读预览，按 Hub 与会话隔离。

import { DefaultFolderOpenedIcon, FileIcon, FolderIcon } from "@react-symbols/icons/utils";
import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { FileContent, FileEntry, FileSearchMatch, Session } from "../../state/types";
import { clearFileOpenRequest } from "../../state/ui";
import { listWorkspaceFiles, readWorkspaceFile, searchWorkspaceFiles } from "../../state/workspace";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FilePreviewPane } from "./filePreview";
import { formatBytes } from "./filePreviewHelpers";
import styles from "./FilesTab.module.css";

interface PreviewEntry {
  file: FileContent;
  line?: number;
  endLine?: number;
}

/** 外壳按 Hub 与会话设 key，切换时由 React 卸载重挂，天然丢弃跨作用域预览与在途请求。 */
export function FilesTab(props: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  return (
    <FilesPane key={`${hubId ?? ""}\0${props.session.id}`} session={props.session} hubId={hubId} />
  );
}

function FilesPane(props: { session: Session; hubId: string | null }) {
  const { session, hubId } = props;
  const [tree, setTree] = useState<Record<string, FileEntry[]>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [loadingDir, setLoadingDir] = useState<Record<string, boolean>>({});
  const [query, setQuery] = useState("");
  const [contentMode, setContentMode] = useState(false);
  const [matches, setMatches] = useState<FileSearchMatch[] | null>(null);
  const [searching, setSearching] = useState(false);
  const [preview, setPreview] = useState<PreviewEntry | null>(null);
  const [history, setHistory] = useState<PreviewEntry[]>([]);
  const [loadingFile, setLoadingFile] = useState(false);
  const mountedRef = useRef(true);
  const dirReqRef = useRef<Map<string, number>>(new Map());
  const fileReqRef = useRef(0);
  const searchReqRef = useRef(0);
  const fileOpenRequest = useMesh((s) => s.fileOpenRequest);

  const isAlive = useCallback(
    (epoch: number) =>
      mountedRef.current && isHubEpoch(epoch) && useMesh.getState().hubId === hubId,
    [hubId],
  );

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      dirReqRef.current.clear();
      fileReqRef.current += 1;
      searchReqRef.current += 1;
    };
  }, []);

  const loadDir = useCallback(
    async (rel: string) => {
      const epoch = currentHubEpoch();
      const seq = (dirReqRef.current.get(rel) ?? 0) + 1;
      dirReqRef.current.set(rel, seq);
      setLoadingDir((prev) => ({ ...prev, [rel]: true }));
      try {
        const res = await listWorkspaceFiles(session.id, rel || null);
        if (!isAlive(epoch) || dirReqRef.current.get(rel) !== seq) return;
        setTree((prev) => ({ ...prev, [rel]: res.entries }));
      } catch (err) {
        if (isAlive(epoch) && dirReqRef.current.get(rel) === seq) reportError(err);
      } finally {
        if (isAlive(epoch) && dirReqRef.current.get(rel) === seq) {
          setLoadingDir((prev) => ({ ...prev, [rel]: false }));
        }
      }
    },
    [session.id, isAlive],
  );

  useEffect(() => {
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
    const epoch = currentHubEpoch();
    const seq = (searchReqRef.current += 1);
    const timer = window.setTimeout(() => {
      if (!isAlive(epoch) || searchReqRef.current !== seq) return;
      setSearching(true);
      void searchWorkspaceFiles(session.id, q, contentMode)
        .then((res) => {
          if (isAlive(epoch) && searchReqRef.current === seq) setMatches(res);
        })
        .catch((err) => {
          if (isAlive(epoch) && searchReqRef.current === seq) reportError(err);
        })
        .finally(() => {
          if (isAlive(epoch) && searchReqRef.current === seq) setSearching(false);
        });
    }, 220);
    return () => {
      window.clearTimeout(timer);
      searchReqRef.current += 1;
    };
  }, [query, contentMode, session.id, isAlive]);

  const toggleDir = (entry: FileEntry) => {
    const next = !expanded[entry.path];
    setExpanded((prev) => ({ ...prev, [entry.path]: next }));
    if (next && !tree[entry.path]) void loadDir(entry.path);
  };

  const previewRef = useRef<{ file: FileContent; line?: number; endLine?: number } | null>(null);
  previewRef.current = preview;
  const historyRef = useRef<{ file: FileContent; line?: number; endLine?: number }[]>([]);
  historyRef.current = history;

  const openFile = useCallback(
    async (
      rel: string,
      opts?: { line?: number; endLine?: number; pushHistory?: boolean; keepHistory?: boolean },
    ) => {
      const epoch = currentHubEpoch();
      const seq = (fileReqRef.current += 1);
      setLoadingFile(true);
      try {
        const file = await readWorkspaceFile(session.id, rel);
        if (isAlive(epoch) && fileReqRef.current === seq) {
          const prev = previewRef.current;
          if (opts?.pushHistory && prev && prev.file.path !== file.path) {
            setHistory((stack) => [...stack.slice(-19), prev]);
          } else if (!opts?.pushHistory && !opts?.keepHistory) {
            setHistory([]);
          }
          setPreview({ file, line: opts?.line, endLine: opts?.endLine });
        }
      } catch (err) {
        if (isAlive(epoch) && fileReqRef.current === seq) reportError(err);
      } finally {
        if (isAlive(epoch) && fileReqRef.current === seq) setLoadingFile(false);
      }
    },
    [session.id, isAlive],
  );

  useEffect(() => {
    if (!fileOpenRequest || fileOpenRequest.sessionId !== session.id) return;
    clearFileOpenRequest(fileOpenRequest.tick);
    void openFile(fileOpenRequest.path, {
      line: fileOpenRequest.line,
      endLine: fileOpenRequest.endLine,
      pushHistory: true,
    });
  }, [fileOpenRequest, session.id, openFile]);

  const handlePreviewBack = () => {
    fileReqRef.current += 1;
    setLoadingFile(false);
    const stack = historyRef.current;
    if (stack.length === 0) {
      setPreview(null);
      return;
    }
    const prev = stack[stack.length - 1] ?? null;
    setHistory(stack.slice(0, -1));
    setPreview(prev);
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
              preview?.file.path === entry.path ? `${styles.row} ${styles.rowActive}` : styles.row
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
        key={`${preview.file.path}:${preview.line ?? 0}:${preview.endLine ?? 0}`}
        sessionId={session.id}
        file={preview.file}
        highlightLine={preview.line}
        highlightEndLine={preview.endLine}
        canStepBack={history.length > 0}
        onBack={handlePreviewBack}
        onRefresh={() =>
          void openFile(preview.file.path, {
            line: preview.line,
            endLine: preview.endLine,
            keepHistory: true,
          })
        }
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
        <EditorOpenMenu sessionId={session.id} />
        <IconButton
          title="刷新目录"
          onClick={() => {
            const dirs = [
              "",
              ...Object.entries(expanded)
                .filter(([, open]) => open)
                .map(([p]) => p),
            ];
            for (const dir of dirs) void loadDir(dir);
          }}
        >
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
                onClick={() => void openFile(m.path, { line: m.line ?? undefined })}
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
                  <span className={styles.matchPathText}>
                    {m.path}
                    {m.line ? `:L${m.line}` : ""}
                  </span>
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
