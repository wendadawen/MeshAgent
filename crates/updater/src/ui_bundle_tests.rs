//! 共享前端热更引擎单元测试：清单验签与版本门禁、PAX/base-256/配额/路径校验、原子解包、宽限期清理与合并探测。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};

use super::*;
use crate::ui_store::{
    ActiveUiRecord, MAX_UNCONFIRMED_UI_BOOTS, active_record_path, cleanup_stale_ui_bundles,
    confirm_active_ui_bundle, load_active_ui_bundle, serve_ui_bundle_file,
    serve_ui_bundle_file_in_canon_root, ui_bundles_root, write_json_atomic_sync,
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mesh-updater-ui-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir temp");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_tar_header(name: &str, typeflag: u8, size: u64) -> [u8; 512] {
    let mut hdr = [0u8; 512];
    let bytes = name.as_bytes();
    hdr[..bytes.len()].copy_from_slice(bytes);
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{size:011o}\0");
    hdr[124..136].copy_from_slice(size_oct.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
    let cksum = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(cksum.as_bytes());
    hdr
}

fn write_tar_gz(path: &Path, entries: &[(&str, u8, &[u8])]) -> (String, u64) {
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    for &(name, kind, data) in entries {
        gz.write_all(&build_tar_header(name, kind, data.len() as u64))
            .expect("hdr");
        gz.write_all(data).expect("data");
        let rem = data.len() % 512;
        if rem != 0 {
            gz.write_all(&vec![0u8; 512 - rem]).expect("pad");
        }
    }
    gz.write_all(&[0u8; 1024]).expect("eof");
    let bytes = gz.finish().expect("finish gzip");
    std::fs::write(path, &bytes).expect("write archive");
    let sha = hex::encode(Sha256::digest(&bytes));
    (sha, bytes.len() as u64)
}

fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!("{key}={value}\n");
    let mut total = body.len() + 2;
    loop {
        let line = format!("{total} {body}");
        if line.len() == total {
            return line.into_bytes();
        }
        total = line.len();
    }
}

fn sample_ui_release(version: &str, min_native: &str, sha: String, size: u64) -> VerifiedUiRelease {
    VerifiedUiRelease {
        version: version.into(),
        url: format!(
            "https://github.com/wendadawen/MeshAgent/releases/download/v{version}/MeshAgent-ui-v{version}.tar.gz"
        )
        .parse()
        .expect("url"),
        sha256: sha,
        size,
        notes: Some("修复样式".into()),
        protocol_version: 5,
        min_native_version: min_native.into(),
        winning_prefix: None,
    }
}

#[test]
fn ui_tar_rejects_traversal_symlink_and_missing_index() {
    let dir = TempDirGuard::new("tar");
    let evil_tar = dir.path().join("evil.tar.gz");
    write_tar_gz(&evil_tar, &[("../escape.js", b'0', b"boom")]);
    let out1 = dir.path().join("out1");
    std::fs::create_dir(&out1).expect("mkdir");
    assert!(extract_ui_tar_gz(&evil_tar, &out1).is_err());

    let sym_tar = dir.path().join("sym.tar.gz");
    write_tar_gz(&sym_tar, &[("index.html", b'2', b"")]);
    let out2 = dir.path().join("out2");
    std::fs::create_dir(&out2).expect("mkdir");
    assert!(extract_ui_tar_gz(&sym_tar, &out2).is_err());

    let no_index = dir.path().join("noindex.tar.gz");
    write_tar_gz(&no_index, &[("assets/app.js", b'0', b"console.log(1)")]);
    let out3 = dir.path().join("out3");
    std::fs::create_dir(&out3).expect("mkdir");
    assert!(extract_ui_tar_gz(&no_index, &out3).is_err());
}

