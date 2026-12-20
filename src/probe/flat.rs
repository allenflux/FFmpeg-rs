//! ffprobe 的 flat 输出。参考 fftools/textformat/tf_flat.c。
//! 数字按原类型输出；文件大小、时长等由 ffprobe 生成的字符串保留双引号。
use super::*;

impl Output {
    pub(super) fn flat_prefix(&self, name: &str, index: u64, mixed: bool) -> String {
        let sep = self.separator;
        let mut prefix = String::new();
        if !self.no_wrappers {
            if mixed {
                prefix.push_str("packets_and_frames");
            } else {
                prefix.push_str(name);
                prefix.push('s');
            }
            prefix.push(sep);
        }
        format!("{prefix}{name}{sep}{index}{sep}")
    }
}

fn field(out: &mut impl Write, prefix: &str, key: &str, v: &Value) -> io::Result<()> {
    let key: String = key
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                char::from(b)
            } else {
                '_'
            }
        })
        .collect();
    write!(out, "{prefix}{key}=")?;
    let text = match v {
        Value::Null
            if matches!(
                key.as_str(),
                "color_space" | "color_transfer" | "color_primaries" | "color_range"
            ) =>
        {
            "unknown"
        }
        Value::Null => "N/A",
        Value::String(t) => t,
        _ => return writeln!(out, "{v}"),
    };
    out.write_all(b"\"")?;
    for b in text.bytes() {
        match b {
            b'\n' => out.write_all(b"\\n")?,
            b'\r' => out.write_all(b"\\r")?,
            b'"' | b'\\' | b'$' | 96 => out.write_all(&[b'\\', b])?,
            _ => out.write_all(&[b])?,
        }
    }
    out.write_all(b"\"\n")
}

impl Row {
    pub(super) fn write_flat(
        &self,
        out: &mut impl Write,
        prefix: &str,
        fmt: &Output,
    ) -> io::Result<()> {
        let sep = fmt.separator;
        for &(key, ref v) in &self.0 {
            match v {
                Value::Object(fields) => {
                    let path = format!("{prefix}{key}{sep}");
                    if key == "disposition" {
                        for key in DISPOSITIONS {
                            if let Some(v) = fields.get(key) {
                                field(out, &path, key, v)?;
                            }
                        }
                    } else {
                        for (key, v) in fields {
                            field(out, &path, key, v)?;
                        }
                    }
                }
                Value::Array(list) if key == "side_data_list" => {
                    let lead = if fmt.no_wrappers {
                        prefix.to_owned()
                    } else {
                        format!("{prefix}{key}{sep}")
                    };
                    for (i, item) in list.iter().enumerate() {
                        let Some(fields) = item.as_object() else {
                            continue;
                        };
                        let path = format!("{lead}side_data{sep}{i}{sep}");
                        for &key in SIDE_ORDER {
                            if let Some(v) = fields.get(key) {
                                field(out, &path, key, v)?;
                            }
                        }
                        for (key, v) in fields {
                            if key != "__type" && !SIDE_ORDER.contains(&key.as_str()) {
                                field(out, &path, key, v)?;
                            }
                        }
                    }
                }
                _ => field(out, prefix, key, v)?,
            }
        }
        Ok(())
    }
}

impl Report {
    pub(super) fn write_flat(&self, opts: &Options, out: &mut impl Write) -> io::Result<()> {
        let fmt = &opts.output;
        for (name, nested) in [("program", &self.programs), ("stream_group", &self.groups)] {
            for (i, (row, members)) in nested.iter().enumerate() {
                let prefix = fmt.flat_prefix(name, i as u64, false);
                row.write_flat(out, &prefix, fmt)?;
                for (j, member) in members.iter().enumerate() {
                    let child = fmt.flat_prefix("stream", j as u64, false);
                    member.write_flat(out, &format!("{prefix}{child}"), fmt)?;
                }
            }
        }
        for (name, rows) in [("stream", &self.streams), ("chapter", &self.chapters)] {
            if name == "stream" && !opts.stream.enabled() {
                continue;
            }
            for (i, row) in rows.iter().enumerate() {
                row.write_flat(out, &fmt.flat_prefix(name, i as u64, false), fmt)?;
            }
        }
        for (name, row) in [
            (
                "format",
                self.format.as_ref().filter(|_| opts.format.enabled()),
            ),
            ("error", self.error.as_ref()),
        ] {
            if let Some(row) = row {
                row.write_flat(out, &format!("{name}{}", fmt.separator), fmt)?;
            }
        }
        Ok(())
    }
}
