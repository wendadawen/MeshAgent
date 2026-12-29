//! 文件下载分片写入、名称清洗与并发取消/完成竞态单元测试。

use super::*;

async fn begin(saves: &FileSaves, dir: &Path, name: &str) -> Result<u64, String> {
    saves
        .begin_save_in_dir(dir.to_owned(), name.to_owned())
        .await
        .map_err(|e| e.to_string())
}

fn count_part_files(dir: &Path) -> Result<usize, String> {
    let mut count = 0;
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        if name
            .to_str()
            .is_some_and(|n| n.starts_with(".meshagent-download-") && n.ends_with(".part"))
        {
            count += 1;
        }
    }
    Ok(count)
}

#[test]
fn sanitizes_download_name_and_publishes_without_overwriting() -> Result<(), String> {
    for (raw, expected) in [
        ("../../etc/passwd", "passwd"),
        ("..hidden.txt", "hidden.txt"),
        ("report.pdf...  ", "report.pdf"),
        ("CON", "_CON"),
        ("CONIN$", "_CONIN$"),
        ("CONOUT$", "_CONOUT$"),
        ("CLOCK$", "_CLOCK$"),
        ("COM0", "_COM0"),
        ("LPT0", "_LPT0"),
        ("COM\u{00B9}.txt", "_COM\u{00B9}.txt"),
        ("LPT\u{00B3}", "_LPT\u{00B3}"),
        ("nul.txt", "_nul.txt"),
        ("report\u{202e}fdp.exe", "reportfdp.exe"),
        (".env", ".env"),
        (".gitignore", ".gitignore"),
        (".env...  ", ".env"),
        ("dir/file.txt/", "file.txt"),
        ("dir\\file.txt\\\\", "file.txt"),
        ("///", "download"),
        ("COM1.tar.gz", "_COM1.tar.gz"),
        ("lpt9.", "_lpt9"),
        ("aux .log", "_aux .log"),
        ("file.CON", "file.CON"),
        ("a:b*c?d.md", "abcd.md"),
        ("   ", "download"),
        (":\u{3000}..\u{3000}:", "download"),
        (":\u{3000}.\u{3000}:", "download"),
        (":\u{3000}report.txt.\u{3000}:", "report.txt"),
        ("CON\u{3000}.txt", "_CON\u{3000}.txt"),
    ] {
        assert_eq!(sanitize_download_name(raw), expected, "raw={raw:?}");
    }
    // 超长保留设备名 + 空白在截断与裁剪尾随空白后必须复检并加下划线前缀。
    assert_eq!(
        sanitize_download_name(&format!("CON{}x.txt", " ".repeat(236))),
        "_CON.txt"
    );
    assert_eq!(
        sanitize_download_name(&format!("NUL{}x", " ".repeat(240))),
        "_NUL"
    );
    assert_eq!(
        sanitize_download_name(&format!("COM1{}x.log", " ".repeat(236))),
        "_COM1.log"
    );
    let truncated = sanitize_download_name(&format!("{}   ...txt", "a".repeat(235)));
    assert!(truncated.len() <= 240 && truncated.ends_with(".txt"));
    assert!(!truncated.ends_with(" .txt") && !truncated.ends_with("..txt"));

    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    std::fs::write(dir.path().join("report.pdf"), b"original").map_err(|e| e.to_string())?;
    let file = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
    std::fs::write(file.path(), b"new").map_err(|e| e.to_string())?;
    let saved =
        publish_file(file.into_temp_path(), dir.path(), "report.pdf").map_err(|e| e.to_string())?;
    assert_eq!(saved, "report (1).pdf");
    assert_eq!(
        std::fs::read(dir.path().join("report.pdf")).ok().as_deref(),
        Some(b"original".as_slice())
    );
    assert_eq!(
        std::fs::read(dir.path().join(saved)).ok().as_deref(),
        Some(b"new".as_slice())
    );

    // 点文件与双扩展名归档重名编号不得写坏文件名。
    for (orig, expected) in [
        (".env", ".env (1)"),
        ("backup.tar.gz", "backup (1).tar.gz"),
        ("backup.tar.bz2", "backup (1).tar.bz2"),
        ("backup.tar.xz", "backup (1).tar.xz"),
        ("backup.tar.zst", "backup (1).tar.zst"),
    ] {
        std::fs::write(dir.path().join(orig), b"a").map_err(|e| e.to_string())?;
        let tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
        std::fs::write(tmp.path(), b"b").map_err(|e| e.to_string())?;
        let got =
            publish_file(tmp.into_temp_path(), dir.path(), orig).map_err(|e| e.to_string())?;
        assert_eq!(got, expected, "orig={orig}");
    }

    // 超过 999 个同名文件时第 1000 个仍应成功落盘。
    let dup_dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    std::fs::write(dup_dir.path().join("dup.txt"), b"x").map_err(|e| e.to_string())?;
    for i in 1..=1000 {
        std::fs::write(dup_dir.path().join(format!("dup ({i}).txt")), b"x")
            .map_err(|e| e.to_string())?;
    }
    let tmp = tempfile::NamedTempFile::new_in(&dup_dir).map_err(|e| e.to_string())?;
    std::fs::write(tmp.path(), b"y").map_err(|e| e.to_string())?;
    let got =
        publish_file(tmp.into_temp_path(), dup_dir.path(), "dup.txt").map_err(|e| e.to_string())?;
    assert_eq!(got, "dup (1001).txt");
    Ok(())
}

