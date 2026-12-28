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
        // ⛔ Цепочка обёрнута в scheduleTick(): она гасит предыдущий таймер, чтобы
        // выход и повторный вход не давали две параллельные цепочки опроса.
        assert!(
            INDEX.contains("function scheduleTick(")
                && INDEX.contains("tickTimer = setTimeout(")
                && !INDEX.contains("setInterval("),
            "опрос должен идти одной цепочкой setTimeout через scheduleTick()"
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
            INDEX.contains("data is stale"),
            "при сбое опроса нужна пометка устаревания данных"
        );
        assert!(
            INDEX.contains("data !== lastData"),
            "таблица должна перерисовываться только при изменении данных"
        );
    }

    /// Инварианты вкладок MVP: поиск/автоподбор/действия/статус не должны
    /// потеряться при будущих правках страницы.
    /// Второй фактор в морде: поле кода на входе и панель в «Настройках».
    /// Бэкенд уже требует код — UI без этих хуков запирал бы владельца.
    #[test]
    fn index_page_totp_guards() {
        assert!(
            INDEX.contains("id=\"auth-code\""),
            "поле кода на входе должно быть"
        );
        assert!(
            INDEX.contains("err.code === \"totp_required\""),
            "второй шаг включается только по ответу сервера"
        );
        assert!(
            INDEX.contains("/api/totp/init") && INDEX.contains("/api/totp/confirm"),
            "включение и подтверждение должны жить в «Настройках»"
        );
        assert!(
            INDEX.contains("/api/totp/disable") && INDEX.contains("id=\"totp-disable-code\""),
            "снятие требует код — без поля это был бы обход 2FA"
        );
        assert!(
            INDEX.contains("id=\"totp-codes\""),
            "резервные коды показываются один раз — список обязателен"
        );
        assert!(
            INDEX.contains("totp_backup_note"),
            "предупреждение, что сервер хранит только хеши"
        );
    }

    #[test]
    fn index_page_tabs_and_actions_guards() {
        assert!(
            INDEX.contains("data-tab=\"search\""),
            "вкладка поиска должна существовать"
        );
        // Вкладка «Статус» убрана владельцем: сводка живёт чипами в шапке
        // «Загрузок», технические числа — только в /api/stats.
        assert!(
            !INDEX.contains("data-tab=\"status\"") && !INDEX.contains("renderStatus"),
            "техническая вкладка «Статус» не должна вернуться"
        );
        assert!(
            INDEX.contains("class=\"chip\"") && INDEX.contains("chip_active"),
            "шапка обязана показывать сводку чипами (ключи i18n chip_*)"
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
        // Вход в морду — серверная cookie-сессия, а не ключ в localStorage
        // (ROADMAP п.0). Прежний guard требовал обратного; ключ остался
        // только в одноразовой миграции старого `slskrd-token`.
        assert!(
            INDEX.contains("/api/login") && INDEX.contains("/api/session"),
            "форма входа обязана звать /api/login и /api/session"
        );
        assert!(
            !INDEX.contains("localStorage.setItem(\"slskrd-token\""),
            "токен нельзя снова класть в localStorage"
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
            INDEX.contains(r#"/[&<>"']/"#),
            "esc() обязан перехватывать & < > \" и апостроф"
        );
        // ⛔ Апостроф не экранировался: сейчас все атрибуты в двойных кавычках,
        // и дыры нет, но первая же атрибутная интерполяция в одинарных кавычках
        // вынесла бы значение из атрибута.
        assert!(
            INDEX.contains("&#39;"),
            "esc() обязан экранировать апостроф: иначе атрибут в одинарных кавычках ломается"
        );
        // ⛔ Замена в таблице была, а символ в класс регулярки не попал: esc()
        // апостроф НЕ экранировал. Проверяем именно класс, а не сущность.
        assert!(
            INDEX.contains("[&<>\"']"),
            "апостроф обязан быть в классе esc(): /[&<>\"']/"
        );
        // Числа из API не доверяем: процент считается с проверкой конечности.
        assert!(
            INDEX.contains("function pctOf("),
            "процент обязан считаться через pctOf() с проверкой Number.isFinite"
        );
        // Выход не должен изображать успех при сбое /api/logout.
        assert!(
            INDEX.contains("logout_failed"),
            "ошибка выхода обязана сообщаться, а не глотаться"
        );
    }

    /// ⛔ Подстрочная проверка не ловила исходный дефект: замена `'` → `&#39;`
    /// в таблице БЫЛА (и проходила `contains("&#39;")`), а в класс регулярки
    /// символ не попал — `esc()` апостроф не экранировал. Проверяем поведением:
    /// исполняем настоящую функцию из страницы в node.
    #[test]
    fn esc_escapes_dangerous_characters_behaviourally() {
        let line = INDEX
            .lines()
            .find(|line| line.trim_start().starts_with("const esc ="))
            .expect("в странице обязан быть esc()");
        let script = format!("{line}\nprocess.stdout.write(esc(\"<&>\\\"'\"));");
        match std::process::Command::new("node")
            .arg("-e")
            .arg(&script)
            .output()
        {
            Ok(output) => {
                let out = String::from_utf8_lossy(&output.stdout);
                assert!(output.status.success(), "esc() не исполнился в node: {out}");
                assert_eq!(
                    out, "&lt;&amp;&gt;&quot;&#39;",
                    "esc() обязан экранировать & < > \" и апостроф"
                );
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && std::env::var_os("SLSKRD_SKIP_NODE").is_some() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => panic!(
                "node не найден: поведенческая проверка esc() не выполнена. \
                 Поставьте node или соберите с SLSKRD_SKIP_NODE=1."
            ),
            Err(error) => panic!("node не смог запуститься: {error}"),
        }
    }

    /// Поиск группирует результаты по «пир + папка», раскрывает содержимое
    /// через folders/contents и умеет скачать выбранные файлы или папку.
    #[test]
    fn index_page_search_folders_guards() {
        assert!(
            INDEX.contains("groupSearchHits"),
            "результаты должны группироваться"
        );
        assert!(
            INDEX.contains("/folders/contents"),
            "раскрытие группы грузит содержимое папки"
        );
        assert!(
            INDEX.contains("/folder-order"),
            "кнопка «скачать папку» должна звать folder-order"
        );
        assert!(
            INDEX.contains("data-sact=\"folder\""),
            "кнопка «скачать папку» должна существовать"
        );
        assert!(
            INDEX.contains("data-sact=\"selected\""),
            "кнопка «скачать выбранные» должна существовать"
        );
        assert!(
            INDEX.contains("download selected"),
            "подпись кнопки выбранных файлов"
        );
    }

    /// Вкладка Uploads: API `/api/uploads` уже был, UI не было. Страница
    /// обязана показывать отдачу и уметь остановить передачу/забыть запись.
    #[test]
    fn index_page_uploads_tab_guards() {
        assert!(
            INDEX.contains("data-tab=\"uploads\""),
            "вкладка Uploads должна существовать"
        );
        assert!(
            INDEX.contains("id=\"tab-uploads\""),
            "секция вкладки Uploads должна существовать"
        );
        assert!(
            INDEX.contains("/api/uploads"),
            "вкладка должна звать серверный /api/uploads"
        );
        assert!(
            INDEX.contains("renderUploads"),
            "ответ /api/uploads должен рендериться"
        );
        assert!(
            INDEX.contains("data-up-act=\"cancel\""),
            "активная отдача должна отменяться кнопкой"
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
            INDEX.contains("chip_storage") && INDEX.contains("status.degraded"),
            "оператор обязан видеть деградацию персистенции (чип в шапке)"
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

    /// Вход и двуязычный UI (ROADMAP п.0, 21.12.2026): cookie-сессии вместо
    /// ключа в localStorage, мастер первого запуска, RU/EN без перезагрузки,
    /// тема `auto` из prefers-color-scheme.
    #[test]
    fn index_page_web_auth_lang_theme_guards() {
        assert!(
            INDEX.contains("id=\"auth-form\""),
            "экран входа обязан существовать"
        );
        assert!(
            INDEX.contains("/api/session") && INDEX.contains("/api/logout"),
            "UI обязан спрашивать состояние сессии и уметь выходить"
        );
        assert!(
            INDEX.contains("suggested_username"),
            "форма входа подставляет действующий логин"
        );
        assert!(
            INDEX.contains("data-tab=\"settings\"") && INDEX.contains("id=\"cred-form\""),
            "вкладка «Настройки» со сменой логина и пароля обязательна"
        );
        assert!(
            INDEX.contains("/api/credentials") && INDEX.contains("/api/settings"),
            "UI обязан звать /api/credentials и /api/settings"
        );
        assert!(
            INDEX.contains("default_password"),
            "пока действует admin/admin, UI показывает предупреждение"
        );
        assert!(
            INDEX.contains("forgot_hint") && INDEX.contains("reset-password"),
            "на экране входа должен быть путь восстановления доступа через SSH"
        );
        assert!(
            INDEX.contains("apikey-rotate") && INDEX.contains("/api/apikey/rotate"),
            "в «Настройках» должна быть перегенерация API-ключа"
        );
        assert!(
            !INDEX.contains("/api/setup"),
            "мастера первого запуска больше нет: креды задаются в конфиге, как в slskd"
        );
        assert!(
            INDEX.contains("prefers-color-scheme") && INDEX.contains("data-theme-mode"),
            "тема по умолчанию — из системных настроек, с ручным override"
        );
        assert!(
            INDEX.contains("slskrd-lang") && INDEX.contains("navigator.language"),
            "язык: дефолт из браузера, ручной выбор в localStorage"
        );
        assert!(
            INDEX.contains("const I18N =") && INDEX.contains("ru: {") && INDEX.contains("en: {"),
            "словари RU/EN — единственный источник текстов"
        );
        assert!(
            INDEX.contains("credentials: \"same-origin\""),
            "cookie сессии должна уходить с запросами (same-origin)"
        );
        assert!(
            INDEX.contains("data-i18n"),
            "статические подписи должны переводиться через data-i18n"
        );
        assert!(
            !INDEX.contains("localeCompare"),
            "guard прежнего теста: сортировка без ICU-коллации"
        );
    }

    /// Порядок списка загрузок: свежие сверху (заказ владельца, 2026-12-14).
    /// /api/downloads отдаёт по возрастанию created_at («новейшие последними» —
    /// контракт MCP-инструмента downloads), поэтому морда обязана сортировать
    /// сама и не полагаться на порядок ответа API.
    ///
    /// Ревью показало: точные подстроки не проверяют поведение (закомментированный
    /// компаратор оставляет тест зелёным) и ломаются от форматирования. Поведение
    /// сортировки исполняется здесь РЕАЛЬНО в node на маркерном срезе
    /// SORT-CORE из index.html; текстовые проверки — только структурные маркеры,
    /// устойчивые к форматированию (ни один не содержит фрагментов выражений).
    #[test]
    fn index_page_downloads_newest_first_guard() {
        // Чистый срез сортировки обязан существовать и исполняться.
        let begin_marker = "/* SORT-CORE-BEGIN */";
        let end_marker = "/* SORT-CORE-END */";
        let begin = INDEX
            .find(begin_marker)
            .expect("index.html обязан определять SORT-CORE срез (начало)");
        let end = INDEX
            .find(end_marker)
            .expect("index.html обязан определять SORT-CORE срез (конец)");
        assert!(begin < end, "маркеры SORT-CORE обязаны идти в порядке");
        let core = &INDEX[begin + begin_marker.len()..end];
        // Тайбрейк по id — как на сервере: порядок КОДОВЫХ ТОЧЕК, не ICU-коллация
        // (localeCompare на разных локалях может дать другой порядок UUID).
        assert!(
            !INDEX.contains("localeCompare"),
            "сортировка морды обязана совпадать с байт-порядком сервера: без localeCompare"
        );
        // Морда обязана звать именно ядро, а не дублировать компаратор рядом.
        assert!(
            INDEX.contains("filtered.sort(newestFirst)") && INDEX.contains("rankActiveFirst"),
            "renderDownloads обязан сортировать через SORT-CORE-функции"
        );
        // Регресс 2026-12-15: инверсия условия при создании строки
        // (`if (!moving)`) оставляла таблицу пустой при любых данных.
        let flat: String = INDEX.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            !flat.contains("if (!moving) { tr = document.createElement(\"tr\");"),
            "условие создания строки перевёрнуто: при moving=false таблица пустеет"
        );
        assert!(
            flat.contains("if (moving) { tr = document.createElement(\"tr\");"),
            "создание строки обязано стоять под `if (moving)`"
        );

        // Поведенческая часть: регион исполняется в node на смесиfixture'ов.
        // Node без аргумента драйвера делает самопроверку сюит из этого теста.
        const DRIVER: &str = r#"
function expect(cond, msg) { if (!cond) { console.error("FAIL: " + msg); process.exit(1); } }
// По возрастанию created_at сервера → морда сверху свежие.
let rows = [{id: "a", created_at: 1}, {id: "b", created_at: 2}];
rows.sort(newestFirst);
expect(rows[0].id === "b", "свежий created_at сверху");
// Равные created_at: тайбрейк по id в ПОРЯДКЕ КОДОВЫХ ТОЧЕК по убыванию
// (сервер сортирует пару (created_at, id) — id по возрастанию; свежие
// сверху зеркалит в большее id первым).
rows = [{id: "aa", created_at: 5}, {id: "ab", created_at: 5}, {id: "Ba", created_at: 5}];
rows.sort(newestFirst);
expect(rows[0].id === "ab" && rows[1].id === "aa" && rows[2].id === "Ba",
  "тайбрейк id — кодовые точки по убыванию (0x42 < 0x61)");
expect(String("B") < String("a"), "санити: кодовые точки, не коллация");
// «Активные сверху»: ранги бегут группами, внутри группы — порядок newestFirst.
rows = [
  {id: "1", created_at: 9, status: "succeeded"},
  {id: "2", created_at: 8, status: "running"},
  {id: "3", created_at: 7, status: "succeeded"},
  {id: "4", created_at: 6, status: "queued"},
  {id: "5", created_at: 5, status: "running"},
];
rows.sort(newestFirst).sort((a, b) => rankActiveFirst(a) - rankActiveFirst(b));
expect(rows.map((r) => r.id).join("") === "25413",
  "активные сверху; внутри ранга — свежие сверху");
"#;
        let script = format!("{core}\n{DRIVER}");
        match std::process::Command::new("node")
            .arg("--input-type=module")
            .arg("-e")
            .arg(&script)
            .output()
        {
            Ok(output) => {
                let out = String::from_utf8_lossy(&output.stdout[..]);
                let err = String::from_utf8_lossy(&output.stderr[..]);
                assert!(
                    output.status.success(),
                    "исполнение сортировки морды в node сломалось: {out}{err}"
                );
            }
            // ⛔ «Молча пропустить» — значит отключить единственный
            // поведенческий гвард сортировки там, где node просто не стоит
            // (обычный случай для этого проекта: node в зависимостях нет).
            // Либо ставим node, либо явно и осознанно отключаем проверку.
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && std::env::var_os("SLSKRD_SKIP_NODE").is_some() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => panic!(
                "node не найден: поведенческая проверка сортировки морды не выполнена. \
                 Поставьте node (или соберите с SLSKRD_SKIP_NODE=1, если это осознанно)."
            ),
            Err(error) => panic!("node не смог запуститься: {error}"),
        }
    }
}
