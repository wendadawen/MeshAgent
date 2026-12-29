//! `web_upload` 下载收口与 `DOM.setFileInputFiles` 白名单只读快照隔离回归测试。

use super::*;
use crate::workspace::test_support::TestDir;

#[test]
fn download_path_strictly_confined_to_owner_browser_output_subdir() {
    let base = TestDir::new("wu-dl");
    let data = base.path().join("data");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&data).expect("data");
    std::fs::create_dir_all(&outside).expect("outside");

    let out_a = owner_download_subdir(&data, "sess-a").expect("out_a");
    let out_b = owner_download_subdir(&data, "sess-b").expect("out_b");

    // 本会话专属目录及非软链子目录（含尾随空格）放行。
    assert_eq!(
        resolve_owner_download_path(&data, "sess-a", &out_a.to_string_lossy()).expect("root ok"),
        out_a
    );
    let sub_ok = out_a.join("sub ");
    assert!(resolve_owner_download_path(&data, "sess-a", &sub_ok.to_string_lossy()).is_ok());

    // 宿主机其他目录、他会话目录、browser-output 根、穿越段及已有普通文件一律拒绝。
    let file_in_out = out_a.join("file.txt");
    std::fs::write(&file_in_out, "x").expect("write");
    for bad in [
        outside.to_string_lossy().into_owned(),
        "/tmp".to_owned(),
        "~/Downloads".to_owned(),
        data.join("browser-output").to_string_lossy().into_owned(),
        out_b.to_string_lossy().into_owned(),
        out_a.join("../other").to_string_lossy().into_owned(),
        file_in_out.to_string_lossy().into_owned(),
    ] {
        assert!(
            resolve_owner_download_path(&data, "sess-a", &bad).is_err(),
            "下载目录必须被拒: {bad}"
        );
    }

    #[cfg(unix)]
    {
        // 专属子目录内指向外部非敏感目录的软链同样必须拦截。
        let escape = out_a.join("escape");
        std::os::unix::fs::symlink(&outside, &escape).expect("symlink");
        assert!(resolve_owner_download_path(&data, "sess-a", &escape.to_string_lossy()).is_err());
        assert!(
            resolve_owner_download_path(&data, "sess-a", &escape.join("sub").to_string_lossy())
                .is_err()
        );
    }
}

