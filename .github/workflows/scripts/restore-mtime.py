"""按 Git 最近一次提交时间还原工作区文件 mtime，提升 CI 增量缓存命中率。"""

import os
import subprocess


def main() -> None:
    out = subprocess.check_output(
        [
            "git",
            "-c",
            "core.quotepath=false",
            "log",
            "-m",
            "--first-parent",
            "--pretty=format:__TS__%ct",
            "--name-only",
        ],
        text=True,
    )
    seen: set[str] = set()
    ts: int | None = None
    for line in out.splitlines():
        if line.startswith("__TS__"):
            ts = int(line[6:])
        elif line and line not in seen and ts is not None:
            seen.add(line)
            if os.path.isfile(line) and not os.path.islink(line):
                os.utime(line, (ts, ts))


if __name__ == "__main__":
    main()
