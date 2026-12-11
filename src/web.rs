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
            INDEX.contains("&"),
            "esc() обязан заменять & на амперсанд-сущность, иначе вставки ломают разметку"
        );
    }
}
