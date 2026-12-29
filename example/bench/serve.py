#!/usr/bin/env python3
"""anginx vs nginx 可视化压测组件（Python 标准库，无第三方依赖）。

自带控制面服务器（默认 127.0.0.1:18090）：托管仪表盘页面（www/），
编排 ab 压测轮次对两个被测服务器（nginx-test :18091 / anginx-test
:18092，代理场景另起静态 origin :18093）施压，实时流式输出压测
过程，返回带中位数/比值/对比图表的压测结果。

接口（仪表盘挂载于 /bench/——静态资产托管自 example/www/bench/，
与演示站集成时由 anginx 直接托管同一目录）：
  GET  /               → 302 /bench/
  GET  /bench/…        仪表盘页面 + 静态资产
  GET  /api/status     工具/被测二进制可用性、钉核方案、忙碌标志
  POST /api/run        启动压测 {scenarios, concurrency, requests,
                       rounds, warmup, pin}（运行中再启 → 409）
  GET  /api/progress   实时进度（phase / 步骤 / 已用时）
  GET  /api/results    最近一次（或进行中）结果：逐轮值 + 中位数 + 比值
  POST /api/stop       停被测服务器（结果保留，便于再压测）
  POST /api/abort      中止进行中的压测（杀 ab 子进程，保留部分结果）

演示站集成：anginx 托管 /bench/ 静态页并经 `location /bench/api/`
前缀替换代理到本控制面（/bench/api/* → :18090/api/*）——本控制面
同时接受两种路径形状，同一份仪表盘 JS（相对 API 路径）两种挂载
通用。

运行产物在 example/bench/run/（生成的配置、测试资产、pid/日志、
results.json）——已 gitignore，按需重新生成。方法学对齐
scripts/bench-m9.sh：钉核（taskset）、足量预热、合理性过滤
（时钟回拨负值 → 有界重试）、场景间冷却、多轮中位数 + CV%。

启动：python3 example/bench/serve.py [端口]，浏览器打开打印的
地址（/bench/）；Ctrl-C 退出（自动清理被测服务器）。
"""

import atexit
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent  # example/bench
ROOT = HERE.parent.parent               # repo root
RUN = HERE / "run"
ASSETS = RUN / "www"                # generated bench test assets (hello/big)
SITE_WWW = HERE.parent / "www"      # example/www — demo site root (dashboard under bench/)
LOGS = RUN / "logs"

PORT_DASH = int(sys.argv[1]) if len(sys.argv) > 1 else 18090
PORT_NGX = 18091
PORT_OUR = 18092
PORT_ORIGIN = 18093

NGINX_BIN = ROOT / "vendor" / "nginx-1.27.4" / "objs" / "nginx"
ANGINX_BIN = ROOT / "target" / "release" / "anginx"

# scenario table (mirrors scripts/bench-m9.sh scenarios A/B/C/D at demo scale)
SCENARIOS = [
    {
        "id": "small-noka",
        "label": "静态小文件（无 keep-alive）",
        "path": "/hello.txt",
        "keepalive": False,
        "warmup_n": 2000,
    },
    {
        "id": "small-ka",
        "label": "静态小文件（keep-alive）",
        "path": "/hello.txt",
        "keepalive": True,
        "warmup_n": 2000,
    },
    {
        "id": "large",
        "label": "静态大文件 1 MiB",
        "path": "/big.bin",
        "keepalive": False,
        "warmup_n": 200,
    },
    {
        "id": "proxy-ka",
        "label": "代理小文件（keep-alive，经 origin）",
        "path": "/p/hello.txt",
        "keepalive": True,
        "warmup_n": 1000,
    },
]
SCENARIO_IDS = [s["id"] for s in SCENARIOS]

# ---- shared state (engine thread writes, HTTP handlers read) ----

