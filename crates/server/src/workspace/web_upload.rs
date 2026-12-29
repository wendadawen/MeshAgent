//! 浏览器下载目录收口与受控文件上传快照隔离（严格限定于会话专属 `browser-output/<hash16>/` 与绑定工作区，
//! 经 `O_NOFOLLOW | O_NONBLOCK` + 单硬链校验生成只读快照以消除软链 TOCTOU）。

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::fs_util::{
    apply_no_follow_nonblock, ensure_real_dir, same_file_identity, verify_single_hardlink,
};
use crate::workspace::external_files::{
    PathPolicy, expand_tilde_path, is_absolute_path_str, lexical_normalize, path_starts_with_safe,
    strip_verbatim_prefix,
};
use crate::workspace::traits::WorkspaceError;

#[path = "web_upload_snapshot.rs"]
mod snapshot;
#[cfg(test)]
use snapshot::UPLOAD_SNAPSHOTS_DIR;
use snapshot::{
    MAX_UPLOAD_FILE_BYTES, cleanup_owner_upload_snapshots_in, create_readonly_snapshot_batch,
};

/// 单次文件选择允许回填的最大文件数量。
const MAX_UPLOAD_FILES: usize = 16;

fn has_windows_ads_colon_for_platform(raw: &str, windows: bool) -> bool {
    if !windows {
        return false;
    }
    let clean = strip_verbatim_prefix(raw);
    let b = clean.as_bytes();
    let skip = usize::from(b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') * 2;
    clean[skip..].contains(':')
}

fn strip_win_seg_ads_and_trailing(seg: &std::ffi::OsStr, windows: bool) -> OsString {
    windows
        .then(|| seg.to_str())
        .flatten()
        .map(|s| {
            s.split(':')
                .next()
                .unwrap_or(s)
                .trim_end_matches(['.', ' '])
        })
        .filter(|base| !base.is_empty())
        .map_or_else(|| seg.to_os_string(), OsString::from)
}

/// 逐段解析本地路径：剥离 `\\?\`（Windows 下先剥离 `:stream` 与尾随 `.`/` `），对已存在段调用 `canonicalize` 解开符号链接；
/// 遇到悬空符号链接立即拒绝，未存在尾部交由 `external_files::lexical_normalize` 统一归一化。
fn resolve_path_for_policy_for_platform(
    path: &Path,
    windows: bool,
) -> Result<PathBuf, WorkspaceError> {
    let stripped = strip_verbatim_prefix(&path.to_string_lossy());
    let mut cur = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    for comp in Path::new(&stripped).components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => {
                has_root = true;
                cur.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    cur.pop();
                    normal_depth -= 1;
                } else if !has_root {
                    cur.push("..");
                }
            }
            Component::Normal(seg) => {
                cur.push(strip_win_seg_ads_and_trailing(seg, windows));
                normal_depth += 1;
                match fs::canonicalize(&cur) {
                    Ok(canon) => {
                        cur = PathBuf::from(strip_verbatim_prefix(&canon.to_string_lossy()));
                        has_root = cur.has_root();
                        normal_depth = cur
                            .components()
                            .filter(|c| matches!(c, Component::Normal(_)))
                            .count();
                    }
                    Err(_)
                        if fs::symlink_metadata(&cur)
                            .is_ok_and(|meta| meta.file_type().is_symlink()) =>
                    {
                        return Err(WorkspaceError::InvalidPath(
                            "安全限制：拒绝解析悬空符号链接路径".into(),
                        ));
                    }
                    Err(_) => {}
                }
            }
        }
    }
    Ok(lexical_normalize(&cur))
}

fn has_parent_dir_segment_for_platform(path: &Path, windows: bool) -> bool {
    let stripped = strip_verbatim_prefix(&path.to_string_lossy());
    Path::new(&stripped).components().any(|c| match c {
        Component::ParentDir => true,
        Component::Normal(seg) if windows => seg
            .to_str()
            .is_some_and(crate::workspace::external_files::is_windows_parent_dir_segment),
        _ => false,
    })
}

