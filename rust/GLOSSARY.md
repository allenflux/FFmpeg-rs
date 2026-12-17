# 代码对应关系

| 原概念 | 本项目中的实现 |
|---|---|
| fftools 选项和转码调度 | options::Job、media::Channel |
| 解复用器、复用器 | rff_format::Demuxer、Muxer |
| 包与解码帧 | rff_core::Packet、Frame，C 边界另用兼容布局 |
| PTS 和 DTS | 显示时间和解码时间。重编码按前者裁剪，复制时按后者截断 |
| 时间基 | AVRational 和 rff_core::Rational，每个时间戳单位对应的秒数 |
| av_max_alloc | 单次申请上限，独立于所有在用内存块合计的限制 |
| cgroup v2 | Linux 在进程组上实施的 CPU 时间和内存限额 |
