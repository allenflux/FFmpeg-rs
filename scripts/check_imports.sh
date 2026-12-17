#!/usr/bin/env bash
# 对 ELF / Mach-O 文件做离线静态检查，不执行上层程序。
set -euo pipefail
client=${1:?请提供已动态链接 FFmpeg 的上层程序或动态库}
root=$(cd "$(dirname "$0")/.." && pwd)
export LC_ALL=C
versions="LIBAVCODEC_63 LIBAVFORMAT_63 LIBAVDEVICE_63 LIBAVFILTER_12 LIBAVUTIL_61 LIBSWSCALE_10 LIBSWRESAMPLE_7"
case "$(uname -s)" in
    Linux)
        options=(-D -u)
        libs=$(readelf -d "$client" | sed -n 's/.*NEEDED.*\[\(lib\(avcodec\|avdevice\|avformat\|avfilter\|avutil\|swscale\|swresample\)\.so[^]]*\)\].*/\1/p')
        for name in $libs; do
            case "$name" in
               libavformat.so.63|libavcodec.so.63|libavdevice.so.63|libavfilter.so.12|libavutil.so.61|libswscale.so.10|libswresample.so.7) ;;
               *) echo "依赖的库版本不在已验证范围内 $name" >&2;exit 1;;
            esac
        done
        ;;
    Darwin) options=(-u) ;;
    *) echo '只支持 Linux 和 macOS' >&2; exit 2 ;;
esac
imports=$(nm "${options[@]}" -- "$client" | awk -v versions="$versions" '
BEGIN {
    n = split(versions, tags, " ")
    for (i = 1; i <= n; i++) {
        lib = tags[i]
        sub(/_[0-9]+$/, "", lib)
        version[tolower(lib)] = tags[i]
    }
}
NR == FNR { expected[$2] = version[$1]; next }
{
    name=$NF
    sub(/^_/, "", name)
    if (name !~ /^(av[a-z0-9]*_|sws_|swr_|swresample_|swscale_)/) next
    if (name ~ /@/) {
        tag=name
        sub(/^[^@]*@+/, "", tag)
        base = name
        sub(/@.*/, "", base)
        if (!(base in expected) || expected[base] != tag) {
            print "未验证的符号版本 " name > "/dev/stderr"
            exit 1
        }
    }
    sub(/@.*/, "", name)
    print name
}' "$root/rust/linux-exports.txt" - | sort -u)
if test -z "$imports"; then
    echo '未发现可检查的动态导入。静态链接或运行时加载的符号需要另行核对。' >&2
    exit 2
fi
missing=$(printf '%s\n' "$imports" | comm -23 - "$root/rust/exports.txt")
if test -n "$missing"; then
    printf '以下导入符号尚未实现，不能直接替换\n%s\n' "$missing" >&2
    exit 1
fi
echo '已识别的导入符号均在导出表内。还需核对结构布局、参数和实际行为。'
