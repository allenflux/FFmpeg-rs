// SPDX-License-Identifier: LGPL-2.1-or-later
//! HuffYUV 2 与 FFVHuff 2/3 的预测、码表和位流。参考 libavcodec/huffyuv*.c。
//! 只处理图像内固定码表，每次打开视频解析一次，像素残差逐帧释放。
use super::{Format, Job, Result, Size, huffman};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Config {
    pub name: &'static str,
    ff: bool,
    pred: u8,
    depth: u8,
    packed: u8,
    sx: u8,
    sy: u8,
    planes: usize,
    interlaced: bool,
}

impl Config {
    fn layout(ff: bool, name: &str, pred: u8) -> Result<Self> {
        let name = Format::parse(name)?.name();
        let (depth, sx, sy, planes, packed) = match name {
            "rgb24" | "bgr0" => (8, 0, 0, 3, 24),
            "bgra" => (8, 0, 0, 4, 32),
            "yuv422p" => (8, 1, 0, 3, 16),
            "yuv420p" if ff => (8, 1, 1, 3, 12),
            "gray" if ff => (8, 0, 0, 1, 0),
            "gray16le" if ff => (16, 0, 0, 1, 0),
            _ if ff => {
                let (base, depth) = if let Some(s) = name.strip_suffix("le") {
                    let (base, d) = s.split_once('p').ok_or("FFVHuff 像素位深无效")?;
                    (base, d.parse::<u8>()?)
                } else {
                    (name.strip_suffix('p').ok_or("FFVHuff 需要平面格式")?, 8)
                };
                let (sx, sy, planes) = match base {
                    "yuv444" | "gbr" => (0, 0, 3),
                    "gbra" | "yuva444" => (0, 0, 4),
                    "yuv422" => (1, 0, 3),
                    "yuva422" => (1, 0, 4),
                    "yuv420" => (1, 1, 3),
                    "yuva420" => (1, 1, 4),
                    "yuv440" => (0, 1, 3),
                    "yuv411" => (2, 0, 3),
                    "yuv410" => (2, 2, 3),
                    _ => return Err("FFVHuff 暂不支持该平面格式".into()),
                };
                if !matches!(depth, 8 | 9 | 10 | 12 | 14 | 16) {
                    return Err("FFVHuff 位深无效".into());
                }
                (depth, sx, sy, planes, 0)
            }
            _ => return Err("HuffYUV 仅支持 yuv422p、rgb24 和 bgra".into()),
        };
        if pred > 2 || pred == 2 && packed >= 24 {
            return Err("HuffYUV 预测模式与像素格式不兼容".into());
        }
        Ok(Self {
            name,
            ff,
            pred,
            depth,
            sx,
            sy,
            planes,
            packed,
            interlaced: false,
        })
    }
    pub(super) fn choose(job: &Job, src: Format) -> Result<Self> {
        let ff = job.video.as_deref() == Some("ffvhuff");
        let pred = match job.lossless_prediction.as_deref().unwrap_or("left") {
            "left" | "0" => 0,
            "plane" | "1" => 1,
            "median" | "2" => 2,
            _ => return Err("HuffYUV 预测值无效".into()),
        };
        let requested = job.output_pixel_format.as_deref().unwrap_or(src.name());
        if requested != "bgr0"
            && let Ok(c) = Self::layout(ff, requested, pred)
        {
            return Ok(c);
        }
        if job.no_auto_convert {
            return Err("HuffYUV 需要转换输入像素格式".into());
        }
        let name = if src.rgb() { "rgb24" } else { "yuv422p" };
        Self::layout(ff, name, pred)
    }
    pub(super) fn parse(tag: &[u8], extra: &[u8]) -> Result<Self> {
        let ff = tag == b"FFVH";
        if extra.len() < 4 || extra[0] & !0x43 != 0 || extra[2] & 0xc0 != 0 {
            return Err("HuffYUV 扩展头或动态码表不支持".into());
        }
        let pred = extra[0] & 3;
        let mut config = match extra[3] {
            0 => {
                let name = match extra[1] {
                    12 => "yuv420p",
                    16 => "yuv422p",
                    24 => "bgr0",
                    32 => "bgra",
                    _ => return Err("HuffYUV 位深无效".into()),
                };
                if (extra[1] >= 24) != (extra[0] & 64 != 0) {
                    return Err("不支持未去相关的 HuffYUV RGB".into());
                }
                Self::layout(ff, name, pred)?
            }
            1 if ff => {
                let depth = (extra[1] >> 4) + 1;
                let suffix = if depth == 8 {
                    String::new()
                } else {
                    format!("{depth}le")
                };
                let alpha = extra[2] & 4 != 0;
                let name = match extra[2] & 3 {
                    0 if !alpha => format!("gray{suffix}"),
                    1 => {
                        let sub = match extra[1] & 15 {
                            0 => "444",
                            1 => "422",
                            5 => "420",
                            4 => "440",
                            2 => "411",
                            10 => "410",
                            _ => return Err("FFVHuff 色度采样模式无效".into()),
                        };
                        format!("yuv{}{sub}p{suffix}", if alpha { "a" } else { "" })
                    }
                    2 => format!("gbr{}p{suffix}", if alpha { "a" } else { "" }),
                    _ => return Err("FFVHuff 平面标志无效".into()),
                };
                let c = Self::layout(true, &name, pred)?;
                if c.packed != 0 {
                    return Err("FFVHuff 平面标志与版本不一致".into());
                }
                c
            }
            _ => return Err("HuffYUV 扩展头版本不受支持".into()),
        };
        config.interlaced = extra[2] & 0x30 == 0x10;
        Ok(config)
    }
    pub(super) fn bitmap(self) -> ([u8; 4], u32) {
        (
            if self.ff { *b"FFVH" } else { *b"HFYU" },
            if self.packed == 0 {
                24
            } else {
                self.packed as u32
            },
        )
    }
    pub(super) fn validate(self, (w, h): Size) -> Result<()> {
        if !w.is_multiple_of(1 << self.sx) || !h.is_multiple_of(1 << self.sy) {
            return Err("HuffYUV 尺寸与色度采样不匹配".into());
        }
        if self.pred == 2
            && self.packed != 0
            && (!w.is_multiple_of(4) || h < ((2 + usize::from(self.interlaced)) << self.sy))
        {
            return Err("HuffYUV 中值预测需要更大的图像及 4 的倍数宽度".into());
        }
        Ok(())
    }
    fn header(self) -> [u8; 4] {
        if self.packed != 0 {
            return [
                self.pred | if self.packed >= 24 { 64 } else { 0 },
                self.packed,
                32,
                0,
            ];
        }
        let flags = if self.planes == 1 {
            0
        } else if self.name.starts_with("gbr") {
            2
        } else {
            1
        };
        [
            self.pred,
            ((self.depth - 1) << 4) | (self.sy << 2) | self.sx,
            32 | flags | if self.planes == 4 { 4 } else { 0 },
            1,
        ]
    }
    fn table_count(self) -> usize {
        if self.packed == 0 { self.planes } else { 3 }
    }
    fn symbols(self) -> usize {
        1 << self.depth.min(14)
    }
    fn dims(self, (w, h): Size, p: usize) -> Size {
        if p == 1 || p == 2 {
            (w >> self.sx, h >> self.sy)
        } else {
            (w, h)
        }
    }
    fn mask(self) -> u16 {
        u16::MAX >> (16 - self.depth)
    }
}

