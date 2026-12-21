"""POSIX smoke test: python3 tests/range_io.py [directory containing ffmpeg and ffprobe]."""
import json
from pathlib import Path
import resource
import signal
import struct
import subprocess
import sys
import tomllib

TESTS = Path(__file__).resolve().parent
BIN = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else TESTS.parent / 'target/release'
COMMON = ('-v error -protocol_whitelist pipe -format_whitelist '
          'mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,flv,mpegts,mpeg,ogg,yuv4mpegpipe '
          '-max_streams 8 -max_alloc 67108864 -max_pixels 9437184 -threads 1').split()
FIELDS = ('-show_entries stream=codec_type,codec_name,width,height,channels,bit_rate,nb_frames,'
          'avg_frame_rate,r_frame_rate:stream_disposition=attached_pic:format=duration '
          '-of json=compact=1 pipe:0').split()


def forbid_file_writes():
    resource.setrlimit(resource.RLIMIT_FSIZE, (0, 0))


def timeout(*_):
    raise TimeoutError('worker-range-v1 stalled')


def exchange(tool, args, data, *, reject=False):
    env = dict(FFMPEG_RS_RANGE_BYTES=str(len(data)), FFMPEG_RS_NETWORK='0',
               FFMPEG_RS_CPU_CORES='1', FFMPEG_RS_MEMORY_MB='512')
    probe = tool == 'ffprobe'
    output = bytearray()
    fetched = 0
    patched = False
    with subprocess.Popen([BIN / tool, *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL if reject else None, env=env,
                          preexec_fn=forbid_file_writes) as proc:
        signal.alarm(20)
        try:
            while frame := proc.stdout.read(13):
                kind, pos, n = struct.unpack('>cQI', frame)
                assert 0 < n <= 256 * 1024
                if kind == b'R':
                    assert pos + n <= len(data) and not (probe and output)
                    fetched += n
                    proc.stdin.write(data[pos:pos+n])
                    proc.stdin.flush()
                    continue
                if probe:
                    assert kind == b'J' and not output and pos == 0 and n <= 16384
                else:
                    assert kind == b'W'
                    if pos != len(output):
                        assert pos + n <= min(1024, len(output))
                        patched = True
                payload = proc.stdout.read(n)
                assert len(payload) == n
                output[pos:pos+n] = payload
            status = proc.wait()
        finally:
            signal.alarm(0)
            if proc.poll() is None:
                proc.kill()
    if reject:
        assert status > 0 and not output
        return
    assert status == 0 and fetched and output
    if probe:
        return json.loads(output), fetched
    assert patched, 'expected an MP4 mdat size backpatch'
    return output


def main():
    if not __debug__:
        raise SystemExit('run without -O')
    signal.signal(signal.SIGALRM, timeout)
    version = tomllib.loads((TESTS.parent / 'Cargo.toml').read_text())['package']['version']
    for tool in ('ffmpeg', 'ffprobe'):
        lines = subprocess.check_output([BIN / tool, '-version'], text=True, timeout=5).splitlines()
        assert lines[0] == f'{tool} version {version} (FFmpeg-rs)' and 'worker-range-v1' in lines, lines
    data = (TESTS / 'fixtures/av.mp4').read_bytes()
    for key, value in [('-protocol_whitelist', 'file'), ('-format_whitelist', 'matroska'),
                       ('-max_streams', '1'), ('-max_pixels', '16'), ('-max_alloc', '1024')]:
        args = COMMON.copy()
        args[args.index(key) + 1] = value
        exchange('ffprobe', args + FIELDS, data, reject=True)

    # Separate mdat and moov without moving any samples. Probing must skip the gap.
    pos = data.rindex(b'moov') - 4
    assert pos > data.index(b'mdat')
    gap = struct.pack('>I4s', 2**20, b'free') + bytes(2**20 - 8)
    padded = data[:pos] + gap + data[pos:]
    source, fetched = exchange('ffprobe', COMMON + FIELDS, padded)
    assert fetched < len(gap)
    args = (['-nostdin', '-y', '-xerror', '-filter_threads', '1'] + COMMON +
            ('-noautorotate -i pipe:0 -map 0:V:0 -map 0:a:0? -map_metadata -1 -map_chapters -1 '
             '-vsync 0 -enc_time_base:v -1 -pix_fmt yuv420p -c:v libx264 -preset veryfast -threads 1 '
             '-x264-params rc-lookahead=6:ref=2 -b:v 64k -c:a copy '
             f'-frames:v 864001 -t 7201 -fs {len(data)} -f mp4 pipe:1').split())
    result = exchange('ffmpeg', args, padded)
    assert len(result) < len(data)
    verified, _ = exchange('ffprobe', COMMON + FIELDS, result)
    assert abs(float(verified['format']['duration']) - float(source['format']['duration'])) <= .25
    assert [s['codec_name'] for s in verified['streams']] == ['h264', 'aac']
    for key in ('width', 'height', 'nb_frames'):
        assert source['streams'][0][key] == verified['streams'][0][key]
    print('worker-range-v1 OK', version, len(data), '->', len(result))


if __name__ == '__main__':
    main()
