#!/usr/bin/env python3
"""anginx 演示后端 API 服务（Python 标准库，无第三方依赖）。

为 example/conf/nginx.conf 的 upstream api_backend 提供：
  GET|POST|... /api/echo        回显 method/path/query/headers/body
  GET        /api/stats         连接数/请求数计数（演示 upstream
                                keepalive 池的连接复用效果）
  POST       /api/stats/reset   计数清零
  GET        /api/chunked       chunked 流式响应（5 块 x 1KiB）
  GET        /api/data?bytes=N  确定性大数据量响应（bin/json 格式、可选
                                chunked 流式——数据量中继完整性/流控/gzip
                                测试，test.sh J 组）
  GET        /slow?ms=3000      睡眠（演示 proxy_read_timeout → 504）
  POST|...   /upload            回显 body 长度（配合 client_max_body_size）
  GET        /status/<code>     返回指定状态码（≥300 透传演示）

统计口径：connections = 接受的 TCP 连接数（keep-alive 多请求共享
一条连接时只 +1）；requests = 处理的 HTTP 请求数。
"""

import json
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

_lock = threading.Lock()
CONNECTIONS = 0
REQUESTS = 0

# request headers selected for echo (avoid leaking environment-related headers)
ECHO_HEADERS = (
    "host",
    "user-agent",
    "accept",
    "connection",
    "content-length",
    "content-type",
    "transfer-encoding",
    "accept-encoding",
)


class Handler(BaseHTTPRequestHandler):
    # HTTP/1.1 → keep-alive (the response must carry Content-Length — the base class satisfies)
    protocol_version = "HTTP/1.1"
    server_version = "demo-api/1.0"

    def log_message(self, fmt, *args):
        sys.stderr.write("%s - %s\n" % (self.address_string(), fmt % args))

    # ---- common responses ----

    def _json(self, status, obj, extra_headers=None):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        for k, v in (extra_headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def _read_body(self):
        te = (self.headers.get("Transfer-Encoding") or "").lower()
        if "chunked" in te:
            # manually decode chunked (demo chunked request-body pass-through/decoding)
            data = b""
            while True:
                line = self.rfile.readline().strip()
                try:
                    size = int(line.split(b";")[0], 16)
                except ValueError:
                    break
                if size == 0:
                    self.rfile.readline()  # trailing CRLF
                    break
                data += self.rfile.read(size)
                self.rfile.readline()  # inter-chunk CRLF
            return data
        length = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(length) if length else b""

    def _echo(self):
        global REQUESTS
        with _lock:
            REQUESTS += 1
        body = self._read_body()
        try:
            body_text = body.decode("utf-8")
        except UnicodeDecodeError:
            body_text = None
        self._json(
            200,
            {
                "method": self.command,
                "path": self.path,
                "headers": {k: v for k, v in self.headers.items() if k.lower() in ECHO_HEADERS},
                "body_len": len(body),
                "body": body_text,
            },
        )

    # ---- deterministic bulk payload (data-volume demos: relay integrity /
    #      flow-control / gzip checks — test.sh group J) ----
    #
    # Content is a fixed deterministic pattern so the test side can
    # regenerate the same bytes and compare sha256:
    #   format=bin  (default): 0..255 byte cycle, octet-stream
    #   format=json: {"size": n, "pad": "<printable 16-char cycle>"}
    # chunked=1 sends the payload as 64KiB chunked frames (streaming
    # relay path instead of Content-Length).
    DATA_MAX = 16 * 1024 * 1024

    def _data(self):
        global REQUESTS
        with _lock:
            REQUESTS += 1
        qs = self.path.split("?", 1)[1] if "?" in self.path else ""
        params = {}
        for kv in qs.split("&"):
            if "=" in kv:
                k, v = kv.split("=", 1)
                params[k] = v
        try:
            n = int(params.get("bytes", "65536"))
        except ValueError:
            return self._json(400, {"error": "bad bytes parameter"})
        if n <= 0 or n > self.DATA_MAX:
            return self._json(400, {"error": "bytes out of range (1..16MiB)"})
        fmt = params.get("format", "bin")
        if fmt == "json":
            unit = b"0123456789abcdef"
            pad = (unit * (n // len(unit) + 1))[:n].decode("ascii")
            body = json.dumps({"size": n, "pad": pad}).encode("utf-8")
            ctype = "application/json; charset=utf-8"
        elif fmt == "bin":
            unit = bytes(range(256))
            body = (unit * (n // 256 + 1))[:n]
            ctype = "application/octet-stream"
        else:
            return self._json(400, {"error": "format must be bin or json"})
        if params.get("chunked") == "1":
            # streaming mode: 64KiB chunked frames (no Content-Length)
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            step = 65536
            for i in range(0, len(body), step):
                c = body[i : i + step]
                self.wfile.write(b"%x\r\n" % len(c) + c + b"\r\n")
                self.wfile.flush()
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
            return
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_GET(self):
        global REQUESTS
        path = self.path.split("?", 1)[0]
        if path == "/api/echo":
            return self._echo()
        if path == "/api/stats":
            with _lock:
                conn, req = CONNECTIONS, REQUESTS
            return self._json(200, {"connections": conn, "requests": req})
        if path == "/api/chunked":
            with _lock:
                REQUESTS += 1
            # chunked streaming response (cf. the ngx_http_chunked_filter client framing)
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for i in range(5):
                chunk = bytes([65 + i]) * 1024
                self.wfile.write(b"%x\r\n" % len(chunk) + chunk + b"\r\n")
                self.wfile.flush()
                time.sleep(0.05)
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
            return
        if path == "/api/data":
            return self._data()
        if path == "/slow" or path.startswith("/slow/"):
            with _lock:
                REQUESTS += 1
            qs = self.path.split("?", 1)[1] if "?" in self.path else ""
            ms = 3000
            for kv in qs.split("&"):
                if kv.startswith("ms="):
                    try:
                        ms = max(0, int(kv[3:]))
                    except ValueError:
                        pass
            time.sleep(ms / 1000.0)
            return self._json(200, {"slept_ms": ms})
        m = re.fullmatch(r"/(api/)?status/(\d{3})", path)
        if m:
            with _lock:
                REQUESTS += 1
            code = int(m.group(2))
            return self._json(code, {"status": code, "note": "上游状态透传演示"})
        with _lock:
            REQUESTS += 1
        self._json(404, {"error": "not found", "path": path})

    def do_HEAD(self):
        # HEAD reuses the GET logic but writes no body (_json already checks command)
        self.do_GET()

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        if path == "/api/stats/reset":
            global CONNECTIONS, REQUESTS
            with _lock:
                CONNECTIONS = 0
                REQUESTS = 0
            return self._json(200, {"reset": True})
        return self._echo()

    def do_PUT(self):
        self._echo()

    def do_PATCH(self):
        self._echo()

    def do_DELETE(self):
        self._echo()


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def process_request(self, request, client_address):
        # +1 per accepted TCP connection (keep-alive reuse observation metric)
        global CONNECTIONS
        with _lock:
            CONNECTIONS += 1
        super().process_request(request, client_address)


def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 18082
    srv = Server(("127.0.0.1", port), Handler)
    print(f"demo api listening on 127.0.0.1:{port}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
