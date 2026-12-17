// SPDX-License-Identifier: LGPL-2.1-or-later
//! 输入列表的公开布局、所有权和选项字典处理。与 libavformat 的 demux.c、avio.c 对照。
use super::*;
use crate::access;
use crate::dict::{Dict, av_dict_copy, av_dict_free, av_dict_iterate, av_dict_set};

pub(super) const NO_PROTOCOL: i32 = -i32::from_le_bytes(*b"\xf8PRO");

/// 在已识别的协议上先检查列表。尚未支持的打开方式由相应入口单独返回错误。
pub(super) fn known(path: &Path) -> bool {
    matches!(
        access::protocol(path),
        "file" | "pipe" | "tcp" | "udp" | "http" | "https"
    )
}

/// C 接口允许直接通过 av_strdup 写入列表。上下文和底层 IO 各自持有一份。
#[repr(transparent)]
#[derive(Default)]
pub(super) struct Field(*mut c_char);

impl Drop for Field {
    fn drop(&mut self) {
        // SAFETY: 和 av_opt_free 一样，字符串由本库的分配器创建，空指针也可释放。
        unsafe { av_free(self.0.cast()) }
    }
}

impl Field {
    fn value(&self) -> Option<&CStr> {
        if self.0.is_null() {
            None
        } else {
            // SAFETY: 字段归上下文所有，借用期间不执行选项写操作。
            Some(unsafe { CStr::from_ptr(self.0) })
        }
    }

    fn text(&self) -> Result<Option<&str>, i32> {
        self.value()
            .map(CStr::to_str)
            .transpose()
            .map_err(|_| EINVAL)
    }

    fn set(&mut self, value: &CStr) -> Result<(), i32> {
        // SAFETY: 先完整复制再释放原值，保留未设置和空字符串之间的区别。
        let copy = unsafe { crate::avutil::av_strdup(value.as_ptr()) };
        if copy.is_null() {
            return Err(ENOMEM);
        }
        *self = Self(copy);
        Ok(())
    }

    pub(super) fn check_format(&self, name: &str) -> Result<(), i32> {
        if self
            .text()?
            .is_some_and(|s| !access::matches(access::aliases(name), s))
        {
            return Err(EINVAL);
        }
        Ok(())
    }
}

#[repr(C)]
#[derive(Default)]
pub(super) struct Protocols {
    allow: Field,
    deny: Field,
}

impl Protocols {
    pub(super) fn inherit(&mut self, src: &Self) -> Result<(), i32> {
        for (dst, from) in [(&mut self.allow, &src.allow), (&mut self.deny, &src.deny)] {
            if dst.0.is_null()
                && let Some(value) = from.value()
            {
                dst.set(value)?;
            }
        }
        Ok(())
    }

    /// 必须在创建、截断文件、连接网络或处理播放列表之前完成。
    pub(super) fn check(&mut self, path: &Path) -> Result<(), i32> {
        let proto = access::protocol(path);
        access::check_protocol(path, self.allow.text()?, self.deny.text()?).map_err(io_error)?;
        if self.allow.0.is_null() {
            let default = match proto {
                "file" => c"file,crypto,data",
                "pipe" => c"crypto,data",
                "http" => c"http,https,tls,rtp,tcp,udp,crypto,httpproxy,data",
                "https" => c"http,https,tls,rtp,tcp,udp,crypto,httpproxy",
                _ => return Ok(()),
            };
            self.allow.set(default)?;
        }
        Ok(())
    }

    /// 不在遍历时修改原字典。上游保留未知键、重复项及它们的相对次序。
    pub(super) unsafe fn apply(
        &mut self,
        mut format: Option<(&mut Field, &mut i32, &mut i32)>,
        options: *mut *mut c_void,
    ) -> Result<Remaining, i32> {
        let mut remaining = Remaining(null_mut());
        // SAFETY: 由上层传入有效的 AVDictionary ** 或空指针，临时字典独立分配。
        unsafe {
            let Some(&dict) = options.cast::<*mut Dict>().as_ref() else {
                return Ok(remaining);
            };
            // avformat_open_input 先复制输入字典，同名键按 av_dict_copy(..., 0)
            // 合并。avio_open2 直接处理原字典，未消费的重复键须保留。
            let mut snapshot = Remaining(null_mut());
            let dict = if format.is_some() {
                let ret = av_dict_copy(&mut snapshot.0, dict, 0);
                if ret < 0 {
                    return Err(ret);
                }
                snapshot.0
            } else {
                dict
            };
            let mut prev = ptr::null();
            while let Some(entry) = av_dict_iterate(dict, prev).as_ref() {
                let value = CStr::from_ptr(entry.value);
                match (CStr::from_ptr(entry.key).to_bytes(), format.as_mut()) {
                    (b"protocol_whitelist", _) => self.allow.set(value)?,
                    (b"protocol_blacklist", _) => self.deny.set(value)?,
                    (b"format_whitelist", Some((field, _, _))) => field.set(value)?,
                    (b"seek_flags", Some((_, _, flags))) => {
                        **flags = seek::parse(value.to_str().map_err(|_| EINVAL)?, **flags)?;
                    }
                    (b"max_streams", Some((_, limit, _))) => {
                        **limit = access::max_streams(value.to_str().map_err(|_| EINVAL)?)?;
                    }
                    _ => {
                        const AV_DICT_MULTIKEY: i32 = 64;
                        let ret =
                            av_dict_set(&mut remaining.0, entry.key, entry.value, AV_DICT_MULTIKEY);
                        if ret < 0 {
                            return Err(ret);
                        }
                    }
                }
                prev = entry;
            }
        }
        Ok(remaining)
    }
}

pub(super) struct Remaining(*mut Dict);