fn assert_err<T>(res: SaveResult<T>, code: ErrorCode) {
    assert!(matches!(res, Err(err) if err.code == code));
}

#[tokio::test]
async fn abort_all_releases_all_slots_and_removes_part_files() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let mut tokens = Vec::new();
    for idx in 0..MAX_SAVES {
        tokens.push(begin(&saves, dir.path(), &format!("archive-{idx}.bin")).await?);
    }
    assert_err(
        saves
            .begin_save_in_dir(dir.path().to_owned(), "overflow.bin".into())
            .await,
        ErrorCode::InvalidInput,
    );
    assert_eq!(count_part_files(dir.path())?, MAX_SAVES);

    let first = tokens[0];
    let chunk = base64::engine::general_purpose::STANDARD.encode(b"partial");
    saves
        .write_chunk(first, chunk)
        .await
        .map_err(|e| e.to_string())?;
    saves.abort_all().await;
    assert_eq!(count_part_files(dir.path())?, 0);
    assert_err(
        saves.write_chunk(first, String::new()).await,
        ErrorCode::NotFound,
    );

    let fresh = begin(&saves, dir.path(), "fresh.bin").await?;
    assert_eq!(count_part_files(dir.path())?, 1);
    saves.abort_save(fresh).await;
    assert_eq!(count_part_files(dir.path())?, 0);
    Ok(())
}

async fn active_handle(saves: &FileSaves, token: u64) -> Result<Arc<Mutex<PendingSave>>, String> {
    let map = saves.inner.pending.lock().await;
    map.get(&token)
        .map(|entry| Arc::clone(&entry.handle))
        .ok_or_else(|| "缺失待处理句柄".into())
}

