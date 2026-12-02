use axum::response::{Html, IntoResponse, Response};

/// Встроенная страница состояния: без сборки фронтенда и без зависимостей,
/// несколько килобайт HTML, который опрашивает `/api/downloads`.
pub async fn index() -> Response {
    Html(INDEX).into_response()
}

const INDEX: &str = r#"<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>slskrd</title>
<style>
  :root { color-scheme: dark light; }
  body { font: 14px/1.5 system-ui, sans-serif; margin: 0; padding: 20px; background: #14161a; color: #e6e6e6; }
  h1 { font-size: 18px; margin: 0 0 4px; }
  .meta { color: #8b93a1; font-size: 12px; margin-bottom: 16px; }
  table { width: 100%; border-collapse: collapse; }
  th, td { text-align: left; padding: 6px 8px; border-bottom: 1px solid #262a31; vertical-align: top; }
  th { font-weight: 600; color: #9aa3b2; font-size: 12px; text-transform: uppercase; letter-spacing: .04em; }
  .bar { height: 6px; background: #262a31; border-radius: 3px; overflow: hidden; min-width: 120px; }
  .bar > i { display: block; height: 100%; background: #4f9cf9; }
  .succeeded { color: #5bd68f; } .failed { color: #ff6b6b; } .running { color: #4f9cf9; }
  .empty { color: #8b93a1; padding: 24px 0; }
</style>
</head>
<body>
<h1>slskrd</h1>
<div class="meta" id="meta">загрузка…</div>
<table>
  <thead><tr><th>пир</th><th>файл</th><th>статус</th><th>прогресс</th></tr></thead>
  <tbody id="rows"></tbody>
</table>
<div class="empty" id="empty" hidden>загрузок пока нет</div>
<script>
const esc = (s) => String(s ?? "").replace(/[&<>"]/g, (c) => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));

async function tick() {
  try {
    const headers = {};
    const token = localStorage.getItem("slskrd-token");
    if (token) headers["Authorization"] = "Bearer " + token;

    const [status, list] = await Promise.all([
      fetch("/api/status", { headers }).then((r) => r.json()),
      fetch("/api/downloads", { headers }).then((r) => r.json()),
    ]);

    document.getElementById("meta").textContent =
      `версия ${status.version} · активных загрузок: ${status.active_downloads}` +
      (status.last_error ? ` · ошибка: ${status.last_error}` : "");

    const rows = document.getElementById("rows");
    const items = list.downloads || [];
    document.getElementById("empty").hidden = items.length > 0;
    rows.innerHTML = items.map((d) => {
      const pct = d.size > 0 ? Math.min(100, Math.round((d.bytes_downloaded / d.size) * 100)) : 0;
      return `<tr>
        <td>${esc(d.user)}</td>
        <td>${esc(d.remote_path)}</td>
        <td class="${esc(d.status)}">${esc(d.status)}${d.error ? " — " + esc(d.error) : ""}</td>
        <td><div class="bar"><i style="width:${pct}%"></i></div><small>${pct}% · ${Math.round(d.bytes_downloaded / 1048576)} МБ</small></td>
      </tr>`;
    }).join("");
  } catch (e) {
    document.getElementById("meta").textContent = "нет связи с демоном: " + e;
  }
}
tick();
setInterval(tick, 2000);
</script>
</body>
</html>
"#;