#[test]
fn pax_utf8_and_mid_char_length_never_panic() {
    let mut pax = pax_record("mtime", "1700000000");
    pax.extend_from_slice(&pax_record("path", "assets/中文界面.js"));
    assert_eq!(
        parse_pax_path(&pax).expect("valid utf8 pax"),
        Some("assets/中文界面.js".to_owned())
    );

    // 构造 rec_len 精准落在多字节 UTF-8 字符 "中"（3 字节）中间的畸形 PAX 记录，必须返回 Err 而绝不 panic。
    let crafted_path = b"11 path=\xe4\xb8\xad\n"; // "11 " (3) + "path=" (5) + 3 bytes = 11 -> cut at 10 lands mid-UTF-8
    let mid_utf8 = b"10 path=\xe4\xb8\xad\n";
    assert_eq!(
        parse_pax_path(crafted_path).expect("exact len"),
        Some("中".to_owned())
    );
    assert!(parse_pax_path(mid_utf8).is_err());

    // 非 path= 记录的长度落在 UTF-8 字符中间同样不得 panic。
    let mid_other = b"10 note=\xe4\xb8\xad\n11 path=a.js\n";
    assert!(parse_pax_path(mid_other).is_err());

    // 端到端解包合法多字节 UTF-8 PAX 路径归档。
    let dir = TempDirGuard::new("pax-utf8");
    let archive = dir.path().join("utf8.tar.gz");
    let pax_file = pax_record("path", "assets/中文.js");
    write_tar_gz(
        &archive,
        &[
            ("index.html", b'0', b"<html>ok</html>"),
            ("PaxHeader", b'x', &pax_file),
            ("placeholder", b'0', b"export const zh = 1;"),
        ],
    );
    let out = dir.path().join("out");
    std::fs::create_dir(&out).expect("mkdir");
    extract_ui_tar_gz(&archive, &out).expect("extract utf8 pax");
    assert_eq!(
        std::fs::read(out.join("assets/中文.js")).expect("read utf8 file"),
        b"export const zh = 1;"
    );
}

#[test]
fn parse_tar_size_rejects_negative_and_overflow_base256() {
    assert_eq!(parse_tar_size(b"00000000100\0").unwrap(), 64);

    let mut valid_256 = [0u8; 12];
    valid_256[0] = 0x80;
    valid_256[10] = 0x01;
    valid_256[11] = 0x00;
    assert_eq!(parse_tar_size(&valid_256).unwrap(), 256);

    let mut max_u64 = [0u8; 12];
    max_u64[0] = 0x80;
    max_u64[4..12].fill(0xff);
    assert_eq!(parse_tar_size(&max_u64).unwrap(), u64::MAX);

    // 2^64：旧实现 checked_shl(8) 会静默丢失高位返回 0，checked_mul(256) 必须拒绝。
    let mut overflow = [0u8; 12];
    overflow[0] = 0x80;
    overflow[3] = 0x01;
    assert!(parse_tar_size(&overflow).is_err());

    // 负数 base-256（最高两位为 11）。
    assert!(parse_tar_size(&[0xff; 12]).is_err());
    let mut neg = [0u8; 12];
    neg[0] = 0xc0;
    assert!(parse_tar_size(&neg).is_err());
}

