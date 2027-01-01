#!/bin/sh
# 只执行仓库中的固定入口。新写入的脚本由解释器读取，避免 Linux 并发派生进程继承写描述符导致 ETXTBSY。
if [ -f "$0.cjs" ]; then
    exec node "$0.cjs" "$@"
fi
exec /bin/sh "$0.sh" "$@"