#[tokio::test]
async fn finish_and_abort_handle_active_ref_and_closed_flag() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let token = begin(&saves, dir.path(), "keep.bin").await?;
    let active_ref = active_handle(&saves, token).await?;
    assert_err(saves.finish_save(token).await, ErrorCode::Storage);
    assert!(saves.inner.pending.lock().await.contains_key(&token));
    drop(active_ref);
    assert_eq!(
        saves.finish_save(token).await.map_err(|e| e.to_string())?,
        "keep.bin"
    );
    assert!(dir.path().join("keep.bin").is_file());

    // 即便仍有克隆句柄未释放，abort_save 也必须立刻置 closed 并关闭文件句柄、删掉 .part。
    let aborted = begin(&saves, dir.path(), "aborted.bin").await?;
    let leaked_ref = active_handle(&saves, aborted).await?;
    saves.abort_save(aborted).await;
    assert_eq!(count_part_files(dir.path())?, 0);
    assert!(leaked_ref.lock().await.closed);
    drop(leaked_ref);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_slow_save_does_not_block_other_tokens() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let a = begin(&saves, dir.path(), "a").await?;
    let b = begin(&saves, dir.path(), "b").await?;
    let handle = active_handle(&saves, a).await?;
    let writing = handle.lock().await;
    let cancelling = saves.abort_save(a);
    tokio::pin!(cancelling);
    tokio::select! {
        biased;
        () = &mut cancelling => return Err("取消未等待在途写入".into()),
        () = std::future::ready(()) => {}
    }
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        saves.write_chunk(b, "Yg==".into()),
    )
    .await;
    res.map_err(|_| "取消 A 阻塞了 B")?
        .map_err(|e| e.to_string())?;
    drop(writing);
    drop(handle);
    cancelling.await;
    saves.abort_save(b).await;
    assert_eq!(count_part_files(dir.path())?, 0);

    // 验证 abort_all 并发清理：单个句柄被慢写入占锁时，其余句柄仍能独立完成清理。
    let slow = begin(&saves, dir.path(), "slow").await?;
    let fast = begin(&saves, dir.path(), "fast").await?;
    let slow_handle = active_handle(&saves, slow).await?;
    let slow_writing = slow_handle.lock().await;
    let aborting = saves.abort_all();
    tokio::pin!(aborting);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while count_part_files(dir.path()).unwrap_or(2) > 1 {
            tokio::select! {
                biased;
                () = &mut aborting => break,
                () = tokio::task::yield_now() => {}
            }
        }
    })
    .await
    .map_err(|_| "慢句柄阻塞了并发清理其他句柄")?;
    assert_eq!(count_part_files(dir.path())?, 1);
    drop(slow_writing);
    drop(slow_handle);
    tokio::time::timeout(std::time::Duration::from_secs(2), aborting)
        .await
        .map_err(|_| "释放慢句柄后 abort_all 超时")?;
    assert_eq!(count_part_files(dir.path())?, 0);
    assert_err(saves.finish_save(fast).await, ErrorCode::NotFound);
    Ok(())
}

#[tokio::test]
async fn write_chunk_failure_closes_save_before_pending_removal() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let token = begin(&saves, dir.path(), "corrupt.bin").await?;
    let pending_lock = saves.inner.pending.lock().await;
    let res_err = saves.write_chunk(token, "!!!not-base64!!!".into());
    // 即使 pending 锁仍被并发方持有，只要先释放让 write_chunk 拿到句柄并失败，
    // 并发 finish_save 也不得在清理前把半成品发布为成功文件。
    drop(pending_lock);
    assert_err(res_err.await, ErrorCode::Storage);
    assert!(!dir.path().join("corrupt.bin").exists());
    assert_eq!(count_part_files(dir.path())?, 0);
    assert_err(saves.finish_save(token).await, ErrorCode::NotFound);

    // 模拟 write_chunk 持句柄期间失败并卡在重新获取 pending 锁的窗口期：
    // 验证释放句柄锁后 save.closed 已为 true且 file/temp 已被摘除。
    let token2 = begin(&saves, dir.path(), "window.bin").await?;
    let handle2 = active_handle(&saves, token2).await?;
    let handle2_ref = Arc::clone(&handle2);
    let write_task = tokio::spawn({
        let saves = saves.clone();
        async move { saves.write_chunk(token2, "!!!bad!!!".into()).await }
    });
    assert_err(
        write_task.await.map_err(|e| e.to_string())?,
        ErrorCode::Storage,
    );
    let locked = handle2_ref.lock().await;
    assert!(locked.closed);
    assert!(locked.file.is_none());
    assert!(locked.temp.is_none());
    drop(locked);
    assert!(!dir.path().join("window.bin").exists());
    Ok(())
}

