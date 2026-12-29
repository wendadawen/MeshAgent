//! macOS `.app` 更新归档预扫（防路径穿越、硬链、外逃软链与特殊设备文件）及包体 `Info.plist` / `codesign` 核验。

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;
const MAX_SYMLINK_HOPS: usize = 16;

/// 在调用 `tar -xzf` 解压前预扫归档清单，拦截绝对路径、`..`、硬链、特殊设备与外逃软链。
pub(super) fn prescan_tar_archive(archive_path: &Path) -> Result<(), String> {
    let output = std::process::Command::new("/usr/bin/tar")
        .args(["-tvzf"])
        .arg(archive_path)
        .output()
        .map_err(|err| format!("预扫更新包清单失败: {err}"))?;
    if !output.status.success() {
        return Err(format!("预扫更新包清单失败（退出码: {}）", output.status));
    }
    let listing = String::from_utf8(output.stdout)
        .map_err(|_| "更新包清单包含非 UTF-8 路径，已拒绝解压".to_owned())?;
    validate_tar_listing(&listing)
}

fn fold_path_key(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_string_lossy().to_ascii_lowercase()),
            Component::CurDir => Some(".".to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn fold_stack_key(stack: &[OsString]) -> String {
    stack
        .iter()
        .map(|seg| seg.to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

pub(super) fn validate_tar_listing(listing: &str) -> Result<(), String> {
    let mut entry_count = 0usize;
    let mut seen_entries: HashSet<String> = HashSet::new();
    let mut all_paths: Vec<PathBuf> = Vec::new();
    let mut symlink_keys: HashSet<String> = HashSet::new();
    let mut symlinks: HashMap<String, (PathBuf, PathBuf)> = HashMap::new();

    for raw_line in listing.lines() {
        let line = raw_line.trim_end();
        if line.is_empty() {
            continue;
        }
        entry_count += 1;
        let (kind, rest) = parse_tar_tv_line(line)?;
        match kind {
            '-' | 'd' => {
                let clean = validate_relative_tar_path(rest)?;
                let key = fold_path_key(&clean);
                if !seen_entries.insert(key) {
                    return Err("更新包包含重复或大小写冲突的路径条目，已拒绝解压".into());
                }
                all_paths.push(clean);
            }
            'l' => {
                let Some((raw_path, raw_target)) = rest.split_once(" -> ") else {
                    return Err("更新包软链条目格式异常，已拒绝解压".into());
                };
                if raw_target.contains(" -> ") {
                    return Err("更新包软链条目包含多重分隔符（ -> ），已拒绝解压".into());
                }
                let clean = validate_relative_tar_path(raw_path)?;
                let key = fold_path_key(&clean);
                if !seen_entries.insert(key.clone()) {
                    return Err("更新包包含重复或大小写冲突的路径条目，已拒绝解压".into());
                }
                validate_symlink_syntax(raw_target)?;
                symlink_keys.insert(key.clone());
                all_paths.push(clean.clone());
                symlinks.insert(key, (clean, PathBuf::from(raw_target)));
            }
            'h' => return Err("更新包包含硬链接条目，已拒绝解压".into()),
            _ => {
                return Err(format!(
                    "更新包包含不受支持的文件类型（{kind}），已拒绝解压"
                ));
            }
        }
    }
    if entry_count == 0 {
        return Err("更新包内容为空，已拒绝解压".into());
    }
    // 第二遍全量复查：防止逆序条目穿透软链目录写入，并按大小写折叠键展开全部链式软链。
    for path in &all_paths {
        ensure_no_symlink_parent(path, &symlink_keys)?;
    }
    for (entry_path, target) in symlinks.values() {
        validate_symlink_stays_inside_bundle(entry_path, target, &symlinks)?;
    }
    Ok(())
}

/// 兼容 macOS bsdtar 与 GNU tar 的 `tar -tvzf` 输出格式，返回 `(文件类型, 路径与目标段)`。
fn parse_tar_tv_line(line: &str) -> Result<(char, &str), String> {
    let first_ws = line
        .find(char::is_whitespace)
        .ok_or_else(|| "更新包清单行格式异常".to_owned())?;
    let mode = &line[..first_ws];
    let Some(kind) = mode.chars().next() else {
        return Err("更新包清单缺少权限字段".into());
    };
    if mode.len() < 10 {
        return Err("更新包清单权限字段不完整".into());
    }
    let mut cursor = first_ws;
    let mut token_idx = 0usize;
    while cursor < line.len() {
        let trimmed_offset = line[cursor..].len() - line[cursor..].trim_start().len();
        cursor += trimmed_offset;
        if cursor >= line.len() {
            break;
        }
        let end = line[cursor..]
            .find(char::is_whitespace)
            .map_or(line.len(), |off| cursor + off);
        let tok = &line[cursor..end];
        cursor = end;
        token_idx += 1;
        // GNU tar: `perm owner/group size YYYY-MM-DD HH:MM path`（跳过 mode 后第 4 个字段为 HH:MM）。
        if token_idx == 4 && tok.contains(':') && tok.len() == 5 {
            let path = line[cursor..].trim_start();
            return (!path.is_empty())
                .then_some((kind, path))
                .ok_or_else(|| "更新包清单缺少文件路径".to_owned());
        }
        // bsdtar: `perm nlink uid gid size Mon DD HH:MM|YYYY path`（跳过 mode 后第 7 个字段为时间或年份）。
        if token_idx == 7 {
            let path = line[cursor..].trim_start();
            return (!path.is_empty())
                .then_some((kind, path))
                .ok_or_else(|| "更新包清单缺少文件路径".to_owned());
        }
    }
    Err("更新包清单行无法定位文件路径".into())
}

fn validate_relative_tar_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty()
        || !raw.is_ascii()
        || raw.starts_with('/')
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err("更新包包含绝对路径、非 ASCII 或非法字符，已拒绝解压".into());
    }
    let stripped = raw.strip_prefix("./").unwrap_or(raw);
    let mut out = PathBuf::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("更新包包含路径穿越（..）或绝对路径，已拒绝解压".into());
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Ok(PathBuf::from("."));
    }
    Ok(out)
}

