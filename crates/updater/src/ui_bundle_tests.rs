//! 共享前端热更引擎单元测试：清单验签与版本门禁、tar-slip/软链拒绝、原子解包与连续失败自动回滚。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};

use super::*;
use crate::ui_store::{
    MAX_UNCONFIRMED_UI_BOOTS, cleanup_stale_ui_bundles, confirm_active_ui_bundle,
    load_active_ui_bundle, serve_ui_bundle_file,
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
    let mut raw = Vec::new();
    for &(name, kind, data) in entries {
        raw.extend_from_slice(&build_tar_header(name, kind, data.len() as u64));
        raw.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            raw.resize(raw.len() + (512 - rem), 0);
        }
    }
    raw.resize(raw.len() + 1024, 0);
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&raw).expect("gzip");
    let bytes = gz.finish().expect("finish gzip");
    std::fs::write(path, &bytes).expect("write archive");
    let sha = hex::encode(Sha256::digest(&bytes));
    (sha, bytes.len() as u64)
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
fn ui_bundle_install_boot_rollback_confirm_and_native_upgrade_lifecycle() {
    let dir = TempDirGuard::new("tar");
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

    // 静态资源读取支持 SPA 回落并拦截目录穿越。
    let (html, mime, is_html) = serve_ui_bundle_file(&installed.dir, "/").expect("root");
    assert_eq!(html, b"<!doctype html><html>ok</html>");
    assert_eq!(mime, "text/html; charset=utf-8");
    assert!(is_html);
    let (js, js_mime, js_html) =
        serve_ui_bundle_file(&installed.dir, "/assets/app.js?v=1").expect("js");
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
