use std::sync::Arc;

use soulseek_rs::{
    CancelHandle, Client, ClientSettings, DownloadStatus, PeerAddress, SearchResult,
};
use std::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::state::{BeginOutcome, CancelOutcome, SearchHit, State};
use crate::store::Store;

/// Команда вместе с меткой постановки в очередь.
///
/// Без метки HTTP ждёт молча и отвечает «движок не ответил» без причины.
/// С меткой он получает «движок занят N секунд» — и понимает, что делать.
pub struct Queued {
    pub command: Command,
    pub queued_at: std::time::Instant,
}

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
    /// Повторить проваленную загрузку с другим пиром.
    Retry {
        id: String,
        reply: std::sync::mpsc::Sender<Result<String, String>>,
    },
    /// Отмена загрузки: делает её поток движка (он владеет клиентом).
    Cancel {
        ask: DeferredCancel,
        reply: std::sync::mpsc::Sender<Result<(), String>>,
    },
    /// Поиск + старт загрузки ОДНИМ шагом в потоке движка.
    DownloadBest {
        query: String,
        want_lossless: bool,
        /// Пиры, от которых НЕ брать файл: их передача только что сорвалась.
        avoid: Vec<String>,
        reply: std::sync::mpsc::Sender<Result<String, String>>,
    },
    Shutdown,
}

pub struct Engine {
    /// Приоритетная очередь: старт загрузки. Долгий поиск здесь не стоит.
    tx_urgent: mpsc::SyncSender<Queued>,
    /// Обычная очередь: поиск.
    tx_normal: mpsc::SyncSender<Queued>,
    pub state: Arc<State>,
    config: Config,
    store: Store,
    cancel: CancelHandle,
    live: std::sync::Mutex<Vec<(String, CancelHandle)>>,
    /// Момент старта — для аптайма в `/api/stats`.
    started_at: std::time::Instant,
}

impl Engine {
    pub async fn start(config: Config) -> Result<Self, String> {
        // ⛔ Одна очередь на всё — долгий поиск задерживает скачивание.
        // Две: urgent (скачать) и normal (искать).
        let (tx_urgent, rx_urgent) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (tx_normal, rx_normal) = mpsc::sync_channel(QUEUE_CAPACITY);
        let mut state = State::default();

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
        // Очередь ожидания переживает рестарт: без этого поставленные, но не
        // начатые загрузки просто исчезали.
        let restored = state.restore_pending(store.load_pending());
        if restored > 0 {
            info!("очередь восстановлена после рестарта: {restored}");
        }
        let interrupted = state.fail_interrupted();
        if interrupted > 0 {
            warn!("помечено прерванными ({interrupted}): передача умерла вместе с процессом");
        }
        store.save_state(&state);
        // Мусор от прошлых обрывов: .part, которым уже не суждено докачаться.
        verify_shares(&config);
        let removed = clean_stale_parts(&config.download_dir, STALE_PART_SECONDS);
        if removed > 0 {
            info!("удалено недокачанных .part на старте: {removed}");
        }

        let mut client = Client::with_settings(settings);
        client
            .connect()
            .map_err(|error| format!("connect: {error}"))?;
        // ⛔ `login()` отдаёт `Result<bool>`, и `Ok(false)` — это ОТКАЗ, а не
        // успех: сервер не дал сессию (занятое имя, неверный пароль, старая
        // сессия ещё жива). Проверка только `is_err()` печатала «вход
        // выполнен» без сессии, и дальше поиск молча отдавал пусто.
        match client.login().map_err(|error| format!("login: {error}"))? {
            true => {}
            false => {
                return Err(
                    "сервер отклонил вход (Ok(false)): имя занято, пароль неверен \
                     или старая сессия ещё держится"
                        .to_owned(),
                )
            }
        }
        info!("вход выполнен: {}", config.username);

        // ⛔ Потолок пула пиров держим ВНУТРИ библиотеки.
        //
        // Она заводит поток-актор на каждого пира, отдавшего результаты поиска,
        // и отпускает его лишь после 5 минут простоя — а наше ленивое
        // переподключение его будит, поэтому пул сам не схлопывается
        // (замер: 1037 после трёх поисков -> плато 525 навсегда).
        //
        // При переполнении реестр выселяет самый старый НЕзанятый актор и тот
        // завершается. Пиры с активной передачей защищены от выселения
        // (`protected_peers`), так что загрузкам потолок не мешает.
        client.set_max_peers(MAX_PEERS);

        let cancel = client.cancel_handle();
        let state = Arc::new(state);
        let state_for_worker = state.clone();
        let worker_config = config.clone();
        let store_for_worker = store.clone();

        // Один поток на весь блокирующий движок. Два потока в tokio остаются
        // под HTTP — так демон держится в считанных десятках мегабайт.
        std::thread::Builder::new()
            .name("slskrd-engine".to_owned())
            .spawn(move || {
                run_engine(
                    client,
                    rx_urgent,
                    rx_normal,
                    state_for_worker,
                    store_for_worker,
                    worker_config,
                )
            })
            .map_err(|error| format!("spawn engine: {error}"))?;

        Ok(Self {
            tx_urgent,
            tx_normal,
            state,
            config,
            store,
            cancel,
            live: std::sync::Mutex::new(Vec::new()),
            started_at: std::time::Instant::now(),
        })
    }

