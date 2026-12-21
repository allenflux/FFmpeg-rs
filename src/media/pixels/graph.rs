// SPDX-License-Identifier: LGPL-2.1-or-later
//! 同步信号源的多输入图。输入按链接标签配对，只持有同一时间戳的工作帧。
use super::*;
use crate::convert::pixels::Combine;

struct Branch {
    cadence: Cadence,
    src: Format,
    size: Size,
    solid: Option<[u8; 4]>,
    blank: bool,
    steps: Vec<Step>,
}
pub(super) struct Graph {
    branches: Vec<Branch>,
    filter: Combine,
    pub layout: (Format, Size),
    pub first: i64,
    pub rate: (i32, i32),
    pub length: i64,
}

pub(super) struct Source {
    pub size: Size,
    pub fps: (i32, i32),
    pub duration: Option<f64>,
    pub color: Option<[u8; 4]>,
}
pub(super) fn source(head: &str, initial: (i32, i32)) -> Result<Source> {
    let solid = head.split('=').next() == Some("color");
    let mut size = (320, 240);
    let mut fps = initial;
    let mut duration = None;
    let mut color = solid.then_some([0, 0, 0, 255]);
    for field in head.split_once('=').map_or("", |v| v.1).split(':') {
        match field.split_once('=') {
            Some(("s" | "size", v)) => size = dimensions(v)?,
            Some(("r" | "rate", v)) => fps = crate::options::frame_rate(v)?,
            Some(("d" | "duration", v)) => duration = Some(crate::options::seconds(v)?),
            None if field.is_empty() => (),
            Some(("c" | "color", _)) | None if solid => {
                let value = field.split_once('=').map_or(field, |v| v.1);
                color = Some(crate::convert::parse_color(value).ok_or("无效的信号源颜色")?);
            }
            None => size = dimensions(field)?,
            _ => return Err(format!("未实现的信号源参数 {field}").into()),
        }
    }
    Ok(Source {
        size,
        fps,
        duration,
        color,
    })
}

fn label(spec: &str) -> Result<(&str, &str)> {
    let (name, rest) = spec
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'))
        .ok_or("输入标签不完整")?;
    if name.is_empty() || name.contains('[') {
        return Err("无效的输入标签".into());
    }
    Ok((name, rest))
}