#[tokio::test]
async fn begin_queued_before_reload_and_write_chunk_errors_clean_part_files() -> Result<(), String>
{
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let guard = saves.inner.pending.lock().await;
    let queued = saves.begin_save_in_dir(dir.path().to_owned(), "old".into());
    tokio::pin!(queued);
    tokio::select! {
        biased;
        _ = &mut queued => return Err("创建下载未等待令牌锁".into()),
        () = std::future::ready(()) => {}
    }
    drop(guard);
    let ((), result) = tokio::join!(biased; saves.abort_all(), queued);
    assert_err(result, ErrorCode::InvalidInput);
    assert_eq!(count_part_files(dir.path())?, 0);

    let bad_b64 = begin(&saves, dir.path(), "bad.bin").await?;
    assert_err(
        saves.write_chunk(bad_b64, "!!!not-base64!!!".into()).await,
        ErrorCode::Storage,
    );
    assert_eq!(count_part_files(dir.path())?, 0);
    assert_err(saves.finish_save(bad_b64).await, ErrorCode::NotFound);

    let oversize = begin(&saves, dir.path(), "big.bin").await?;
    let big = "A".repeat(MAX_CHUNK_CHARS + 1);
    assert_err(
        saves.write_chunk(oversize, big).await,
        ErrorCode::InvalidInput,
    );
    assert_eq!(count_part_files(dir.path())?, 0);
    Ok(())
}

#[test]
fn cleanup_stale_parts_removes_only_old_regular_download_parts() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let old_mtime = std::time::SystemTime::now()
        .checked_sub(STALE_PART_MAX_AGE + std::time::Duration::from_secs(60))
        .ok_or("old mtime")?;
    let touch_old = |path: &Path| -> Result<(), String> {
        std::fs::write(path, b"x").map_err(|e| e.to_string())?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?
            .set_modified(old_mtime)
            .map_err(|e| e.to_string())
    };
    let stale = dir.path().join(".meshagent-download-old.part");
    let fresh = dir.path().join(".meshagent-download-fresh.part");
    let unrelated = dir.path().join("notes.part");
    let outside = dir.path().join("outside.txt");
    touch_old(&stale)?;
    std::fs::write(&fresh, b"active").map_err(|e| e.to_string())?;
    touch_old(&unrelated)?;
    touch_old(&outside)?;
    #[cfg(unix)]
    let link = {
        let p = dir.path().join(".meshagent-download-link.part");
        std::os::unix::fs::symlink(&outside, &p).map_err(|e| e.to_string())?;
        p
    };

    let removed = cleanup_stale_parts_in_dir(dir.path(), STALE_PART_MAX_AGE);
    assert_eq!(removed, 1);
    assert!(!stale.exists());
    assert!(fresh.exists());
    assert!(unrelated.exists());
    #[cfg(unix)]
    {
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(outside.exists());
    }
    Ok(())
}

