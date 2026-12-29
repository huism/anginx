"use strict";
// anginx vs nginx bench dashboard — vanilla JS + canvas charts (no deps).
// Flow: load status → render badges/scenario checkboxes → user tunes params
// → POST api/run → poll api/progress (+ api/results for live partial
// medians) → render grouped bar charts, ratio chips and the detail table.
// Charts keep hit regions for hover tooltips; params persist in localStorage.
//
// The dashboard mounts two ways and all API calls are RELATIVE ("api/…"),
// resolved against the page URL (/bench/…): standalone the control plane
// (:18090) serves both the page and the API; embedded in the demo site
// anginx serves www/bench/ statically and proxies /bench/api/… to the
// control plane (:18090/api/…) — the same relative URLs work on both.

const $ = (id) => document.getElementById(id);

const state = {
  status: null,
  results: null,
  pollTimer: null,
  running: false,
  // hit regions for tooltips: { rps: [...], lat: [...] }
  hits: { rps: [], lat: [] },
};

const SHORT_LABELS = {
  "small-noka": "小文件·无KA",
  "small-ka": "小文件·KA",
  large: "大文件 1MiB",
  "proxy-ka": "代理·KA",
};

const PHASE_TEXT = {
  idle: "待机",
  preparing: "准备中",
  warming: "预热",
  running: "压测中",
  done: "完成",
  aborted: "已中止",
  error: "出错",
};

// ---- formatting helpers ----

function fmtNum(n, d) {
  if (n == null || !isFinite(n)) return "—";
  return Number(n).toLocaleString("zh-CN", {
    minimumFractionDigits: d == null ? 1 : d,
    maximumFractionDigits: d == null ? 1 : d,
  });
}

function fmtRps(n) {
  if (n == null || !isFinite(n)) return "—";
  return Math.round(n).toLocaleString("zh-CN");
}

function fmtK(n) {
  if (n == null || !isFinite(n)) return "—";
  return (Math.round((n / 1000) * 10) / 10).toFixed(1) + "k";
}

function ratioClass(pct) {
  if (pct == null) return "";
  if (pct >= 100) return "good";
  if (pct >= 99) return "mid";
  return "low";
}

function esc(s) {
  return String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
}

// ---- status / scenario setup ----

async function loadStatus() {
  try {
    const s = await fetch("api/status").then((r) => r.json());
    state.status = s;
    renderBadges(s);
    renderScenarios(s);
    restoreParams();
    applyAvailability(s);
  } catch (e) {
    $("run-error").textContent = "控制面不可达：" + e.message;
  }
}

function renderBadges(s) {
  const chip = (ok, text) =>
    `<span class="badge ${ok ? "ok" : "bad"}">${esc(text)}</span>`;
  const pin = s.pinning.skipped
    ? chip(false, "钉核跳过")
    : chip(true, `钉核 srv ${s.pinning.server} / origin ${s.pinning.origin} / ab ${s.pinning.ab}`);
  $("status-badges").innerHTML =
    chip(s.nginx.available, "nginx " + (s.nginx.available ? "✓" : "缺失")) +
    chip(s.anginx.available, "anginx " + (s.anginx.available ? "✓" : "未构建")) +
    chip(s.ab.available, "ab " + (s.ab.available ? "✓" : "缺失")) +
    pin;
}

function renderScenarios(s) {
  $("scenario-list").innerHTML = s.scenarios
    .map(
      (sc, i) =>
        `<label><input type="checkbox" class="scen" value="${esc(sc.id)}" ${i < 2 ? "checked" : ""}>${esc(sc.label)}</label>`
    )
    .join("");
}

function applyAvailability(s) {
  // disable the run button when the load generator or the tested binary is missing
  const ok = s.ab.available && s.anginx.available;
  $("run-btn").disabled = !ok;
  if (!ok) {
    $("run-error").textContent = !s.anginx.available
      ? "anginx 未构建：先 cargo build --release"
      : "ab 不可用：安装 apache2-utils 或导出 AB=/path/to/ab";
  }
}

// ---- parameter persistence ----