#[test]
fn upload_whitelist_blocks_arbitrary_host_paths_symlinks_hardlinks_and_snapshots_readonly() {
    let base = TestDir::new("wu-up");
    let data = base.path().join("data");
    let ws = base.path().join("ws");
    let external = base.path().join("external");
    std::fs::create_dir_all(&data).expect("data");
    std::fs::create_dir_all(&ws).expect("ws");
    std::fs::create_dir_all(&external).expect("external");

    let out_a = owner_download_subdir(&data, "sess-a").expect("out_a");
    let out_b = owner_download_subdir(&data, "sess-b").expect("out_b");
    let sandbox_a = data.join("sessions/sess-a/workspace");
    let sandbox_b = data.join("sessions/sess-b/workspace");
    std::fs::create_dir_all(&sandbox_a).expect("sandbox_a");
    std::fs::create_dir_all(&sandbox_b).expect("sandbox_b");

    let f_out_a = out_a.join(" spaced report .txt ");
    let f_ws = ws.join("spec.md");
    let f_sb_a = sandbox_a.join("note.txt");
    let f_sb_b = sandbox_b.join("other.txt");
    let f_out_b = out_b.join("other.pdf");
    let f_ext = external.join("id_rsa");
    std::fs::write(&f_out_a, "from-out").expect("w");
    std::fs::write(&f_ws, "from-ws").expect("w");
    std::fs::write(&f_sb_a, "from-sb").expect("w");
    std::fs::write(&f_sb_b, "secret-sb").expect("w");
    std::fs::write(&f_out_b, "secret-out").expect("w");
    std::fs::write(&f_ext, "SSH_PRIV_KEY").expect("w");

    // 1) 白名单内文件（专属 browser-output、绑定工作区、沙箱工作区）均生成独立只读快照。
    let snaps = validate_absolute_file_input_paths(
        &data,
        "sess-a",
        Some(&ws),
        &[
            f_out_a.to_string_lossy().into_owned(),
            f_ws.to_string_lossy().into_owned(),
            f_sb_a.to_string_lossy().into_owned(),
        ],
    )
    .expect("whitelist ok");
    assert_eq!(snaps.len(), 3);
    assert!(snaps[0].ends_with(" spaced report .txt "));
    assert_eq!(std::fs::read_to_string(&snaps[0]).expect("r0"), "from-out");
    assert_eq!(std::fs::read_to_string(&snaps[1]).expect("r1"), "from-ws");
    assert_eq!(std::fs::read_to_string(&snaps[2]).expect("r2"), "from-sb");
    for s in &snaps {
        assert!(Path::new(s).starts_with(&out_a));
        assert!(s.contains(UPLOAD_SNAPSHOTS_DIR));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(s).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o400, "快照必须收紧为只读 0o400: {s}");
        }
    }

    // 修改原工作区文件不影响已生成快照（隔离校验到读取的窗口）。
    std::fs::write(&f_ws, "mutated-later").expect("mutate");
    assert_eq!(
        std::fs::read_to_string(&snaps[1]).expect("snap intact"),
        "from-ws"
    );

    // 2) 未绑定工作区时，拒绝原外部 ws 文件，但仍放行专属 browser-output 与沙箱工作区。
    assert!(
        validate_absolute_file_input_paths(
            &data,
            "sess-a",
            None,
            &[f_ws.to_string_lossy().into_owned()]
        )
        .is_err()
    );
    assert!(
        validate_absolute_file_input_paths(
            &data,
            "sess-a",
            None,
            &[f_sb_a.to_string_lossy().into_owned()]
        )
        .is_ok()
    );

    // 3) 拒绝宿主机任意文件、他会话输出目录、他会话沙箱及目录穿越。
    for bad in [
        f_ext.to_string_lossy().into_owned(),
        f_out_b.to_string_lossy().into_owned(),
        f_sb_b.to_string_lossy().into_owned(),
        ws.join("../external/id_rsa").to_string_lossy().into_owned(),
    ] {
        assert!(
            validate_absolute_file_input_paths(
                &data,
                "sess-a",
                Some(&ws),
                std::slice::from_ref(&bad)
            )
            .is_err(),
            "越界上传必须被拒: {bad}"
        );
    }

    #[cfg(unix)]
    {
        // 4) 拒绝工作区内软链（即使指向白名单外普通文件）与多硬链接文件。
        let sym_in_ws = ws.join("sym.txt");
        std::os::unix::fs::symlink(&f_ext, &sym_in_ws).expect("symlink");
        assert!(
            validate_absolute_file_input_paths(
                &data,
                "sess-a",
                Some(&ws),
                &[sym_in_ws.to_string_lossy().into_owned()]
            )
            .is_err()
        );
        let hl_in_ws = ws.join("hardlink.txt");
        std::fs::hard_link(&f_ext, &hl_in_ws).expect("hardlink");
        assert!(
            validate_absolute_file_input_paths(
                &data,
                "sess-a",
                Some(&ws),
                &[hl_in_ws.to_string_lossy().into_owned()]
            )
            .is_err()
        );
        let hl_in_out = out_a.join("hl-out.txt");
        std::fs::hard_link(&f_ext, &hl_in_out).expect("hardlink out");
        assert!(
            validate_absolute_file_input_paths(
                &data,
                "sess-a",
                Some(&ws),
                &[hl_in_out.to_string_lossy().into_owned()]
            )
            .is_err()
        );
    }

    // 5) 清理会话快照目录可完整移除生成的文件。
    cleanup_owner_upload_snapshots(&data, "sess-a");
    assert!(!out_a.join(UPLOAD_SNAPSHOTS_DIR).exists());
}