fn real_dir_chain(base: &Path, segs: &[&str]) -> Option<PathBuf> {
    let mut cur = base.to_path_buf();
    for seg in std::iter::once(None).chain(segs.iter().copied().map(Some)) {
        if let Some(s) = seg {
            cur.push(s);
        }
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    }
    Some(cur)
}

/// 判断 `owner_id` 是否为安全的单段会话目录名（禁止 `/`、`\`、`\0`、`.`、`..`）。
fn is_safe_session_segment(owner_id: &str) -> bool {
    !owner_id.is_empty()
        && owner_id.trim() == owner_id
        && owner_id != "."
        && owner_id != ".."
        && !owner_id.contains(['/', '\\', '\0'])
        && (!cfg!(windows) || (!owner_id.contains(':') && !owner_id.ends_with(['.', ' '])))
}

/// 派生当前 `owner_id` 在 `<data_dir>/browser-output/` 下的 16 位十六进制私有子目录名。
fn owner_output_subdir_name(owner_id: &str) -> Result<String, &'static str> {
    (!owner_id.trim().is_empty())
        .then(|| crate::util::sha256_hex(owner_id.as_bytes())[..16].to_owned())
        .ok_or("安全限制：缺少会话归属信息，拒绝访问浏览器输出目录")
}

/// 为指定 `owner_id` 派生、创建并校验私有输出/下载子目录 `<data_dir>/browser-output/<hash16>`（返回已剥离 `\\?\` 的真实路径）。
pub(in crate::workspace) fn owner_download_subdir(
    data_dir: &Path,
    owner_id: &str,
) -> Result<PathBuf, &'static str> {
    let subdir_name = owner_output_subdir_name(owner_id)?;
    ensure_real_dir(data_dir, false).map_err(|_| "安全限制：浏览器数据目录无效")?;
    let output_dir = data_dir.join("browser-output");
    ensure_real_dir(&output_dir, true).map_err(|_| "安全限制：浏览器输出目录无效")?;
    let canonical_root =
        fs::canonicalize(&output_dir).map_err(|_| "安全限制：无法解析浏览器输出目录")?;
    let owner_dir = canonical_root.join(&subdir_name);
    ensure_real_dir(&owner_dir, true).map_err(|_| "安全限制：会话输出子目录无效")?;
    let canonical_owner =
        fs::canonicalize(&owner_dir).map_err(|_| "安全限制：无法解析会话输出子目录")?;
    if !canonical_owner.starts_with(&canonical_root) {
        return Err("安全限制：会话输出目录越界");
    }
    Ok(PathBuf::from(strip_verbatim_prefix(
        &canonical_owner.to_string_lossy(),
    )))
}

fn push_root_aliases(out: &mut Vec<PathBuf>, path: &Path) {
    let clean = PathBuf::from(strip_verbatim_prefix(&path.to_string_lossy()));
    if clean.as_os_str().is_empty() {
        return;
    }
    if !out.iter().any(|existing| existing == &clean) {
        out.push(clean.clone());
    }
    #[cfg(target_os = "macos")]
    {
        let s = clean.to_string_lossy();
        for (a, b) in [
            ("/tmp", "/private/tmp"),
            ("/var", "/private/var"),
            ("/etc", "/private/etc"),
        ] {
            for (from, to) in [(a, b), (b, a)] {
                if let Some(rest) = s
                    .strip_prefix(from)
                    .filter(|r| r.is_empty() || r.starts_with('/'))
                {
                    let paired = PathBuf::from(format!("{to}{rest}"));
                    if !out.iter().any(|existing| existing == &paired) {
                        out.push(paired);
                    }
                }
            }
        }
    }
}

/// 若 `target` 位于 `root` 内（跨平台大小写/NFD 安全），返回相对 `root` 的普通路径段列表。
fn strip_root_rel_segments(target: &Path, root: &Path) -> Option<Vec<OsString>> {
    if !path_starts_with_safe(target, root) {
        return None;
    }
    let root_count = root.components().count();
    let mut segs = Vec::new();
    for comp in target.components().skip(root_count) {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => segs.push(seg.to_os_string()),
            _ => return None,
        }
    }
    Some(segs)
}

