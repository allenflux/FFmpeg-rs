//! NTSC 丢帧时间码。每逢整十分钟保留帧号，其他分钟跳过前两个帧号（60 帧则跳过四个）。
#![forbid(unsafe_code)]
pub fn av_timecode_adjust_ntsc_framenum2(framenum: i32, fps: i32) -> i32 {
    if fps == 0 || fps % 30 != 0 {
        return framenum;
    }
    let drop = fps / 30 * 2;
    let cycle = (fps / 30).wrapping_mul(17982);
    if cycle / 10 == 0 {
        return framenum;
    }
    let d = framenum.wrapping_div(cycle);
    let m = framenum.wrapping_rem(cycle);
    framenum
        .wrapping_add(9i32.wrapping_mul(drop).wrapping_mul(d))
        .wrapping_add(drop.wrapping_mul(m.wrapping_sub(drop).wrapping_div(cycle / 10)))
}
#[cfg(test)]
mod tests {
    #[test]
    fn minute_boundary() {
        let adjust = super::av_timecode_adjust_ntsc_framenum2;
        assert_eq!(adjust(1799, 30), 1799);
        assert_eq!(adjust(1800, 30), 1802);
        assert_eq!(adjust(17982, 30), 18000);
        assert_eq!(adjust(3600, 60), 3604);
    }
}