    /// Поиск без обрезки — внутренний, для автоподбора.
    pub async fn search(&self, query: String) -> Result<Vec<SearchHit>, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.enqueue(&self.tx_normal, Command::Search { query, reply })?;
        rx.await.map_err(|_| "движок не ответил".to_owned())
    }

    pub async fn download(
        &self,
        user: String,
        remote_path: String,
        size: u64,
    ) -> Result<String, String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.enqueue(
            &self.tx_urgent,
            Command::Download {
                user,
                remote_path,
                size,
                reply,
            },
        )?;
        rx.await
            .map_err(|_| "движок не ответил".to_owned())
            .and_then(|inner| inner)
    }

    /// Положить команду в канал, не блокируя tokio-воркер.
    ///
    /// ⛔ `SyncSender::send` блокирующий: при полном канале он замораживает
    /// воркер и с ним весь HTTP (так у нас уже «висели» загрузки на нуле).
    /// `try_send` превращает «канал полон» во внятную ошибку немедленно.
    fn enqueue(&self, tx: &mpsc::SyncSender<Queued>, command: Command) -> Result<(), String> {
        tx.try_send(Queued {
            command,
            queued_at: std::time::Instant::now(),
        })
        .map_err(|error| match error {
            mpsc::TrySendError::Full(_) => "очередь движка переполнена".to_owned(),
            mpsc::TrySendError::Disconnected(_) => "движок остановлен".to_owned(),
        })
    }

    /// Повторить проваленную загрузку (с другим пиром).
    pub async fn retry(&self, id: String) -> Result<String, String> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.enqueue(&self.tx_urgent, Command::Retry { id, reply })?;
        rx.recv_timeout(COMMAND_MAX_WAIT)
            .map_err(|_| "движок не ответил на повтор".to_owned())?
    }

    pub async fn shutdown(&self) {
        let _ = self.enqueue(&self.tx_urgent, Command::Shutdown);
        self.cancel.cancel();
    }
}

/// Сколько команда может прождать в очереди, прежде чем считается протухшей.
///
/// Ориентир — самые долгие операции: поиск 15 с, автоподбор до пяти попыток
/// по 60 с. 300 с покрывает и то, и другое, а настоящий завис виден за пять
/// минут, а не за десять.
const COMMAND_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Ёмкость каждого канала. Реальный трафик — единицы команд в минуту;
/// маленькая ёмкость делает переполнение заметным сразу, а не «потом».
const QUEUE_CAPACITY: usize = 128;

fn parse_server(value: &str) -> Result<PeerAddress, String> {
    let (host, port) = value
        .rsplit_once(':')
        .ok_or_else(|| format!("server_address должен быть host:port, получено {value}"))?;
    let port: u16 = port.parse().map_err(|_| format!("порт: {port}"))?;
    Ok(PeerAddress::new(host.to_owned(), port))
}

/// Забрать следующую команду: сначала приоритетная очередь, потом обычная.
///
/// `None` — команды не пришло за отведённое время (движок простаивает),
/// `Some(None)` — обе очереди закрыты, пора выходить.
pub fn next_command(
    urgent: &mpsc::Receiver<Queued>,
    normal: &mpsc::Receiver<Queued>,
    wait: std::time::Duration,
) -> Option<Option<Queued>> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        // Приоритет проверяем КАЖДЫЙ раз: пока ждали обычную, могла прийти срочная.
        match urgent.try_recv() {
            Ok(queued) => return Some(Some(queued)),
            Err(mpsc::TryRecvError::Disconnected) => return Some(None),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        match normal.recv_timeout(left.min(std::time::Duration::from_millis(200))) {
            Ok(queued) => return Some(Some(queued)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Обычная очередь закрыта — но приоритетная могла остаться живой.
                return match urgent.try_recv() {
                    Ok(queued) => Some(Some(queued)),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => Some(None),
                };
            }
        }
    }
}

