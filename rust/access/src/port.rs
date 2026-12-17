//! 协议和格式按两份列表匹配。空指针视作空列表，大小写敏感。
#![forbid(unsafe_code)]

pub fn av_match_list(
    name: Option<&[u8]>,
    list: Option<&[u8]>,
    separator: std::ffi::c_char,
) -> std::ffi::c_int {
    let (Some(a), Some(b)) = (name, list) else {
        return 0;
    };
    let sep = separator;
    // 原循环从下标 1 开始检查分隔符，首字符也是分隔符时必须继续比较下一段。
    fn fields(mut s: &[u8], sep: u8) -> impl Iterator<Item = &[u8]> {
        std::iter::from_fn(move || {
            if s.is_empty() {
                return None;
            }
            let n = s[1..]
                .iter()
                .position(|&x| x == sep)
                .map_or(s.len(), |n| n + 1);
            let field = &s[..n];
            s = if s[0] == sep {
                &s[1..]
            } else {
                s.get(n + 1..).unwrap_or_default()
            };
            Some(field)
        })
    }
    i32::from(fields(a, sep as u8).any(|x| fields(b, sep as u8).any(|y| x == y)))
}