// 码长相同的符号按值升序，越长的码越靠左。短码使用前十位直接查表。
pub(super) struct Table {
    pub(super) codes: Vec<(u32, u8)>,
    quick: Vec<(u16, u8)>,
    sorted: Vec<(u32, u16, u8)>,
}
impl Table {
    pub(super) fn new(lens: &[u8]) -> Result<Self> {
        let mut order: Vec<_> = (0..lens.len()).filter(|&i| lens[i] != 0).collect();
        order.sort_unstable_by_key(|&i| (std::cmp::Reverse(lens[i]), i));
        let mut codes = vec![(0, 0); lens.len()];
        let mut quick = vec![(0, 0); 1024];
        let mut sorted = Vec::with_capacity(order.len());
        let mut base = 0u64;
        for i in order {
            let n = lens[i];
            let step = 1u64 << (32 - n);
            if base >= 1 << 32 || !base.is_multiple_of(step) {
                return Err("HuffYUV 码字重叠".into());
            }
            let prefix = (base >> (32 - n)) as u32;
            codes[i] = (prefix, n);
            sorted.push((base as u32, i as u16, n));
            if n <= 10 {
                quick[(base >> 22) as usize..((base + step) >> 22) as usize].fill((i as u16, n));
            }
            base += step;
        }
        if base != 1 << 32 {
            return Err("HuffYUV 码表不完整".into());
        }
        Ok(Self {
            codes,
            quick,
            sorted,
        })
    }
    // MagicYUV 也使用这套规范码字，但按大端字节流读取。
    pub(super) fn decode_be(&self, source: &[u8], dst: &mut [u8]) -> Result<()> {
        let mut input = source.iter().copied();
        let mut reader = Reader {
            data: [].iter(),
            word: 0,
            bits: 0,
        };
        for v in dst {
            while reader.bits < 32 {
                let Some(b) = input.next() else {
                    break;
                };
                reader.word |= u64::from(b) << (56 - reader.bits);
                reader.bits += 8;
            }
            *v = self.read(&mut reader)? as u8;
        }
        Ok(())
    }
    fn read(&self, b: &mut Reader<'_>) -> Result<u16> {
        let v = b.peek();
        let (mut sym, mut n) = self.quick[(v >> 22) as usize];
        if n == 0 {
            let idx = self.sorted.partition_point(|&(code, _, _)| code <= v);
            (_, sym, n) = self.sorted[idx - 1];
        }
        b.skip(n)?;
        Ok(sym)
    }
}