fn ensure_no_symlink_parent(path: &Path, symlink_keys: &HashSet<String>) -> Result<(), String> {
    let mut prefix = PathBuf::new();
    let comps: Vec<_> = path.components().collect();
    if comps.len() <= 1 {
        return Ok(());
    }
    for comp in &comps[..comps.len() - 1] {
        prefix.push(comp);
        if symlink_keys.contains(&fold_path_key(&prefix)) {
            return Err("更新包条目试图穿透软链目录写入，已拒绝解压".into());
        }
    }
    Ok(())
}

fn validate_symlink_syntax(target: &str) -> Result<(), String> {
    if target.is_empty()
        || !target.is_ascii()
        || target.starts_with('/')
        || target.contains('\\')
        || target.chars().any(char::is_control)
    {
        return Err("更新包包含绝对、非 ASCII 或非法软链目标，已拒绝解压".into());
    }
    Ok(())
}

fn validate_symlink_stays_inside_bundle(
    entry_path: &Path,
    target: &Path,
    symlinks: &HashMap<String, (PathBuf, PathBuf)>,
) -> Result<(), String> {
    let mut stack: Vec<OsString> = entry_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();
    if stack.pop().is_none() {
        return Err("更新包软链条目缺少父路径".into());
    }
    // 软链链式解析必须始终停留在顶层应用包目录（深度 >= 1）之内，禁止外逃或成环。
    let min_depth = usize::from(!stack.is_empty());
    let mut pending: VecDeque<Component<'_>> = target.components().collect();
    let mut hops = 0usize;
    while let Some(comp) = pending.pop_front() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                stack.push(seg.to_os_string());
                let cur_key = fold_stack_key(&stack);
                if let Some((_, next_target)) = symlinks.get(&cur_key) {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return Err("更新包软链嵌套过深或存在循环，已拒绝解压".into());
                    }
                    stack.pop();
                    let next_comps: Vec<Component<'_>> = next_target.components().collect();
                    for next_comp in next_comps.into_iter().rev() {
                        pending.push_front(next_comp);
                    }
                }
            }
            Component::ParentDir => {
                if stack.len() <= min_depth {
                    return Err("更新包包含外逃应用包目录的软链，已拒绝解压".into());
                }
                stack.pop();
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("更新包包含绝对软链目标，已拒绝解压".into());
            }
        }
    }
    Ok(())
}

