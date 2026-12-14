use axum::response::{Html, IntoResponse, Response};

/// Встроенная страница: без сборки фронтенда и без зависимостей. Ресурс лежит
/// в `web/index.html` и вшивается в бинарник на компиляции — policy-совместимо
/// (никакого node/npm, стоимость — килобайты в бинарнике).
pub async fn index() -> Response {
    Html(INDEX).into_response()
}

const INDEX: &str = include_str!("../web/index.html");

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

    /// Инварианты вкладок MVP: поиск/автоподбор/действия/статус не должны
    /// потеряться при будущих правках страницы.
    #[test]
    fn index_page_tabs_and_actions_guards() {
        assert!(
            INDEX.contains("data-tab=\"search\"") && INDEX.contains("data-tab=\"status\""),
            "вкладки поиска и статуса должны существовать"
        );
        assert!(
            INDEX.contains("/api/searches"),
            "поиск должен звать серверный поиск, а не имитировать его"
        );
        assert!(
            INDEX.contains("/api/fetch"),
            "автоподбор должен звать /api/fetch"
        );
        assert!(
            INDEX.contains("\"DELETE\""),
            "отмена загрузки должна быть DELETE-запросом"
        );
        assert!(
            INDEX.contains("/retry"),
            "повтор должен звать retry-эндпоинт"
        );
        assert!(
            INDEX.contains("confirm("),
            "разрушительное действие (отмена) требует подтверждения"
        );
        assert!(
            INDEX.contains("session_drops"),
            "вкладка статуса обязана показывать счётчик разрывов сессии"
        );
        assert!(
            INDEX.contains("slskrd-token"),
            "токен должен браться из localStorage под прежним ключом"
        );
        assert!(
            INDEX.contains("const esc ="),
            "все вставки должны идти через экранирование esc()"
        );
        assert!(
            INDEX.contains("'\u{26}':'\u{26}amp;'"),
            "esc() обязан заменять & на амперсанд-сущность; прежний INDEX.contains(\"&\") \
             был всегда истинен (&& в JS) и не ловил ничего"
        );
        assert!(
            INDEX.contains(r#"/[&<>"]"#),
            "esc() обязан перехватывать все четыре символа: & < > \""
        );
    }

    /// Регрессии ревью-раунда 1 (REVIEW-v1, 2c56280): навигация мышью,
    /// честный исход отмены, причина провала, деградация персистенции,
    /// точечная перерисовка таблицы, чистка мёртвых веток.
    #[test]
    fn index_page_review_round1_guards() {
        assert!(
            INDEX.contains("\"nav.tabs\").addEventListener(\"click\""),
            "кнопки вкладок обязаны работать мышью: без клик-листенера навигация доступна только через hash"
        );
        assert!(
            INDEX.contains("Promise.allSettled"),
            "тик не должен гасить весь снимок из-за отказа одного эндпоинта"
        );
        assert!(
            INDEX.contains("degradedOk"),
            "503 от /api/status с телом статуса — данные о деградации, а не потеря связи"
        );
        assert!(
            INDEX.contains("СОСТОЯНИЕ НЕ СОХРАНЯЕТСЯ"),
            "оператор обязан видеть деградацию персистенции"
        );
        assert!(
            INDEX.contains("already_finished"),
            "исход отмены already_finished нельзя показывать как «загрузка отменена»"
        );
        assert!(
            INDEX.contains("${err}"),
            "причина провала обязана попадать в строку таблицы"
        );
        assert!(
            INDEX.contains("tr[data-id="),
            "строки таблицы должны ключеваться по id — точечное обновление вместо полного rebuild"
        );
        assert!(
            !INDEX.contains("esc(status.version"),
            "версия экранируется один раз, иначе сущности удваиваются"
        );
        assert!(
            !INDEX.contains("finalizing"),
            "сервер никогда не отдаёт статус finalizing: мёртвые ветки удалены"
        );
    }

    /// Порядок списка загрузок: свежие сверху (заказ владельца, 2026-12-14).
    /// /api/downloads отдаёт по возрастанию created_at («новейшие последними» —
    /// контракт MCP-инструмента downloads), поэтому морда обязана сортировать
    /// сама и не полагаться на порядок ответа API.
    #[test]
    fn index_page_downloads_newest_first_guard() {
        assert!(
            INDEX.contains("(b.created_at || 0) - (a.created_at || 0)"),
            "таблица загрузок обязана сортироваться по created_at по убыванию: свежие записи сверху"
        );
        assert!(
            INDEX.contains("String(b.id).localeCompare(String(a.id))"),
            "при равных created_at порядок обязан быть детерминированным (тайбрейк по id)"
        );
        // «Активные сверху» не должно отменять новый порядок: сортировка по рангу
        // обязана быть стабильной (slice().sort по рангу без своих тайбрейков).
        assert!(
            INDEX.contains("rows = rows.slice().sort((a, b) => rank(a) - rank(b));"),
            "сортировка «активные сверху» обязана оставаться стабильной поверх «свежие сверху»"
        );
    }
}
