// SPDX-License-Identifier: LGPL-2.1-or-later
//! pos 是后端的物理位置。读模式减去尚未消费的字节，写模式加上尚未提交的字节，
//! 才得到 avio_tell 的逻辑位置。自定义回调沿用调用方提供的缓冲区。
use super::*;

impl Avio {
    pub(super) fn used(&self) -> usize {
        self.ptr.addr().saturating_sub(self.buffer.addr())
    }
    fn remaining(&self) -> usize {
        self.end.addr().saturating_sub(self.ptr.addr())
    }
    pub(super) fn filled(&self) -> usize {
        self.used()
            .max(self.ptr_max.addr().saturating_sub(self.buffer.addr()))
    }
    pub(super) fn tell(&self) -> i64 {
        if self.write_flag != 0 {
            self.pos.saturating_add(self.used() as i64)
        } else {
            self.pos
                .saturating_sub(self.remaining() as i64)
                .saturating_sub(self.replay_left as i64)
        }
    }
    pub(super) fn reset_input(&mut self) {
        self.ptr = self.buffer;
        self.end = self.buffer;
        self.ptr_max = self.buffer;
        self.replay.clear();
        self.replay_left = 0;
    }
    fn capacity(&self) -> io::Result<usize> {
        let n =
            usize::try_from(self.buffer_size).map_err(|_| io::Error::from_raw_os_error(-EINVAL))?;
        if (n != 0 && self.buffer.is_null())
            || (!self.owned.is_empty()
                && (!ptr::eq(self.buffer, self.owned.as_ptr()) || n > self.owned.len()))
            || self.ptr.addr() < self.buffer.addr()
            || self.ptr.addr() > self.end.addr()
            || self.end.addr() - self.buffer.addr() > n
            || self.filled() > n
        {
            return Err(io::Error::from_raw_os_error(-EINVAL));
        }
        Ok(n)
    }

    pub(super) fn refill(&mut self) -> io::Result<usize> {
        if self.eof != 0 || self.write_flag != 0 {
            return Ok(0);
        }
        let cap = self.capacity()?;
        if cap == 0 || (self.read_packet.is_none() && matches!(self.storage, Storage::Callback)) {
            self.eof = 1;
            return Ok(0);
        }
        // SAFETY: 缓冲区由本对象持有或由调用方提供，容量已在上面检查，后端不持有其切片。
        let dst = unsafe { std::slice::from_raw_parts_mut(self.buffer, cap) };
        let n = self.read_direct(dst)?;
        // EOF 必须保留原来的窗口，允许上层向回定位后继续读。
        if n > 0 {
            self.ptr = self.buffer;
            self.end = self.buffer.wrapping_add(n);
        }
        Ok(n)
    }