/// 匹配任意允许的根目录别名并返回相对于该根的普通路径段。
fn match_root_segments(target: &Path, aliases: &[PathBuf]) -> Option<Vec<OsString>> {
    aliases
        .iter()
        .find_map(|alias| strip_root_rel_segments(target, alias))
}

fn is_upload_snapshots_root_seg(segs: &[OsString]) -> bool {
    segs.first().is_some_and(|seg| {
        let norm = strip_win_seg_ads_and_trailing(seg, cfg!(windows));
        norm.to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(snapshot::UPLOAD_SNAPSHOTS_DIR))
    })
}

fn check_download_rel_segs_allowed(
    raw_rel: &[OsString],
    resolved_rel: &[OsString],
) -> Result<(), &'static str> {
    if is_upload_snapshots_root_seg(raw_rel) || is_upload_snapshots_root_seg(resolved_rel) {
        return Err("安全限制：禁止将浏览器下载目录指向托管快照目录 .upload-snapshots");
    }
    Ok(())
}

fn aliases_for_pair(a: &Path, b: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    push_root_aliases(&mut out, a);
    push_root_aliases(&mut out, b);
    out
}

fn verify_download_segments(owner_dir: &Path, segs: &[OsString]) -> Result<(), &'static str> {
    let mut cur = owner_dir.to_path_buf();
    for seg in segs {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("安全限制：downloadPath 禁止经过或指向符号链接");
            }
            Ok(meta) if !meta.is_dir() => {
                return Err("安全限制：downloadPath 不能指向已存在的非目录文件");
            }
            Ok(_) => {
                let canon =
                    fs::canonicalize(&cur).map_err(|_| "安全限制：无法校验浏览器下载目录")?;
                if !path_starts_with_safe(&canon, owner_dir) {
                    return Err("安全限制：浏览器下载目录越出当前会话专属目录");
                }
                if strip_root_rel_segments(&canon, owner_dir)
                    .is_some_and(|s| is_upload_snapshots_root_seg(&s))
                {
                    return Err("安全限制：禁止将浏览器下载目录指向托管快照目录 .upload-snapshots");
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return Err("安全限制：无法校验浏览器下载目录"),
        }
    }
    Ok(())
}

/// 严格收口浏览器下载目录：只允许位于 `<data_dir>/browser-output/<hash16>/` 下，
/// 拒绝 `..` 穿越、Windows ADS `:` 流语法、悬空/站内符号链接、托管快照目录与已有非目录文件。
pub(in crate::workspace) fn resolve_owner_download_path(
    data_dir: &Path,
    owner_id: &str,
    raw: &str,
) -> Result<PathBuf, &'static str> {
    if raw.bytes().any(|b| b == 0) || !is_absolute_path_str(raw) {
        return Err("安全限制：downloadPath 必须为有效的绝对路径");
    }
    if has_windows_ads_colon_for_platform(raw, cfg!(windows)) {
        return Err("安全限制：downloadPath 禁止包含 NTFS ADS 冒号流语法");
    }
    let owner_dir = owner_download_subdir(data_dir, owner_id)?;
    let subdir_name = owner_output_subdir_name(owner_id)?;
    let expanded = expand_tilde_path(raw).map_err(|_| "安全限制：无法解析下载目录路径")?;
    if has_parent_dir_segment_for_platform(&expanded, cfg!(windows)) {
        return Err("安全限制：downloadPath 禁止包含目录穿越段");
    }
    let resolved = resolve_path_for_policy_for_platform(&expanded, cfg!(windows))
        .map_err(|_| "安全限制：禁止将浏览器下载目录指向悬空符号链接")?;
    if !path_starts_with_safe(&resolved, &owner_dir) {
        return Err("安全限制：浏览器下载目录仅允许位于当前会话专属 browser-output 子目录内");
    }
    let aliases = aliases_for_pair(
        &owner_dir,
        &data_dir.join("browser-output").join(&subdir_name),
    );
    let resolved_rel_segs = strip_root_rel_segments(&resolved, &owner_dir)
        .ok_or("安全限制：浏览器下载目录越出当前会话专属 browser-output 子目录")?;
    // 若祖先目录使用 Windows 8.3 短名导致原始路径未字面匹配 aliases，在已规范化通过边界校验后回退为 resolved_rel_segs。
    let rel_segs =
        match_root_segments(&expanded, &aliases).unwrap_or_else(|| resolved_rel_segs.clone());
    check_download_rel_segs_allowed(&rel_segs, &resolved_rel_segs)?;

    // 同步核验原始段（禁站内软链解引用）与规范化段（已存在目录再 canonicalize 复核边界与禁写快照目录）。
    verify_download_segments(&owner_dir, &rel_segs)?;
    verify_download_segments(&owner_dir, &resolved_rel_segs)?;
    let final_path = resolved_rel_segs
        .into_iter()
        .fold(owner_dir, |acc, seg| acc.join(seg));
    Ok(PathBuf::from(strip_verbatim_prefix(
        &final_path.to_string_lossy(),
    )))
}

