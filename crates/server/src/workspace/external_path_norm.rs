//! 跨平台路径归一化、Windows 前缀剥离、APFS/Win Unicode 折叠与 `O_NOFOLLOW | O_NONBLOCK` 安全打开标记。

use std::fs::OpenOptions;
use std::path::{Component, Path, PathBuf};

/// 在 Unix 上为 `OpenOptions` 同时附加 `O_NOFOLLOW | O_NONBLOCK`，阻断软链跟随与 FIFO TOCTOU 永久阻塞。
pub(in crate::workspace) fn apply_no_follow_nonblock(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        let flags: i32 = 0x0100 | 0x0004;
        #[cfg(all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x"
            )
        ))]
        let flags: i32 = 0o400_000 | 0o4_000;
        #[cfg(all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64"
            )
        ))]
        let flags: i32 = 0o100_000 | 0o4_000;
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly",
            all(
                any(target_os = "linux", target_os = "android"),
                any(
                    target_arch = "x86",
                    target_arch = "x86_64",
                    target_arch = "riscv32",
                    target_arch = "riscv64",
                    target_arch = "loongarch64",
                    target_arch = "s390x",
                    target_arch = "arm",
                    target_arch = "aarch64",
                    target_arch = "powerpc",
                    target_arch = "powerpc64"
                )
            )
        )))]
        let flags: i32 = 0;
        if flags != 0 {
            options.custom_flags(flags);
        }
    }
    #[cfg(not(unix))]
    let _ = options;
}