/// 核验解压后 `.app/Contents/Info.plist` 的 `CFBundleShortVersionString` 与清单版本严格一致。
pub(super) fn verify_bundle_short_version(
    app_dir: &Path,
    expected_version: &str,
) -> Result<(), String> {
    let contents_dir = app_dir.join("Contents");
    let plist_path = contents_dir.join("Info.plist");
    for dir in [app_dir, contents_dir.as_path()] {
        let meta = std::fs::symlink_metadata(dir)
            .map_err(|err| format!("读取更新包目录元数据失败: {err}"))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("更新包目录结构异常（拒绝软链或非目录）".into());
        }
    }
    let plist_meta = std::fs::symlink_metadata(&plist_path)
        .map_err(|err| format!("更新包缺少 Info.plist: {err}"))?;
    if plist_meta.file_type().is_symlink() || !plist_meta.file_type().is_file() {
        return Err("更新包 Info.plist 不是普通文件".into());
    }
    if plist_meta.len() > MAX_INFO_PLIST_BYTES {
        return Err("更新包 Info.plist 超出安全大小上限".into());
    }
    let actual = read_bundle_short_version(&plist_path)?;
    let expected = expected_version.trim();
    let expected_norm = expected
        .strip_prefix('v')
        .or_else(|| expected.strip_prefix('V'))
        .unwrap_or(expected);
    if actual.trim() != expected_norm {
        return Err(format!(
            "更新包 Info.plist 版本（{}）与签名清单版本（{}）不一致，已拒绝安装",
            actual.trim(),
            expected_norm
        ));
    }
    Ok(())
}

/// 在替换并删除旧包前核验新版 `.app` 的 macOS 代码签名完整性。
#[cfg(target_os = "macos")]
pub(super) fn verify_macos_codesign(app_dir: &Path) -> Result<(), String> {
    let output = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app_dir)
        .output()
        .map_err(|err| format!("执行新版应用签名校验失败: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("新版应用 codesign 校验失败（退出码: {}）", output.status)
        } else {
            format!("新版应用 codesign 校验失败: {detail}")
        });
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(super) fn verify_macos_codesign(_app_dir: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn read_bundle_short_version(plist_path: &Path) -> Result<String, String> {
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(plist_path)
        .output()
        .map_err(|err| format!("解析更新包 Info.plist 失败: {err}"))?;
    if !output.status.success() {
        return Err("更新包 Info.plist 缺少有效的 CFBundleShortVersionString".into());
    }
    String::from_utf8(output.stdout)
        .map_err(|_| "更新包 Info.plist 版本号不是有效 UTF-8".to_owned())
}

#[cfg(not(target_os = "macos"))]
fn read_bundle_short_version(plist_path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(plist_path)
        .map_err(|err| format!("读取更新包 Info.plist 失败: {err}"))?;
    extract_xml_plist_string(&text, "CFBundleShortVersionString")
        .ok_or_else(|| "更新包 Info.plist 缺少有效的 CFBundleShortVersionString".into())
}

#[cfg(any(not(target_os = "macos"), test))]
pub(super) fn extract_xml_plist_string(xml: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let start = xml.find(&needle)? + needle.len();
    let rest = xml[start..].trim_start();
    let after_open = rest.strip_prefix("<string>")?;
    let end = after_open.find("</string>")?;
    Some(after_open[..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::validate_tar_listing;

    #[test]
    fn rejects_duplicate_apfs_case_collision_and_reverse_symlink_parent() {
        // 合法 Electron 框架链式软链零误杀。
        let ok = "\
drwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/
drwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/Contents/Frameworks/Electron Framework.framework/Versions/A/
lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/Contents/Frameworks/Electron Framework.framework/Versions/Current -> A
lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/Contents/Frameworks/Electron Framework.framework/Resources -> Versions/Current/Resources";
        assert!(validate_tar_listing(ok).is_ok());

        for bad in [
            // 1. 重复路径覆盖跳过逃逸软链校验。
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/bad -> ../../etc/passwd\nlrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/bad -> Contents",
            // 2. 大小写冲突重名条目（APFS）。
            "-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/Contents/File\n-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/contents/file",
            // 3. APFS 大小写不敏感链式软链逃逸（单独 x/a/b -> ../.. 合法，经 B/.. 展开后外逃）。
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/x/a/b -> ../..\nlrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/x/a/esc -> B/..",
            // 4. 逆序条目穿透软链目录写入。
            "-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/sub/evil\nlrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/sub -> Contents",
            // 5. 大小写差异穿透软链目录写入。
            "-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/SUB/evil\nlrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/sub -> Contents",
            // 6. APFS NFC/NFD 归一化碰撞（café vs cafe + U+0301）。
            "-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/Contents/caf\u{00e9}\n-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/Contents/cafe\u{0301}",
            // 7. Unicode 全量大小写折叠绕过（ß vs ss、ς vs σ）及非 ASCII 软链目标。
            "-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/Contents/stra\u{00df}e\n-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/Contents/strasse",
            "-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/Contents/\u{03c2}\n-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/Contents/\u{03c3}",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/Contents/link -> caf\u{00e9}",
        ] {
            assert!(
                validate_tar_listing(bad).is_err(),
                "必须拦截预扫绕过向量: {bad}"
            );
        }
    }
}