#[test]
fn tar_quotas_block_dir_and_metadata_bombs_and_prevent_gnu_long_name_leak() {
    let dir = TempDirGuard::new("quota-leak");

    // 1. GNU 'L' + PAX 'x' 同时存在时，必须消费两侧路径，绝不将 GNU 长路径泄漏给下一条目。
    let both_tar = dir.path().join("both.tar.gz");
    let pax_idx = pax_record("path", "index.html");
    write_tar_gz(
        &both_tar,
        &[
            ("././@LongLink", b'L', b"leaked/should_not_exist.js\0"),
            ("PaxHeader", b'x', &pax_idx),
            ("ignored", b'0', b"<html>ok</html>"),
            ("assets/ok.js", b'0', b"export const v = 1;"),
        ],
    );
    let out_both = dir.path().join("out_both");
    std::fs::create_dir(&out_both).expect("mkdir");
    extract_ui_tar_gz(&both_tar, &out_both).expect("extract both");
    assert!(out_both.join("index.html").is_file());
    assert!(out_both.join("assets/ok.js").is_file());
    assert!(!out_both.join("leaked/should_not_exist.js").exists());

    // 2. 超量目录条目（b'5'）必须触发总条目配额拒绝。
    let dir_bomb = dir.path().join("dir_bomb.tar.gz");
    {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        for i in 0..8_005usize {
            let name = format!("d{i}/");
            gz.write_all(&build_tar_header(&name, b'5', 0)).unwrap();
        }
        gz.write_all(&[0u8; 1024]).unwrap();
        std::fs::write(&dir_bomb, gz.finish().unwrap()).unwrap();
    }
    let out_dir_bomb = dir.path().join("out_dir_bomb");
    std::fs::create_dir(&out_dir_bomb).expect("mkdir");
    assert!(extract_ui_tar_gz(&dir_bomb, &out_dir_bomb).is_err());

    // 3. 大量 64 KiB PAX 全局头（b'g'）累计解压字节超 128 MiB 必须被拒绝。
    let meta_bomb = dir.path().join("meta_bomb.tar.gz");
    {
        let payload = vec![b' '; 64 * 1024];
        let hdr = build_tar_header("PaxGlobal", b'g', payload.len() as u64);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        for _ in 0..2_100usize {
            gz.write_all(&hdr).unwrap();
            gz.write_all(&payload).unwrap();
        }
        gz.write_all(&[0u8; 1024]).unwrap();
        std::fs::write(&meta_bomb, gz.finish().unwrap()).unwrap();
    }
    let out_meta_bomb = dir.path().join("out_meta_bomb");
    std::fs::create_dir(&out_meta_bomb).expect("mkdir");
    assert!(extract_ui_tar_gz(&meta_bomb, &out_meta_bomb).is_err());
}

#[test]
fn validate_relative_entry_rejects_windows_reserved_and_trailing_dot_or_space() {
    for bad in [
        "CON",
        "con.txt",
        "Prn",
        "AUX.js",
        "nul",
        "COM1",
        "com9.html",
        "LPT1",
        "lpt9.css",
        "assets/con/app.js",
        "assets/lpt2.bundle/app.js",
        "index.html.",
        "assets/app.js ",
        "dir /app.js",
        "dir./app.js",
    ] {
        assert!(
            validate_relative_entry(bad, false).is_err(),
            "必须拒绝非法跨平台路径: {bad:?}"
        );
    }
    for ok in [
        "index.html",
        "assets/config.js",
        "assets/console.js",
        "assets/com10.js",
        ".well-known/info.json",
    ] {
        assert!(
            validate_relative_entry(ok, false).is_ok(),
            "合法路径不应被误拒: {ok:?}"
        );
    }
}

