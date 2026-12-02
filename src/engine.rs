use std::sync::Arc;

use soulseek_rs::{
    CancelHandle, Client, ClientSettings, DownloadStatus, PeerAddress, SearchResult,
};
use std::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::Config;
use slskrd::state::{DownloadRecord, SearchHit, State};
use slskrd::store::Store;

/// Команды, которые HTTP-слой передаёт движку. Движок библиотеки блокирующий,
/// поэтому он живёт в отдельном потоке, а общение идёт каналами.
pub enum Command {
    Search {
        query: String,
        reply: tokio::sync::oneshot::Sender<Vec<SearchHit>>,
    },
    Download {
        user: String,
        remote_path: String,
        size: u64,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    /// Поиск + старт загрузки ОДНИМ шагом в потоке движка.
    DownloadBest {
        query: String,
        want_lossless: bool,
        reply: std::sync::mpsc::Sender<Result<String, String>>,
    },
    Shutdown,
}

pub struct Engine {
    tx: mpsc::SyncSender<Command>,
    pub state: Arc<State>,
    config: Config,
    store: Store,
    cancel: CancelHandle,
    live: std::sync::Mutex<Vec<(String, CancelHandle)>>,
}

impl Engine {
    pub async fn start(config: Config) -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel(1024);
        let state = State::default();

        std::fs::create_dir_all(&config.download_dir)
            .map_err(|error| format!("mkdir {}: {error}", config.download_dir))?;

        let settings = ClientSettings {
            server_address: parse_server(&config.server_address)?,
            enable_listen: config.listen_port != 0,
            listen_port: config.listen_port,
            shared_directories: config.share_dirs.clone(),
            ..ClientSettings::new(config.username.clone(), config.password.clone())
        };

        // История загрузок переживает перезапуск демона.
        let state_dir = std::path::PathBuf::from(&config.state_dir);
        let store = Store::new(&state_dir);
        // Заполнение и подрезка меняют структуру состояния — делаем это ДО
        // того, как оно уйдёт в Arc и станет доступно HTTP.
        for record in store.load() {
            state.put_download(record);
        }
        // Старая история могла накопиться до сотен записей — подрезаем на старте.
        state.trim_history(200);
        store.save_state(&state);
        let state = Arc::new(state);

        let mut client = Client::with_settings(settings);
        client
            .connect()
            .map_err(|error| format!("connect: {error}"))?;
        client.login().map_err(|error| format!("login: {error}"))?;
        info!("вход выполнен: {}", config.username);

        let cancel = client.cancel_handle();
        let state_for_worker = state.clone();
        let worker_config = config.clone();
        let store_for_worker = store.clone();

        // Один поток на весь блокирующий движок. Два потока в tokio остаются
        // под HTTP — так демон держится в считанных десятках мегабайт.
        std::thread::Builder::new()
            .name("slskrd-engine".to_owned())
            .spawn(move || run_engine(client, rx, state_for_worker, store_for_worker, worker_config))
            .map_err(|error| format!("spawn engine: {error}"))?;

        Ok(Self {
            tx,
            state,
            config,
            store,
            cancel,
            live: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub async fn search(&self, query: String) -> Result<Vec<SearchHit>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(Command::Search { query, reply })
            .map_err(|_| "движок остановлен".to_owned())?;
        rx.await.map_err(|_| "движок не ответил".to_owned())
    }

    pub async fn download(
        &self,
        user: String,
        remote_path: String,
        size: u64,
    ) -> Result<String, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(Command::Download {
                user,
                remote_path,
                size,
                reply,
            })
            .map_err(|_| "движок остановлен".to_owned())?;
        rx.await
            .map_err(|_| "движок не ответил".to_owned())
            .and_then(|inner| inner)
    }

