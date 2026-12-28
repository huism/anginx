// iouring-nginx 演示：前端调用代理端点（proxy_pass → upstream 后端）
(function () {
  var out = document.getElementById("api-out");

  function show(text) {
    out.textContent = text;
  }

  function getJson(url) {
    var t0 = performance.now();
    return fetch(url)
      .then(function (r) {
        return r.text().then(function (body) {
          var ms = Math.round(performance.now() - t0);
          try {
            return JSON.stringify(JSON.parse(body), null, 2) + "\n(HTTP " + r.status + ", " + ms + " ms)";
          } catch (e) {
            return body + "\n(HTTP " + r.status + ", " + ms + " ms)";
          }
        });
      })
      .catch(function (e) {
        return "请求失败: " + e;
      });
  }

  document.getElementById("echo-btn").addEventListener("click", function () {
    show("请求中…");
    getJson("/api/echo").then(show);
  });

  document.getElementById("stats-btn").addEventListener("click", function () {
    show("请求中…");
    // connections = 后端接受的 TCP 连接数（keepalive 池复用时恒为个位数）
    getJson("/api/stats").then(function (t) {
      show("后端计数（connections = upstream keepalive 池复用的 TCP 连接数）:\n" + t);
    });
  });

  document.getElementById("chunked-btn").addEventListener("click", function () {
    show("请求中…");
    var t0 = performance.now();
    fetch("/api/chunked")
      .then(function (r) {
        return r.text();
      })
      .then(function (body) {
        var ms = Math.round(performance.now() - t0);
        show("chunked 流式响应完成：" + body.length + " 字节（" + ms + " ms）\n前 16 字节: " + body.slice(0, 16));
      })
      .catch(function (e) {
        show("请求失败: " + e);
      });
  });
})();