fn run_engine(
    mut client: Client,
    rx_urgent: mpsc::Receiver<Queued>,
    rx_normal: mpsc::Receiver<Queued>,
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
    let seen_away: std::sync::Mutex<PeerBacklog> =
        std::sync::Mutex::new(PeerBacklog::default());
    let mut last_scan = std::time::Instant::now();
    let mut last_stall_check = std::time::Instant::now();
    let mut last_logged_mb: u64 = 0;
    loop {
        // Любая пауза в работе — повод поднять из очереди следующую загрузку.
        pump_queue(&client, &state, &store, &config);
        supervise_session(&mut client, &state);
        // ⛔ Таймаут передач проверяется КАЖДЫЙ виток, а не только когда пришла
        // команда. Раньше `stalled_running` стоял в ветке исполнения команды:
        // сервис, в который ничего не приходит, не проверял простой никогда —
        // то есть механизм не работал ровно тогда, когда зависание и случается.
        // Раз в 5 с — это про запас: лишних блокировок состояния не даёт,
        // а зависшая передача видна за минуту даже при полной тишине.
        if last_stall_check.elapsed() >= STALL_CHECK_EVERY {
            last_stall_check = std::time::Instant::now();
            if let Some(stuck) = state.stalled_running(config.transfer_timeout_seconds) {
                for id in stuck {
                    if let Some(record) = state.download(&id) {
                        warn!(
                            "загрузка {id} без прогресса дольше {} с — снимаю",
                            config.transfer_timeout_seconds
                        );
                        let ask = DeferredCancel {
                            user: record.user.clone(),
                            path: record.remote_path.clone(),
                            id: id.clone(),
                            was_queued: false,
                        };
                        let _ = cancel_stuck(&client, &state, &store, &ask);
                    }
                }
            }
        }

        // Ждём команду не дольше секунды: освободившийся слот должен
        // подхватываться из очереди даже без новых запросов от API.
        let queued = match next_command(
            &rx_urgent,
            &rx_normal,
            std::time::Duration::from_millis(500),
        ) {
            Some(Some(queued)) => queued,
            Some(None) => break,
            None => {
                // Лениво подтягиваем пиров не чаще, чем раз в минуту.
                if last_scan.elapsed() >= std::time::Duration::from_secs(60) {
                    last_scan = std::time::Instant::now();
                    // ⛔ Без потолка список пополнялся всеми пирами из поиска
                    // (сотни), а разбирался медленнее — рос неограниченно.
                    let batch = {
                        let mut backlog = seen_away.lock().unwrap_or_else(|e| e.into_inner());
                        backlog.take_batch(RECONNECT_PER_MINUTE)
                    };
                    if let Some(dropped) = batch.dropped {
                        warn!(
                            "ленивое переподключение: отброшено {dropped} имён (список был полон)"
                        );
                    }
                    for user in batch.peers {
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
        };
        // Протухшая команда: клиент уже не ждёт «старые» данные, а движок
        // был занят чем-то долгим. Отвечаем отказом и не исполняем.
        let waited = queued.queued_at.elapsed();
        if waited > COMMAND_MAX_WAIT {
            warn!(
                "команда прождала {:.0} с в очереди — отказ (движок был занят)",
                waited.as_secs_f64()
            );
            reject_stale(queued.command, waited);
            continue;
        }
        match queued.command {
            Command::Search { query, reply } => {
                let hits = match search(&mut client, &query, &config) {
                    Ok(hits) => {
                        {
                            let mut backlog =
                                seen_away.lock().unwrap_or_else(|e| e.into_inner());
                            let mut known: std::collections::HashSet<String> =
                                backlog.queue.iter().cloned().collect();
                            for hit in &hits {
                                if known.insert(hit.user.clone()) {
                                    backlog.push(hit.user.clone());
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
                match start_download(&client, &state, &store, &config, &user, &remote_path, size, false) {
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
                avoid,
                reply,
            } => {
                let result =
                    pick_and_start(&mut client, &state, &store, &config, &query, want_lossless, &avoid);
                let _ = reply.send(result);
            }
            Command::Retry { id, reply } => {
                let result = retry_download(&mut client, &state, &store, &config, &id);
                let _ = reply.send(result);
            }
            Command::Cancel { ask, reply } => {
                let result = cancel_download(&client, &state, &store, &ask);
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
                // ⛔ Поле `speed` в ответе пира — КИЛОБИТЫ в секунду
                // (1 Кбит = 125 байт/с). Но сеть шлёт в нём мусор: на живой
                // выборке 60 из 60 ответов дали >200 МБ/с при u32 в поле,
                // то есть пиры пишут туда не килобиты, а что попало. Поэтому
                // наружу отдаём байты/с только для правдоподобных значений,
                // иначе None — сортировка тогда не выносит мусор наверх.
                speed: {
                    let kbit = u64::from(response.speed);
                    let plausible = kbit > 0 && kbit * 125 <= MAX_PLAUSIBLE_PEER_SPEED;
                    plausible.then_some(kbit * 125)
                },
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
    start_download_claimed(client, state, store, config, user, remote_path, size, defer, None)
}

/// То же, но с явно заданной записью.
///
/// `existing = Some(id)` — запись УЖЕ создана и выдана из очереди
/// (`take_pending_for_slot` перевёл её в `running`). Для такой записи нельзя
/// звать `begin_or_reuse`: она найдёт её же (running), вставит копию с тем же
/// id и СБРОСИТ статус в `queued` — прогресс и удержание слота теряются.
/// Найдено ревью Claude.
#[allow(clippy::too_many_arguments)]
fn start_download_claimed(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    user: &str,
    remote_path: &str,
    size: u64,
    defer: bool,
    existing: Option<String>,
) -> Result<String, String> {
    // ⛔ Повтор того же файла с того же пира — всегда дубль: пир не отдаст его
    // быстрее, а провал запишется дважды. На живом замере было 8 пар повторов
    // по три штуки (агентские повторы fetch). Отдаём id уже идущей загрузки.
    // ⛔ Проверка дубля и вставка — в ОДНОЙ блокировке (`begin_or_reuse`).
    // Раздельные `find_active` + `put_download` оставляли окно: два
    // параллельных запроса оба видели «дубля нет» и создавали по загрузке.
    let from_queue = existing.is_some();
    let id = match existing {
        // Запись заведена и слот уже взят очередью: ничего не вставляем.
        Some(id) => id,
        None => {
            // ⛔ Происхождение записи берём ЯВНО, а не из статуса: у
            // переиспользованной записи статус тоже может быть `queued`, и
            // тогда её пытались бы стартовать повторно. Ревью Gemini (2-й круг).
            match state.begin_or_reuse(
                uuid::Uuid::new_v4().to_string(),
                user,
                remote_path,
                size,
            ) {
                // Этот файл уже качается — второй раз не стартуем.
                BeginOutcome::Existing(id) => return Ok(id),
                BeginOutcome::Created(id) => id,
            }
        }
    };
    if defer {
        state.push_pending(id.clone(), user.to_owned(), remote_path.to_owned(), size);
        store.save_state(state);
        return Ok(id);
    }
    if !from_queue {
        if let Some(holder_id) = state.claim_slot(&id) {
            // ⛔ Слотов нет — но запись УЖЕ в очереди (`claim_slot` её положил).
            // Раньше это отдавалось как ошибка без сохранения: агент не получал
            // id, а после рестарта запись и место в очереди пропадали. Это
            // очередь, а не отказ. Найдено ревью Claude.
            store.save_state(state);
            debug!("загрузка {id} поставлена в очередь (держит {holder_id})");
            return Ok(id);
        }
    }

    // ⛔ Отметку прогресса ставим ДО `client.download`: запись уже `running`
    // (слот занят), и если библиотека зависнет прямо в этом вызове, отчёт
    // простоя не увидит запись вовсе — она не попадёт в `progress`, а
    // `stalled_running` смотрит только те, что там есть. Найдено ревью ChatGPT.
    state.note_progress(&id, 0);

    // ⛔ Слот уже занят (claim_slot выше), поэтому отказ библиотеки НЕ должен
    // просто возвращать Err: запись осталась бы `running` вне очереди, висела
    // в лимите навсегда и занимала место среди max_active_downloads. Живой
    // замер: три подряд отказа → три вечно `running` записи с нулём байт.
    let (_download, mut updates) = match client.download(
        remote_path.to_owned(),
        user.to_owned(),
        size,
        config.download_dir.clone(),
    ) {
        Ok(pair) => pair,
        Err(error) => {
            state.update_download(&id, |record| {
                record.status = "failed".to_owned();
                record.error = Some(format!("не удалось начать передачу: {error}"));
            });
            store.save_state(state);
            return Err(format!("download: {error}"));
        }
    };

    let state_for_updates = state.clone();
    let id_for_updates = id.clone();
    // Каталог стока нужен потоку watcher'а: по нему проверяется, что файл
    // действительно лёг на диск (единственное доказательство приёмки).
    let download_dir = config.download_dir.clone();
    let store_for_updates = store.clone();
    std::thread::Builder::new()
        .name("slskrd-dl".to_owned())
        .spawn(move || {
            state_for_updates.note_progress(&id_for_updates, 0);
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
                        // ⛔ Терминальную запись не трогаем ВООБЩЕ: отмена в
                        // библиотеке асинхронна, и до события Cancelled приходят
                        // ещё InProgress. Они дописывали байты, и API показывал
                        // «отменено», но с растущим прогрессом. Проверено живьём.
                        // Найдено ревью Qwen.
                        state_for_updates.update_download(&id_for_updates, |record| {
                            if record.status == "queued" || record.status == "running" {
                                record.status = "running".to_owned();
                                record.bytes_downloaded = bytes_downloaded;
                                // Клиент знает настоящий размер: запрос размера у
                                // пира отдаётся в total_bytes. Без этого Size
                                // оставался 0 при вызове без поля size и прогресс
                                // посчитать было не из чего.
                                if total_bytes > 0 {
                                    record.size = total_bytes;
                                }
                                // (5) Ориентир для сверки целостности: если
                                // каталожного размера не было, берём первое
                                // сообщение пира. Оно не меньше реального файла,
                                // а сверка ищет именно «короче ожидаемого».
                                if record.expected_size == 0 && total_bytes > 0 {
                                    record.expected_size = total_bytes;
                                }
                            }
                        });
                        state_for_updates.note_progress(&id_for_updates, bytes_downloaded);
                    }
                    DownloadStatus::Paused {
                        bytes_downloaded,
                        total_bytes,
                    } => {
                        state_for_updates.note_progress(&id_for_updates, bytes_downloaded);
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
                        // ⛔ Возвращаем признак перехода: если запись уже
                        // терминальная (отменили или сняли по простою), вся
                        // постобработка (поиск файла, проверка, completed_total)
                        // идти НЕ должна — иначе отменённая загрузка засчитается
                        // успешной. Найдено ревью Claude.
                        let (transitioned, tail) = state_for_updates
                            .update_download_with(&id_for_updates, |record| {
                                let transitioned =
                                    record.status == "queued" || record.status == "running";
                                if transitioned {
                                    record.status = "succeeded".to_owned();
                                }
                                if record.size == 0 {
                                    record.size = record.bytes_downloaded;
                                }
                                record.bytes_downloaded = record.size;
                                let tail = std::path::Path::new(&record.remote_path)
                                    .file_name()
                                    .map(|n| {
                                        n.to_string_lossy()
                                            .rsplit(['\\', '/'])
                                            .next()
                                            .unwrap_or_default()
                                            .to_owned()
                                    })
                                    .unwrap_or_default();
                                (transitioned, tail)
                            })
                            .unwrap_or_default();
                        if !transitioned {
                            info!(
                                "[library] {id_for_updates}: Completed для уже завершённой записи — пропускаю"
                            );
                            break;
                        }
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
                                // ⛔ «Completed» от библиотеки значит «передача
                                // кончилась», а не «файл целый». Битые FLAC уже
                                // попадали в сток и всплывали на разборе вручную.
                                // Ожидаемый размер — каталожный (из результата
                                // поиска) или, если его не было, первое сообщение
                                // пира в InProgress. Свой `size` библиотека
                                // затирает фактическим, поэтому он не годится.
                                // ⛔ НЕ `size`: библиотека перезаписывает его
                                // фактически полученным, и оборванная передача
                                // даёт совпадающие значения — сверка проходит
                                // впустую. Ориентир — размер из каталога пира.
                                // ⛔ Только `expected_size` (размер из каталога
                                // пира). `.max(size).max(bytes_downloaded)` брал
                                // НАИБОЛЬШЕЕ, а перезаписанные значения при
                                // обрыве могут его превышать — порог завышался и
                                // усечённый файл проходил проверку. Ревью Gemini.
                                let expected = state_for_updates
                                    .download(&id_for_updates)
                                    .map(|record| record.expected_size)
                                    .unwrap_or(0);
                                if expected == 0 {
                                    // ⛔ Сверять не с чем: `/download` без `size`
                                    // парсится как 0, и пир так и не сообщил
                                    // объём. Молча выдавать «целый» нельзя —
                                    // это и была дыра, ради которой вводился
                                    // expected_size. Говорим прямо.
                                    warn!(
                                        "[library] {id_for_updates}: размер неизвестен — целостность НЕ проверена"
                                    );
                                }
                                match verify_download_sized(&file, expected) {
                                    Ok(()) => state_for_updates.bump_completed(),
                                    Err(reason) => {
                                        warn!(
                                            "[library] файл повреждён: {} — {reason}",
                                            file.display()
                                        );
                                        state_for_updates.update_download(
                                            &id_for_updates,
                                            |record| {
                                                record.status = "failed".to_owned();
                                                record.error =
                                                    Some(format!("повреждённый файл: {reason}"));
                                            },
                                        );
                                    }
                                }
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
                            // Терминальный исход, поставленный раньше (например
                            // «остановлено: нет прогресса»), не переписываем.
                            if record.status == "queued" || record.status == "running" {
                                record.status = "cancelled".to_owned();
                                record.error = Some("отменено".to_owned());
                            }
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
    avoid: &[String],
) -> Result<String, String> {
    let hits = search(client, query, config)?;
    let mut usable: Vec<_> = hits
        .into_iter()
        .filter(|h| h.free_slot)
        // ⛔ Пир, только что не отдавший файл (`The user went offline`,
        // `Overwhelmed with requests`), оказывается первым и по слоту, и по
        // скорости — и автоподбор звал его снова, тратя на провал ещё 15 с.
        // Агент, который сам повторяет fetch после transfer_failed, получал
        // ТУ ЖЕ загрузку. Найдено ревью Claude («может ли новый fetch взять
        // того же пира») — да, мог.
        .filter(|h| !avoid.iter().any(|name| name == &h.user))
        .collect();
    // ⛔ Порядок ответов сетевого поиска — это порядок прихода пакетов, а не
    // качество пира: `search()` сортирует, но фильтр `free_slot` и потери при
    // отборе перемешивают. Прежде брались ПЕРВЫЕ три — фактически случайные.
    // Агентскому пути нужен тот же порядок, что отдаёт `/api/searches`.
    usable.sort_by(|a, b| {
        b.free_slot
            .cmp(&a.free_slot)
            .then(b.speed.unwrap_or(0).cmp(&a.speed.unwrap_or(0)))
            .then(b.size.cmp(&a.size))
    });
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
            // Отбор по формату сохраняет порядок `usable` — пиры с лучшей
            // скоростью остаются первыми, `take(MAX_ATTEMPTS)` берёт их.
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
    const MAX_ATTEMPTS: usize = 3;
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
        // Запоминаем запрос: по нему следующий автоподбор поймёт, чьи провалы
        // относятся к этому треку (см. `DownloadRecord::query`).
        state.set_query(&id, query);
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
        // ⛔ 60 с на КАЖДОГО из пяти кандидатов давали до 5 минут ожидания в
        // HTTP-ручке: `/api/fetch` висел 75 с, а клиент думал, что поиск не
        // работает. Пир либо отвечает быстро (`running`), либо уже прислал
        // провал; 15 с достаточно, чтобы увидеть первое событие.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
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
                info!(
                    "[autopick] пир {} ещё не начал отдавать за 15 с — оставлен в очереди",
                    candidate.user
                );
                return Ok(id);
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
    Err(last_error)
}

impl Engine {
    /// Служебные числа для `/api/stats`.
    ///
    /// Потоки и память читаются из `/proc/self` — без сторонних крейтов.
    pub fn stats(&self) -> serde_json::Value {
        let threads = std::fs::read_dir("/proc/self/task")
            .map(|dir| dir.count())
            .unwrap_or(0);
        let rss_kb = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find(|line| line.starts_with("VmRSS:"))
                    .and_then(|line| line.split_whitespace().nth(1))
                    .and_then(|value| value.parse::<u64>().ok())
            })
            .unwrap_or(0);
        serde_json::json!({
            "uptime_seconds": self.started_at.elapsed().as_secs(),
            "threads": threads,
            "rss_bytes": rss_kb.saturating_mul(1024),
            "active_downloads": self.state.active_count(),
            "pending": self.state.pending_len(),
            "total_downloads": self.state.downloads().len(),
            "completed_total": self.state.completed_total(),
            "max_active_downloads": self.state.max_active(),
            "last_error": self.state.last_error(),
        })
    }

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
        self.download_best_avoiding(query, want_lossless, Vec::new())
    }

    /// То же, но с запретом на пиров: их передача только что сорвалась.
    ///
    /// `avoid` не бывает пустым на бесконечное время: `/api/fetch` кладёт туда
    /// пиров из недавних `failed` по этому же треку. Пустой список — обычный
    /// автоподбор, поведение прежнее.
    pub fn download_best_avoiding(
        &self,
        query: String,
        want_lossless: bool,
        avoid: Vec<String>,
    ) -> Result<String, String> {
        let (reply, rx) = std::sync::mpsc::channel();
        // Через канал движка: поиск и старт загрузки должны идти в его потоке,
        // а не в tokio-воркере (иначе ватчер остаётся с мёртвым соединением).
        self.enqueue(
            &self.tx_urgent,
            Command::DownloadBest {
                query,
                want_lossless,
                avoid,
                reply,
            },
        )?;
        rx.recv_timeout(COMMAND_MAX_WAIT)
            .map_err(|_| "автоподбор не ответил: движок занят".to_owned())?
    }

    /// Отменить активную загрузку. Пока передача идёт в потоке движка,
    /// отмена означает: помечаем запись и просим у движка снять передачу.
    pub fn cancel(&self, id: &str) -> Result<(), String> {
        let record = self.state.download(id).ok_or_else(|| "загрузка не найдена".to_owned())?;
        if matches!(record.status.as_str(), "succeeded" | "failed") {
            return Err("загрузка уже завершена".to_owned());
        }
        // ⛔ Раньше здесь только ставился статус `failed`, а библиотеку никто
        // не просил сбросить передачу: файл продолжал качаться и занимать слот.
        // Теперь отмена идёт через движок (он владеет клиентом).
        let deferred = self.state.drop_pending(id);
        let ask = DeferredCancel {
            user: record.user.clone(),
            path: record.remote_path.clone(),
            id: id.to_owned(),
            was_queued: deferred,
        };
        let (reply, rx) = mpsc::channel();
        self.enqueue(&self.tx_urgent, Command::Cancel { ask, reply })?;
        rx.recv_timeout(COMMAND_MAX_WAIT)
            .map_err(|_| "движок не ответил на отмену".to_owned())?
    }
}

/// Стартовать из очереди столько загрузок, сколько позволяет лимит слотов.
fn pump_queue(client: &Client, state: &Arc<State>, store: &Store, config: &Config) {
    // ⚠️ Слот занимается здесь, в момент выдачи из очереди: `take_pending_for_slot`
    // переводит запись в `queued` в той же блокировке. Иначе два соседних
    // вызова видят «всего один running» и выдают по загрузке каждый.
    while let Some((id, user, remote_path, size)) = state.take_pending_for_slot() {
        // ⛔ Запись взята из очереди и УЖЕ в `running`: передаём её id явно,
        // иначе `begin_or_reuse` перезапишет её копией и сбросит статус.
        // Найдено ревью Claude.
        match start_download_claimed(
            client,
            state,
            store,
            config,
            &user,
            &remote_path,
            size,
            false,
            Some(id.clone()),
        ) {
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

/// Сколько пиров переспрашивать за один проход (раз в минуту).
///
/// Каждый `connect_peer` заставляет библиотеку заново зарегистрировать актора,
/// и старый завершается. Толпа сразу — тот самый потолок потоков, от которого
/// лечились; 60 в минуту убирает не меньше, чем создаёт поиск (25–30).
pub const RECONNECT_PER_MINUTE: usize = 60;

/// Сколько имён хранить в списке ожидания.
///
/// Список пополняется ВСЕМИ пирами из поиска (сотни), а разбирается по 60 в
/// минуту — без потолка он рос бы неограниченно. Старые имена всё равно
/// протухли: их акторы уже отпущены или уйдут сами.
pub const BACKLOG_MAX: usize = 500;

/// Список пиров, которых надо переспросить, чтобы отпустить их потоки.
///
/// Отдельная структура, а не `VecDeque`: у неё есть потолок и учёт отброшенных.
#[derive(Default)]
pub struct PeerBacklog {
    pub queue: std::collections::VecDeque<String>,
    /// Сколько имён выкинули в последнем пополнении (для лога).
    pub dropped: Option<usize>,
}

/// Пачка, которую движок переспросит прямо сейчас.
pub struct ReconnectBatch {
    pub peers: Vec<String>,
    pub dropped: Option<usize>,
}

impl PeerBacklog {
    /// Добавить пира; при переполнении выкидываются самые старые.
    pub fn push(&mut self, user: String) {
        self.queue.push_back(user);
        while self.queue.len() > BACKLOG_MAX {
            self.queue.pop_front();
            self.dropped = Some(self.dropped.unwrap_or(0) + 1);
        }
    }

    /// Взять до `limit` имён и очистить учёт отброшенных.
    ///
    /// ⚠️ `drain(..).take(limit)` НЕ работает: `drain` осушает вектор целиком,
    /// и `take` лишь отрезает уже опустевшее — очередь терялась. Поэтому берём
    /// `pop_front` ровно `limit` раз.
    pub fn take_batch(&mut self, limit: usize) -> ReconnectBatch {
        let mut peers = Vec::with_capacity(limit.min(self.queue.len()));
        for _ in 0..limit {
            match self.queue.pop_front() {
                Some(user) => peers.push(user),
                None => break,
            }
        }
        ReconnectBatch {
            peers,
            dropped: self.dropped.take(),
        }
    }
}

/// Возраст `.part`, после которого файл считается мусором обрыва.
///
/// Библиотека не удаляет недокачанное сама: обрыв пира оставлял файл навсегда
/// и диск копился «битыми flac» на разборе. Сутки — с большим запасом: живая
/// загрузка столько не качается.
const STALE_PART_SECONDS: u64 = 24 * 60 * 60;

/// Удалить `.part` старше `max_age_secs`. Возвращает число удалённых.
pub fn clean_stale_parts(dir: &str, max_age_secs: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_part = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"));
        if !is_part {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age.as_secs() > max_age_secs);
        if old_enough && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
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

/// Запрос на отмену, переданный в поток движка.
pub struct DeferredCancel {
    pub user: String,
    pub path: String,
    pub id: String,
    /// Была ли загрузка в очереди (тогда библиотеку дёргать не нужно).
    pub was_queued: bool,
}

/// Снять передачу в библиотеке и отметить запись отменённой.
fn cancel_download(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    ask: &DeferredCancel,
) -> Result<(), String> {
    // ⛔ Сначала АТОМАРНО отбираем запись, и только потом трогаем библиотеку.
    // Иначе (как раньше) `cancel_download` уходил в библиотеку ещё до проверки
    // статуса — в том числе для передачи, которая уже завершилась, а по
    // контракту `Completed` приходит ДО переименования `.part`.
    // Ревью Gemini (двойная блокировка) и ChatGPT (порядок вызова).
    let label = if ask.was_queued {
        "отменено пользователем (была в очереди)"
    } else {
        "отменено пользователем"
    };
    match state.cancel_result(&ask.id, label.to_owned()) {
        // Уже терминальная или её нет — библиотеку не трогаем, и не врём,
        // будто отменили. Найдено ревью Claude.
        CancelOutcome::AlreadyFinished => {
            return Err("загрузка уже завершена — отменять нечего".to_owned())
        }
        CancelOutcome::NotFound => return Err("загрузка не найдена".to_owned()),
        CancelOutcome::Cancelled => {}
    }
    // ⛔ Отменённую запись надо вынуть из очереди: иначе элемент переживает
    // запись и висит мусором. Найдено ревью ChatGPT.
    state.drop_pending(&ask.id);
    let library_had_it = !ask.was_queued && client.cancel_download(&ask.user, &ask.path);
    let label = if library_had_it {
        "отменено пользователем"
    } else if ask.was_queued {
        "отменено пользователем (была в очереди)"
    } else {
        // Библиотека уже не знала эту передачу: отменять нечего,
        // но и притворяться, что отменили, нечестно.
        "отменено пользователем (передача уже не шла)"
    };
    state.update_download(&ask.id, |record| {
        record.error = Some(label.to_owned());
    });
    store.save_state(state);
    Ok(())
}

/// Ответить отказом тому, кто ждёт результат протухшей команды.
fn reject_stale(command: Command, waited: std::time::Duration) {
    let reason = format!("движок занят {:.0} с — команда устарела", waited.as_secs_f64());
    match command {
        Command::Search { reply, .. } => {
            // У поиска ответ — просто список: пустой означает «ничего не нашли».
            // Отказ виден в журнале; клиент не должен ждать ещё раз.
            warn!("устаревший поиск отклонён: {reason}");
            let _ = reply.send(Vec::new());
        }
        Command::Download { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::DownloadBest { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Cancel { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Retry { reply, .. } => {
            let _ = reply.send(Err(reason));
        }
        Command::Shutdown => {}
    }
}

/// Проверить скачанный файл: размер и (для FLAC) читаемость заголовка.
///
/// ⛔ Размер библиотека пишет свой, и он же лежит в записи — сверять его с
/// самим собой бессмысленно. Сверяем ФАКТИЧЕСКИЙ размер на диске с тем, что
/// заявил пир, и требуем узнаваемого заголовка формата: нулевой файл или
/// обрезанный кусок маскировались под «готово».
pub fn verify_download(file: &std::path::Path) -> Result<(), String> {
    verify_download_sized(file, 0)
}

/// То же, но со сверкой объёма.
///
/// ⛔ Библиотека переписывает `size` на то, что сообщил пир в `InProgress`
/// (проверено: заявленные 131 МБ стали 35 МБ), а `Completed` приходит и на
/// ОБОРВАННУЮ передачу. Сигнатуры `fLaC` в начале файла достаточно, чтобы
/// обрезанный FLAC прошёл проверку, поэтому сверяем ещё и длину: файл короче
/// ожидаемого — недокачанный. `expected == 0` значит «размер неизвестен»,
/// сверять не с чем.
pub fn verify_download_sized(file: &std::path::Path, expected: u64) -> Result<(), String> {
    let meta = std::fs::metadata(file).map_err(|error| format!("нет файла: {error}"))?;
    if meta.len() == 0 {
        return Err("файл нулевого размера".to_owned());
    }
    if expected > 0 && meta.len() < expected {
        return Err(format!(
            "недокачано: {} из {expected} байт",
            meta.len()
        ));
    }
    let ext = file
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "flac" {
        return Ok(());
    }
    let mut header = [0u8; 4];
    use std::io::Read;
    let mut file_handle =
        std::fs::File::open(file).map_err(|error| format!("не открылся: {error}"))?;
    file_handle
        .read_exact(&mut header)
        .map_err(|error| format!("обрезан: {error}"))?;
    if &header != b"fLaC" {
        return Err("не FLAC (нет сигнатуры fLaC)".to_owned());
    }
    Ok(())
}

/// Повторить загрузку с ДРУГИМ пиром.
///
/// ⛔ Провал пира в Soulseek — норма (ушёл офлайн, отдал битый файл). Запись
/// оставалась `failed` навсегда, и клиенту приходилось искать заново.
pub fn retry_download(
    client: &mut Client,
    state: &Arc<State>,
    store: &Store,
    config: &Config,
    id: &str,
) -> Result<String, String> {
    let record = state.download(id).ok_or_else(|| "загрузка не найдена".to_owned())?;
    if record.status != "failed" {
        return Err("повторить можно только проваленную загрузку".to_owned());
    }
    let query = std::path::Path::new(&record.remote_path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| record.remote_path.clone());
    let hits = search(client, &query, config)?;
    let candidate = hits
        .into_iter()
        .find(|hit| hit.free_slot && hit.user != record.user)
        .ok_or_else(|| "другого пира с этим треком не нашлось".to_owned())?;
    let new_id = start_download(
        client,
        state,
        store,
        config,
        &candidate.user,
        &candidate.path,
        candidate.size,
        false,
    )?;
    state.update_download(id, |old| {
        old.error = Some(format!("повторено как {new_id}"));
    });
    Ok(new_id)
}

/// Проверить, что шары существуют и не пусты.
///
/// ⛔ `share_dirs` отдаётся библиотеке молча: если каталог пуст или не
/// существует, сеть видит нас как пира без файлов, и очереди к нам
/// растягиваются — без единой ошибки в логе. Проверяем на старте.
fn verify_shares(config: &Config) {
    if config.share_dirs.is_empty() {
        warn!("шары не заданы: сеть будет ставить нас в конец очередей");
        return;
    }
    for dir in &config.share_dirs {
        let path = std::path::Path::new(dir);
        if !path.is_dir() {
            warn!("шар {dir} не найден — сеть его не увидит");
            continue;
        }
        let files = std::fs::read_dir(path).map(|entries| entries.count()).unwrap_or(0);
        if files == 0 {
            warn!("шар {dir} пуст — сеть увидит пира без файлов");
        } else {
            info!("шар {dir}: {files} записей верхнего уровня");
        }
    }
}

/// Потолок числа пир-акторов в реестре библиотеки.
///
/// В покое живёт 7–30 акторов, после поиска пик около тысячи. 128 — заведомо
/// выше рабочего и заведомо ниже того, где начинается EAGAIN на ARM.
const MAX_PEERS: usize = 128;

/// Верхняя граница правдоподобной скорости пира, байт/с.
///
/// 10 Гбит/с — потолок, выше которого ответ заведомо не отражает реальную
/// скорость пира (наблюдали 2.9 ГБ/с от одного и того же поля).
const MAX_PLAUSIBLE_PEER_SPEED: u64 = 10_000_000_000 / 8;

/// Текущее число потоков процесса.
pub fn current_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .map(|dir| dir.count())
        .unwrap_or(0)
}

/// Как часто проверять передачи на простой.
///
/// Проверка недорогая (счётчик по уже загруженным записям), но держать её в
/// каждом витке незачем: скользящее окно в 5 с не изменит вердикта.
const STALL_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Отменить передачу, признанную зависшей.
///
/// ⛔ Отличается от `cancel_download` тем, что НЕ верит, будто библиотека о ней
/// знает: запись могла остаться `running` после отказа в старте (см.
/// `start_download`) и в библиотеке её нет. Поэтому статус ставим сразу, а
/// `cancel_download` зовём только как доброе дело — его `false` не повод
/// оставить запись живой.
fn cancel_stuck(
    client: &Client,
    state: &Arc<State>,
    store: &Store,
    ask: &DeferredCancel,
) -> Result<(), String> {
    // ⛔ Порядок важен: сначала АТОМАРНО забираем запись из `running`, и только
    // потом трогаем библиотеку.
    //
    // Раньше `client.cancel_download(...)` стоял ВНУТРИ аргумента
    // `finish_if_running`, а аргументы вычисляются ДО вызова. Значит отмена
    // уходила в библиотеку ещё до проверки статуса — в том числе для передачи,
    // которая уже завершилась. По контракту библиотеки `Completed` приходит
    // ДО финального переименования `.part`, так что отмена могла навредить
    // финализации готового файла. Найдено ревью ChatGPT.
    let claimed = state.finish_if_running(
        &ask.id,
        "failed",
        Some("остановлено: нет прогресса".to_owned()),
    );
    if !claimed {
        // Запись уже терминальная: трогать библиотеку нельзя, это не наша передача.
        return Ok(());
    }
    let library_had_it = client.cancel_download(&ask.user, &ask.path);
    if !library_had_it {
        state.update_download(&ask.id, |record| {
            record.error =
                Some("остановлено: нет прогресса (передача в библиотеке уже не шла)".to_owned());
        });
    }
    store.save_state(state);
    Ok(())
}