_lock = threading.Lock()
_ABORT = threading.Event()  # set by POST /api/abort — engine + ab wait loops observe it
STATE = {
    "phase": "idle",  # idle | preparing | warming | running | done | aborted | error
    "message": "",
    "step": 0,
    "step_total": 0,
    "started": 0.0,
    "elapsed": 0.0,
    "params": None,
    "results": None,
}
SERVERS = {}  # role → (Popen or None, pidfile path or None, stderr log handle)


def log(msg):
    sys.stderr.write("[bench] %s\n" % msg)
    sys.stderr.flush()


# ---- tool resolution / pinning ----


def resolve_ab():
    """ab binary + environment (AB= override, LD_LIBRARY_PATH passthrough —
    root-less deb extractions need their lib dir exported, cf. bench-m9.sh).
    Resolution order: AB= → PATH → the local root-less extraction layout
    (/tmp/ab-local) used on hosts without apache2-utils installed."""
    path = os.environ.get("AB") or shutil.which("ab")
    ld_default = Path("/tmp/ab-local/extracted/usr/lib/x86_64-linux-gnu")
    if not path:
        fallback = Path("/tmp/ab-local/extracted/usr/bin/ab")
        if fallback.exists():
            path = str(fallback)
    if not path:
        return None, {}
    env = dict(os.environ)
    ld = os.environ.get("LD_LIBRARY_PATH")
    if not ld and ld_default.is_dir():
        env["LD_LIBRARY_PATH"] = str(ld_default)
    return path, env


def pin_plan(want):
    """CPU pinning plan (cf. bench-m9.sh auto-plan): server 0-3 / origin 4-7 /
    ab 8-11 on ≥12 CPUs; ab shares the origin set on 8-11; skipped below 8."""
    nproc = os.cpu_count() or 1
    have = shutil.which("taskset") is not None
    if not want or not have or nproc < 8:
        return {"server": None, "origin": None, "ab": None, "skipped": True,
                "reason": "taskset 不可用或核数 <8" if have is False or nproc < 8 else ""}
    if nproc >= 12:
        return {"server": "0-3", "origin": "4-7", "ab": "8-11", "skipped": False}
    return {"server": "0-3", "origin": "4-7", "ab": "4-7", "skipped": False}


# ---- run directory / assets / configs ----


def prepare_run_dir():
    ASSETS.mkdir(parents=True, exist_ok=True)
    LOGS.mkdir(parents=True, exist_ok=True)
    hello = ASSETS / "hello.txt"
    if not hello.exists():
        hello.write_bytes(b"hello world\n")
    big = ASSETS / "big.bin"
    if not big.exists() or big.stat().st_size != 1048576:
        big.write_bytes(os.urandom(1048576))
    write_configs()


def write_configs():
    """Subject configs — isomorphic templates proven by scripts/bench-m9.sh
    (worker_processes 4; /p/ proxied to the origin; anginx uses the empty
    events block per its config grammar)."""
    (RUN / "origin.conf").write_text(
        f"""worker_processes 4;
pid {RUN}/origin.pid;
error_log {LOGS}/origin-error.log warn;
events {{ worker_connections 1024; }}
http {{
    access_log off;
    server {{
        listen 127.0.0.1:{PORT_ORIGIN};
        root {ASSETS};
    }}
}}
"""
    )
    (RUN / "nginx-test.conf").write_text(
        f"""worker_processes 4;
pid {RUN}/nginx-test.pid;
error_log {LOGS}/nginx-test-error.log warn;
events {{ worker_connections 1024; }}
http {{
    access_log off;
    server {{
        listen 127.0.0.1:{PORT_NGX};
        root {ASSETS};
        location /p/ {{ proxy_pass http://127.0.0.1:{PORT_ORIGIN}/; }}
    }}
}}
"""
    )
    (RUN / "our.conf").write_text(
        f"""worker_processes 4;
pid {RUN}/our.pid;
events {{ }}
http {{
    access_log off;
    server {{
        listen 127.0.0.1:{PORT_OUR};
        root {ASSETS};
        location /p/ {{ proxy_pass http://127.0.0.1:{PORT_ORIGIN}/; }}
    }}
}}
"""
    )