function collectParams() {
  return {
    scenarios: Array.from(document.querySelectorAll(".scen:checked")).map((el) => el.value),
    concurrency: parseInt($("p-concurrency").value, 10),
    requests: parseInt($("p-requests").value, 10),
    rounds: parseInt($("p-rounds").value, 10),
    warmup: $("p-warmup").checked,
    pin: $("p-pin").checked,
  };
}

function saveParams(p) {
  try {
    localStorage.setItem("bench-params", JSON.stringify(p));
  } catch (e) {
    /* storage unavailable (private mode) — persistence is best-effort */
  }
}

function restoreParams() {
  let p = null;
  try {
    p = JSON.parse(localStorage.getItem("bench-params") || "null");
  } catch (e) {
    p = null;
  }
  if (!p || !state.status) return;
  const ids = new Set(state.status.scenarios.map((s) => s.id));
  document.querySelectorAll(".scen").forEach((el) => {
    el.checked = Array.isArray(p.scenarios) ? p.scenarios.includes(el.value) && ids.has(el.value) : el.defaultChecked;
  });
  if (p.concurrency != null) $("p-concurrency").value = p.concurrency;
  if (p.requests != null) $("p-requests").value = p.requests;
  if (p.rounds != null) $("p-rounds").value = p.rounds;
  if (p.warmup != null) $("p-warmup").checked = !!p.warmup;
  if (p.pin != null) $("p-pin").checked = !!p.pin;
}

// ---- run control ----

async function startRun() {
  const params = collectParams();
  if (!params.scenarios.length) {
    $("run-error").textContent = "至少选择一个场景";
    return;
  }
  $("run-error").textContent = "";
  saveParams(params);
  let res, body;
  try {
    res = await fetch("api/run", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(params),
    });
    body = await res.json();
  } catch (e) {
    $("run-error").textContent = "启动失败：" + e.message;
    return;
  }
  if (!res.ok) {
    $("run-error").textContent = body.error || "启动失败";
    return;
  }
  state.running = true;
  $("run-btn").disabled = true;
  $("abort-btn").classList.remove("hidden");
  $("abort-btn").disabled = false;
  $("progress").classList.remove("hidden");
  $("progress-fill").style.width = "0%";
  startPolling();
}

async function stopServers() {
  try {
    const body = await fetch("api/stop", { method: "POST" }).then((r) => r.json());
    $("run-error").textContent = body.error || "";
    if (!body.error) flashStopOk();
  } catch (e) {
    $("run-error").textContent = "停止失败：" + e.message;
  }
}

function flashStopOk() {
  const el = $("run-error");
  el.style.color = "var(--accent)";
  el.textContent = "被测服务器已停止（结果保留）";
  setTimeout(() => {
    el.textContent = "";
    el.style.color = "";
  }, 3000);
}

function startPolling() {
  stopPolling();
  state.pollTimer = setInterval(async () => {
    let p;
    try {
      p = await fetch("api/progress").then((r) => r.json());
    } catch (e) {
      return; // transient fetch error — keep polling
    }
    renderProgress(p);
    await loadResults();
    if (p.phase === "done" || p.phase === "error" || p.phase === "aborted") {
      stopPolling();
      state.running = false;
      $("run-btn").disabled = !(state.status && state.status.ab.available && state.status.anginx.available);
      $("abort-btn").classList.add("hidden");
      if (p.phase === "error") {
        $("run-error").textContent = p.message || "压测出错";
      } else if (p.phase === "aborted") {
        const el = $("run-error");
        el.style.color = "var(--accent)";
        el.textContent = "压测已中止（部分结果保留）";
        setTimeout(() => {
          el.textContent = "";
          el.style.color = "";
        }, 4000);
      }
    }
  }, 700);
}

function stopPolling() {
  if (state.pollTimer) {
    clearInterval(state.pollTimer);
    state.pollTimer = null;
  }
}

function renderProgress(p) {
  const phase = PHASE_TEXT[p.phase] || p.phase;
  const stepTxt = p.step_total ? `第 ${p.step}/${p.step_total} 步 · ` : "";
  const timeTxt = p.elapsed ? ` · 已用时 ${fmtNum(p.elapsed)}s` : "";
  $("progress-text").textContent = `${phase}｜${stepTxt}${p.message || ""}${timeTxt}`;
  const pct = p.step_total ? Math.min(100, (p.step / p.step_total) * 100) : p.phase === "done" ? 100 : 4;
  $("progress-fill").style.width = pct + "%";
}