#[derive(Default)]
struct Writer {
    data: Vec<u8>,
    word: u64,
    bits: u8,
}
impl Writer {
    fn put(&mut self, v: u32, n: u8) {
        self.word = (self.word << n) | u64::from(v);
        self.bits += n;
        if self.bits >= 32 {
            self.bits -= 32;
            self.data
                .extend(((self.word >> self.bits) as u32).to_le_bytes());
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.put(0, 32 - self.bits);
        }
        self.data
    }
}
struct Reader<'a> {
    data: std::slice::Iter<'a, [u8; 4]>,
    word: u64,
    bits: u8,
}
impl Reader<'_> {
    fn peek(&mut self) -> u32 {
        if self.bits < 32
            && let Some(v) = self.data.next()
        {
            self.word |= u64::from(u32::from_le_bytes(*v)) << (32 - self.bits);
            self.bits += 32;
        }
        (self.word >> 32) as u32
    }
    fn skip(&mut self, n: u8) -> Result<()> {
        self.bits = self.bits.checked_sub(n).ok_or("HuffYUV 位流过短")?;
        self.word <<= n;
        Ok(())
    }
}

pub(super) struct Codec {
    cfg: Config,
    tables: Vec<Arc<Table>>,
}

impl Codec {
    pub(super) fn encoder(cfg: Config) -> Result<(Self, Vec<u8>)> {
        let n = cfg.symbols();
        let stats: Vec<u64> = (0..n)
            .map(|i| {
                let d = i.min(n - i) as u64;
                100000000 / (d * d + 1)
            })
            .collect();
        let lens = huffman::lengths(&stats, false)?;
        let mut runs = vec![];
        let mut i = 0;
        while i < n {
            let value = lens[i];
            let mut count = 1;
            while count < 255 && i + count < n && lens[i + count] == value {
                count += 1;
            }
            if count <= 7 {
                runs.push(value | (count as u8) << 5);
            } else {
                runs.extend([value, count as u8]);
            }
            i += count;
        }
        let mut extra = cfg.header().to_vec();
        for _ in 0..cfg.table_count() {
            extra.extend(&runs);
        }
        let table = Arc::new(Table::new(&lens)?);
        Ok((
            Self {
                cfg,
                tables: vec![table; cfg.table_count()],
            },
            extra,
        ))
    }
    pub(super) fn decoder(cfg: Config, extra: &[u8]) -> Result<Self> {
        let mut input = extra.get(4..).ok_or("HuffYUV 码表缺失")?.iter().copied();
        let mut tables = vec![];
        let n = cfg.symbols();
        for _ in 0..cfg.table_count() {
            let mut lens = Vec::with_capacity(n);
            while lens.len() < n {
                let item = input.next().ok_or("HuffYUV 码长表截断")?;
                let count = if item < 32 {
                    input.next().ok_or("HuffYUV 游程截断")?
                } else {
                    item >> 5
                };
                let end = lens.len() + count as usize;
                if count == 0 || end > n {
                    return Err("HuffYUV 码长重复数错误".into());
                }
                lens.resize(end, item & 31);
            }
            tables.push(Arc::new(Table::new(&lens)?));
        }
        Ok(Self { cfg, tables })
    }