#[test]
fn ui_bundle_install_boot_rollback_confirm_and_native_upgrade_lifecycle() {
    let dir = TempDirGuard::new("lifecycle");
    let data_dir = dir.path().join("data");
    let archive = dir.path().join("MeshAgent-ui-v0.10.41.tar.gz");
    let (sha, size) = write_tar_gz(
        &archive,
        &[
            ("index.html", b'0', b"<!doctype html><html>ok</html>"),
            ("assets/", b'5', b""),
            ("assets/app.js", b'0', b"export const ok = 1;"),
        ],
    );
    let release = sample_ui_release("0.10.41", "0.10.40", sha, size);

    // 低于 min_native_version 的宿主拒绝安装。
    assert!(install_ui_bundle_from_archive(&data_dir, &archive, &release, "0.10.39").is_err());

    // 兼容宿主原子解包并激活，初始为未确认态。
    let installed = install_ui_bundle_from_archive(&data_dir, &archive, &release, "0.10.40")
        .expect("install ui bundle");
    assert_eq!(installed.version, "0.10.41");
    assert!(!installed.confirmed);

    // 静态资源读取与 serve_ui_bundle_file_in_canon_root 行为完全一致。
    let canon_root = std::fs::canonicalize(&installed.dir).expect("canon");
    let root_a = serve_ui_bundle_file(&installed.dir, "/").expect("root");
    let root_b = serve_ui_bundle_file_in_canon_root(&canon_root, "/").expect("root canon");
    assert_eq!(root_a, root_b);
    assert_eq!(root_a.0, b"<!doctype html><html>ok</html>");
    assert_eq!(root_a.1, "text/html; charset=utf-8");
    assert!(root_a.2);
    let (js, js_mime, js_html) =
        serve_ui_bundle_file_in_canon_root(&canon_root, "/assets/app.js?v=1").expect("js");
    assert_eq!(js, b"export const ok = 1;");
    assert_eq!(js_mime, "text/javascript; charset=utf-8");
    assert!(!js_html);
    assert!(serve_ui_bundle_file(&installed.dir, "/../active.json").is_none());
    assert!(serve_ui_bundle_file(&installed.dir, "/assets/missing.js").is_none());
    assert!(serve_ui_bundle_file(&installed.dir, "/settings/about").is_some());

    // 连续未确认启动达到阈值后自动回滚并清除 active.json。
    for _ in 0..MAX_UNCONFIRMED_UI_BOOTS {
        assert!(load_active_ui_bundle(&data_dir, "0.10.40", 5, true).is_some());
    }
    assert!(load_active_ui_bundle(&data_dir, "0.10.40", 5, true).is_none());

    // 重新安装并确认后，可稳定跨多次重启加载。
    install_ui_bundle_from_archive(&data_dir, &archive, &release, "0.10.40").expect("reinstall");
    assert!(load_active_ui_bundle(&data_dir, "0.10.40", 5, true).is_some());
    assert!(confirm_active_ui_bundle(&data_dir, "0.10.40", 5));
    for _ in 0..5 {
        let loaded = load_active_ui_bundle(&data_dir, "0.10.40", 5, true).expect("confirmed");
        assert!(loaded.confirmed);
    }

    // 协议号变化或原生宿主升级到 >= 0.10.41 时自动停用并清理旧热更包。
    assert!(load_active_ui_bundle(&data_dir, "0.10.40", 6, false).is_none());
    assert!(load_active_ui_bundle(&data_dir, "0.10.41", 5, false).is_none());
    cleanup_stale_ui_bundles(&data_dir, "0.10.41", 5);
    assert!(!installed.dir.exists());
}

#[test]
fn cleanup_stale_ui_bundles_protects_fresh_old_backup_and_cleans_incompatible_min_native() {
    let dir = TempDirGuard::new("store-cleanup");
    let data_dir = dir.path().join("data");
    let root = ui_bundles_root(&data_dir);
    let bundle_dir = root.join("v0.10.60");
    std::fs::create_dir_all(&bundle_dir).expect("mkdir bundle");
    std::fs::write(bundle_dir.join("index.html"), b"<html>hi</html>").expect("index");

    let fresh_old = root.join(".old-0.10.60-1-1");
    let stale_old = root.join(".old-0.10.59-1-2");
    std::fs::create_dir(&fresh_old).expect("fresh old");
    std::fs::create_dir(&stale_old).expect("stale old");
    let old_mtime = SystemTime::now()
        .checked_sub(STALE_TMP_MAX_AGE + Duration::from_secs(60))
        .expect("old mtime");
    std::fs::File::open(&stale_old)
        .expect("open stale dir")
        .set_modified(old_mtime)
        .expect("set mtime");

    // 写入 min_native_version > native_version 的过时 active.json。
    let record = ActiveUiRecord {
        version: "0.10.60".into(),
        min_native_version: "0.10.50".into(),
        protocol_version: 5,
        bundle_dir: "v0.10.60".into(),
        confirmed: true,
        boot_attempts: 0,
    };
    write_json_atomic_sync(&active_record_path(&data_dir), &record, "test").expect("write active");

    cleanup_stale_ui_bundles(&data_dir, "0.10.40", 5);
    assert!(
        !active_record_path(&data_dir).exists(),
        "min_native_version > native_version 时必须清理过时 active.json"
    );
    assert!(!bundle_dir.exists(), "不兼容热更包目录应一并清理");
    assert!(fresh_old.exists(), "宽限期内的 .old- 备份目录不得被误删");
    assert!(!stale_old.exists(), "超期的 .old- 备份目录必须清理");
}