impl Remaining {
    /// avformat_open_input 成功后才替换字典，avio_open2 在尝试打开协议前就替换。
    pub(super) unsafe fn commit(mut self, options: *mut *mut c_void) -> Self {
        // SAFETY: 调用方独占同一个字典槽位，交换后由析构器释放原字典。
        if let Some(slot) = unsafe { options.cast::<*mut Dict>().as_mut() } {
            std::mem::swap(slot, &mut self.0);
        }
        self
    }
}

impl Drop for Remaining {
    fn drop(&mut self) {
        // SAFETY: 临时字典从未交给调用方，或交换后持有原字典。
        unsafe { av_dict_free(&mut self.0) }
    }
}

// 公开 AVOption 的描述符，偏移使用实际字段计算，避免和上下文布局脱节。
#[repr(C)]
pub(super) struct OptionDesc {
    name: *const c_char,
    help: *const c_char,
    offset: i32,
    kind: i32,
    default_value: i64,
    min: f64,
    max: f64,
    flags: i32,
    unit: *const c_char,
}

// SAFETY: 所有指针指向静态常量或为空，表只读。
unsafe impl Sync for OptionDesc {}

const fn option(name: &'static CStr, help: &'static CStr, offset: usize) -> OptionDesc {
    OptionDesc {
        name: name.as_ptr(),
        help: help.as_ptr(),
        offset: offset as i32,
        kind: 6, // AV_OPT_TYPE_STRING
        default_value: 0,
        min: 0.,
        max: 0.,
        flags: 2, // AV_OPT_FLAG_DECODING_PARAM
        unit: ptr::null(),
    }
}

pub(super) static OPTIONS: [OptionDesc; 8] = [
    option(
        c"format_whitelist",
        c"List of demuxers that are allowed to be used",
        std::mem::offset_of!(Context, format_whitelist),
    ),
    option(
        c"protocol_whitelist",
        c"List of protocols that are allowed to be used",
        std::mem::offset_of!(Context, protocols.allow),
    ),
    option(
        c"protocol_blacklist",
        c"List of protocols that are not allowed to be used",
        std::mem::offset_of!(Context, protocols.deny),
    ),
    OptionDesc {
        kind: 2, // AV_OPT_TYPE_INT
        default_value: access::DEFAULT_MAX_STREAMS as i64,
        max: i32::MAX as f64,
        ..option(
            c"max_streams",
            c"maximum number of streams",
            std::mem::offset_of!(Context, max_streams),
        )
    },
    OptionDesc {
        kind: 1, // AV_OPT_TYPE_FLAGS
        unit: c"seek_flags".as_ptr(),
        max: i32::MAX as f64,
        ..option(
            c"seek_flags",
            c"flags added to every seek",
            std::mem::offset_of!(Context, seek_flags),
        )
    },
    OptionDesc {
        kind: 11, // AV_OPT_TYPE_CONST
        unit: c"seek_flags".as_ptr(),
        default_value: 4,
        min: i32::MIN as f64,
        max: i32::MAX as f64,
        ..option(
            c"any",
            c"allow seeking to non-keyframes on demuxer level when supported",
            0,
        )
    },
    OptionDesc {
        kind: 11,
        unit: c"seek_flags".as_ptr(),
        default_value: seek::PREROLL as i64,
        min: i32::MIN as f64,
        max: i32::MAX as f64,
        ..option(
            c"preroll",
            c"move the target of a seek back by the audio pre-roll, for decoding",
            0,
        )
    },
    // SAFETY: 空名称终止表，仅含整数、浮点数和可空指针。
    unsafe { std::mem::zeroed() },
];

const _: () = {
    assert!(size_of::<OptionDesc>() == 64);
    assert!(std::mem::offset_of!(Context, max_streams) == 236);
    assert!(std::mem::offset_of!(Context, format_whitelist) == 344);
    assert!(std::mem::offset_of!(Context, protocols.allow) == 352);
    assert!(std::mem::offset_of!(Context, protocols.deny) == 360);
};

#[cfg(test)]
mod tests {
    use crate::access::{check_protocol, check_source, is_playlist, protocol};
    use std::path::Path;

    #[test]
    fn rejected_url_cannot_be_opened_as_a_local_file() {
        for url in [
            "tcp:input",
            "tcp://127.0.0.1:0",
            "https:input",
            "fd:5",
            "pipe:9",
        ] {
            let path = Path::new(url);
            assert_ne!(protocol(path), "file");
            assert!(check_source(path).is_err());
        }
        assert!(check_protocol(Path::new("dir:a/file"), Some("file,pipe"), None).is_err());
        for path in ["pipe:0", "file:tcp:input", "dir/a:b"] {
            assert!(check_protocol(Path::new(path), Some("file,pipe"), None).is_ok());
        }
    }

    #[test]
    fn network_playlists_require_nested_protocol_checks() {
        assert!(is_playlist(Path::new("https://example.invalid/a.m3u8?v=1")));
        assert!(!is_playlist(Path::new("file:a.m3u8?v=1")));
        assert!(!is_playlist(Path::new("file:.m3u8")));
        assert!(is_playlist(Path::new("file:a.m3u8")));
        let udp = Path::new("udp://127.0.0.1:0/a.m3u8");
        assert!(check_protocol(udp, Some("udp"), None).is_err());
        assert!(check_protocol(udp, None, Some("file")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_keep_their_protocol_and_playlist_suffix() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let path = Path::new(OsStr::from_bytes(b"udp:\xff.m3u8"));
        assert_eq!(protocol(path), "udp");
        assert!(check_source(path).is_err());
        let path = Path::new(OsStr::from_bytes(b"dir/\xff.m3u8"));
        assert_eq!(protocol(path), "file");
        assert!(is_playlist(path));
    }
}
