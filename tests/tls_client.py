"""只在回环地址上测试 HTTPS。一次性证书仅传给测试子进程，不改系统证书库。"""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import ssl
import subprocess
import tempfile
from threading import Thread


def generate(root, name, host):
    # OpenSSL 仅用于测试时制作短期证书，媒体程序不调用它。
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True, timeout=20)

    openssl("req", "-newkey", "rsa:2048", "-nodes", "-x509", "-days", "1",
            "-keyout", f"{name}.key", "-out", f"{name}.pem", "-subj", f"/CN={name}",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-keyout", f"{name}-leaf.key",
            "-out", f"{name}.csr", "-subj", f"/CN={host}")
    extensions = root / "extensions.cnf"
    extensions.write_text("basicConstraints=critical,CA:FALSE\nkeyUsage=digitalSignature\n"
                          "extendedKeyUsage=serverAuth\nsubjectAltName=IP:" + host + "\n")
    openssl("x509", "-req", "-in", f"{name}.csr", "-CA", f"{name}.pem",
            "-CAkey", f"{name}.key", "-set_serial", "2", "-days", "1",
            "-out", f"{name}-leaf.pem", "-extfile", str(extensions))


class LocalServer(ThreadingHTTPServer):
    # 先记录 TCP 连接，再做 TLS 握手。区分默认禁网、证书拒绝和 HTTP 请求。
    def get_request(self):
        conn, address = super().get_request()
        self.connections += 1
        conn.settimeout(5)
        try:
            return self.context.wrap_socket(conn, server_side=True), address
        except OSError:
            conn.close()
            raise


class Sample(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.server.requests += 1
        self.send_response(200)
        self.send_header("Content-Type", "video/mp4")
        self.send_header("Content-Length", str(len(self.server.payload)))
        self.end_headers()
        self.wfile.write(self.server.payload)


def verify(probe, root, version, cert, trusted, enabled, success):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = context.maximum_version = version
    context.load_cert_chain(root / f"{cert}-leaf.pem", root / f"{cert}-leaf.key")
    with LocalServer(("127.0.0.1", 0), Sample) as server:
        server.context = context
        server.connections = 0
        server.requests = 0
        server.payload = Path("tests/fixtures/av.mp4").read_bytes()
        thread = Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            url = f"https://127.0.0.1:{server.server_port}/media.mp4"
            env = dict(os.environ, SSL_CERT_FILE=str(root / f"{trusted}.pem"),
                       SSL_CERT_DIR=str(root / "empty"))
            env.pop("FFMPEG_RS_NETWORK", None)
            if enabled:
                env["FFMPEG_RS_NETWORK"] = "1"
            result = subprocess.run([probe, "-v", "error", "-show_entries", "format=duration",
                                     "-of", "default=nw=1:nk=1", url], env=env,
                                    capture_output=True, timeout=15)
            if success:
                ok = (result.returncode == 0 and result.stdout.strip() == b"3.000000"
                      and not result.stderr and server.requests == 1)
            else:
                ok = result.returncode > 0 and server.requests == 0 and not result.stdout
                if enabled:
                    ok = ok and server.connections > 0
                else:
                    ok = ok and server.connections == 0 and b"FFMPEG_RS_NETWORK" in result.stderr
            if not ok:
                raise RuntimeError((version.name, cert, trusted, enabled, result.returncode,
                                    server.connections, server.requests, result.stdout[:100], result.stderr[:300]))
        finally:
            server.shutdown()
            thread.join(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--probe", type=Path, default=Path("target/release/ffprobe"))
    probe = parser.parse_args().probe.resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "empty").mkdir()
        generate(root, "loopback", "127.0.0.1")
        generate(root, "different", "127.0.0.2")
        for version in (ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3):
            verify(probe, root, version, "loopback", "loopback", True, True)
            verify(probe, root, version, "loopback", "loopback", False, False)
            verify(probe, root, version, "loopback", "different", True, False)
            verify(probe, root, version, "different", "different", True, False)
            print(version.name, "受信任证书、默认禁网、未知根证书及地址不匹配均通过")


if __name__ == "__main__":
    main()