    // 同一遍历顺序同时供编码和解码使用。版本 2 的 YUV 使用交错的 YUYV 顺序，
    // 4:2:0 的无色度行只写亮度。版本 3 从头到尾按平面存储。
    fn visit(
        &self,
        size: Size,
        planes: &mut [Vec<u16>],
        mut sample: impl FnMut(usize, &mut u16) -> Result<()>,
    ) -> Result<()> {
        let (w, h) = size;
        if self.cfg.packed == 0 {
            for (p, plane) in planes.iter_mut().enumerate() {
                for v in plane {
                    sample(p, v)?;
                }
            }
        } else if self.cfg.packed >= 24 {
            // 位流固定为逐像素交错的 G、B、R、A 顺序，需要交替访问不同平面。
            #[allow(clippy::needless_range_loop)]
            for k in 1..w * h {
                for &p in &[1usize, 0, 2, 3][..self.cfg.planes] {
                    sample(p.min(2), &mut planes[p][k])?;
                }
            }
        } else {
            let mut cy = 0;
            for y in 0..h {
                let chroma = self.cfg.sy == 0
                    || y >= 2 * cy
                    || self.cfg.pred == 2 && y <= 1 + usize::from(self.cfg.interlaced);
                for x in (if y == 0 { 2 } else { 0 }..w).step_by(2) {
                    sample(0, &mut planes[0][y * w + x])?;
                    if chroma {
                        sample(1, &mut planes[1][(cy * w + x) / 2])?;
                    }
                    sample(0, &mut planes[0][y * w + x + 1])?;
                    if chroma {
                        sample(2, &mut planes[2][(cy * w + x) / 2])?;
                    }
                }
                if chroma {
                    cy += 1;
                }
            }
        }
        Ok(())
    }

