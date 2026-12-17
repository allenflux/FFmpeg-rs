use ffmpeg_rs::{limits, media};

fn main() {
    // SAFETY: 仅在独立命令的单线程入口设置，不改变调用动态库的宿主环境。
    unsafe {
        std::env::set_var("MP3_RESERVOIR", "0");
    }
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if let Err((status, message)) = limits::initialize()
        .map_err(|e| (1, e))
        .and_then(|()| media::run_cli(&args))
    {
        eprintln!("ffmpeg: {message}");
        std::process::exit(status);
    }
}
