// 浏览器下载保留在所属根会话，完成后可按需保存到当前 Link。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { Popover } from "../../components/overlays";
import { downloadWebFile } from "../../state/downloads";
import { reportError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { WebDownloadInfo } from "../../state/types";
import { listWebDownloads, onWorkspaceEvent, removeWebDownload } from "../../state/workspace";
import { useDismiss } from "../hooks";
import { formatBytes } from "./filePreviewHelpers";
import styles from "./WebTab.module.css";

function downloadStatus(file: WebDownloadInfo): string {
  if (file.status === "completed") return formatBytes(file.received_bytes);
  if (file.status === "canceled") return "下载已中断";
  return file.total_bytes > 0
    ? `下载中 · ${Math.min(100, Math.floor((file.received_bytes / file.total_bytes) * 100))}%`
    : `下载中 · ${formatBytes(file.received_bytes)}`;
}

export function WebDownloadsButton({ sessionId, ownerId }: { sessionId: string; ownerId: string }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const [open, setOpen] = useState(false);
  const [files, setFiles] = useState<WebDownloadInfo[]>([]);
  const [refresh, setRefresh] = useState(0);
  const anchor = useRef<HTMLDivElement>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchor, open, close);

  useEffect(() => {
    setFiles([]);
    setOpen(false);
  }, [hubId, sessionId]);

  useEffect(() => {
    if (!hubId || !connected) return;
    let current = true;
    let request = 0;
    let pending = false;
    let timer: number | undefined;
    const load = async () => {
      window.clearTimeout(timer);
      const seq = ++request;
      try {
        const items = await listWebDownloads(sessionId);
        if (!current || seq !== request) return;
        setFiles(items);
        pending = items.some((file) => file.status === "downloading");
        if (pending) {
          timer = window.setTimeout(() => void load(), 600);
        }
      } catch {
        // 旧 Hub 不提供附件清单。下载入口仍可使用系统浏览器提示。
        if (current && seq === request && pending)
          timer = window.setTimeout(() => void load(), 1000);
      }
    };
    const off = onWorkspaceEvent(({ session_id, event }) => {
      if (
        event.type === "web_download_requested" &&
        event.download_id &&
        (session_id === sessionId || session_id === ownerId)
      ) {
        setOpen(true);
        void load();
      }
    });
    void load();
    return () => {
      current = false;
      window.clearTimeout(timer);
      off();
    };
  }, [hubId, connected, sessionId, ownerId, refresh]);

  const remove = (file: WebDownloadInfo) => {
    void removeWebDownload(sessionId, file.id)
      .then(() => setRefresh((value) => value + 1))
      .catch(reportError);
  };

  return (
    <div ref={anchor} className={styles.downloadAnchor}>
      <IconButton
        title="浏览器下载"
        active={open || files.some((file) => file.status === "downloading")}
        onClick={() => {
          setOpen(!open);
          if (!open) setRefresh((value) => value + 1);
        }}
      >
        <Icon name="download" size={14} />
      </IconButton>
      {open ? (
        <Popover placement="below-end">
          <div className={styles.downloadList}>
            {files.length === 0 ? <div className={styles.downloadStatus}>暂无下载</div> : null}
            {files.map((file) => (
              <div className={styles.downloadRow} key={file.id}>
                <div className={styles.downloadTitle} title={file.file_name}>
                  {file.file_name}
                </div>
                <div className={styles.downloadActions}>
                  <span className={styles.downloadStatus}>{downloadStatus(file)}</span>
                  {file.status === "completed" ? (
                    <Button
                      size="xs"
                      variant="primary"
                      onClick={() => void downloadWebFile(sessionId, file)}
                    >
                      保存到本机
                    </Button>
                  ) : null}
                  <Button size="xs" onClick={() => remove(file)}>
                    {file.status === "downloading" ? "取消" : "移除"}
                  </Button>
                </div>
              </div>
            ))}
          </div>
        </Popover>
      ) : null}
    </div>
  );
}