struct UploadRoot {
    canon: PathBuf,
    aliases: Vec<PathBuf>,
    check_policy: bool,
}

fn verified_sandbox_workspace(data_dir: &Path, owner_id: &str) -> Option<PathBuf> {
    if data_dir.as_os_str().is_empty() || !is_safe_session_segment(owner_id) {
        return None;
    }
    let cur = real_dir_chain(data_dir, &["sessions", owner_id, "workspace"])?;
    let canon = fs::canonicalize(cur).ok()?;
    Some(PathBuf::from(strip_verbatim_prefix(
        &canon.to_string_lossy(),
    )))
}

fn collect_upload_roots(
    policy: &PathPolicy,
    data_dir: &Path,
    owner_id: &str,
    workspace_dir: Option<&Path>,
) -> Result<(PathBuf, Vec<UploadRoot>), WorkspaceError> {
    let owner_dir = owner_download_subdir(data_dir, owner_id)
        .map_err(|m| WorkspaceError::InvalidPath(m.into()))?;
    let subdir_name =
        owner_output_subdir_name(owner_id).map_err(|m| WorkspaceError::InvalidPath(m.into()))?;
    let owner_aliases = aliases_for_pair(
        &owner_dir,
        &data_dir.join("browser-output").join(&subdir_name),
    );
    let mut roots = vec![UploadRoot {
        canon: owner_dir.clone(),
        aliases: owner_aliases,
        check_policy: false,
    }];

    let sandbox_ws = verified_sandbox_workspace(data_dir, owner_id);
    if let Some(ref sb) = sandbox_ws {
        let aliases = aliases_for_pair(
            sb,
            &data_dir.join("sessions").join(owner_id).join("workspace"),
        );
        roots.push(UploadRoot {
            canon: sb.clone(),
            aliases,
            check_policy: true,
        });
    }

    if let Some(ws) = workspace_dir
        && !ws.as_os_str().is_empty()
        && let Ok(canon_raw) = fs::canonicalize(ws)
    {
        let canon = PathBuf::from(strip_verbatim_prefix(&canon_raw.to_string_lossy()));
        let is_sandbox = sandbox_ws.as_ref().is_some_and(|sb| {
            path_starts_with_safe(&canon, sb) && path_starts_with_safe(sb, &canon)
        });
        if !is_sandbox
            && !policy.is_sensitive(&canon)
            && !policy.overlaps_data_dir(&canon)
            && fs::symlink_metadata(&canon).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            && !roots.iter().any(|r| r.canon == canon)
        {
            let mut aliases = Vec::new();
            push_root_aliases(&mut aliases, &canon);
            push_root_aliases(&mut aliases, ws);
            roots.push(UploadRoot {
                canon,
                aliases,
                check_policy: true,
            });
        }
    }

    Ok((owner_dir, roots))
}