#[test]
fn snapshot_pruning_enforces_batch_and_byte_limits_and_cleanup_rejects_symlink_parents() {
    let base = TestDir::new("wu-prune");
    let snap_root = base.path().join("snaps");
    std::fs::create_dir_all(&snap_root).expect("mkdir");
    for (name, bytes) in [("b1", 10u8), ("b2", 10), ("b3", 10)] {
        let dir = snap_root.join(name);
        std::fs::create_dir_all(&dir).expect("batch");
        std::fs::write(dir.join("f.bin"), vec![b'x'; usize::from(bytes)]).expect("write");
    }
    // 批次数上限 2 + incoming 1：至少淘汰 2 个旧批次使 remaining < 2。
    snapshot::prune_for_test(&snap_root, 1, 2, 100, None);
    let left_after_count = std::fs::read_dir(&snap_root).expect("rd").count();
    assert_eq!(left_after_count, 1);

    // 豁免当前正在创建的 batch 目录时，绝不会淘汰自身。
    let current = snap_root.join("current-batch");
    std::fs::create_dir_all(&current).expect("current");
    std::fs::write(current.join("keep.bin"), vec![b'z'; 10]).expect("write current");
    snapshot::prune_for_test(&snap_root, 10, 1, 12, Some(&current));
    assert!(current.join("keep.bin").exists(), "当前 batch 不得被自删");
    assert_eq!(std::fs::read_dir(&snap_root).expect("rd").count(), 1);

    // 字节上限 12 + incoming 5：现有 10 字节会被淘汰以满足 10+5<=12。
    snapshot::prune_for_test(&snap_root, 5, 10, 12, None);
    assert_eq!(std::fs::read_dir(&snap_root).expect("rd").count(), 0);

    #[cfg(unix)]
    {
        // 父级 browser-output 为软链时，清理绝不得跟随删除目标目录内容。
        let victim = base.path().join("victim-out");
        let owner_hash = owner_output_subdir_name("sess-sym").expect("hash");
        let victim_snap = victim
            .join(&owner_hash)
            .join(UPLOAD_SNAPSHOTS_DIR)
            .join("b0");
        std::fs::create_dir_all(&victim_snap).expect("victim");
        let keep = victim_snap.join("keep.txt");
        std::fs::write(&keep, "untouched").expect("write");

        let fake_data = base.path().join("fake-data");
        std::fs::create_dir_all(&fake_data).expect("fake data");
        std::os::unix::fs::symlink(&victim, fake_data.join("browser-output")).expect("symlink");
        cleanup_owner_upload_snapshots(&fake_data, "sess-sym");
        assert!(keep.exists(), "browser-output 为软链时禁止越界清理");
    }
}

