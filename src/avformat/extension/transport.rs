//! RTP 等上层逐批送入 188 字节 TS。分 PID 保留尚未完整的 PES，分别限制流数、总量和单包长度。
use super::*;
#[derive(Default)]
struct Pes {
    data: Vec<u8>,
    pid: u16,
    stream: i32,
    cc: u8,
    lost: bool,
}
struct Ts {
    ctx: *mut Context,
    pmts: Vec<u16>,
    streams: Vec<Pes>,
    max: usize,
}
fn word(data: &[u8]) -> usize {
    usize::from(u16::from_be_bytes([data[0], data[1]]))
}
fn pid(data: &[u8]) -> u16 {
    word(data) as u16 & 0x1fff
}
fn stamp(data: &[u8]) -> i64 {
    i64::from(data[0] >> 1 & 7) << 30
        | (word(&data[1..]) as i64 >> 1) << 15
        | (word(&data[3..]) as i64 >> 1)
}
impl Ts {
    fn register(&mut self, id: u16, ty: u8) -> Result<(), i32> {
        if self.streams.iter().any(|p| p.pid == id) {
            return Ok(());
        }
        let (kind, codec) = match ty {
            1 => (0, 1),
            2 => (0, 2),
            0x10 => (0, 12),
            0x1b => (0, 27),
            0x24 => (0, 172),
            3 | 4 => (1, 86016),
            15 => (1, 86018),
            0x11 => (1, 86065),
            0x81 => (1, 86019),
            0x87 => (1, 86056),
            _ => return Ok(()),
        };
        if self.streams.len() >= 64 {
            return Err(ENOMEM);
        }
        self.streams.try_reserve(1).map_err(|_| ENOMEM)?;
        // SAFETY: 解析上下文的父对象在关闭之前保持有效，每个流由父对象持有。
        unsafe {
            let s = output::avformat_new_stream(self.ctx, null())
                .as_mut()
                .ok_or(ENOMEM)?;
            s.id = id.into();
            s.time_base = Ratio { num: 1, den: 90000 };
            s.pts_wrap_bits = 33;
            (*s.codecpar).codec_type = kind;
            (*s.codecpar).codec_id = codec;
            (*s.codecpar).codec_tag = ty.into();
            self.streams.push(Pes {
                pid: id,
                stream: s.index,
                ..Default::default()
            });
        }
        Ok(())
    }
    fn section(&mut self, id: u16, data: &[u8]) -> Result<(), i32> {
        let Some(table) = data.get(1 + usize::from(data[0])..) else {
            return Ok(());
        };
        if table.len() < 8 {
            return Ok(());
        }
        let end = 3 + (word(&table[1..]) & 4095);
        if end < 12 || end > table.len() {
            return Ok(());
        }
        let table = &table[..end - 4];
        if id == 0 && table[0] == 0 {
            for row in table[8..].as_chunks::<4>().0 {
                let p = pid(&row[2..]);
                if word(row) != 0 && !self.pmts.contains(&p) && self.pmts.len() < 64 {
                    self.pmts.push(p)
                }
            }
        } else if table[0] == 2 && table.len() >= 12 {
            let mut pos = 12 + (word(&table[10..]) & 4095);
            while pos + 5 <= table.len() {
                self.register(pid(&table[pos + 1..]), table[pos])?;
                pos += 5 + (word(&table[pos + 3..]) & 4095)
            }
        }
        Ok(())
    }
    fn feed(&mut self, block: &[u8], packet: &mut Packet) -> Result<bool, i32> {
        let id = pid(&block[1..]);
        if id == 8191 || block[3] & 0x10 == 0 || block[3] & 0xc0 != 0 {
            return Ok(false);
        }
        let start = block[1] & 64 != 0;
        let offset = if block[3] & 32 != 0 {
            5 + usize::from(block[4])
        } else {
            4
        };
        let Some(payload) = block.get(offset..).filter(|p| !p.is_empty()) else {
            return Ok(false);
        };
        if id == 0 || self.pmts.contains(&id) {
            if start {
                self.section(id, payload)?
            }
            return Ok(false);
        }
        if start && payload.starts_with(&[0, 0, 1]) && payload.len() >= 4 {
            match payload[3] {
                0xe0..=0xef => self.register(id, 2)?,
                0xc0..=0xdf => self.register(id, 3)?,
                _ => {}
            }
        }
        let total = self
            .streams
            .iter()
            .map(|p| p.data.capacity())
            .sum::<usize>();
        let Some(state) = self.streams.iter_mut().find(|p| p.pid == id) else {
            return Ok(false);
        };
        let mut complete = false;
        if start {
            if !state.data.is_empty() {
                complete = state.emit(packet)?;
            }
            state.lost = false;
        } else {
            if state.data.is_empty() {
                return Ok(false);
            }
            if block[3] & 15 == state.cc {
                return Ok(false);
            }
            if (state.cc + 1) & 15 != block[3] & 15 {
                state.lost = true
            }
        }
        state.cc = block[3] & 15;
        state.lost |= block[1] & 128 != 0;
        let len = state.data.len() + payload.len();
        let cap = state.data.capacity();
        if len > cap {
            let target = len.next_power_of_two().min(self.max.min(8 << 20));
            if target < len || total - cap + target > self.max {
                state.data = Vec::new();
                return if complete { Ok(true) } else { Err(ENOMEM) };
            }
            if state
                .data
                .try_reserve_exact(target - state.data.len())
                .is_err()
            {
                state.data = Vec::new();
                return if complete { Ok(true) } else { Err(ENOMEM) };
            }
        }
        state.data.extend_from_slice(payload);
        if !complete && len >= 6 {
            let size = word(&state.data[4..]);
            if size != 0 && len >= size + 6 {
                complete = state.emit(packet)?
            }
        }
        Ok(complete)
    }
}
impl Pes {
    fn emit(&mut self, packet: &mut Packet) -> Result<bool, i32> {
        let b = &self.data;
        if b.len() < 9 || !b.starts_with(&[0, 0, 1]) {
            self.data.clear();
            return Ok(false);
        }
        let size = word(&b[4..]);
        let end = if size == 0 {
            b.len()
        } else {
            b.len().min(size + 6)
        };
        let start = 9 + usize::from(b[8]);
        if start >= end {
            self.data.clear();
            return Ok(false);
        }
        // SAFETY: 输出包由调用者独占，数据在 av_new_packet 成功后才复制。不引用将被下一轮复用的 PES 缓冲。
        unsafe {
            let ret = av_new_packet(packet, (end - start) as i32);
            if ret < 0 {
                return Err(ret);
            }
            ptr::copy_nonoverlapping(b[start..].as_ptr(), packet.data, end - start);
        }
        packet.stream_index = self.stream;
        if self.lost || size != 0 && end < size + 6 {
            packet.flags |= 2
        }
        if b[7] & 128 != 0 && start >= 14 {
            packet.pts = stamp(&b[9..]);
            packet.dts = if b[7] & 64 != 0 && start >= 19 {
                stamp(&b[14..])
            } else {
                packet.pts
            };
        }
        self.data.clear();
        Ok(true)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_mpegts_parse_open(ctx: *mut Context) -> *mut Ts {
    if ctx.is_null() {
        return null_mut();
    }
    let max = (crate::limits::memory_bytes() / 8).min(32 << 20);
    if max < 188 {
        return null_mut();
    }
    let ts = av_mallocz(size_of::<Ts>()).cast::<Ts>();
    if !ts.is_null() {
        // SAFETY: 独占新分配且满足 Ts 对齐要求的内存。
        unsafe {
            ts.write(Ts {
                ctx,
                max,
                streams: Vec::new(),
                pmts: Vec::new(),
            })
        }
    }
    ts
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_mpegts_parse_packet(
    ts: *mut Ts,
    out: *mut Packet,
    buf: *const u8,
    len: i32,
) -> i32 {
    if ts.is_null() || out.is_null() || buf.is_null() || len < 188 {
        return INVALID;
    }
    // SAFETY: 上层分别提供独占解析器、空包和长度为 len 的只读输入。
    let (ts, pkt, bytes) = unsafe {
        (
            &mut *ts,
            &mut *out,
            std::slice::from_raw_parts(buf, len as usize),
        )
    };
    let mut pos = 0;
    while pos + 188 <= bytes.len() {
        if bytes[pos] != 0x47 {
            pos += 1;
            continue;
        }
        match ts.feed(&bytes[pos..pos + 188], pkt) {
            Ok(true) => return (pos + 188) as i32,
            Ok(false) => pos += 188,
            Err(code) => return code,
        }
    }
    INVALID
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_mpegts_parse_close(ts: *mut Ts) {
    if !ts.is_null() {
        // SAFETY: 仅接收 parse_open 返回的独占对象，先析构分 PID 缓冲再释放外层。
        unsafe {
            ptr::drop_in_place(ts);
            av_free(ts.cast())
        }
    }
}
