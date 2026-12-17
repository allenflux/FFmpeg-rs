#!/usr/bin/env bash
# 同时收集函数与数据符号，排除编解码依赖自身的导出。
set -euo pipefail
export LC_ALL=C
case "$(uname -s)" in
    Linux) "${NM:-nm}" -D --defined-only "$1" ;;
    Darwin) nm -gU "$1" ;;
    *) exit 2 ;;
esac | awk '{ n=$NF; sub(/^_/,"",n); sub(/@.*/,"",n); if (n ~ /^(av|sws_|swr_|swscale_|swresample_)/) print n }' | sort -u