impl Graph {
    pub fn parse(job: &Job, spec: &str, steps: &mut Vec<Step>) -> Result<(Self, Format, Size)> {
        let (sources, mut sink) = spec.rsplit_once(';').ok_or("缺少图输出")?;
        let mut names = std::collections::HashMap::new();
        for source in sources.split(';') {
            let (mut body, _) = source.trim().split_once('[').ok_or("信号源未命名")?;
            let mut links = &source.trim()[body.len()..];
            let split = body.ends_with(",split") || body.ends_with(",split=2");
            if split {
                body = body.rsplit_once(',').ok_or("缺少分流输入")?.0;
            }
            for _ in 0..if split { 2 } else { 1 } {
                let (name, rest) = label(links)?;
                if names.len() >= 3 || names.insert(name, body).is_some() {
                    return Err("重复或过多的信号源标签".into());
                }
                links = rest;
            }
            if !links.is_empty() {
                return Err("多余的输出标签".into());
            }
        }
        sink = sink.trim();
        let mut branches = Vec::new();
        let mut layouts = Vec::new();
        let mut budget = crate::limits::memory_bytes() / 4;
        while sink.starts_with('[') {
            let (name, rest) = label(sink)?;
            sink = rest;
            let mut spec = names.remove(name).ok_or("输入标签未绑定")?.split(',');
            let head = spec.next().ok_or("缺少信号源")?;
            let kind = head.split('=').next().ok_or("缺少信号源名称")?;
            if !matches!(kind, "color" | "testsrc2" | "nullsrc") {
                return Err("尚未实现此图输入".into());
            }
            let Source {
                size,
                fps,
                duration,
                color,
            } = source(head, (25, 1))?;
            let mut filters = spec.peekable();
            let (src, size) = layout(kind != "testsrc2", size, &mut filters)?;
            job.access
                .dimensions(size.0.try_into()?, size.1.try_into()?)?;
            job.access.allocation(src.bytes(size)?)?;
            let cadence = Cadence::parse(fps, duration, job, &mut filters)?;
            let mut chain_steps = vec![];
            let layout = chain(
                &filters.collect::<Vec<_>>().join(","),
                src,
                size,
                &mut chain_steps,
            )?;
            for step in &mut chain_steps {
                if let Step::Effect(e, _) = step {
                    e.set_rate(cadence.rate.0 as f64 / cadence.rate.1 as f64);
                }
                if matches!(
                    step,
                    Step::Window(_)
                        | Step::Temporal(_)
                        | Step::Reverse
                        | Step::DrawGraph(_)
                        | Step::Scope(_)
                ) {
                    return Err("多输入分支不支持额外的时域窗口".into());
                }
            }
            budget = budget
                .checked_sub(layout.0.bytes(layout.1)?.max(src.bytes(size)?))
                .ok_or("输入图超出内存预算")?;
            branches.push(Branch {
                src,
                size,
                cadence,
                solid: color,
                blank: kind == "nullsrc",
                steps: chain_steps,
            });
            layouts.push(layout);
        }
        if !names.is_empty() {
            return Err("存在未连接输入".into());
        }
        let (operation, tail) = sink.split_once(',').unwrap_or((sink, ""));
        let (name, opts) = operation.split_once('=').unwrap_or((operation, ""));
        let rate = branches.first().ok_or("合并滤镜缺少输入")?.cadence.rate;
        let filter = Combine::parse(name, opts, &layouts, rate)?;
        let layout = layouts[0];
        let first = branches[0].cadence.first;
        let length = branches[0].cadence.length;
        if branches
            .iter()
            .any(|b| b.cadence.first != first || b.cadence.rate != rate)
        {
            return Err("多输入分支时间轴不一致".into());
        }
        let length = if let Combine::Xfade { offset, .. } = filter {
            if offset < 0 || offset > length {
                return Err("转场起始时间超出首段".into());
            }
            offset
                .checked_add(branches[1].cadence.length)
                .ok_or("转场时长溢出")?
        } else {
            if branches.iter().any(|b| b.cadence.length != length) {
                return Err("多输入分支时长不一致".into());
            }
            length
        };
        let (layout, first, rate, length) = if let Combine::Pack(mode) = filter {
            let target = mode.size(layout.0, layout.1, layouts[1].1)?;
            let sequence = mode == crate::convert::pixels::Pack::Frames;
            let factors = if sequence { 2 } else { 1 };
            let rate = if sequence && rate.1 % 2 == 0 {
                (rate.0, rate.1 / 2)
            } else {
                (rate.0.checked_mul(factors).ok_or("图像帧率溢出")?, rate.1)
            };
            (
                (layout.0, target),
                first * i64::from(factors),
                rate,
                length * i64::from(factors),
            )
        } else {
            (layout, first, rate, length)
        };
        let (dst, size) = chain(tail, layout.0, layout.1, steps)?;
        Ok((
            Self {
                branches,
                filter,
                layout,
                first,
                rate,
                length,
            },
            dst,
            size,
        ))
    }
    pub fn frame(&mut self, index: i64) -> Result<Image> {
        let mut frames = Vec::with_capacity(self.branches.len());
        for (i, b) in self.branches.iter_mut().enumerate() {
            let index = if matches!(
                self.filter,
                Combine::Pack(crate::convert::pixels::Pack::Frames)
            ) {
                if i as i64 != index % 2 {
                    continue;
                }
                index / 2
            } else {
                index
            };
            let index = if let Combine::Xfade {
                offset, duration, ..
            } = self.filter
            {
                // 第二路从转场起点开始独立计时，被覆盖的首段尾部不再取帧。
                if i == 0 && (index >= b.cadence.length || index > offset.saturating_add(duration))
                {
                    continue;
                }
                if i == 1 {
                    if index < offset {
                        continue;
                    }
                    index - offset
                } else {
                    index
                }
            } else {
                index
            };
            let pts = b.cadence.first.checked_add(index).ok_or("输入时间戳溢出")?;
            let time = pts as f64 * b.cadence.rate.1 as f64 / b.cadence.rate.0 as f64;
            let frame = if let Some(color) = b.solid {
                Image::canvas(b.src, b.size, color)?
            } else {
                let data = if b.blank {
                    vec![0; b.src.bytes(b.size)?]
                } else {
                    testsrc2::render_as(
                        b.src.name(),
                        b.size,
                        b.cadence.source,
                        b.cadence.index(pts)?,
                    )
                };
                Image::read(b.src, b.size, &data)?
            };
            frames.push(execute(frame, &mut b.steps, index, time)?);
        }
        if frames.len() == 1 {
            return frames.pop().ok_or_else(|| "缺少转场图像".into());
        }
        self.filter.apply(frames, index)
    }
}

// 未经过 scale 时信号源可直接与相邻 format 协商采样布局。
// 缺省 YUV420P 仍对齐偶数宽高，整分辨率格式保留奇数边缘。
pub(super) fn layout(
    flexible: bool,
    size: Size,
    filters: &mut std::iter::Peekable<std::str::Split<'_, char>>,
) -> Result<(Format, Size)> {
    if let Some(name) = filters.peek().and_then(|s| s.strip_prefix("format=")) {
        let fmt = Format::parse(name.strip_prefix("pix_fmts=").unwrap_or(name))?;
        if flexible || testsrc2::direct(fmt.name(), size).is_some() {
            filters.next();
            return Ok((
                fmt,
                if flexible {
                    size
                } else {
                    testsrc2::direct(fmt.name(), size).ok_or("无效的测试信号布局")?
                },
            ));
        }
    }
    Ok((
        Format::parse("yuv420p")?,
        if flexible {
            size
        } else {
            (size.0 & !1, size.1 & !1)
        },
    ))
}