    pub(super) fn encode(&self, size: Size, data: &[u8]) -> Result<Vec<u8>> {
        let (w, h) = size;
        let cfg = self.cfg;
        cfg.validate(size)?;
        if data.len() != Format::parse(cfg.name)?.bytes(size)? {
            return Err("HuffYUV 像素长度无效".into());
        }
        let mut planes = Vec::with_capacity(cfg.planes);
        let mut writer = Writer::default();
        if cfg.packed >= 24 {
            for p in 0..cfg.planes {
                let component = if cfg.packed == 24 { 2 - p } else { p };
                let mut plane = Vec::with_capacity(w * h);
                for row in data.chunks_exact(w * cfg.planes).rev() {
                    plane.extend(
                        row[component..]
                            .iter()
                            .step_by(cfg.planes)
                            .map(|&v| u16::from(v)),
                    );
                }
                planes.push(plane);
            }
            let mut first = [0; 4];
            for (i, p) in planes.iter().enumerate() {
                first[4 - cfg.planes + i] = p[0] as u8;
            }
            writer.put(u32::from_le_bytes(first), 32);
        } else {
            let mut pos = 0;
            for p in 0..cfg.planes {
                let (pw, ph) = cfg.dims(size, p);
                let end = pos + pw * ph * (if cfg.depth == 8 { 1 } else { 2 });
                let bytes = &data[pos..end];
                planes.push(if cfg.depth == 8 {
                    bytes.iter().map(|&v| u16::from(v)).collect()
                } else {
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&b| u16::from_le_bytes(b) & cfg.mask())
                        .collect()
                });
                pos = end;
            }
            if cfg.packed != 0 {
                writer.put(
                    u32::from_le_bytes([
                        planes[0][0] as u8,
                        planes[1][0] as u8,
                        planes[0][1] as u8,
                        planes[2][0] as u8,
                    ]),
                    32,
                );
            }
        }
        for (p, plane) in planes.iter_mut().enumerate() {
            transform(cfg, plane, cfg.dims(size, p).0, p, false);
        }
        if cfg.packed >= 24 {
            for i in 1..w * h {
                for p in [0, 2] {
                    planes[p][i] = planes[p][i].wrapping_sub(planes[1][i]) & 255;
                }
            }
        }
        let tail = cfg.depth.saturating_sub(14);
        self.visit(size, &mut planes, |p, v| {
            let (word, n) = self.tables[p].codes[(*v >> tail) as usize];
            writer.put(word, n);
            if tail > 0 {
                writer.put(u32::from(*v & 3), tail);
            }
            Ok(())
        })?;
        Ok(writer.finish())
    }

    pub(super) fn decode(&self, size: Size, packet: &[u8]) -> Result<Vec<u8>> {
        let (w, h) = size;
        let cfg = self.cfg;
        cfg.validate(size)?;
        if !packet.len().is_multiple_of(4) {
            return Err("HuffYUV 位流未按 32 位对齐".into());
        }
        let mut reader = Reader {
            data: packet.as_chunks::<4>().0.iter(),
            word: 0,
            bits: 0,
        };
        let mut planes: Vec<_> = (0..cfg.planes)
            .map(|p| {
                let (pw, ph) = cfg.dims(size, p);
                vec![0; pw * ph]
            })
            .collect();
        if cfg.packed != 0 {
            let initial = reader.peek().to_le_bytes();
            reader.skip(32)?;
            if cfg.packed >= 24 {
                for (p, plane) in planes.iter_mut().enumerate() {
                    plane[0] = u16::from(initial[4 - cfg.planes + p]);
                }
            } else {
                for (i, (p, k)) in [(0, 0), (1, 0), (0, 1), (2, 0)].into_iter().enumerate() {
                    planes[p][k] = u16::from(initial[i]);
                }
            }
        }
        let tail = cfg.depth.saturating_sub(14);
        self.visit(size, &mut planes, |p, v| {
            *v = self.tables[p].read(&mut reader)?;
            if tail > 0 {
                *v = (*v << tail) | ((reader.peek() >> (32 - tail)) as u16);
                reader.skip(tail)?;
            }
            Ok(())
        })?;
        if cfg.packed >= 24 {
            for i in 1..w * h {
                for p in [0, 2] {
                    planes[p][i] = planes[p][i].wrapping_add(planes[1][i]) & 255;
                }
            }
        }
        for (p, plane) in planes.iter_mut().enumerate() {
            transform(cfg, plane, cfg.dims(size, p).0, p, true);
        }
        let mut data = Vec::with_capacity(Format::parse(cfg.name)?.bytes(size)?);
        if cfg.packed >= 24 {
            for row in (0..h).rev() {
                for i in row * w..(row + 1) * w {
                    for plane in &planes {
                        data.push(plane[i] as u8);
                    }
                    if cfg.packed == 24 {
                        data.push(255);
                    }
                }
            }
        } else {
            for plane in planes {
                if cfg.depth == 8 {
                    data.extend(plane.into_iter().map(|v| v as u8));
                } else {
                    for v in plane {
                        data.extend(v.to_le_bytes());
                    }
                }
            }
        }
        Ok(data)
    }
}

// 逆序求残差，正序重建。平面预测先做垂直差再做水平差，跨行仍沿用末样本。
fn transform(cfg: Config, buf: &mut [u16], w: usize, plane: usize, decode: bool) {
    let mask = cfg.mask();
    let step = w * (1 + usize::from(cfg.interlaced));
    let skip = if cfg.packed == 0 {
        0
    } else if cfg.packed < 24 && plane == 0 {
        2
    } else {
        1
    };
    let warm = if cfg.packed == 0 {
        0
    } else if plane == 0 {
        4
    } else {
        2
    };
    if !decode && cfg.pred == 1 {
        for i in (step..buf.len()).rev() {
            buf[i] = buf[i].wrapping_sub(buf[i - step]) & mask;
        }
    }
    for k in skip..buf.len() {
        let i = if decode {
            k
        } else {
            buf.len() - 1 - (k - skip)
        };
        let left = if i == 0 { 0 } else { buf[i - 1] };
        let pred = if cfg.pred == 2 && i >= step + warm {
            let up = buf[i - step];
            let upper_left = if i == step {
                buf[0] & 255
            } else {
                buf[i - step - 1]
            };
            (left.wrapping_add(up).wrapping_sub(upper_left) & mask)
                .clamp(left.min(up), left.max(up))
        } else {
            left
        };
        buf[i] = if decode {
            buf[i].wrapping_add(pred)
        } else {
            buf[i].wrapping_sub(pred)
        } & mask;
    }
    if decode && cfg.pred == 1 {
        for i in step..buf.len() {
            buf[i] = buf[i].wrapping_add(buf[i - step]) & mask;
        }
    }
}
