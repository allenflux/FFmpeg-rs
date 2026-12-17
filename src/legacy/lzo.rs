//! LZO1X 解码。显式跟踪剩余长度，即使输入截断也不会读取尾部填充。
struct Decoder<'a> {
    src: &'a [u8],
    dst: &'a mut [std::mem::MaybeUninit<u8>],
    pos: usize,
    error: i32,
    padding: bool,
}
impl Decoder<'_> {
    fn byte(&mut self) -> usize {
        if let Some((&x, tail)) = self.src.split_first() {
            self.src = tail;
            x as usize
        } else {
            // 模拟原接口约定的零填充，不对调用方提供的缓冲区做越界读取。
            self.padding = true;
            0
        }
    }
    fn length(&mut self, x: usize, mask: usize) -> usize {
        if x & mask != 0 {
            return x & mask;
        }
        let mut n = mask;
        loop {
            if self.src.is_empty() {
                self.error |= 1;
                return n + 1;
            }
            let b = self.byte();
            if b != 0 {
                return n + b;
            }
            if n >= i32::MAX as usize - 1000 {
                self.error |= 8;
                return n;
            }
            n += 255
        }
    }
    fn limit(&mut self, n: usize) -> usize {
        if n > self.dst.len() - self.pos {
            self.error |= 2;
            self.dst.len() - self.pos
        } else {
            n
        }
    }
    fn copy(&mut self, n: usize) {
        if self.padding || n > self.src.len() {
            self.error |= 1
        }
        let n = self.limit(n.min(self.src.len()));
        for (i, &b) in self.src[..n].iter().enumerate() {
            self.dst[self.pos + i].write(b);
        }
        self.src = &self.src[n..];
        self.pos += n
    }
    fn decode(&mut self) {
        let mut state = 0;
        let mut x = self.byte();
        if x > 17 {
            self.copy(x - 17);
            x = self.byte();
            if x < 16 {
                self.error |= 8
            }
        }
        if self.padding {
            self.error |= 1;
        }
        while self.error == 0 {
            let (len, back) = if x > 63 {
                ((x >> 5) - 1, (self.byte() << 3) + ((x >> 2) & 7) + 1)
            } else if x > 31 {
                let n = self.length(x, 31);
                x = self.byte();
                (n, (self.byte() << 6) + (x >> 2) + 1)
            } else if x > 15 {
                let n = self.length(x, 7);
                let base = 16384 + ((x & 8) << 11);
                x = self.byte();
                let back = base + (self.byte() << 6) + (x >> 2);
                if back == 16384 {
                    // 末尾标志缺少字节时禁止报告解码成功。
                    if n != 1 {
                        self.error |= 8
                    } else if self.padding {
                        self.error |= 1;
                    }
                    break;
                }
                (n, back)
            } else if state == 0 {
                let n = self.length(x, 15);
                self.copy(n + 3);
                x = self.byte();
                if x > 15 {
                    continue;
                }
                (1, 2049 + (self.byte() << 2) + (x >> 2))
            } else {
                (0, 1 + (self.byte() << 2) + (x >> 2))
            };
            if back > self.pos {
                self.error |= 4
            } else {
                let n = self.limit(len + 2);
                // 回溯区可能和输出重叠，按顺序传播已初始化的字节。
                for _ in 0..n {
                    self.dst[self.pos] = self.dst[self.pos - back];
                    self.pos += 1
                }
            }
            state = x & 3;
            self.copy(state);
            x = self.byte()
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_lzo1x_decode(
    out: *mut u8,
    olen: *mut i32,
    input: *const u8,
    ilen: *mut i32,
) -> i32 {
    if olen.is_null() || ilen.is_null() {
        return 8;
    }
    // SAFETY: 调用方给出独立输入、输出和两个剩余长度，输出区允许未初始化。
    unsafe {
        let flags =
            (i32::from(*olen <= 0 || out.is_null()) * 2) | i32::from(*ilen <= 0 || input.is_null());
        if flags != 0 {
            return flags;
        }
        let mut d = Decoder {
            src: std::slice::from_raw_parts(input, *ilen as usize),
            dst: std::slice::from_raw_parts_mut(out.cast(), *olen as usize),
            pos: 0,
            error: 0,
            padding: false,
        };
        d.decode();
        *ilen = d.src.len() as i32;
        *olen -= d.pos as i32;
        d.error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_marker_cannot_succeed_with_implicit_padding() {
        for marker in [&[17u8][..], &[17, 0][..], &[17, 0, 0][..]] {
            let mut input = vec![20, 65, 66, 67];
            input.extend_from_slice(marker);
            let mut dst = [std::mem::MaybeUninit::uninit(); 8];
            let mut d = Decoder {
                src: &input,
                dst: &mut dst,
                pos: 0,
                error: 0,
                padding: false,
            };
            d.decode();
            assert_eq!(d.pos, 3);
            assert_eq!(d.error, i32::from(marker.len() != 3));
        }
    }
}