/// 剥离 Windows 扩展长度前缀与 Win32 设备前缀（大小写不敏感匹配 `UNC\`/`UNC/`），保留原始分隔符。
/// 覆盖 `\\?\`、`//?/`、`\\.\`、`//./` 及对应 `UNC` 变体。
pub fn strip_verbatim_prefix(raw: &str) -> String {
    let bytes = raw.as_bytes();
    if bytes.len() >= 4
        && (raw.starts_with(r"\\?\")
            || raw.starts_with("//?/")
            || raw.starts_with(r"\\.\")
            || raw.starts_with("//./"))
    {
        let sep = bytes[0];
        let rest = &raw[4..];
        if rest.len() >= 4
            && rest.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
            && matches!(rest.as_bytes()[3], b'\\' | b'/')
        {
            let tail = &rest[4..];
            return if sep == b'/' {
                format!("//{tail}")
            } else {
                format!(r"\\{tail}")
            };
        }
        return rest.to_owned();
    }
    raw.to_owned()
}

/// 判断请求路径是否为宿主机绝对路径（含 Windows `\\?\`/`\\.\` 前缀、盘符相对路径 `C:foo`）或 `~/` 主目录路径。
pub fn is_absolute_path_str(s: &str) -> bool {
    if s.starts_with('/') || s.starts_with('\\') || s.starts_with("~/") || s.starts_with("~\\") {
        return true;
    }
    let clean = strip_verbatim_prefix(s);
    let bytes = clean.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// 将宿主机路径统一转换为 `/` 分隔并剥离 Windows 扩展长度/设备前缀。
pub fn normalize_display_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    strip_verbatim_prefix(&raw)
}

/// 词法归一化路径：剥离扩展长度/设备前缀并折叠 `.`、多余分隔符与 `..`（绝不触碰文件系统）；
/// Windows 模式下额外保留盘符前缀（如 `C:secrets\hub.key` 不误当 ADS 截断）并剥离盘符后的 NTFS ADS 与尾随 `.` / 空格。
pub(in crate::workspace) fn lexical_normalize_for_policy(
    path: &Path,
    strip_win_trailing: bool,
) -> PathBuf {
    let stripped = strip_verbatim_prefix(&path.to_string_lossy());
    let source = if strip_win_trailing {
        stripped.replace('\\', "/")
    } else {
        stripped
    };
    let mut out = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    let pop_parent = |out: &mut PathBuf, normal_depth: &mut usize, has_root: bool| {
        if *normal_depth > 0 {
            out.pop();
            *normal_depth -= 1;
        } else if !has_root {
            out.push("..");
        }
    };
    for comp in Path::new(&source).components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                has_root = true;
                out.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => pop_parent(&mut out, &mut normal_depth, has_root),
            Component::Normal(seg) => {
                if strip_win_trailing && let Some(s) = seg.to_str() {
                    let is_drive_prefix = out.as_os_str().is_empty()
                        && s.len() >= 2
                        && s.as_bytes()[0].is_ascii_alphabetic()
                        && s.as_bytes()[1] == b':';
                    if is_drive_prefix {
                        let drive = &s[..2];
                        let rest = &s[2..];
                        out.push(drive);
                        normal_depth += 1;
                        if !rest.is_empty() {
                            let base = rest.split(':').next().unwrap_or(rest);
                            let no_space = base.trim_end_matches(' ');
                            if no_space == ".." {
                                pop_parent(&mut out, &mut normal_depth, has_root);
                            } else if no_space != "." {
                                let trimmed = no_space.trim_end_matches(['.', ' ']);
                                if !trimmed.is_empty() {
                                    out.push(trimmed);
                                    normal_depth += 1;
                                }
                            }
                        }
                        continue;
                    }
                    let base = s.split(':').next().unwrap_or(s);
                    let no_space = base.trim_end_matches(' ');
                    if no_space == "." {
                        continue;
                    }
                    if no_space == ".." {
                        pop_parent(&mut out, &mut normal_depth, has_root);
                        continue;
                    }
                    let trimmed = no_space.trim_end_matches(['.', ' ']);
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                        normal_depth += 1;
                        continue;
                    }
                }
                out.push(seg);
                normal_depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Latin-1 Supplement 常见预组合字母到 NFD `(基字母, 组合附加符)` 的映射表（用于 macOS APFS 路径归一化比对）。
fn decompose_latin_char(ch: char) -> Option<(char, char)> {
    match ch {
        '\u{00C0}' => Some(('A', '\u{0300}')),
        '\u{00C1}' => Some(('A', '\u{0301}')),
        '\u{00C2}' => Some(('A', '\u{0302}')),
        '\u{00C3}' => Some(('A', '\u{0303}')),
        '\u{00C4}' => Some(('A', '\u{0308}')),
        '\u{00C5}' => Some(('A', '\u{030A}')),
        '\u{00C7}' => Some(('C', '\u{0327}')),
        '\u{00C8}' => Some(('E', '\u{0300}')),
        '\u{00C9}' => Some(('E', '\u{0301}')),
        '\u{00CA}' => Some(('E', '\u{0302}')),
        '\u{00CB}' => Some(('E', '\u{0308}')),
        '\u{00CC}' => Some(('I', '\u{0300}')),
        '\u{00CD}' => Some(('I', '\u{0301}')),
        '\u{00CE}' => Some(('I', '\u{0302}')),
        '\u{00CF}' => Some(('I', '\u{0308}')),
        '\u{00D1}' => Some(('N', '\u{0303}')),
        '\u{00D2}' => Some(('O', '\u{0300}')),
        '\u{00D3}' => Some(('O', '\u{0301}')),
        '\u{00D4}' => Some(('O', '\u{0302}')),
        '\u{00D5}' => Some(('O', '\u{0303}')),
        '\u{00D6}' => Some(('O', '\u{0308}')),
        '\u{00D9}' => Some(('U', '\u{0300}')),
        '\u{00DA}' => Some(('U', '\u{0301}')),
        '\u{00DB}' => Some(('U', '\u{0302}')),
        '\u{00DC}' => Some(('U', '\u{0308}')),
        '\u{00DD}' => Some(('Y', '\u{0301}')),
        '\u{00E0}' => Some(('a', '\u{0300}')),
        '\u{00E1}' => Some(('a', '\u{0301}')),
        '\u{00E2}' => Some(('a', '\u{0302}')),
        '\u{00E3}' => Some(('a', '\u{0303}')),
        '\u{00E4}' => Some(('a', '\u{0308}')),
        '\u{00E5}' => Some(('a', '\u{030A}')),
        '\u{00E7}' => Some(('c', '\u{0327}')),
        '\u{00E8}' => Some(('e', '\u{0300}')),
        '\u{00E9}' => Some(('e', '\u{0301}')),
        '\u{00EA}' => Some(('e', '\u{0302}')),
        '\u{00EB}' => Some(('e', '\u{0308}')),
        '\u{00EC}' => Some(('i', '\u{0300}')),
        '\u{00ED}' => Some(('i', '\u{0301}')),
        '\u{00EE}' => Some(('i', '\u{0302}')),
        '\u{00EF}' => Some(('i', '\u{0308}')),
        '\u{00F1}' => Some(('n', '\u{0303}')),
        '\u{00F2}' => Some(('o', '\u{0300}')),
        '\u{00F3}' => Some(('o', '\u{0301}')),
        '\u{00F4}' => Some(('o', '\u{0302}')),
        '\u{00F5}' => Some(('o', '\u{0303}')),
        '\u{00F6}' => Some(('o', '\u{0308}')),
        '\u{00F9}' => Some(('u', '\u{0300}')),
        '\u{00FA}' => Some(('u', '\u{0301}')),
        '\u{00FB}' => Some(('u', '\u{0302}')),
        '\u{00FC}' => Some(('u', '\u{0308}')),
        '\u{00FD}' => Some(('y', '\u{0301}')),
        '\u{00FF}' => Some(('y', '\u{0308}')),
        _ => None,
    }
}

/// 路径大小写折叠与轻量 NFD 归一化（覆盖非 ASCII 大小写如 `CAFÉ` 及 NFC/NFD 等价如 `café` vs `cafe\u{0301}`）。
pub(in crate::workspace) fn fold_path_case_and_nfd(input: &str) -> String {
    if input.is_ascii() {
        return input.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(input.len() + 4);
    for ch in input.chars() {
        if let Some((base, comb)) = decompose_latin_char(ch) {
            for lc in base.to_lowercase() {
                out.push(lc);
            }
            out.push(comb);
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

pub(in crate::workspace) fn path_starts_with_mode(
    path: &Path,
    prefix: &Path,
    case_and_nfd_insensitive: bool,
) -> bool {
    let p = normalize_display_path(path);
    let pre = normalize_display_path(prefix);
    let pre = pre.trim_end_matches('/');
    if case_and_nfd_insensitive {
        let pl = fold_path_case_and_nfd(&p);
        let prel = fold_path_case_and_nfd(pre);
        pl == prel || pl.starts_with(&format!("{prel}/"))
    } else {
        p == pre || p.starts_with(&format!("{pre}/"))
    }
}

/// 跨大小写/NFD 不敏感文件系统（macOS/Windows）安全的路径前缀判断。
pub(in crate::workspace) fn path_starts_with_safe(path: &Path, prefix: &Path) -> bool {
    path_starts_with_mode(
        path,
        prefix,
        cfg!(any(target_os = "macos", target_os = "windows")),
    )
}
