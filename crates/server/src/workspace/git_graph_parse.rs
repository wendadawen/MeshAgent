//! 提交文件清单 `-z` 输出解析与相对路径校验测试。

use mesh_protocol::GitFileChange;

use crate::workspace::git_diff_filter::RepoPaths;

// -z 的状态、路径各自占一个字段；重命名的 numstat 则以空路径引出旧、新两个字段。
pub(in crate::workspace) fn parse_commit_files(
    paths: &RepoPaths,
    status: &str,
    numstat: &str,
) -> Vec<GitFileChange> {
    // 有界读取可能截在路径中间，绝不能将尾部残片当作真实文件名。
    let complete = |s: &str| s.rfind('\0').map_or(0, |n| n + 1);
    let mut fields = status[..complete(status)].split_terminator('\0');
    let mut by_path = std::collections::HashMap::new();
    while let Some(code) = fields.next() {
        let Some(kind) = code.chars().next() else {
            continue;
        };
        let Some(first) = fields.next() else { break };
        let path = if matches!(kind, 'R' | 'C') {
            let Some(new) = fields.next() else { break };
            new
        } else {
            first
        };
        by_path.insert(path, kind);
    }
    let mut fields = numstat[..complete(numstat)].split_terminator('\0');
    let mut files = Vec::new();
    while let Some(record) = fields.next() {
        let mut parts = record.splitn(3, '\t');
        let (Some(add), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let path = if path.is_empty() {
            let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                break;
            };
            if paths.sensitive(old) {
                continue;
            }
            new
        } else {
            path
        };
        let Some(kind) = by_path.get(path) else {
            continue;
        };
        if !path.is_empty() && !paths.sensitive(path) {
            files.push(GitFileChange {
                path: path.to_owned(),
                status: kind.to_string(),
                additions: add.parse().unwrap_or(0),
                deletions: del.parse().unwrap_or(0),
            });
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::super::ensure_safe_rel_path;

    #[test]
    fn validate_rel_path_accepts_special_names_and_rejects_traversal() {
        for ok in ["docs/v1..v2.md", "-notes.txt", ":draft.md", "src/lib.rs"] {
            assert_eq!(
                ensure_safe_rel_path(ok).ok(),
                Some(ok),
                "应放行合法路径 {ok}"
            );
        }
        for bad in ["", "../secret", "a/../b", "/etc/passwd", "a\0b"] {
            assert!(ensure_safe_rel_path(bad).is_err(), "应拦截非法路径 {bad:?}");
        }
    }
}