/// 在受控根目录内逐级校验无符号链接、敏感策略与单硬链，再以 `O_NOFOLLOW | O_NONBLOCK` 打开普通文件。
fn open_confined_upload_source(
    root: &UploadRoot,
    rel_segs: &[OsString],
    policy: &PathPolicy,
) -> Result<(File, Metadata, OsString), WorkspaceError> {
    if rel_segs.is_empty() {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：上传路径不能为目录".into(),
        ));
    }
    let deny = |msg: &str| WorkspaceError::InvalidPath(msg.to_owned());
    let root_meta =
        fs::symlink_metadata(&root.canon).map_err(|_| deny("安全限制：上传根目录不可访问"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(deny("安全限制：上传根目录无效或为符号链接"));
    }
    if root.check_policy && policy.is_sensitive(&root.canon) {
        return Err(deny("安全限制：禁止上传敏感目录文件"));
    }

    let mut ancestors = Vec::with_capacity(rel_segs.len());
    let mut cur = root.canon.clone();
    ancestors.push((cur.clone(), root_meta));
    for dir_seg in &rel_segs[..rel_segs.len() - 1] {
        cur.push(dir_seg);
        if root.check_policy && policy.is_sensitive(&cur) {
            return Err(deny("安全限制：禁止上传敏感目录文件"));
        }
        let meta = fs::symlink_metadata(&cur)
            .map_err(|_| deny("安全限制：上传文件父目录不存在或无法访问"))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(deny("安全限制：上传路径禁止经过符号链接或非目录"));
        }
        ancestors.push((cur.clone(), meta));
    }

    let leaf_name = rel_segs[rel_segs.len() - 1].clone();
    let abs = cur.join(&leaf_name);
    if root.check_policy && policy.is_sensitive(&abs) {
        return Err(deny(
            "安全限制：禁止上传 Hub 内部状态或 Electron userData 文件",
        ));
    }
    let before =
        fs::symlink_metadata(&abs).map_err(|_| deny("安全限制：上传文件不存在或无法访问"))?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(deny("安全限制：仅允许上传普通文件，拒绝符号链接"));
    }
    verify_single_hardlink(&before, &abs).map_err(|_| deny("安全限制：拒绝上传多硬链接文件"))?;

    let mut options = OpenOptions::new();
    options.read(true);
    apply_no_follow_nonblock(&mut options);
    let file = options
        .open(&abs)
        .map_err(|_| deny("安全限制：无法以安全模式打开上传文件"))?;
    let after = file
        .metadata()
        .map_err(|_| deny("安全限制：无法读取上传文件元数据"))?;
    if !after.is_file() || !same_file_identity(&before, &after) {
        return Err(deny("安全限制：打开期间上传文件身份发生变化"));
    }
    verify_single_hardlink(&after, &abs).map_err(|_| deny("安全限制：拒绝上传多硬链接文件"))?;
    if root.check_policy && policy.is_sensitive_inode(&after) {
        return Err(deny("安全限制：禁止上传敏感硬链接文件"));
    }
    if after.len() > MAX_UPLOAD_FILE_BYTES {
        return Err(deny("安全限制：单个上传文件超过 100 MiB 上限"));
    }

    // 打开后复核逐级父目录、末级 lstat 与规范路径均未发生软链替换或越界。
    for (anc_path, prev_meta) in &ancestors {
        let cur_meta = fs::symlink_metadata(anc_path)
            .map_err(|_| deny("安全限制：打开期间上传父目录发生变化"))?;
        if cur_meta.file_type().is_symlink()
            || !cur_meta.is_dir()
            || !same_file_identity(prev_meta, &cur_meta)
        {
            return Err(deny("安全限制：打开期间上传父目录结构发生变化"));
        }
    }
    let after_lstat =
        fs::symlink_metadata(&abs).map_err(|_| deny("安全限制：打开期间上传文件发生变化"))?;
    if after_lstat.file_type().is_symlink()
        || !after_lstat.is_file()
        || !same_file_identity(&after_lstat, &after)
    {
        return Err(deny("安全限制：打开期间上传文件已被替换"));
    }
    let after_canon =
        fs::canonicalize(&abs).map_err(|_| deny("安全限制：无法校验上传文件规范路径"))?;
    if !path_starts_with_safe(&after_canon, &root.canon)
        || (root.check_policy && policy.is_sensitive(&after_canon))
    {
        return Err(deny("安全限制：上传文件越出白名单目录"));
    }
    let canon_meta =
        fs::metadata(&after_canon).map_err(|_| deny("安全限制：无法校验上传文件规范路径元数据"))?;
    if !same_file_identity(&canon_meta, &after) {
        return Err(deny("安全限制：打开后上传文件规范路径身份不匹配"));
    }

    Ok((file, after, leaf_name))
}