# ---- subject server lifecycle ----


def start_server(role, binary, conf, cpus, daemon):
    """Start one subject server. nginx daemonizes (pidfile kill path);
    anginx runs as a foreground child (Popen kill path) — cf. bench-m9.sh
    startup (nginx self-detaches; tested side foreground + nohup).
    stderr is captured to run/logs/<role>-stderr.log (crash evidence —
    discarding it hid a worker-panic during the high-concurrency
    diagnosis)."""
    cmd = [binary]
    if cpus:
        cmd = ["taskset", "-c", cpus] + cmd
    cmd += ["-p", str(RUN), "-c", str(conf)]
    # nginx daemonizes by default (pidfile kill path); anginx stays a
    # foreground child (Popen kill path) — cf. bench-m9.sh startup
    err_path = LOGS / ("%s-stderr.log" % role)
    errf = open(err_path, "w", encoding="utf-8")
    log("启动 %s: %s (stderr → %s)" % (role, " ".join(cmd), err_path))
    proc = subprocess.Popen(cmd, stdout=errf, stderr=errf)
    pidfile = RUN / (role + ".pid")
    SERVERS[role] = (proc if not daemon else None, pidfile if daemon else None, errf)
    return proc


def server_pid(role):
    entry = SERVERS.get(role)
    if not entry:
        return None
    proc, pidfile = entry[0], entry[1]
    if proc is not None:
        return proc.pid
    if pidfile is not None and pidfile.exists():
        try:
            return int(pidfile.read_text().strip())
        except (ValueError, OSError):
            return None
    return None


def stop_servers():
    """Terminate every subject server started this session (pids recorded
    here only — never broad pattern kills)."""
    for role in list(SERVERS):
        pid = server_pid(role)
        if pid:
            try:
                os.kill(pid, 15)  # SIGTERM
            except OSError:
                pass
    for role, entry in SERVERS.items():
        proc = entry[0]
        errf = entry[2]
        if proc is not None:
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        if errf is not None:
            try:
                errf.close()
            except OSError:
                pass
    SERVERS.clear()
    for pf in RUN.glob("*.pid"):
        try:
            pf.unlink()
        except OSError:
            pass


