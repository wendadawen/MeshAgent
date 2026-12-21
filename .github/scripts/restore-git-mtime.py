#!/usr/bin/env python3
"""将 Git 跟踪文件的 mtime 还原为最后一次修改该文件的提交时间。

用途：GitHub Actions 每次 checkout 会把所有源码 mtime 设为当前时间，导致 Cargo 误判
工作区 crate 全部过期。配合 `Swatinem/rust-cache` 的 `cache-workspace-crates: true`，
还原稳定提交时间后未改动 crate 可直接命中编译缓存。
"""

from __future__ import annotations

import os
import subprocess
import sys


def main() -> int:
    tracked = set(subprocess.check_output(["git", "ls-files", "-z"]).split(b"\0"))
    tracked.discard(b"")
    if not tracked:
        return 0
    remaining = set(tracked)

    # `-m` 同步展开合并提交的文件列表，避免极少数手解冲突的合并提交漏记时间。
    raw = subprocess.check_output(
        ["git", "log", "-m", "--format=%x01%ct", "--name-only", "-z"]
    )

    ts: int | None = None
    restored = 0
    for token in raw.split(b"\0"):
        token = token.lstrip(b"\n")
        if not token:
            continue
        if token.startswith(b"\x01"):
            ts = int(token[1:])
            continue
        if ts is not None and token in remaining:
            remaining.discard(token)
            try:
                os.utime(token, (ts, ts), follow_symlinks=False)
                restored += 1
            except OSError:
                pass
            if not remaining:
                break

    print(f"restore-git-mtime: restored {restored}/{len(tracked)} tracked files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
