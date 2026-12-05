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
const meta = document.getElementById("meta");
let latest = 0;    // монотонный номер тика: устаревший ответ не перезаписывает свежий
let lastData = ""; // сериализованный снимок: таблица перерисовывается только при изменении

async function tick() {
  try {
    const headers = {};
    const token = localStorage.getItem("slskrd-token");
    if (token) headers["Authorization"] = "Bearer " + token;

    const check = (r) => {
      if (!r.ok) {
        const err = new Error("HTTP " + r.status);
        err.status = r.status;
        throw err;
      }
      return r.json();
    };

    const seq = ++latest;
    const [status, list] = await Promise.all([
      fetch("/api/status", { headers }).then(check),
      // Сервер clamp'ит limit до 10000: запрос без limit отдаёт только
      // последние 100 записей с truncated: true, который легко пропустить.
      fetch("/api/downloads?limit=10000", { headers }).then(check),
    ]);
    if (seq !== latest) return; // ответ раннего тика пришёл после позднего

    meta.textContent =
      `версия ${status.version} · активных загрузок: ${status.active_downloads}` +
      (status.last_error ? ` · ошибка: ${status.last_error}` : "") +
      ` · обновлено: ${new Date().toTimeString().slice(0, 8)}`;

    const data = JSON.stringify([status, list]);
    const items = list.downloads || [];
    document.getElementById("empty").hidden = items.length > 0;
    if (list.truncated) {
      meta.textContent += ` · показаны ${list.returned} из ${list.total}`;
    }
    if (data !== lastData) {
      lastData = data;
      document.getElementById("rows").innerHTML = items.map((d) => {
        const pct = d.size > 0 ? Math.min(100, Math.round((d.bytes_downloaded / d.size) * 100)) : 0;
        return `<tr>
          <td>${esc(d.user)}</td>
          <td>${esc(d.remote_path)}</td>
          <td class="${esc(d.status)}">${esc(d.status)}${d.error ? " — " + esc(d.error) : ""}</td>
          <td><div class="bar"><i style="width:${pct}%"></i></div><small>${pct}% · ${Math.round(d.bytes_downloaded / 1048576)} МБ</small></td>
        </tr>`;
      }).join("");
    }
  } catch (e) {
    if (e && e.status === 401) {
      meta.textContent = "доступ запрещён: требуется токен API (slskrd-token в localStorage)";
    } else {
      meta.textContent = "нет связи с демоном: " + e +
        (lastData ? " · данные устарели" : "");
    }
  } finally {
    // Цепочка вместо setInterval: следующий тик только после завершения
    // предыдущего, параллельные опросы невозможны.
    setTimeout(tick, 2000);
  }
}
tick();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::INDEX;

    /// Регрессии по ревью страницы (Qwen, 247bdd2): клиент обязан проверять
    /// HTTP-статус, не наслаивать опросы и не терять усечённый список.
    #[test]
    fn index_page_review_guards() {
        assert!(
            INDEX.contains("if (!r.ok)"),
            "клиент не проверяет HTTP-статус: 401/500 маскируются под пустые данные"
        );
        assert!(
            INDEX.contains("e.status === 401"),
            "401 должен показываться отдельным сообщением про токен"
        );
        assert!(
            INDEX.contains("setTimeout(tick, 2000)") && !INDEX.contains("setInterval("),
            "опрос должен идти цепочкой setTimeout, а не наслаивающимся setInterval"
        );
        assert!(
            INDEX.contains("seq !== latest"),
            "устаревший ответ должен отбрасываться, а не перезаписывать свежий снимок"
        );
        assert!(
            INDEX.contains("limit=10000"),
            "список должен запрашиваться целиком: дефолт сервера — 100 записей"
        );
        assert!(
            INDEX.contains("list.truncated"),
            "усечение должно доводиться до оператора"
        );
        assert!(
            INDEX.contains("данные устарели"),
            "при сбое опроса нужна пометка устаревания данных"
        );
        assert!(
            INDEX.contains("data !== lastData"),
            "таблица должна перерисовываться только при изменении данных"
        );
    }
}
