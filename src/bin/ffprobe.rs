use ffmpeg_rs::{limits, probe};

fn main() {
    if let Err(message) = limits::initialize() {
        eprintln!("ffprobe: {message}");
        std::process::exit(1);
    }
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "-version") {
        println!("ffprobe version {} (FFmpeg-rs)", env!("CARGO_PKG_VERSION"));
        println!("worker-range-v1");
    } else if args.iter().any(|arg| arg == "-h" || arg == "-help") {
        println!(
            "ffprobe [-v error] [-select_streams v:0] [-show_streams] [-show_format] [-show_entries format=duration] [-of json] INPUT"
        );
    } else {
        std::process::exit(probe::run(&args));
    }
}
