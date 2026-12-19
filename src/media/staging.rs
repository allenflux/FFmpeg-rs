// SPDX-License-Identifier: LGPL-2.1-or-later
//! 文件输出先写到目标文件系统上的匿名文件。强杀不会执行 Drop，
//! 所以在开始转码之前就去掉目录项，由内核在最后一个描述符关闭时释放空间。
use super::*;

pub(super) enum Staging {
    #[cfg(target_os = "linux")]
    Anonymous,
    Unlinked,
}

fn directory(path: &Path) -> io::Result<&Path> {
    match path.parent() {
        Some(dir) if dir.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(dir) => Ok(dir),
        None => Err(io::ErrorKind::InvalidInput.into()),
    }
}

// 只对自己独占创建的文件执行清理，绝不按后缀清扫目录。并发任务和旧输出均不受影响。
struct Pending(PathBuf);
impl Drop for Pending {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

impl Pending {
    fn create<T>(
        dir: &Path,
        mut create: impl FnMut(&Path) -> io::Result<T>,
    ) -> io::Result<(Self, T)> {
        for _ in 0..16 {
            let id = getrandom::u64().map_err(|_| io::Error::other("不能生成独占临时文件名"))?;
            let path = dir.join(format!(".ffmpeg-rs-{id:016x}.part"));
            match create(&path) {
                Ok(value) => return Ok((Self(path), value)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("无法分配独占临时文件"))
    }

    fn unlink(mut self) -> io::Result<()> {
        fs::remove_file(&self.0)?;
        self.0.clear();
        Ok(())
    }

    fn install(mut self, job: &Job) -> io::Result<()> {
        if job.overwrite {
            fs::rename(&self.0, &job.output)?;
            self.0.clear();
        } else {
            // 同一目录硬链接是原子的，若另一任务已发布，不能覆盖对方的输出。
            fs::hard_link(&self.0, &job.output)?;
        }
        Ok(())
    }
}

impl Staging {
    pub fn open(job: &Job) -> Result<(Self, File)> {
        if job.output.exists() {
            if !job.overwrite {
                return Err("输出已存在，覆盖需要 -y".into());
            }
            let dest = job.output.canonicalize()?;
            if std::iter::once(&job.input)
                .chain(job.extra_input.iter())
                .chain(job.more_inputs.iter().map(|m| &m.path))
                .any(|input| input.canonicalize().is_ok_and(|p| p == dest))
            {
                return Err("输入和输出不能是同一个文件".into());
            }
            if !job.output.is_file() {
                return Err("目标不是普通文件".into());
            }
        }
        let dir = directory(&job.output)?;
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Mode, OFlags, open};
            if let Ok(fd) = open(
                dir,
                OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o666),
            ) {
                return Ok((Self::Anonymous, File::from(fd)));
            }
        }
        let (path, file) = Pending::create(dir, |path| File::create_new(path))?;
        path.unlink()?;
        Ok((Self::Unlinked, file))
    }

    #[cfg(target_os = "linux")]
    fn materialize(&self, file: &File, path: &Path) -> io::Result<()> {
        use rustix::fs::{AtFlags, CWD, linkat};
        use std::os::fd::AsRawFd;
        if matches!(self, Self::Unlinked) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        // 无特权容器可能不允许 AT_EMPTY_PATH。只跟随当前进程持有的文件描述符。
        if let Err(e) = linkat(file, "", CWD, path, AtFlags::EMPTY_PATH) {
            if e == rustix::io::Errno::EXIST {
                return Err(e.into());
            }
            let source = format!("/proc/self/fd/{}", file.as_raw_fd());
            linkat(CWD, source, CWD, path, AtFlags::SYMLINK_FOLLOW)?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn materialize(&self, file: &File, path: &Path) -> io::Result<()> {
        use rustix::fs::{CWD, CloneFlags, fclonefileat};
        Ok(fclonefileat(file, CWD, path, CloneFlags::empty())?)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn materialize(&self, _: &File, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn publish(self, job: &Job, mut file: File) -> Result<()> {
        file.sync_all()?;
        // 新文件直接链接或克隆到最终路径。只有覆盖已有文件时才需一次同目录原子重命名。
        let dir = directory(&job.output)?;
        let result = match self.materialize(&file, &job.output) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && job.overwrite => {
                Pending::create(dir, |path| self.materialize(&file, path))
            }
            Err(e) => Err(e),
        };
        match result {
            Ok((pending, ())) => pending.install(job)?,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Unsupported
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::InvalidInput
                ) =>
            {
                // 不支持匿名文件重新链接或克隆的文件系统。仅在封装成功之后
                // 才做有界流式复制，并确保复制失败时原目标文件不变。
                let (pending, mut output) = Pending::create(dir, |path| File::create_new(path))?;
                file.rewind()?;
                let length = file.metadata()?.len();
                if io::copy(&mut file, &mut output)? != length {
                    return Err("临时文件复制不完整".into());
                }
                output.sync_all()?;
                drop(output);
                pending.install(job)?;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}