#[tokio::test]
async fn begin_save_reclaims_idle_expired_slot_when_full() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let mut tokens = Vec::new();
    for idx in 0..MAX_SAVES {
        tokens.push(begin(&saves, dir.path(), &format!("slot-{idx}.bin")).await?);
    }
    // 槽位全满且均活跃时必须拒绝新增。
    assert_err(
        saves
            .begin_save_in_dir(dir.path().to_owned(), "blocked.bin".into())
            .await,
        ErrorCode::InvalidInput,
    );
    // 将首个槽位回拨为超期闲置后，新保存应自动回收它及其 .part 文件并成功分配；
    // 且提前持有的句柄必须已置 closed 并摘除 file/temp，杜绝 write_chunk 抢锁续写竞态。
    let old_instant = Instant::now()
        .checked_sub(IDLE_SAVE_TIMEOUT + Duration::from_secs(10))
        .ok_or("old instant")?;
    let expired_handle = active_handle(&saves, tokens[0]).await?;
    expired_handle.lock().await.last_active = old_instant;

    let fresh = begin(&saves, dir.path(), "reclaimed.bin").await?;
    assert_eq!(count_part_files(dir.path())?, MAX_SAVES);
    let closed_state = expired_handle.lock().await;
    assert!(closed_state.closed);
    assert!(closed_state.file.is_none());
    assert!(closed_state.temp.is_none());
    drop(closed_state);
    drop(expired_handle);
    assert_err(
        saves.write_chunk(tokens[0], "Yg==".into()).await,
        ErrorCode::NotFound,
    );
    assert_err(saves.finish_save(tokens[0]).await, ErrorCode::NotFound);
    saves.abort_save(fresh).await;
    saves.abort_all().await;
    assert_eq!(count_part_files(dir.path())?, 0);
    Ok(())
}

#[tokio::test]
async fn abort_before_generation_cleans_only_old_page_saves() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let old_epoch = saves.current_generation();
    let old_token = saves
        .begin_save_in_dir_with_epoch(dir.path().to_owned(), "old.bin".into(), old_epoch)
        .await
        .map_err(|e| e.to_string())?;
    let reset_gen = saves.bump_generation();
    // 旧页面在途 begin_save（捕获 old_epoch）在重置推进代际后必须被拒绝。
    assert_err(
        saves
            .begin_save_in_dir_with_epoch(dir.path().to_owned(), "stale.bin".into(), old_epoch)
            .await,
        ErrorCode::InvalidInput,
    );
    // 新页面捕获 reset_gen 并创建保存任务；延迟执行的 abort_before_generation 不得误杀它。
    let new_epoch = saves.current_generation();
    assert_eq!(new_epoch, reset_gen);
    let new_token = saves
        .begin_save_in_dir_with_epoch(dir.path().to_owned(), "new.bin".into(), new_epoch)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        saves
            .inner
            .pending
            .lock()
            .await
            .get(&new_token)
            .map(|entry| entry.created_gen),
        Some(new_epoch)
    );

    saves.abort_before_generation(reset_gen).await;
    assert_eq!(saves.current_generation(), reset_gen);
    assert_err(saves.finish_save(old_token).await, ErrorCode::NotFound);
    assert_eq!(
        saves
            .finish_save(new_token)
            .await
            .map_err(|e| e.to_string())?,
        "new.bin"
    );
    assert_eq!(count_part_files(dir.path())?, 0);
    Ok(())
}

#[tokio::test]
async fn stale_generation_rejected_on_write_finish_and_reclaimed_before_max_saves()
-> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let saves = FileSaves::default();
    let mut tokens = Vec::new();
    for idx in 0..MAX_SAVES {
        tokens.push(begin(&saves, dir.path(), &format!("old-{idx}.bin")).await?);
    }
    // 推进代际但不提前跑 abort_before_generation，模拟旧重置后台任务尚未获取锁。
    let reset_gen = saves.bump_generation();
    assert_err(
        saves.write_chunk(tokens[0], "Yg==".into()).await,
        ErrorCode::InvalidInput,
    );
    assert_err(saves.finish_save(tokens[1]).await, ErrorCode::InvalidInput);
    // 新页面发起保存时应先回收其余 6 个旧代际槽位，绝不误报“同时进行的下载任务过多”。
    let fresh = saves
        .begin_save_in_dir_with_epoch(dir.path().to_owned(), "fresh.bin".into(), reset_gen)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(count_part_files(dir.path())?, 1);
    assert_eq!(
        saves.finish_save(fresh).await.map_err(|e| e.to_string())?,
        "fresh.bin"
    );
    Ok(())
}
