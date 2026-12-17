//! 可寻址输入。网络默认禁用，流和播放列表受独立的落盘预算限制。
use crate::media::Result;
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek},
    path::Path,
};

pub(crate) fn network_enabled() -> bool {
    env::var("FFMPEG_RS_NETWORK").as_deref() == Ok("1")
}
fn spool(mut src: impl Read) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let cap = match env::var("FFMPEG_RS_SPOOL_MB") {
        Ok(value) => value.parse::<u64>()?,
        Err(env::VarError::NotPresent) => 256,
        Err(e) => return Err(e.into()),
    };
    if !(1..=65536).contains(&cap) {
        return Err("FFMPEG_RS_SPOOL_MB 超出 1..65536".into());
    }
    let cap = cap << 20;
    for i in 0..128 {
        let path = env::temp_dir().join(format!(".ffmpeg-rs-spool-{}-{i}", std::process::id()));
        let mut f = match File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        // 打开后立即移除目录项，任务取消或进程被终止也不会留下输入副本。
        fs::remove_file(path)?;
        if io::copy(&mut src.by_ref().take(cap + 1), &mut f)? > cap {
            return Err("流输入超出 FFMPEG_RS_SPOOL_MB".into());
        }
        f.rewind()?;
        return Ok(f);
    }
    Err("无法为输入分配临时文件".into())
}
fn local_playlist(path: &Path) -> Result<File> {
    let dir = path
        .canonicalize()?
        .parent()
        .ok_or("播放列表路径无效")?
        .to_owned();
    let mut text = String::new();
    File::open(path)?
        .take(1_048_577)
        .read_to_string(&mut text)?;
    if text.len() > 1_048_576
        || !text.trim_start().starts_with("#EXTM3U")
        || text.contains("#EXT-X-MAP")
        || text.contains("#EXT-X-KEY")
        || text.contains("#EXT-X-BYTERANGE")
    {
        return Err("只支持未加密的 TS 点播列表".into());
    }
    let mut names = Vec::new();
    for name in text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
    {
        let file = dir.join(name).canonicalize()?;
        if names.len() >= 16384
            || !file.starts_with(&dir)
            || !file.is_file()
            || !name.ends_with(".ts")
        {
            return Err("播放列表只允许同目录的本地 TS 片段".into());
        }
        names.push(file);
    }
    if names.is_empty() {
        return Err("空播放列表".into());
    }
    let mut iter = names.into_iter();
    let mut current = None;
    // 每次仅打开一个分片，避免大播放列表耗尽描述符。
    struct Chain<F>(F);
    impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for Chain<F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (self.0)(buf)
        }
    }
    spool(Chain(move |buf: &mut [u8]| {
        loop {
            if current.is_none() {
                let Some(next) = iter.next() else {
                    return Ok(0);
                };
                current = Some(File::open(next)?);
            }
            if let Some(f) = &mut current {
                let n = f.read(buf)?;
                if n != 0 || buf.is_empty() {
                    return Ok(n);
                }
            }
            current = None
        }
    }))
}
pub(crate) fn open(path: &Path) -> Result<File> {
    let label = path.to_str().unwrap_or_default();
    if rff_io::is_pipe(label) {
        return spool(io::stdin().lock());
    }
    if rff_io::is_url(label) || rff_io::is_udp(label) {
        if !network_enabled() {
            return Err("网络输入未启用，受信任的服务可设置 FFMPEG_RS_NETWORK=1".into());
        }
        let hls = label
            .split(['?', '#'])
            .next()
            .is_some_and(|p| p.ends_with(".m3u8"));
        return spool(if hls {
            rff_format_hls::open_input(label)?
        } else {
            rff_io::open(label)?
        });
    }
    let path = label.strip_prefix("file:").map_or(path, Path::new);
    if !path.metadata()?.is_file() {
        return Err("输入不是普通文件".into());
    }
    if path.extension().is_some_and(|s| s == "m3u8") {
        return local_playlist(path);
    }
    Ok(File::open(path)?)
}
