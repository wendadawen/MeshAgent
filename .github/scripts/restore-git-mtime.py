#!/usr/bin/env python3
"""将 Git 跟踪文件的 mtime 还原为最后一次修改该文件的提交时间。

用途：GitHub Actions 每次 checkout 会把所有源码 mtime 设为当前时间，导致 Cargo 误判
工作区 crate 全部过期。配合 `actions/cache@v4` 缓存 `target/` 编译产物，
还原稳定提交时间后未改动 crate 可直接命中编译缓存。
"""

from __future__ import annotations

import os
import subprocess
import sys


def parse_git_log_entries(raw: bytes):
    """状态机解析 `git log --first-parent -m --format=%x01%ct --name-status --no-renames -z`。

    每次状态码后无条件读取 1 个原始路径 token，避免以 `\\x01` 或 `\\n` 开头的文件名被误判或跳过。
    """
    tokens = raw.split(b"\0")
    i = 0
    n = len(tokens)
    ts: int | None = None
    expect_status = False

    while i < n:
        tok = tokens[i]
        i += 1
        if not tok:
            continue
        if not expect_status or tok.startswith(b"\x01") or tok.startswith(b"\n\x01"):
            stripped = tok.lstrip(b"\n")
            if stripped.startswith(b"\x01"):
                try:
                    ts = int(stripped[1:])
                except ValueError:
                    ts = None
                expect_status = True
                continue
        if ts is None:
            continue
        status = tok.lstrip(b"\n")
        if status and status[:1] in (b"A", b"M", b"D", b"T", b"U", b"X", b"B", b"R", b"C"):
            if status[:1] in (b"R", b"C") and i + 1 < n:
                i += 1  # 跳过旧路径（正常已传 --no-renames，仅作防御）
            if i < n:
                path_bytes = tokens[i]
                i += 1
                if path_bytes:
                    yield ts, path_bytes
            expect_status = True


def apply_mtime(path_bytes: bytes, ts: int) -> bool:
    """设置文件或符号链接自身 mtime；跨平台不支持 `follow_symlinks=False` 时安全回退。"""
    try:
        os.utime(path_bytes, (ts, ts), follow_symlinks=False)
        return True
    except NotImplementedError:
        if os.path.islink(path_bytes):
            return False
        try:
            os.utime(path_bytes, (ts, ts))
            return True
        except OSError:
            return False
    except OSError:
        return False


def main() -> int:
    tracked = set(subprocess.check_output(["git", "ls-files", "-z"]).split(b"\0"))
    tracked.discard(b"")
    if not tracked:
        return 0
    remaining = set(tracked)

    # `--first-parent -m` 仅相对主线第一父提交展开合并提交，防止篡改未改动分支文件的 mtime。
    raw = subprocess.check_output(
        [
            "git",
            "log",
            "--first-parent",
            "-m",
            "--format=%x01%ct",
            "--name-status",
            "--no-renames",
            "-z",
        ]
    )

    restored = 0
    for ts, path_bytes in parse_git_log_entries(raw):
        if path_bytes in remaining:
            remaining.discard(path_bytes)
            if apply_mtime(path_bytes, ts):
                restored += 1
            if not remaining:
                break

    print(f"restore-git-mtime: restored {restored}/{len(tracked)} tracked files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