// ---- results loading / rendering ----

async function loadResults() {
  try {
    const r = await fetch("api/results").then((x) => x.json());
    if (r && Array.isArray(r.scenarios) && r.scenarios.length) {
      state.results = r;
      renderResults(r);
    }
  } catch (e) {
    /* keep the previous rendering on a transient error */
  }
}

function renderResults(res) {
  $("results").classList.remove("hidden");
  const meta = [];
  if (res.started_at) meta.push("开始 " + res.started_at);
  if (res.finished_at) meta.push("结束 " + res.finished_at);
  if (res.elapsed_s != null) meta.push("用时 " + fmtNum(res.elapsed_s) + "s");
  if (res.params) {
    meta.push(`-c ${res.params.concurrency} -n ${res.params.requests} × ${res.params.rounds} 轮`);
  }
  meta.push(
    `<span class="legend"><span><span class="swatch" style="background:var(--ngx)"></span>nginx</span>` +
      `<span><span class="swatch" style="background:var(--our)"></span>anginx</span></span>`
  );
  $("results-meta").innerHTML = meta.join(" ｜ ");

  $("results-notes").innerHTML = (res.notes || [])
    .map((n) => "⚠ " + esc(n))
    .join("<br>");

  renderRatioSummary(res);
  drawRpsChart(res);
  drawLatChart(res);
  renderTable(res);
}

function renderRatioSummary(res) {
  const withRatio = res.scenarios.filter((s) => s.ratio_pct != null);
  if (!withRatio.length) {
    $("ratio-summary").innerHTML = '<span class="chip low">无比值（nginx 侧缺失）——仅 anginx 绝对值</span>';
    return;
  }
  const ok = withRatio.filter((s) => s.ratio_pct >= 99).length;
  const chips = withRatio
    .map(
      (s) =>
        `<span class="chip ${ratioClass(s.ratio_pct)}">${esc(SHORT_LABELS[s.id] || s.label)} ${fmtNum(s.ratio_pct)}%</span>`
    )
    .join("");
  $("ratio-summary").innerHTML =
    `<span class="chip ${ok === withRatio.length ? "good" : ok ? "mid" : "low"}">${ok}/${withRatio.length} 场景 ≥99%</span> ` +
    chips;
}

// ---- canvas chart engine (grouped bars, hit regions, DPR-aware) ----

function setupCanvas(canvas) {
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.clientWidth || 900;
  const h = canvas.clientHeight || 300;
  canvas.width = Math.round(w * dpr);
  canvas.height = Math.round(h * dpr);
  const ctx = canvas.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  return { ctx, w, h };
}

function niceMax(v) {
  if (v <= 0) return 1;
  const exp = Math.floor(Math.log10(v));
  const base = Math.pow(10, exp);
  const frac = v / base;
  const nice = frac <= 1 ? 1 : frac <= 2 ? 2 : frac <= 2.5 ? 2.5 : frac <= 5 ? 5 : 10;
  return nice * base;
}