#[test]
fn batch_upload_rejects_oversized_total_and_prevents_self_eviction_and_races() {
    let base = TestDir::new("wu-batch");
    let data = base.path().join("data");
    let src_dir = base.path().join("src");
    let src_a = src_dir.join("a");
    let src_b = src_dir.join("b");
    std::fs::create_dir_all(&src_a).expect("src_a");
    std::fs::create_dir_all(&src_b).expect("src_b");
    let owner_dir = owner_download_subdir(&data, "sess-batch").expect("owner_dir");

    // 1) 先写入一个现有批次作为哨兵。
    let seed = src_dir.join("seed.txt");
    std::fs::write(&seed, "seed").expect("seed");
    let seed_f = std::fs::File::open(&seed).expect("open seed");
    let seed_m = seed_f.metadata().expect("meta seed");
    let seed_snaps = snapshot::create_readonly_snapshot_batch_with_limits(
        &owner_dir,
        vec![(seed_f, seed_m, OsString::from("seed.txt"))],
        4,
        snapshot::MAX_SNAPSHOT_TOTAL_BYTES,
    )
    .expect("seed batch");
    assert!(Path::new(&seed_snaps[0]).exists());

    // 2) 4 × 80 MiB 稀疏文件（320 MiB > 256 MiB）：整批立即拒收，且不得误删现有批次。
    let mut huge_batch = Vec::new();
    for i in 0..4 {
        let p = src_dir.join(format!("huge-{i}.bin"));
        let f = std::fs::File::create(&p).expect("create sparse");
        f.set_len(80 * 1024 * 1024).expect("set_len");
        let rf = std::fs::File::open(&p).expect("open sparse");
        let m = rf.metadata().expect("meta sparse");
        huge_batch.push((rf, m, OsString::from(format!("huge-{i}.bin"))));
    }
    assert!(
        snapshot::create_readonly_snapshot_batch_with_limits(
            &owner_dir,
            huge_batch,
            4,
            snapshot::MAX_SNAPSHOT_TOTAL_BYTES
        )
        .is_err(),
        "4×80MiB 整批总字节超 256MiB 必须拒收"
    );
    assert!(Path::new(&seed_snaps[0]).exists(), "拒收不得误删已有快照");

    // 3) 多文件同批共享同一 batch 目录且支持同名文件，max_batches=1 时不得自我淘汰。
    let dup_a = src_a.join("dup.txt");
    let dup_b = src_b.join("dup.txt");
    std::fs::write(&dup_a, "from-a").expect("dup a");
    std::fs::write(&dup_b, "from-b").expect("dup b");
    let fa = std::fs::File::open(&dup_a).expect("open a");
    let fb = std::fs::File::open(&dup_b).expect("open b");
    let ma = fa.metadata().expect("ma");
    let mb = fb.metadata().expect("mb");
    let multi = snapshot::create_readonly_snapshot_batch_with_limits(
        &owner_dir,
        vec![
            (fa, ma, OsString::from("dup.txt")),
            (fb, mb, OsString::from("dup.txt")),
        ],
        1,
        1024,
    )
    .expect("multi same batch");
    assert_eq!(multi.len(), 2);
    assert_eq!(std::fs::read_to_string(&multi[0]).expect("r0"), "from-a");
    assert_eq!(std::fs::read_to_string(&multi[1]).expect("r1"), "from-b");
    let snap_root = owner_dir.join(UPLOAD_SNAPSHOTS_DIR);
    assert_eq!(std::fs::read_dir(&snap_root).expect("rd").count(), 1);

    // 4) 同 owner_id 并发落盘受互斥锁串行保护，总批次数绝不突破上限。
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let owner_dir = owner_dir.clone();
            let p = src_dir.join(format!("c-{i}.txt"));
            std::fs::write(&p, format!("payload-{i}")).expect("write c");
            std::thread::spawn(move || {
                let f = std::fs::File::open(&p).expect("open c");
                let m = f.metadata().expect("mc");
                snapshot::create_readonly_snapshot_batch_with_limits(
                    &owner_dir,
                    vec![(f, m, OsString::from(format!("c-{i}.txt")))],
                    2,
                    1024,
                )
                .expect("concurrent batch")
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread join");
    }
    let retained = std::fs::read_dir(&snap_root).expect("rd").count();
    assert!(retained <= 2, "并发落盘后批次数不得突破上限: {retained}");
}

#[test]
fn download_blocks_upload_snapshots_cleanup_handles_deep_and_root_files_and_win_parent_dir() {
    let base = TestDir::new("wu-r7");
    let data = base.path().join("data");
    let out_a = owner_download_subdir(&data, "sess-a").expect("out_a");

    // 1) 禁止 downloadPath 首段为 .upload-snapshots（大小写不敏感）。
    for bad in [
        out_a.join(UPLOAD_SNAPSHOTS_DIR),
        out_a.join(".UPLOAD-SNAPSHOTS"),
        out_a.join(".Upload-Snapshots/nested"),
    ] {
        assert!(
            resolve_owner_download_path(&data, "sess-a", &bad.to_string_lossy()).is_err(),
            "禁止下载目录指向托管快照目录: {}",
            bad.display()
        );
    }

    // 2) cleanup_owner_upload_snapshots_in 清理根部普通文件与深层残留子目录，且不跟随软链。
    let snap_root = out_a.join(UPLOAD_SNAPSHOTS_DIR);
    let deep_dir = snap_root.join("b1/lvl1/lvl2/lvl3");
    std::fs::create_dir_all(&deep_dir).expect("deep");
    std::fs::write(snap_root.join("root-stray.bin"), "x").expect("stray");
    std::fs::write(deep_dir.join("leaf.bin"), "y").expect("leaf");
    #[cfg(unix)]
    {
        let victim = base.path().join("victim.txt");
        std::fs::write(&victim, "keep").expect("victim");
        let batch_sym = snap_root.join("b-sym");
        std::fs::create_dir_all(&batch_sym).expect("b-sym");
        std::os::unix::fs::symlink(&victim, batch_sym.join("link")).expect("sym");
        cleanup_owner_upload_snapshots_in(&snap_root);
        assert!(!snap_root.join("root-stray.bin").exists());
        assert!(!deep_dir.join("leaf.bin").exists());
        assert!(victim.exists(), "不得跟随软链删除目标文件");
        assert!(batch_sym.join("link").symlink_metadata().is_ok());
    }
    #[cfg(not(unix))]
    {
        cleanup_owner_upload_snapshots_in(&snap_root);
        assert!(!snap_root.exists());
    }

    // 3) Windows 父目录段检测不得把 ".." / ".. " / "..:ads" 误判为普通段。
    assert!(has_parent_dir_segment_for_platform(
        Path::new("a/.. /b"),
        true
    ));
    assert!(has_parent_dir_segment_for_platform(
        Path::new("a/..:ads/b"),
        true
    ));
    assert!(has_parent_dir_segment_for_platform(
        Path::new("a/.. :$DATA/b"),
        true
    ));
    assert!(has_parent_dir_segment_for_platform(
        Path::new("a/.../b"),
        true
    ));
    assert!(has_parent_dir_segment_for_platform(
        Path::new("a/.. ./b"),
        true
    ));
    assert!(has_parent_dir_segment_for_platform(
        Path::new("a/. /b"),
        true
    ));
    assert!(!has_parent_dir_segment_for_platform(
        Path::new("a/.. /b"),
        false
    ));
}

#[test]
fn download_blocks_canonical_upload_snapshots_and_remove_subdir_distinguishes_not_found() {
    let base = TestDir::new("wu-r8");
    let data = base.path().join("data");
    let out_a = owner_download_subdir(&data, "sess-a").expect("out_a");

    // 1) 模拟 Windows 8.3 短名（raw 非 .upload-snapshots，但规范化首段命中 .upload-snapshots）必须拒绝。
    assert!(
        check_download_rel_segs_allowed(
            &[OsString::from("UPLOAD~1")],
            &[OsString::from(UPLOAD_SNAPSHOTS_DIR)]
        )
        .is_err()
    );
    assert!(
        check_download_rel_segs_allowed(
            &[OsString::from("sub")],
            &[OsString::from(".UPLOAD-SNAPSHOTS")]
        )
        .is_err()
    );
    #[cfg(unix)]
    {
        let snap_dir = out_a.join(UPLOAD_SNAPSHOTS_DIR);
        std::fs::create_dir_all(&snap_dir).expect("snap_dir");
        let alias = out_a.join("UPLOAD~1");
        std::os::unix::fs::symlink(&snap_dir, &alias).expect("alias");
        let err = resolve_owner_download_path(&data, "sess-a", &alias.to_string_lossy())
            .expect_err("规范化指向 .upload-snapshots 必须拒绝");
        assert!(
            err.contains(".upload-snapshots"),
            "错误应命中快照禁写: {err}"
        );
    }

    // 2) remove_verified_snapshot_subdir 仅在 NotFound 时返回 true，其余元数据错误返回 false。
    let missing = base.path().join("does-not-exist");
    assert!(snapshot::remove_verified_snapshot_subdir_for_test(&missing));
    let plain_file = base.path().join("plain.bin");
    std::fs::write(&plain_file, "x").expect("write");
    assert!(!snapshot::remove_verified_snapshot_subdir_for_test(
        &plain_file
    ));
    let too_long = base.path().join("x".repeat(1024));
    assert!(!snapshot::remove_verified_snapshot_subdir_for_test(
        &too_long
    ));
}

#[test]
fn windows_ads_blocked_and_posix_double_slash_allowed() {
    // 1) Windows ADS 冒号流语法仅允许盘符后的首冒号。
    assert!(has_windows_ads_colon_for_platform(
        r"C:\data\browser-output\abc\UPLOAD~1:x",
        true
    ));
    assert!(has_windows_ads_colon_for_platform(
        r"\\?\C:\data\browser-output\abc\sub:stream",
        true
    ));
    assert!(!has_windows_ads_colon_for_platform(
        r"C:\data\browser-output\abc\sub",
        true
    ));
    assert!(!has_windows_ads_colon_for_platform("/tmp/a:b", false));
    assert_eq!(
        strip_win_seg_ads_and_trailing(std::ffi::OsStr::new("UPLOAD~1:x"), true),
        OsString::from("UPLOAD~1")
    );
    assert_eq!(
        strip_win_seg_ads_and_trailing(std::ffi::OsStr::new("sub . "), true),
        OsString::from("sub")
    );

    // 2) resolve_owner_download_path 对含双斜杠的合法子目录正常放行。
    let base = TestDir::new("wu-r9");
    let data = base.path().join("data");
    let out_a = owner_download_subdir(&data, "sess-a").expect("out_a");
    let doubled = format!("{}//sub", out_a.to_string_lossy());
    if cfg!(unix) {
        assert!(resolve_owner_download_path(&data, "sess-a", &doubled).is_ok());
    }
}
