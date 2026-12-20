// SPDX-License-Identifier: LGPL-2.1-or-later
// 依据 FFmpeg libavformat/sccdec.c、sccenc.c 移植。
// Copyright (c) 2017 Paul B Mahol
use super::{Job, NOPTS, Result, limits};
use crate::eval::Formula;
use std::io::{Read, Write};
use std::ops::Range;

pub(super) const HEADER: &[u8] = b"Scenarist_SCC V1.0";

pub(super) fn normalize(text: &mut [u8]) -> &[u8] {
    // SCC 的行头和码字全是 ASCII，原地压缩带 BOM 的 UTF-16，避免第二份文件缓存。
    if text.starts_with(&[0xff, 0xfe]) || text.starts_with(&[0xfe, 0xff]) {
        let high = usize::from(text[0] == 0xff);
        let n = (text.len() - 2) / 2;
        for i in 0..n {
            let pos = 2 + i * 2;
            text[i] = if text[pos + high] == 0 {
                text[pos + 1 - high]
            } else {
                b'?'
            };
        }
        &text[..n]
    } else {
        text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text)
    }
}

pub(super) fn has_header(bytes: &[u8]) -> bool {
    let first = bytes
        .iter()
        .position(|c| !matches!(c, b'\r' | b'\n'))
        .unwrap_or(bytes.len());
    bytes[first..].starts_with(HEADER)
}

#[derive(Debug)]
pub(super) struct Packet {
    pub pts: i64,
    duration: i64,
    range: Range<usize>,
}
pub(super) struct Queue {
    pub packets: Vec<Packet>,
    pairs: Vec<[u8; 2]>,
}

fn timestamp(line: &[u8]) -> Option<i64> {
    if line.len() <= 13 || line[2] != b':' || line[5] != b':' || !matches!(line[8], b':' | b';') {
        return None;
    }
    let number = |i: usize| {
        let a = (line[i] as char).to_digit(10)?;
        let b = (line[i + 1] as char).to_digit(10)?;
        Some(i64::from(a * 10 + b))
    };
    Some((number(0)? * 3600 + number(3)? * 60 + number(6)?) * 1000 + number(9)? * 33)
}

fn pair(token: &[u8]) -> Option<[u8; 2]> {
    let hex = |i: usize| (token[i] as char).to_digit(16).map(|x| x as u8);
    if token.len() < 4 {
        return None;
    }
    Some([hex(0)? << 4 | hex(1)?, hex(2)? << 4 | hex(3)?])
}

impl Queue {
    pub fn read(job: &Job) -> Result<Self> {
        let input = crate::source::open(&job.input)?;
        let size = usize::try_from(input.metadata()?.len())?;
        // 文件、码字、索引三块内存分别检查上限。即使每行只有一个码字也有界。
        let cap = (limits::memory_bytes() / 16).min(64 << 20);
        if size > cap {
            return Err("SCC 输入超出内存预算".into());
        }
        job.access.allocation(size)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size)?;
        input.take(size as u64).read_to_end(&mut bytes)?;
        Self::parse(normalize(&mut bytes), job, cap)
    }

    fn parse(bytes: &[u8], job: &Job, cap: usize) -> Result<Self> {
        if job.input_fmt.as_deref() != Some("scc") && !has_header(bytes) {
            return Err("无效的 Scenarist SCC 文件头".into());
        }
        let mut queue = Self {
            packets: Vec::new(),
            pairs: Vec::new(),
        };
        let n = bytes.len() / 5 + 1;
        job.access.allocation(n * size_of::<[u8; 2]>())?;
        queue.pairs.try_reserve_exact(n)?;
        for line in bytes.split(|&ch| matches!(ch, b'\r' | b'\n')) {
            let Some(mut pts) = timestamp(line) else {
                continue;
            };
            if line.len() >= 4096 {
                return Err("SCC 字幕行过长".into());
            }
            if let Some(prev) = queue.packets.last_mut() {
                prev.duration = pts - prev.pts;
            }
            let mut start = queue.pairs.len();
            let mut words = line[12..]
                .split(|&ch| ch == b' ')
                .filter(|t| !t.is_empty())
                .peekable();
            while let Some(word) = words.next() {
                let Some(code) = pair(word) else {
                    break;
                };
                let length = queue.pairs.len() - start;
                // 同一行内重新加载后立即清屏的组合需拆包，每个 608 数据对占 33 毫秒。
                if length > 4
                    && code == [0x94, 0x20]
                    && words.peek().and_then(|t| pair(t)) == Some([0x94, 0x2c])
                {
                    let duration = length as i64 * 33;
                    queue.push(job, cap, start, pts, duration)?;
                    start = queue.pairs.len();
                    pts += duration;
                }
                queue.pairs.push(code);
            }
            queue.push(job, cap, start, pts, 0)?;
        }
        let packets = &mut queue.packets;
        let pairs = &queue.pairs;
        packets.sort_unstable_by_key(|p| (p.pts, p.range.start));
        for i in 1..packets.len() {
            if packets[i - 1].duration < 0 {
                packets[i - 1].duration = packets[i].pts - packets[i - 1].pts;
            }
        }
        packets.dedup_by(|a, b| {
            a.pts == b.pts
                && a.duration == b.duration
                && pairs[a.range.clone()] == pairs[b.range.clone()]
        });
        Ok(queue)
    }

    fn push(&mut self, job: &Job, cap: usize, start: usize, pts: i64, duration: i64) -> Result<()> {
        if start == self.pairs.len() {
            return Ok(());
        }
        if self.packets.len() == self.packets.capacity() {
            let n = self.packets.len().max(16);
            let bytes = (self.packets.len() + n) * size_of::<Packet>();
            if bytes > cap {
                return Err("SCC 字幕包索引超出内存预算".into());
            }
            job.access.allocation(bytes)?;
            self.packets.try_reserve_exact(n)?;
        }
        self.packets.push(Packet {
            pts,
            duration,
            range: start..self.pairs.len(),
        });
        Ok(())
    }

    pub fn pairs(&self, p: &Packet) -> &[[u8; 2]] {
        &self.pairs[p.range.clone()]
    }

    pub fn seek(&self, ms: i64) -> usize {
        let packets = &self.packets;
        if packets.len() < 2 {
            return 0;
        }
        let mut i = packets
            .partition_point(|p| p.pts <= ms)
            .saturating_sub(1)
            .min(packets.len() - 2);
        let selected = packets[i].pts;
        while i > 0
            && (packets[i - 1].pts == selected
                || packets[i - 1].pts + packets[i - 1].duration > selected)
        {
            i -= 1;
        }
        i
    }
}