function drawGrouped(canvasKey, res, opts) {
  const canvas = $(canvasKey);
  const { ctx, w, h } = setupCanvas(canvas);
  const hits = (state.hits[canvasKey === "rps-chart" ? "rps" : "lat"] = []);
  const groups = res.scenarios.map((s) => ({
    label: SHORT_LABELS[s.id] || s.label,
    full: s.label,
    bars: [
      s.nginx ? { v: opts.pick(s.nginx), name: "nginx", color: getVar("--ngx") } : null,
      { v: opts.pick(s.our), name: "anginx", color: getVar("--our") },
    ].filter(Boolean),
    entry: s,
  }));

  const mL = 64, mR = 16, mT = 30, mB = 40;
  const plotW = w - mL - mR, plotH = h - mT - mB;
  const values = groups.flatMap((g) => g.bars.map((b) => b.v)).filter((v) => v != null && isFinite(v));
  const maxV = niceMax(Math.max(1, ...values) * 1.18);

  // grid + y ticks
  ctx.strokeStyle = "#2d333b";
  ctx.fillStyle = "#8b949e";
  ctx.font = "11px sans-serif";
  ctx.textAlign = "right";
  ctx.textBaseline = "middle";
  const ticks = 4;
  for (let i = 0; i <= ticks; i++) {
    const val = (maxV / ticks) * i;
    const y = mT + plotH - (plotH * i) / ticks;
    ctx.beginPath();
    ctx.moveTo(mL, y);
    ctx.lineTo(w - mR, y);
    ctx.stroke();
    ctx.fillText(opts.fmtTick(val), mL - 8, y);
  }

  // bars
  const groupW = plotW / groups.length;
  groups.forEach((g, gi) => {
    const n = g.bars.length;
    const barW = Math.min(64, (groupW * 0.62) / n);
    const totalW = barW * n + (n - 1) * 6;
    let x = mL + groupW * gi + (groupW - totalW) / 2;
    g.bars.forEach((b) => {
      const v = b.v == null || !isFinite(b.v) ? 0 : b.v;
      const bh = Math.max(2, (v / maxV) * plotH);
      const y = mT + plotH - bh;
      ctx.fillStyle = b.color;
      ctx.fillRect(x, y, barW, bh);
      // value label above the bar
      ctx.fillStyle = "#e6e6e6";
      ctx.font = "bold 11px sans-serif";
      ctx.textAlign = "center";
      ctx.textBaseline = "bottom";
      ctx.fillText(opts.fmtValue(b.v), x + barW / 2, y - 4);
      // hit region for the tooltip
      hits.push({
        x, y: mT, w: barW, h: plotH,
        lines: tooltipLines(g, b),
      });
      x += barW + 6;
    });
    // x label (scenario short name)
    ctx.fillStyle = "#8b949e";
    ctx.font = "11px sans-serif";
    ctx.textAlign = "center";
    ctx.textBaseline = "top";
    ctx.fillText(g.label, mL + groupW * gi + groupW / 2, mT + plotH + 8);
    // ratio chip text under the label when available
    if (opts.ratios && g.entry.ratio_pct != null) {
      ctx.fillStyle = g.entry.ratio_pct >= 99 ? "#7ee787" : "#d29922";
      ctx.fillText(fmtNum(g.entry.ratio_pct) + "%", mL + groupW * gi + groupW / 2, mT + plotH + 22);
    }
  });

  // axis unit
  ctx.fillStyle = "#8b949e";
  ctx.textAlign = "left";
  ctx.textBaseline = "top";
  ctx.fillText(opts.unit, mL, 8);
}

function getVar(name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim() || "#79c0ff";
}

function tooltipLines(g, b) {
  const s = g.entry;
  const side = b.name;
  const data = side === "nginx" ? s.nginx : s.our;
  const lines = [`${g.full} — ${side}`];
  if (!data) return lines;
  lines.push(`RPS（中位）: ${fmtRps(data.median_rps)}`);
  lines.push(`时延（中位）: ${fmtNum(data.median_lat_ms, 3)} ms`);
  if (data.cv_rps != null) lines.push(`RPS CV: ${fmtNum(data.cv_rps)}%`);
  lines.push(`失败: ${data.total_failed || 0}`);
  const rounds = (data.rounds || []).filter(Boolean);
  if (rounds.length) {
    lines.push("逐轮 RPS: " + rounds.map((r) => fmtK(r.rps)).join(" / "));
  }
  if (s.ratio_pct != null && side === "anginx") {
    lines.push(`比值: ${fmtNum(s.ratio_pct)}%`);
  }
  return lines;
}

function drawRpsChart(res) {
  drawGrouped("rps-chart", res, {
    pick: (s) => s.median_rps,
    fmtTick: (v) => fmtK(v),
    fmtValue: (v) => fmtRps(v),
    unit: "RPS（requests/sec，越高越好）",
    ratios: true,
  });
}

function drawLatChart(res) {
  drawGrouped("lat-chart", res, {
    pick: (s) => s.median_lat_ms,
    fmtTick: (v) => fmtNum(v, v < 10 ? 2 : 1),
    fmtValue: (v) => fmtNum(v, 3),
    unit: "ms（mean，越低越好）",
    ratios: false,
  });
}

// ---- detail table ----