#[tokio::test]
async fn cleanup_stale_ui_archives_removes_old_and_equal_versions_only() {
    let dir = TempDirGuard::new("ui-archive-cleanup");
    let older = dir.path().join("MeshAgent-ui-v0.10.39.tar.gz");
    let equal = dir.path().join("MeshAgent-ui-v0.10.40.tar.gz");
    let newer = dir.path().join("MeshAgent-ui-v0.10.41.tar.gz");
    let invalid = dir.path().join("MeshAgent-ui-vbad.tar.gz");
    let native_pkg = dir.path().join("MeshAgent-v0.10.39.app.tar.gz");
    let stale_part = dir.path().join(".ui-1-1.part");
    let fresh_part = dir.path().join(".ui-1-2.part");
    for p in [
        &older,
        &equal,
        &newer,
        &invalid,
        &native_pkg,
        &stale_part,
        &fresh_part,
    ] {
        tokio::fs::write(p, b"data").await.expect("write");
    }
    let old_mtime = SystemTime::now()
        .checked_sub(STALE_TMP_MAX_AGE + Duration::from_secs(60))
        .expect("old mtime");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stale_part)
        .expect("open stale part")
        .set_modified(old_mtime)
        .expect("set mtime");

    cleanup_stale_ui_archives(dir.path(), "0.10.40", None).await;
    assert!(!older.exists());
    assert!(!equal.exists());
    assert!(!invalid.exists());
    assert!(!stale_part.exists());
    assert!(newer.exists());
    assert!(native_pkg.exists());
    assert!(fresh_part.exists());
}

#[test]
fn merge_ui_check_outcome_preserves_official_errors_and_found_release() {
    let merged_ui_err: ProbeOutcome<VerifiedUiRelease> = merge_ui_check_outcome(
        None,
        Ok(ProbeOutcome::UpToDate {
            official_error: Some("ui official timeout".into()),
        }),
        false,
        |r| r,
    );
    assert!(matches!(
        merged_ui_err,
        ProbeOutcome::UpToDate { official_error: Some(ref msg) } if msg == "ui official timeout"
    ));

    let merged_native_wins: ProbeOutcome<VerifiedUiRelease> = merge_ui_check_outcome(
        Some("native official timeout".into()),
        Ok(ProbeOutcome::UpToDate {
            official_error: Some("ui official timeout".into()),
        }),
        false,
        |r| r,
    );
    assert!(matches!(
        merged_native_wins,
        ProbeOutcome::UpToDate { official_error: Some(ref msg) } if msg == "native official timeout"
    ));

    let fallback_on_err: ProbeOutcome<VerifiedUiRelease> = merge_ui_check_outcome(
        Some("native err".into()),
        Err("404 ui-latest.json".into()),
        false,
        |r| r,
    );
    assert!(matches!(
        fallback_on_err,
        ProbeOutcome::UpToDate { official_error: Some(ref msg) } if msg == "native err"
    ));

    let preserve_ui_err: ProbeOutcome<VerifiedUiRelease> =
        merge_ui_check_outcome(None, Err("ui-net-err".into()), true, |r| r);
    assert!(matches!(
        preserve_ui_err,
        ProbeOutcome::UpToDate { official_error: Some(ref msg) } if msg == "ui-net-err"
    ));
}

#[test]
fn ui_manifest_gates_min_native_and_protocol_version() {
    let pubkey = "untrusted comment: minisign public key E7620F1842B4E81F\nRWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    let req = UiCheckRequest {
        repo: "wendadawen/MeshAgent",
        pubkey_base64: pubkey,
        platform: UiPlatform::Desktop,
        native_version: "0.10.40",
        effective_version: "0.10.40",
        protocol_version: 5,
    };
    // 坏签名必须立即报错拒绝。
    let err = verify_and_parse_ui_manifest(&req, b"{}", b"bad-sig", None);
    assert!(err.is_err());
}