/// 清理指定会话的托管上传快照目录（逐级核验 `browser-output`、`<hash16>` 与 `.upload-snapshots` 均非符号链接）。
pub(in crate::workspace) fn cleanup_owner_upload_snapshots(data_dir: &Path, owner_id: &str) {
    let Ok(subdir_name) = owner_output_subdir_name(owner_id) else {
        return;
    };
    if let Some(cur) = real_dir_chain(
        &data_dir.join("browser-output"),
        &[&subdir_name, snapshot::UPLOAD_SNAPSHOTS_DIR],
    ) {
        cleanup_owner_upload_snapshots_in(&cur);
    }
}

fn open_validated_upload_single(
    policy: &PathPolicy,
    roots: &[UploadRoot],
    raw: &str,
) -> Result<(File, Metadata, OsString), WorkspaceError> {
    if raw.trim().is_empty() || raw.bytes().any(|b| b == 0) {
        return Err(WorkspaceError::InvalidPath("文件路径无效".into()));
    }
    if !is_absolute_path_str(raw) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：DOM.setFileInputFiles 仅允许绝对路径".into(),
        ));
    }
    if has_windows_ads_colon_for_platform(raw, cfg!(windows)) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：DOM.setFileInputFiles 禁止包含 NTFS ADS 冒号流语法".into(),
        ));
    }
    let expanded = expand_tilde_path(raw)?;
    if has_parent_dir_segment_for_platform(&expanded, cfg!(windows)) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：DOM.setFileInputFiles 禁止包含目录穿越段".into(),
        ));
    }
    let (matched_root, rel_segs) = roots
        .iter()
        .find_map(|root| match_root_segments(&expanded, &root.aliases).map(|segs| (root, segs)))
        .ok_or_else(|| {
            WorkspaceError::InvalidPath(
                "安全限制：DOM.setFileInputFiles 仅允许上传当前会话工作区或 browser-output 专属目录内文件"
                    .into(),
            )
        })?;
    open_confined_upload_source(matched_root, &rel_segs, policy)
}

/// 校验经 CDP `DOM.setFileInputFiles` 传入的绝对文件路径，仅放行当前会话绑定工作区（或沙箱工作区）与专属 `browser-output/<hash16>/`，
/// 并通过 `O_NOFOLLOW | O_NONBLOCK` + 单硬链校验生成同一批次只读快照返回给浏览器。
pub(in crate::workspace) fn validate_absolute_file_input_paths(
    data_dir: &Path,
    owner_id: &str,
    workspace_dir: Option<&Path>,
    raw_paths: &[String],
) -> Result<Vec<String>, WorkspaceError> {
    if raw_paths.is_empty() {
        return Ok(Vec::new());
    }
    if raw_paths.len() > MAX_UPLOAD_FILES {
        return Err(WorkspaceError::InvalidPath(format!(
            "单次最多上传 {MAX_UPLOAD_FILES} 个文件"
        )));
    }
    let policy = PathPolicy::new(data_dir);
    let (owner_dir, roots) = collect_upload_roots(&policy, data_dir, owner_id, workspace_dir)?;
    let opened = raw_paths
        .iter()
        .map(|raw| open_validated_upload_single(&policy, &roots, raw))
        .collect::<Result<Vec<_>, _>>()?;
    create_readonly_snapshot_batch(&owner_dir, opened)
}

#[cfg(test)]
#[path = "web_upload_tests.rs"]
mod tests;