function renderTable(res) {
  const head =
    "<tr><th>场景</th><th>nginx RPS</th><th>anginx RPS</th><th>比值</th>" +
    "<th>nginx 时延(ms)</th><th>anginx 时延(ms)</th><th>失败</th><th>CV%(n/o)</th><th>逐轮 RPS</th></tr>";
  const rows = res.scenarios
    .map((s) => {
      const ngx = s.nginx, our = s.our;
      const rounds = (src) =>
        src ? (src.rounds || []).filter(Boolean).map((r) => fmtK(r.rps)).join(" / ") || "—" : "—";
      const cv = (a, b) =>
        a && b && a.cv_rps != null && b.cv_rps != null
          ? `${fmtNum(a.cv_rps)} / ${fmtNum(b.cv_rps)}`
          : "—";
      return (
        `<tr><td>${esc(s.label)}</td>` +
        `<td>${fmtRps(ngx && ngx.median_rps)}</td>` +
        `<td>${fmtRps(our && our.median_rps)}</td>` +
        `<td class="${s.ratio_pct != null ? "r-" + ratioClass(s.ratio_pct) : ""}">${s.ratio_pct != null ? fmtNum(s.ratio_pct) + "%" : "—"}</td>` +
        `<td>${fmtNum(ngx && ngx.median_lat_ms, 3)}</td>` +
        `<td>${fmtNum(our && our.median_lat_ms, 3)}</td>` +
        `<td>${(ngx ? ngx.total_failed : 0) + (our ? our.total_failed : 0)}</td>` +
        `<td>${cv(ngx, our)}</td>` +
        `<td>${rounds(ngx)} ｜ ${rounds(our)}</td></tr>`
      );
    })
    .join("");
  $("results-table").innerHTML = head + rows;
}

// ---- tooltip (hover hit-testing on both charts) ----

function bindTooltip(canvasKey, hitsKey) {
  const canvas = $(canvasKey);
  const tip = $("tooltip");
  canvas.addEventListener("mousemove", (ev) => {
    const rect = canvas.getBoundingClientRect();
    const x = ev.clientX - rect.left;
    const y = ev.clientY - rect.top;
    const hit = state.hits[hitsKey].find((h) => x >= h.x && x <= h.x + h.w && y >= h.y && y <= h.y + h.h);
    if (!hit) {
      tip.classList.add("hidden");
      return;
    }
    tip.textContent = "";
    hit.lines.forEach((ln, i) => {
      if (i) tip.appendChild(document.createElement("br"));
      tip.appendChild(document.createTextNode(ln));
    });
    tip.classList.remove("hidden");
    const tw = tip.offsetWidth, th = tip.offsetHeight;
    let tx = ev.clientX + 14, ty = ev.clientY + 14;
    if (tx + tw > window.innerWidth - 8) tx = ev.clientX - tw - 14;
    if (ty + th > window.innerHeight - 8) ty = ev.clientY - th - 14;
    tip.style.left = tx + "px";
    tip.style.top = ty + "px";
  });
  canvas.addEventListener("mouseleave", () => tip.classList.add("hidden"));
}

// ---- wiring ----

$("run-btn").addEventListener("click", startRun);
$("stop-btn").addEventListener("click", stopServers);
$("abort-btn").addEventListener("click", async () => {
  try {
    const body = await fetch("api/abort", { method: "POST" }).then((r) => r.json());
    if (body.error) {
      $("run-error").textContent = body.error;
    } else {
      // one abort per run — the button stays disabled until the engine acknowledges
      $("abort-btn").disabled = true;
    }
  } catch (e) {
    $("run-error").textContent = "中止失败：" + e.message;
  }
});
bindTooltip("rps-chart", "rps");
bindTooltip("lat-chart", "lat");
window.addEventListener("resize", () => {
  if (state.results) {
    drawRpsChart(state.results);
    drawLatChart(state.results);
  }
});

(async function init() {
  await loadStatus();
  await loadResults(); // restore the previous run (persisted under run/)
  const p = await fetch("api/progress").then((r) => r.json()).catch(() => null);
  if (p && (p.phase === "preparing" || p.phase === "warming" || p.phase === "running")) {
    // a run is in flight (page reloaded mid-run) — resume polling
    state.running = true;
    $("run-btn").disabled = true;
    $("progress").classList.remove("hidden");
    startPolling();
  }
})();