    pub(super) fn read_some(&mut self, dst: &mut [u8], partial: bool) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        if self.write_flag != 0 {
            return self.read_direct(dst);
        }
        let cap = self.capacity()?;
        if self.replay_left != 0 {
            let n = dst.len().min(self.replay_left);
            for v in &mut dst[..n] {
                self.replay_left -= 1;
                *v = self.replay[self.replay_left];
            }
            return Ok(n);
        }
        self.replay.clear();
        if self.remaining() == 0 {
            let fixed = matches!(self.storage, Storage::Callback) && self.read_packet.is_none();
            if !fixed && (cap == 0 || (!partial && (dst.len() > cap || self.direct != 0))) {
                let n = self.read_direct(dst)?;
                if n != 0 {
                    self.reset_input();
                }
                return Ok(n);
            }
            if self.refill()? == 0 {
                return Ok(0);
            }
        }
        let n = dst.len().min(self.remaining());
        // SAFETY: 有效区间在公开缓冲区内，目标切片可容纳 n 字节。允许区域有重叠。
        unsafe { ptr::copy(self.ptr, dst.as_mut_ptr(), n) };
        self.ptr = self.ptr.wrapping_add(n);
        Ok(n)
    }

    fn commit(&mut self, restore: bool) -> io::Result<()> {
        self.capacity()?;
        if self.write_flag == 0 {
            self.reset_input();
            return Ok(());
        }
        let len = self.filled();
        let offset = self.used();
        self.ptr = self.buffer;
        self.ptr_max = self.buffer;
        if len == 0 {
            return Ok(());
        }
        if self.error < 0 {
            self.pos = self.pos.saturating_add(len as i64);
            return Ok(());
        }
        // SAFETY: len 不超过缓冲区容量，且仅包含写入或回填过的数据。
        let mut bytes = unsafe { std::slice::from_raw_parts(self.buffer, len) };
        while !bytes.is_empty() {
            let n = self.write_direct(bytes)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        if restore && offset < len {
            let pos = self.pos.saturating_sub((len - offset) as i64);
            self.seek_direct(SeekFrom::Start(pos as u64))?;
        }
        Ok(())
    }

    pub(super) fn reposition(&mut self, at: i64, short: bool) -> io::Result<u64> {
        if at < 0 {
            return Err(io::Error::from_raw_os_error(-EINVAL));
        }
        self.capacity()?;
        let write = self.write_flag != 0;
        // 无法回退的输入也允许在刚探测的字节区间内定位。保留已经消费的前缀，
        // 直到读请求跨出探测窗口，避免读取签名后再从文件头解封装时丢失数据。
        if !write && !self.replay.is_empty() {
            let end = self.pos.saturating_sub(self.remaining() as i64);
            if at >= end.saturating_sub(self.replay.len() as i64) && at <= end {
                self.replay_left = (end - at) as usize;
                self.eof = 0;
                return Ok(at as u64);
            }
            if at > end && short && self.seekable == 0 {
                self.replay.clear();
                self.replay_left = 0;
            }
        }
        let start = self.tell().saturating_sub(self.used() as i64);
        let size = if write {
            self.filled()
        } else {
            self.used() + self.remaining()
        };
        let relative = at.saturating_sub(start);
        if relative >= 0 && (self.direct == 0 || self.seekable == 0) && self.replay.is_empty() {
            if relative as u64 <= size as u64 {
                if write {
                    self.ptr_max = self.buffer.wrapping_add(size);
                }
                self.ptr = self.buffer.wrapping_add(relative as usize);
                self.eof = 0;
                return Ok(at as u64);
            }
            if !write && short && (self.seekable == 0 || relative <= size as i64 + 32768) {
                while self.pos < at {
                    if self.refill()? == 0 {
                        return Err(io::Error::from_raw_os_error(-EOF));
                    }
                }
                let back = (self.pos - at) as usize;
                if back > self.remaining() {
                    return Err(io::Error::from_raw_os_error(-EINVAL));
                }
                self.ptr = self.end.wrapping_sub(back);
                self.eof = 0;
                return Ok(at as u64);
            }
        }
        if write {
            self.commit(false)?;
        }
        if self.seekable == 0 && self.seek.is_none() {
            return Err(io::Error::from_raw_os_error(32));
        }
        let pos = self.seek_direct(SeekFrom::Start(at as u64))?;
        if !write {
            self.reset_input();
        }
        Ok(pos)
    }
}

impl Read for Avio {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.read_some(buf, false) {
            Err(e) => {
                self.eof = 1;
                self.error = io_error(e);
                Err(io::Error::from_raw_os_error(self.error.saturating_neg()))
            }
            other => other,
        }
    }
}

impl Write for Avio {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        let capacity = self.capacity()?;
        if self.write_flag == 0 || capacity == 0 || self.direct != 0 {
            if self.write_flag != 0 {
                self.commit(true)?;
            }
            return self.write_direct(src);
        }
        let n = src.len().min(self.remaining());
        if n == 0 && !src.is_empty() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        // SAFETY: n 不超过源和目标的有效范围。上层可以用同一缓冲区中的已有数据回填。
        unsafe { ptr::copy(src.as_ptr(), self.ptr, n) };
        self.ptr = self.ptr.wrapping_add(n);
        if self.ptr == self.end {
            self.commit(false)?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.commit(true)?;
        if let Storage::File(f) = &mut self.storage {
            f.flush()?;
        }
        if self.error < 0 {
            return Err(self.fail(self.error));
        }
        Ok(())
    }
}

impl Seek for Avio {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Current(0) => return Ok(self.tell() as u64),
            SeekFrom::Start(n) => i64::try_from(n).ok(),
            SeekFrom::Current(n) => self.tell().checked_add(n),
            SeekFrom::End(n) => i64::try_from(self.size()?)
                .ok()
                .and_then(|v| v.checked_add(n)),
        }
        .ok_or_else(|| io::Error::from_raw_os_error(-EINVAL))?;
        self.reposition(pos, false)
    }
}
