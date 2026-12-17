//! 直接回放 rust-anything 录下的原函数返回值。无需在测试机安装 C 参考库。
use ffmpeg_rs::{av_compare_mod, av_gcd, av_rescale, av_rescale_rnd, av_size_mult};
use serde_json::{Value, json};

#[test]
fn recorded_libavutil_cases() {
    let mut count = 0;
    for line in include_str!("../rust/avutil/cases.jsonl").lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let args = |index: usize| case["args"][index].as_i64().unwrap();
        let actual = match case["fn"].as_str().unwrap() {
            "av_gcd" => json!(av_gcd(args(0), args(1))),
            "av_rescale" => json!(av_rescale(args(0), args(1), args(2))),
            "av_rescale_rnd" => json!(av_rescale_rnd(args(0), args(1), args(2), args(3) as i32)),
            "av_compare_mod" => json!(av_compare_mod(
                args(0) as u64,
                args(1) as u64,
                args(2) as u64
            )),
            "av_size_mult" => {
                let mut value = args(2) as usize;
                // SAFETY: value 在调用期间由该函数独占。
                let result =
                    unsafe { av_size_mult(args(0) as usize, args(1) as usize, &mut value) };
                json!({"return":result,"r":value})
            }
            _ => panic!("无法识别录制函数"),
        };
        assert_eq!(actual, case["ok"], "{line}");
        count += 1;
    }
    assert_eq!(count, 1126);
}