def wait_ready(port, timeout=10.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.settimeout(0.5)
            if s.connect_ex(("127.0.0.1", port)) == 0:
                return True
        time.sleep(0.1)
    return False


# ---- ab execution / parsing ----


_RPS_RE = re.compile(r"Requests per second:\s+([0-9.]+)")
_LAT_RE = re.compile(r"Time per request:\s+([0-9.]+)\s+\[ms\]\s+\(mean\)")
_COMPLETE_RE = re.compile(r"Complete requests:\s+(\d+)")
_FAILED_RE = re.compile(r"Failed requests:\s+(\d+)")


def run_ab(ab_path, ab_env, url, keepalive, n, c, cpus, timeout=600):
    """One measured ab run → {rps, lat_ms, complete, failed} or None on a
    malformed/aborted/timed-out round (WSL2 clock resync can produce
    negative metrics — bounded retry, cf. bench-m9.sh sanity filter).

    Popen-based wait loop so the engine abort flag kills the ab
    subprocess promptly; malformed rounds log ab's exit code and stderr
    (discarding stderr hid the worker-panic evidence during the
    high-concurrency diagnosis)."""
    cmd = [ab_path]
    if cpus:
        cmd = ["taskset", "-c", cpus] + cmd
    cmd += ["-n", str(n), "-c", str(c)]
    if keepalive:
        cmd += ["-k"]
    cmd += [url]
    deadline = time.time() + timeout
    for attempt in range(3):
        if _ABORT.is_set():
            return None
        proc = subprocess.Popen(
            cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=ab_env
        )
        timed_out = False
        while True:
            if _ABORT.is_set():
                proc.kill()
                proc.communicate()
                log("ab 已中止（%s）" % url)
                return None
            try:
                out, err = proc.communicate(timeout=0.5)
                break
            except subprocess.TimeoutExpired:
                if time.time() > deadline:
                    proc.kill()
                    out, err = proc.communicate()
                    timed_out = True
                    break
        rps_m = _RPS_RE.search(out)
        comp_m = _COMPLETE_RE.search(out)
        rps = float(rps_m.group(1)) if rps_m else None
        complete = int(comp_m.group(1)) if comp_m else 0
        # sanity: usable round only when RPS parsed positive, requests
        # completed, and the run was not killed on the overall deadline
        if rps is not None and rps > 0 and complete > 0 and not timed_out:
            lat_m = _LAT_RE.search(out)
            fail_m = _FAILED_RE.search(out)
            return {
                "rps": rps,
                "lat_ms": float(lat_m.group(1)) if lat_m else None,
                "complete": complete,
                "failed": int(fail_m.group(1)) if fail_m else 0,
            }
        log(
            "ab 轮次畸形（重试 %d/3）: %s (exit %s)\nstderr: %s"
            % (attempt + 1, url, proc.returncode, (err or "").strip()[:400])
        )
        time.sleep(0.5)
    log("ab 连续畸形轮次（放弃）: %s" % url)
    return None


# ---- statistics ----


def median(vals):
    v = sorted(x for x in vals if x is not None)
    if not v:
        return None
    n = len(v)
    return v[n // 2] if n % 2 else (v[n // 2 - 1] + v[n // 2]) / 2


def cv_pct(vals):
    v = [x for x in vals if x is not None]
    if len(v) < 2:
        return None
    m = sum(v) / len(v)
    var = sum((x - m) ** 2 for x in v) / len(v)
    return (var ** 0.5) / m * 100 if m else None


def summarize(side_results):
    """Median + CV over the per-round samples of one side."""
    rps = [r["rps"] for r in side_results if r]
    lat = [r["lat_ms"] for r in side_results if r]
    failed = sum(r["failed"] for r in side_results if r)
    return {
        "rounds": side_results,
        "median_rps": median(rps),
        "median_lat_ms": median(lat),
        "cv_rps": cv_pct(rps),
        "total_failed": failed,
    }


# ---- engine ----


def set_state(**kw):
    with _lock:
        STATE.update(kw)


def engine_run(params):
    """Background benchmark engine: prepare → start subjects → warmup →
    measured rounds (results updated incrementally for live rendering) →
    summary. Single run at a time (busy flag gates /api/run)."""
    t0 = time.time()
    _ABORT.clear()
    scenarios = [s for s in SCENARIOS if s["id"] in params["scenarios"]]
    need_origin = any(s["id"] == "proxy-ka" for s in scenarios)
    notes = []
    ab_path, ab_env = resolve_ab()
    if not ab_path:
        set_state(phase="error", message="ab 不可用：安装 apache2-utils 或设 AB=/path/to/ab", busy=False)
        return
    pin = pin_plan(params.get("pin", True))
    if pin["skipped"] and params.get("pin", True):
        notes.append("钉核跳过（%s）" % (pin.get("reason") or "taskset 不可用"))
    has_nginx = NGINX_BIN.exists()
    sides_count = 2 if has_nginx else 1
    if not has_nginx:
        notes.append("nginx 二进制缺失（vendor/nginx-1.27.4）——仅 anginx 绝对值，无比值")
    try:
        set_state(phase="preparing", message="准备运行目录与被测服务器", step=0,
                  step_total=len(scenarios) * params["rounds"] * sides_count,
                  started=t0, elapsed=0.0, params=params, results=None)
        prepare_run_dir()
        stop_servers()  # idempotent restart (stale instances from a previous session)
        if need_origin:
            start_server("origin", str(NGINX_BIN), RUN / "origin.conf", pin["origin"], daemon=True)
        start_server("nginx-test", str(NGINX_BIN), RUN / "nginx-test.conf", pin["server"], daemon=True)
        start_server("anginx-test", str(ANGINX_BIN), RUN / "our.conf", pin["server"], daemon=False)
        ok_origin = (not need_origin) or wait_ready(PORT_ORIGIN)
        ok_ngx = wait_ready(PORT_NGX)
        ok_our = wait_ready(PORT_OUR)
        if not (ok_origin and ok_ngx and ok_our):
            stop_servers()
            set_state(phase="error", message="被测服务器未就绪（查看 run/logs/）", busy=False)
            return

        # results carry the final shape from the start (live partial medians
        # render progressively as rounds complete)
        def blank_side():
            return {"rounds": [], "median_rps": None, "median_lat_ms": None,
                    "cv_rps": None, "total_failed": 0}

        results = {
            "scenarios": [
                {
                    "id": s["id"],
                    "label": s["label"],
                    "nginx": blank_side() if has_nginx else None,
                    "our": blank_side(),
                    "ratio_pct": None,
                }
                for s in scenarios
            ],
            "notes": notes,
            "started_at": time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(t0)),
            "params": params,
        }

        # warmup (substantial unmeasured load per side — cf. bench-m9 warmup)
        aborted = False
        if params.get("warmup", True) and not _ABORT.is_set():
            set_state(phase="warming", message="预热（页缓存/连接/分配器）")
            for s in scenarios:
                if _ABORT.is_set():
                    aborted = True
                    break
                for port in ([PORT_NGX] if has_nginx else []) + [PORT_OUR]:
                    if _ABORT.is_set():
                        aborted = True
                        break
                    set_state(message="预热 %s" % s["label"])
                    run_ab(ab_path, ab_env, "http://127.0.0.1:%d%s" % (port, s["path"]),
                           s["keepalive"], min(s["warmup_n"], params["requests"]), 10, pin["ab"])
                if aborted:
                    break

        # measured rounds — results updated incrementally (live UI rendering)
        if not aborted:
            set_state(phase="running", message="压测中")
        total_steps = len(scenarios) * params["rounds"] * sides_count
        step = 0
        for rnd in range(1, params["rounds"] + 1):
            if _ABORT.is_set():
                aborted = True
                break
            for s in scenarios:
                if _ABORT.is_set():
                    aborted = True
                    break
                sides = ([("nginx", PORT_NGX)] if has_nginx else []) + [("our", PORT_OUR)]
                for side, port in sides:
                    if _ABORT.is_set():
                        aborted = True
                        break
                    step += 1
                    set_state(step=step,
                              message="第 %d 轮 · %s · %s" % (rnd, s["label"], "nginx" if side == "nginx" else "anginx"),
                              elapsed=time.time() - t0)
                    url = "http://127.0.0.1:%d%s" % (port, s["path"])
                    r = run_ab(ab_path, ab_env, url, s["keepalive"],
                               params["requests"], params["concurrency"], pin["ab"])
                    with _lock:
                        entry = next(e for e in results["scenarios"] if e["id"] == s["id"])
                        if r is not None:
                            entry[side]["rounds"].append(r)
                        entry[side] = summarize(entry[side]["rounds"])
                        ngx, our = entry["nginx"], entry["our"]
                        entry["ratio_pct"] = (
                            our["median_rps"] / ngx["median_rps"] * 100
                            if ngx and ngx["median_rps"] and our["median_rps"]
                            else None
                        )
                        results["elapsed_s"] = time.time() - t0
                        STATE["results"] = results
                    if r is None and not _ABORT.is_set():
                        notes.append("%s · %s · 第 %d 轮：ab 轮次畸形（无有效数据）"
                                     % (s["label"], "nginx" if side == "nginx" else "anginx", rnd))
                    time.sleep(1)  # inter-measurement cooldown (cf. bench-m9)

        results["finished_at"] = time.strftime("%Y-%m-%d %H:%M:%S")
        results["elapsed_s"] = time.time() - t0
        if aborted:
            results["notes"].append("压测被用户中止（保留部分结果）")
        with _lock:
            STATE["results"] = results
        (RUN / "results.json").write_text(
            json.dumps(results, ensure_ascii=False, indent=1), encoding="utf-8"
        )
        set_state(phase="aborted" if aborted else "done",
                  message="已中止" if aborted else "完成",
                  elapsed=time.time() - t0, busy=False)
        log("压测%s（%.1fs）" % ("中止" if aborted else "完成", time.time() - t0))
    except Exception as e:  # engine must never take the server down
        log("引擎异常: %r" % e)
        set_state(phase="error", message="引擎异常: %r" % (e,), busy=False)


# ---- HTTP layer ----


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "bench-ui/1.0"

    def log_message(self, fmt, *args):
        pass  # quiet access log (the dashboard polls frequently)

    # -- helpers --

    def _send(self, status, body, ctype="application/json; charset=utf-8", extra=None):
        if isinstance(body, str):
            body = body.encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def _json(self, status, obj):
        self._send(status, json.dumps(obj, ensure_ascii=False))

    def _static(self, rel):
        p = (SITE_WWW / rel).resolve()
        try:
            p.relative_to(SITE_WWW.resolve())  # path-traversal guard
        except ValueError:
            self._send(403, "forbidden", "text/plain")
            return
        if not p.is_file():
            self._send(404, "not found", "text/plain")
            return
        ctype = {
            ".html": "text/html; charset=utf-8",
            ".js": "application/javascript; charset=utf-8",
            ".css": "text/css; charset=utf-8",
            ".json": "application/json; charset=utf-8",
            ".svg": "image/svg+xml",
        }.get(p.suffix, "application/octet-stream")
        self._send(200, p.read_bytes(), ctype, {"Cache-Control": "no-store"})

    # -- routes --

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        # embedded-mount alias: /bench/api/* → /api/* (the demo site's anginx
        # proxies the same shape, so the dashboard JS uses relative paths and
        # both mounts resolve identically)
        if path.startswith("/bench/api/"):
            path = "/api/" + path[len("/bench/api/"):]
        if path in ("/", "/bench"):
            # dashboard root → /bench/ (relative asset/API resolution needs
            # the trailing slash)
            self._send(302, "", "text/plain", {"Location": "/bench/"})
        elif path == "/bench/":
            self._static("bench/index.html")
        elif path.startswith("/bench/"):
            self._static(path.lstrip("/"))
        elif path == "/api/status":
            with _lock:
                busy = STATE["phase"] in ("preparing", "warming", "running")
            ab_path, _ = resolve_ab()
            nproc = os.cpu_count() or 1
            self._json(200, {
                "nginx": {"available": NGINX_BIN.exists(), "path": str(NGINX_BIN)},
                "anginx": {"available": ANGINX_BIN.exists(), "path": str(ANGINX_BIN)},
                "ab": {"available": ab_path is not None, "path": ab_path},
                "pinning": pin_plan(True),
                "nproc": nproc,
                "busy": busy,
                "phase": STATE["phase"],
                "scenarios": [{"id": s["id"], "label": s["label"]} for s in SCENARIOS],
            })
        elif path == "/api/progress":
            with _lock:
                self._json(200, {
                    "phase": STATE["phase"],
                    "message": STATE["message"],
                    "step": STATE["step"],
                    "step_total": STATE["step_total"],
                    "elapsed": round(time.time() - STATE["started"], 1) if STATE["started"] else 0.0,
                })
        elif path == "/api/results":
            with _lock:
                res = STATE["results"]
            if res is None and (RUN / "results.json").exists():
                try:
                    res = json.loads((RUN / "results.json").read_text(encoding="utf-8"))
                except (ValueError, OSError):
                    res = None
            self._json(200, res or {})
        elif path == "/api/scenarios":
            self._json(200, [{"id": s["id"], "label": s["label"]} for s in SCENARIOS])
        else:
            self._send(404, "not found", "text/plain")

    def do_POST(self):
        path = self.path.split("?", 1)[0]
        # embedded-mount alias (cf. do_GET): /bench/api/* → /api/*
        if path.startswith("/bench/api/"):
            path = "/api/" + path[len("/bench/api/"):]
        if path == "/api/run":
            with _lock:
                if STATE["phase"] in ("preparing", "warming", "running"):
                    self._json(409, {"error": "已有压测在运行"})
                    return
            try:
                length = int(self.headers.get("Content-Length") or 0)
                params = json.loads(self.rfile.read(length) or b"{}")
                err = validate_params(params)
                if err:
                    self._json(400, {"error": err})
                    return
            except (ValueError, json.JSONDecodeError):
                self._json(400, {"error": "请求体须为 JSON"})
                return
            if not ANGINX_BIN.exists():
                self._json(422, {"error": "anginx 未构建：cargo build --release（target/release/anginx 缺失）"})
                return
            with _lock:
                STATE.update(phase="preparing", busy=True, step=0, elapsed=0.0)
            threading.Thread(target=engine_run, args=(params,), daemon=True).start()
            self._json(202, {"ok": True})
        elif path == "/api/stop":
            with _lock:
                if STATE["phase"] in ("preparing", "warming", "running"):
                    self._json(409, {"error": "压测运行中，不能停止被测服务器"})
                    return
            stop_servers()
            self._json(200, {"ok": True})
        elif path == "/api/abort":
            with _lock:
                if STATE["phase"] not in ("preparing", "warming", "running"):
                    self._json(409, {"error": "没有进行中的压测"})
                    return
            _ABORT.set()
            self._json(202, {"ok": True})
        else:
            self._send(404, "not found", "text/plain")


def validate_params(p):
    """Validate + clamp run parameters (returns an error message or None)."""
    if not isinstance(p.get("scenarios"), list) or not p["scenarios"]:
        return "scenarios 须为非空数组"
    bad = [s for s in p["scenarios"] if s not in SCENARIO_IDS]
    if bad:
        return "未知场景: %s" % ",".join(map(str, bad))
    try:
        p["concurrency"] = max(1, min(1000, int(p.get("concurrency", 50))))
        p["requests"] = max(100, min(2_000_000, int(p.get("requests", 20000))))
        p["rounds"] = max(1, min(5, int(p.get("rounds", 1))))
    except (TypeError, ValueError):
        return "concurrency/requests/rounds 须为整数"
    p["warmup"] = bool(p.get("warmup", True))
    p["pin"] = bool(p.get("pin", True))
    return None


def shutdown(*_args):
    stop_servers()
    os._exit(0)


def main():
    ab_path, _ = resolve_ab()
    log("控制面: http://127.0.0.1:%d/bench/" % PORT_DASH)
    log("nginx: %s | anginx: %s | ab: %s | taskset: %s" % (
        "✓" if NGINX_BIN.exists() else "✗（仅 anginx 绝对值）",
        "✓" if ANGINX_BIN.exists() else "✗（需 cargo build --release）",
        ab_path or "✗（安装 apache2-utils 或 AB= 覆盖）",
        shutil.which("taskset") or "✗（钉核跳过）",
    ))
    signal.signal(signal.SIGINT, shutdown)
    signal.signal(signal.SIGTERM, shutdown)
    atexit.register(stop_servers)
    server = ThreadingHTTPServer(("127.0.0.1", PORT_DASH), Handler)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        shutdown()


if __name__ == "__main__":
    main()