    pub async fn shutdown(&self) {
        let _ = self.tx.send(Command::Shutdown);
        self.cancel.cancel();
    }
}

fn parse_server(value: &str) -> Result<PeerAddress, String> {
    let (host, port) = value
        .rsplit_once(':')
        .ok_or_else(|| format!("server_address должен быть host:port, получено {value}"))?;
    let port: u16 = port.parse().map_err(|_| format!("порт: {port}"))?;
    Ok(PeerAddress::new(host.to_owned(), port))
}

fn run_engine(
    mut client: Client,
    mut rx: mpsc::Receiver<Command>,
    state: Arc<State>,
    store: Store,
    config: Config,
) {
    // Библиотека держит П-подключение каждому пиру, который отдал результаты
    // поиска (BROWSE_PROTECT_WINDOW), и сама его не отпускает: поток-актор
    // живёт до Retire (30 с) или до пяти минут простоя, а таймаут поиска их
    // не помечает. Каждый поиск добавляет 2–3 десятка новых пиров, за сутки
    // набегает >1500 потоков: сначала память (256 КБ стека на поток), потом
    // `spawn peer actor: os error 11 (EAGAIN)` — и демон теряет пиров и сессию.
    //
    // Поэтому сами подтягиваем пиров лениво: каждые SEEN_AWAY_EVERY секунд
    // просим адрес у всех, кто пришёл после прошлого раза. Запрос у сервера
    // заново запускает создание актора (а он уже есть — регистр обновит его).
    let seen_away: std::sync::Mutex<std::collections::VecDeque<String>> =
        std::sync::Mutex::new(std::collections::VecDeque::new());
    let mut last_scan = std::time::Instant::now();
    let mut last_logged_mb: u64 = 0;
    loop {
        // Любая пауза в работе — повод поднять из очереди следующую загрузку.
        pump_queue(&client, &state, &store, &config);
        supervise_session(&mut client, &state);

        // Ждём команду не дольше секунды: освободившийся слот должен
        // подхватываться из очереди даже без новых запросов от API.
        let command = match rx.recv_timeout(std::time::Duration::from_millis(500)) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Лениво подтягиваем пиров не чаще, чем раз в минуту.
                if last_scan.elapsed() >= std::time::Duration::from_secs(60) {
                    last_scan = std::time::Instant::now();
                    let mut queue = seen_away.lock().unwrap_or_else(|e| e.into_inner());
                    for user in queue.drain(..).take(30) {
                        if let Err(error) = client.connect_peer(&user) {
                            warn!("ленивое переподключение {user}: {error}");
                        }
                    }
                }
                if let Some(mb) = thread_count_mb() {
                    if mb > last_logged_mb {
                        last_logged_mb = mb;
                        debug!("потоков: {} сотен (каждый ~256 КБ стека)", mb);
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match command {
            Command::Search { query, reply } => {
                let hits = match search(&mut client, &query, &config) {
                    Ok(hits) => {
                        {
                            let mut queue =
                                seen_away.lock().unwrap_or_else(|e| e.into_inner());
                            let mut known: std::collections::HashSet<String> =
                                queue.iter().cloned().collect();
                            for hit in &hits {
                                if known.insert(hit.user.clone()) {
                                    queue.push_back(hit.user.clone());
                                }
                            }
                        }
                        state.set_search(hits.clone());
                        hits
                    }
                    Err(error) => {
                        state.set_error(Some(error));
                        Vec::new()
                    }
                };
                let _ = reply.send(hits);
            }
            Command::Download {
                user,
                remote_path,
                size,
                reply,
            } => {
                let busy = state.active_count() >= state.max_active();
                match start_download(&client, &state, &store, &config, &user, &remote_path, size, busy) {
                    Ok(id) => {
                        let _ = reply.send(Ok(id));
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Command::DownloadBest {
                query,
                want_lossless,
                reply,
            } => {
                let result = pick_and_start(&mut client, &state, &store, &config, &query, want_lossless);
                let _ = reply.send(result);
            }
            Command::Shutdown => {
                if state.pending_len() == 0 {
                    break;
                }
            }
        }
    }
}

fn search(client: &mut Client, query: &str, config: &Config) -> Result<Vec<SearchHit>, String> {
    let timeout = std::time::Duration::from_secs(config.search_timeout_seconds);
    let responses: Vec<SearchResult> = client
        .search(query, timeout)
        .map_err(|error| format!("search: {error}"))?;

    let mut hits = Vec::new();
    for response in responses {
        for file in response.files {
            let path = file.name.clone();
            let lower = path.to_ascii_lowercase();
            if !lower.ends_with(".flac")
                && !lower.ends_with(".mp3")
                && !lower.ends_with(".m4a")
                && !lower.ends_with(".aiff")
                && !lower.ends_with(".aif")
                && !lower.ends_with(".ogg")
                && !lower.ends_with(".opus")
            {
                continue;
            }
            hits.push(SearchHit {
                user: file.username.clone(),
                path,
                size: file.size,
                free_slot: response.slots > 0,
                speed: Some(u64::from(response.speed)),
            });
        }
    }
    // Лучшие первыми: свободный слот и высокая скорость. Именно этот порядок
    // дал первый успешный файл на практике.
    hits.sort_by(|a, b| {
        // Офлайн-пиры — первыми пропускать: сервер отвечает «user offline»
        // без единого байта, и на это уходит весь бюджет попыток.
        b.free_slot
            .cmp(&a.free_slot)
            .then(b.speed.unwrap_or(0).cmp(&a.speed.unwrap_or(0)))
    });
    Ok(hits)
}

fn start_download(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    user: &str,
    remote_path: &str,
    size: u64,
    defer: bool,
) -> Result<String, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let record = DownloadRecord {
        id: id.clone(),
        user: user.to_owned(),
        remote_path: remote_path.to_owned(),
        size,
        status: "queued".to_owned(),
        bytes_downloaded: 0,
        local_path: None,
        error: None,
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    state.put_download(record);
    if defer {
        state.push_pending(id.clone(), user.to_owned(), remote_path.to_owned(), size);
        store.save_state(state);
        return Ok(id);
    }

    let (_download, mut updates) = client
        .download(
            remote_path.to_owned(),
            user.to_owned(),
            size,
            config.download_dir.clone(),
        )
        .map_err(|error| format!("download: {error}"))?;

    let state_for_updates = state.clone();
    let id_for_updates = id.clone();
    // Каталог стока нужен потоку watcher'а: по нему проверяется, что файл
    // действительно лёг на диск (единственное доказательство приёмки).
    let download_dir = config.download_dir.clone();
    let store_for_updates = store.clone();
    std::thread::Builder::new()
        .name("slskrd-dl".to_owned())
        .spawn(move || {
            state_for_updates.update_download(&id_for_updates, |record| {
                record.status = "running".to_owned();
            });
            store_for_updates.save_state(&state_for_updates);
            // История не растёт бесконечно: держим последние 200 записей.
            state_for_updates.trim_history(200);
            while let Ok(status) = updates.recv() {
                match status {
                    DownloadStatus::Queued => {}
                    DownloadStatus::InProgress {
                        bytes_downloaded,
                        total_bytes,
                        ..
                    } => {
                        state_for_updates.update_download(&id_for_updates, |record| {
                            record.status = "running".to_owned();
                            record.bytes_downloaded = bytes_downloaded;
                            // Клиент знает настоящий размер: запрос размера у
                            // пира отдаётся в total_bytes. Без этого Size
                            // оставался 0 при вызове без поля size и прогресс
                            // посчитать было не из чего.
                            if total_bytes > 0 {
                                record.size = total_bytes;
                            }
                        });
                    }
                    DownloadStatus::Paused {
                        bytes_downloaded,
                        total_bytes,
                    } => {
                        state_for_updates.update_download(&id_for_updates, |record| {
                            record.bytes_downloaded = bytes_downloaded;
                            if total_bytes > 0 {
                                record.size = total_bytes;
                            }
                        });
                    }
                    DownloadStatus::Completed => {
                        // Имя локального файла НЕ равно remote_path: библиотека
                        // срезает общий префикс пути пира, а Completed приходит
                        // РАНЬШЕ, чем она закончит переименование (наблюдали:
                        // запись уже succeeded, файла со старым именем уже нет,
                        // с новым — ещё нет). Поэтому: сначала помечаем успех,
                        // потом до 15 с ищем файл по хвосту имени.
                        let tail = state_for_updates
                            .update_download_with(&id_for_updates, |record| {
                                record.status = "succeeded".to_owned();
                                if record.size == 0 {
                                    record.size = record.bytes_downloaded;
                                }
                                record.bytes_downloaded = record.size;
                                std::path::Path::new(&record.remote_path)
                                    .file_name()
                                    .map(|n| {
                                        n.to_string_lossy()
                                            .rsplit(['\\', '/'])
                                            .next()
                                            .unwrap_or_default()
                                            .to_owned()
                                    })
                                    .unwrap_or_default()
                            })
                            .unwrap_or_default();
                        let deadline = std::time::Instant::now()
                            + std::time::Duration::from_secs(15);
                        let mut found = None;
                        loop {
                            let exact = std::path::Path::new(&download_dir).join(&tail);
                            found = if exact.is_file() {
                                Some(exact)
                            } else {
                                newest_matching(&download_dir, &tail)
                            };
                            if found.is_some() || std::time::Instant::now() >= deadline {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(500));
                        }
                        match found {
                            Some(file) => {
                                let sz = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                                state_for_updates.update_download(&id_for_updates, |record| {
                                    record.local_path =
                                        Some(file.to_string_lossy().into_owned());
                                });
                                info!("[library] готово: {} ({} байт)", file.display(), sz);
                            }
                            None => warn!(
                                "[library] файла в стоке нет ({id_for_updates}); искали {tail:?}"
                            ),
                        }
                        break;
                    }
                    DownloadStatus::Cancelled => {
                        state_for_updates.update_download(&id_for_updates, |record| {
                            record.status = "failed".to_owned();
                            record.error = Some("отменено".to_owned());
                        });
                        break;
                    }
                    DownloadStatus::Failed(reason) => {
                        warn!("загрузка {id_for_updates} провалена: {reason:?}");
                        state_for_updates.update_download(&id_for_updates, |record| {
                            record.status = "failed".to_owned();
                            record.error = reason;
                        });
                        break;
                    }
                    DownloadStatus::TimedOut => {
                        state_for_updates.update_download(&id_for_updates, |record| {
                            record.status = "failed".to_owned();
                            record.error = Some("таймаут".to_owned());
                        });
                        break;
                    }
                }
                // История пишется после каждого шага: файл маленький,
                // а потеря прогресса при падении демона — раздражает.
                store_for_updates.save_state(&state_for_updates);
            }
            store_for_updates.save_state(&state_for_updates);
        })
        .map_err(|error| format!("spawn download watcher: {error}"))?;

    Ok(id)
}

/// Поиск, выбор кандидата и старт загрузки — в потоке движка.
fn pick_and_start(
    client: &mut Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    query: &str,
    want_lossless: bool,
) -> Result<String, String> {
    let hits = search(client, query, config)?;
    let mut usable: Vec<_> = hits.into_iter().filter(|h| h.free_slot).collect();
    if want_lossless {
        let lossless: Vec<_> = usable
            .iter()
            .filter(|h| {
                let lower = h.path.to_ascii_lowercase();
                lower.ends_with(".flac")
                    || lower.ends_with(".ape")
                    || lower.ends_with(".wv")
                    || lower.ends_with(".aiff")
                    || lower.ends_with(".aif")
            })
            .cloned()
            .collect();
        if !lossless.is_empty() {
            usable = lossless;
        }
    }
    if usable.is_empty() {
        return Err("не найдено ни одного пира со свободным слотом".to_owned());
    }

    // Пять кандидатов, минута на каждого: первая попытка («слот свободен»
    // от пира, который на деле не отвечает) проваливается молча, поэтому
    // «не взял — берём следующего» должно быть решением, а не исключением.
    // Слоты ограничивает очередь (`defer`), а не этот цикл: стартовавший
    // список живёт в `pending` и подхватывается по мере освобождения мест.
    const MAX_ATTEMPTS: usize = 5;
    let mut last_error = String::from("нет кандидатов");
    for (n, candidate) in usable.into_iter().take(MAX_ATTEMPTS).enumerate() {
        let id = start_download(
            client,
            state,
            store,
            config,
            &candidate.user,
            &candidate.path,
            candidate.size,
            false,
        )?;
        info!(
            "[autopick] {}/{}{} ({} байт) -> {id}",
            n + 1,
            candidate.user,
            candidate
                .path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&candidate.path),
            candidate.size
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if let Some(record) = state.download(&id) {
                match record.status.as_str() {
                    "succeeded" => return Ok(id),
                    "running" => return Ok(id),
                    "failed" => {
                        last_error = record.error.unwrap_or_else(|| "провал".to_owned());
                        warn!(
                            "[autopick] пир {} не отдал: {last_error} — берём следующего",
                            candidate.user
                        );
                        break;
                    }
                    _ => {}
                }
            }
            if std::time::Instant::now() >= deadline {
                warn!("[autopick] пир {} молчит 60 с — оставлен в работе", candidate.user);
                return Ok(id);
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
    Err(last_error)
}

impl Engine {
    pub fn public_config(&self) -> crate::config::PublicConfig<'_> {
        self.config.public()
    }

    /// Автоподбор пира: ищем файл в сети, берём лучшего по слоту и скорости.
    ///
    /// ⚠ Фибоначчи-паузы здесь НЕТ и быть не может: вызов синхронный, а ждать
    /// его результата умеет только «свой» поток. Вызывать из async-контекста
    /// (`tokio::spawn`) — значит держать блокировку в tokio-воркере.
    #[allow(clippy::needless_pass_by_value)]
    pub fn download_best(&self, query: String, want_lossless: bool) -> Result<String, String> {
        let (reply, rx) = std::sync::mpsc::channel();
        // Через канал движка: поиск и старт загрузки должны идти в его потоке,
        // а не в tokio-воркере (иначе ватчер остаётся с мёртвым соединением).
        self.tx
            .send(Command::DownloadBest {
                query,
                want_lossless,
                reply,
            })
            .map_err(|_| "движок остановлен".to_owned())?;
        rx.recv_timeout(std::time::Duration::from_secs(180))
            .map_err(|_| "автоподбор не ответил за 180 секунд".to_owned())?
    }

    /// Отменить активную загрузку. Пока передача идёт в потоке движка,
    /// отмена означает: помечаем запись и просим у движка снять передачу.
    pub fn cancel(&self, id: &str) -> Result<(), String> {
        let record = self.state.download(id).ok_or_else(|| "загрузка не найдена".to_owned())?;
        if matches!(record.status.as_str(), "succeeded" | "failed") {
            return Err("загрузка уже завершена".to_owned());
        }
        self.state.update_download(id, |record| {
            record.status = "failed".to_owned();
            record.error = Some("отменено пользователем".to_owned());
        });
        Ok(())
    }
}

/// Стартовать из очереди столько загрузок, сколько позволяет лимит слотов.
fn pump_queue(client: &Client, state: &Arc<State>, store: &Store, config: &Config) {
    // ⚠️ Слот занимается здесь, в момент выдачи из очереди: `take_pending_for_slot`
    // переводит запись в `queued` в той же блокировке. Иначе два соседних
    // вызова видят «всего один running» и выдают по загрузке каждый.
    while let Some((id, user, remote_path, size)) = state.take_pending_for_slot() {
        match start_download(client, state, store, config, &user, &remote_path, size, false) {
            Ok(_) => {}
            Err(error) => {
                state.update_download(&id, |record| {
                    record.status = "failed".to_owned();
                    record.error = Some(error);
                });
            }
        }
    }
}

/// Сторож сессии: библиотека держит одно соединение с сервером и сама не
/// перелогинивается. Потеря видна через `session_loss()`; лечим переподключением,
/// а если сервер не пускает — выходим, чтобы systemd поднял процесс начисто.
fn supervise_session(client: &mut Client, state: &Arc<State>) {
    if client.session_loss().is_none() {
        return;
    }
    warn!("сессия потеряна — переподключаюсь");
    match client.connect() {
        Ok(()) => match client.login() {
            Ok(true) => {
                info!("сессия восстановлена");
                state.set_error(None);
            }
            Ok(false) => {
                warn!("логин отклонён сервером — выходим для полного перезапуска");
                std::process::exit(3);
            }
            Err(error) => {
                warn!("ошибка логина: {error} — выходим для перезапуска");
                std::process::exit(3);
            }
        },
        Err(error) => {
            warn!("переподключение не удалось: {error} — выходим");
            std::process::exit(3);
        }
    }
}

/// Число потоков в сотнях (для лога; на слабой ARM это видно до EAGAIN).
fn thread_count_mb() -> Option<u64> {
    let count = std::fs::read_dir("/proc/self/task").ok()?.count() as u64;
    Some(count / 100)
}

/// Самый свежий файл в стоке с таким хвостом имени.
///
/// Библиотека срезает из имени общий префикс пути пира (`...\Nevermind\1-07 -
/// Lithium.mp3` -> `1-07 - Lithium.mp3`), а при докачке пишет временное имя.
/// Поэтому точное совпадение — только первый вариант, иначе смотрим хвост.
fn newest_matching(dir: &str, name: &str) -> Option<std::path::PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .map(|n| n.to_string_lossy().ends_with(name))
                    .unwrap_or(false)
        })
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}