#[derive(Default)]
pub(super) struct SetTs {
    ts: Option<Formula>,
    pts: Option<Formula>,
    dts: Option<Formula>,
    first: Option<i64>,
}

impl SetTs {
    pub fn parse(spec: Option<&str>) -> Result<Self> {
        let mut filter = Self::default();
        let Some(spec) = spec else {
            return Ok(filter);
        };
        let expr = spec
            .strip_prefix("setts=")
            .ok_or("SCC 字幕只支持 setts 时间戳过滤器")?;
        for (i, part) in expr.split(':').enumerate() {
            let (name, source) = part
                .split_once('=')
                .unwrap_or((if i == 0 { "ts" } else { "" }, part));
            let dest = match name {
                "ts" => &mut filter.ts,
                "pts" => &mut filter.pts,
                "dts" => &mut filter.dts,
                _ => return Err("不支持该 setts 选项".into()),
            };
            let source = source.replace("\\,", ",");
            *dest = Some(
                Formula::compile(
                    &source,
                    &[
                        "N", "TS", "PTS", "DTS", "DURATION", "STARTPTS", "STARTDTS", "TB",
                        "TB_OUT", "NOPTS",
                    ],
                )
                .map_err(|_| "无效的 setts 表达式")?,
            );
        }
        Ok(filter)
    }

    pub fn apply(&mut self, n: usize, p: &Packet, offset: i64) -> Result<i64> {
        let pts = p.pts - offset;
        let start = *self.first.get_or_insert(pts) as f64;
        let t = pts as f64;
        let vars = [
            n as f64,
            t,
            t,
            t,
            p.duration as f64,
            start,
            start,
            0.001,
            0.001,
            NOPTS as f64,
        ];
        let eval = |f: &mut Option<Formula>, default: i64| -> Result<i64> {
            let Some(formula) = f else {
                return Ok(default);
            };
            let v = formula.evaluate(&vars).map_err(|_| "setts 计算失败")?;
            if v == NOPTS as f64 {
                return Ok(NOPTS);
            }
            if !v.is_finite() || v.abs() > (i64::MAX / 1000) as f64 {
                return Err("字幕时间戳越界".into());
            }
            Ok(v.round_ties_even() as i64)
        };
        let ts = eval(&mut self.ts, pts)?;
        let pts = eval(&mut self.pts, ts)?;
        let dts = eval(&mut self.dts, ts)?;
        Ok(if pts == NOPTS { dts } else { pts })
    }
}

#[derive(Default)]
pub(super) struct CopyWriter {
    previous: Option<(i64, i64, i64, i64)>,
    inside: bool,
}
impl CopyWriter {
    pub fn packet(&mut self, out: &mut dyn Write, ms: i64, pairs: &[[u8; 2]]) -> Result<()> {
        let stamp = (
            ms / 3600000,
            ms / 60000 % 60,
            ms / 1000 % 60,
            ms % 1000 / 33,
        );
        let (h, m, s, f) = stamp;
        let mut any = false;
        for &[hi, lo] in pairs {
            if hi == 0x80 && lo == 0x80 {
                continue;
            }
            if self.inside {
                write!(out, " ")?;
            } else {
                write!(out, "\n{h:02}:{m:02}:{s:02}:{f:02}\t")?;
            }
            self.inside = true;
            any = true;
            write!(out, "{hi:02x}{lo:02x}")?;
        }
        if any {
            if self.previous != Some(stamp) {
                writeln!(out)?;
                self.inside = false;
            }
            self.previous = Some(stamp);
        }
        Ok(())
    }
}

// RCWT 将同一毫秒的 608 三元组合并为一簇，簇长度由小端 16 位计数字段限制。
#[derive(Default)]
pub(super) struct Rcwt {
    pts: Option<i64>,
    data: Vec<u8>,
}
impl Rcwt {
    pub fn flush(&mut self, out: &mut dyn Write) -> Result<()> {
        if let Some(pts) = self.pts.take() {
            out.write_all(&pts.to_le_bytes())?;
            out.write_all(&((self.data.len() / 3) as u16).to_le_bytes())?;
            out.write_all(&self.data)?;
            self.data.clear();
        }
        Ok(())
    }
    pub fn packet(
        &mut self,
        job: &Job,
        out: &mut dyn Write,
        time: i64,
        pairs: &[[u8; 2]],
    ) -> Result<()> {
        for &[hi, lo] in pairs {
            if self.pts != Some(time) || self.data.len() >= 3 * usize::from(u16::MAX) {
                self.flush(out)?;
                self.pts = Some(time);
            }
            if self.data.capacity() - self.data.len() < 3 {
                let grow = 4096.min(3 * usize::from(u16::MAX) - self.data.len());
                job.access.allocation(self.data.len() + grow)?;
                self.data.try_reserve_exact(grow)?;
            }
            self.data.extend([0xfc, hi, lo]);
        }
        Ok(())
    }
}
