//! Потеря сессии из-за РЕАЛЬНОГО обрыва сети, а не тестового шва.
//!
//! До этого теста `session_drops` проверялся только швом
//! `session_test_seams::forced_loss()`: он подменяет `Client::session_loss()`
//! на той же нити. Здесь сеть рвётся по-настоящему, и шов не участвует вовсе —
//! интеграционный тест собирает библиотеку без `cfg(test)`, поэтому подмены
//! в бинаре нет.
//!
//! Схема:
//!
//! ```text
//! slskrd ──TCP──▶ proxy (127.0.0.1:P) ──TCP──▶ mock Soulseek (127.0.0.1:M)
//! ```
//!
//! 1. Прокси переливает байты в обе стороны двумя потоками.
//! 2. `break_network()` закрывает оба живых сокета (`shutdown(Both)`) и
//!    перестаёт форвардить: новые соединения принимаются на уровне ядра, но
//!    вверх не уходят. Для демона это ровно обрыв на живом сокете (EOF), а
//!    затем «сервер не отвечает».
//! 3. Демон замечает потерю, инкрементит `session_drops`, пишет причину и
//!    пытается переподключиться. Пока ворота закрыты, `login()` висит в
//!    ожидании вердикта — это детерминированное окно, в котором видно
//!    промежуточное состояние (без гонки «успели/не успели»).
//! 4. `/api/metrics` и `/api/diagnostics` не берут блокировку клиента, поэтому
//!    читаются, пока движок держит `client.write()` в переподключении.
//!    `/api/status` в этот момент блокируется на `client.read()` — тест его в
//!    окне переподключения не дёргает.
//! 5. `restore()` открывает ворота: `login()` получает вердикт, библиотека
//!    снимает `session_loss`, движок стирает `session_error`. Счётчик
//!    остаётся `1` — нового обрыва не было.
//!
//! ⚠️ Почему ворота, а не «просто закрыть листенер»: в проде неудачное
//! переподключение — это `exit(3)` (`abandon_session`), процесс обязан умереть,
//! чтобы systemd поднял его начисто. Тест «сеть лежит» без восстановления
//! проверял бы смерть процесса, а не сторожа сессии. Здесь сеть недоступна
//! ровно на время замера, после чего поднимается — и проверяется именно
//! восстановление.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const API_TOKEN: &str = "session-loss-live-token";
/// Ожидание первого `200` от `/api/status`.
const READY_DEADLINE: Duration = Duration::from_secs(15);
/// Ожидание того, что демон заметил обрыв.
const DROP_DEADLINE: Duration = Duration::from_secs(15);
/// Ожидание переподключения после возврата сети.
const RESTORE_DEADLINE: Duration = Duration::from_secs(20);
/// Сколько наблюдаем за счётчиком после восстановления: второй потери без
/// нового обрыва быть не должно.
const QUIET_PERIOD: Duration = Duration::from_secs(2);
const HTTP_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

static PORT_SEQUENCE: AtomicU32 = AtomicU32::new(0);

#[test]
fn real_network_break_increments_session_drops_and_daemon_recovers() {
    let mock = MockSoulseek::spawn();
    let proxy = Proxy::start(mock.port);
    let http_port = free_port();
    let dir = unique_dir("session-loss-live");
    let config_path = dir.join("slskrd.toml");
    let state_dir = dir.join("state");
    let download_dir = dir.join("downloads");
    std::fs::create_dir_all(&state_dir).expect("create state dir");
    std::fs::create_dir_all(&download_dir).expect("create download dir");

    let config = format!(
        "username = \"session-loss-live\"\n\
         password = \"session-loss-live\"\n\
         server_address = \"127.0.0.1:{proxy_port}\"\n\
         listen_port = 0\n\
         http_bind = \"127.0.0.1:{http_port}\"\n\
         api_token = \"{API_TOKEN}\"\n\
         state_dir = \"{}\"\n\
         download_dir = \"{}\"\n",
        state_dir.display(),
        download_dir.display(),
        proxy_port = proxy.port,
    );
    std::fs::write(&config_path, config).expect("write config");

    let mut daemon = Daemon::spawn(&config_path, &dir);

    // 1. Готовность и живая сессия: /api/status отвечает, потерь нет,
    //    мок получил кадр логина и ответил успехом.
    let ready = wait_for(READY_DEADLINE, || {
        match get_json(http_port, "/api/status") {
            Ok(status) if status["service"] == "slskrd" => Ok(Some(status)),
            Ok(status) => Err(format!("не тот сервис в /api/status: {status}")),
            Err(error) => Err(error),
        }
    })
    .unwrap_or_else(|error| panic!("демон не поднялся: {error}\n{}", daemon.dump()));
    assert_eq!(
        ready["session_drops"].as_u64(),
        Some(0),
        "на старте потерь быть не должно: {ready}"
    );
    assert!(
        ready["session_loss"].is_null(),
        "сессия на старте должна быть живой: {ready}"
    );
    assert!(
        ready["last_error"].is_null(),
        "на старте ошибок быть не должно: {ready}"
    );
    let logins_before = wait_for(READY_DEADLINE, || {
        let logins = mock.logins();
        if logins >= 1 {
            Ok(Some(logins))
        } else {
            Ok(None)
        }
    })
    .unwrap_or_else(|error| panic!("мок не увидел логина: {error}\n{}", daemon.dump()));
    eprintln!("старт: session_drops=0, логинов на моке={logins_before}");

    // 2. Настоящий обрыв: живой сокет демона закрывается, прокси перестаёт
    //    форвардить.
    proxy.break_network();
    let broken_at = Instant::now();

    // Потерю видно по метрике: эндпоинт не берёт блокировку клиента, поэтому
    // отвечает, пока движок сидит в переподключении.
    let drops = wait_for(DROP_DEADLINE, || {
        let text = http_get(http_port, "/api/metrics")?;
        let drops = metric_value(&text, "slskrd_session_drops_total")
            .ok_or_else(|| "в /api/metrics нет slskrd_session_drops_total".to_owned())?;
        if drops >= 1 {
            Ok(Some(drops))
        } else {
            Ok(None)
        }
    })
    .unwrap_or_else(|error| {
        panic!(
            "обрыв не дошёл до сторожа сессии: {error}\n{}",
            daemon.dump()
        )
    });
    eprintln!(
        "обрыв замечен за {} мс: session_drops={drops}",
        broken_at.elapsed().as_millis()
    );

    // Причина потери — в /api/diagnostics (тоже без блокировки клиента).
    let (diag_drops, reason) = wait_for(DROP_DEADLINE, || {
        let diagnostics = get_json(http_port, "/api/diagnostics")?;
        let drops = diagnostics["session"]["drops"].as_u64().unwrap_or(0);
        if drops < 1 {
            return Ok(None);
        }
        let reason = diagnostics["session"]["last_error"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        Ok(Some((drops, reason)))
    })
    .unwrap_or_else(|error| {
        panic!(
            "нет причины потери в /api/diagnostics: {error}\n{}",
            daemon.dump()
        )
    });
    assert_eq!(
        diag_drops, drops,
        "счётчики metrics и diagnostics разошлись"
    );
    assert!(
        reason.contains("сессия потеряна") && reason.contains("оборвалось"),
        "причина потери пустая или невнятная: {reason:?}"
    );
    eprintln!("причина потери: {reason:?}");

    // 3. Демон жив и HTTP отвечает, пока сети нет.
    assert!(
        daemon.try_wait().is_none(),
        "демон умер на обрыве ({})\n{}",
        daemon.status_text(),
        daemon.dump()
    );
    http_get(http_port, "/api/metrics").unwrap_or_else(|error| {
        panic!("HTTP не отвечает после обрыва: {error}\n{}", daemon.dump())
    });
    assert_eq!(
        mock.logins(),
        logins_before,
        "переподключение не должно было случиться, пока сеть недоступна"
    );
    eprintln!("после обрыва: процесс жив, /api/metrics отвечает");

    // 4. Сеть вернулась: демон переподключается, потеря снимается.
    proxy.restore();
    let restored_at = Instant::now();
    wait_for(RESTORE_DEADLINE, || {
        if mock.logins() <= logins_before {
            return Ok(None);
        }
        let text = http_get(http_port, "/api/metrics")?;
        match metric_value(&text, "slskrd_session_drops_total") {
            Some(1) => Ok(Some(())),
            Some(other) => Err(format!("session_drops вырос до {other} без нового обрыва")),
            None => Err("в /api/metrics нет slskrd_session_drops_total".to_owned()),
        }
    })
    .unwrap_or_else(|error| panic!("демон не переподключился: {error}\n{}", daemon.dump()));

    // /api/status после восстановления: потеря снята, счётчик ровно один.
    // Вызов может упереться в `client.read()`, пока движок ещё держит
    // `client.write()` — тогда он честно падает по таймауту и пробуется снова.
    let status = wait_for(RESTORE_DEADLINE, || {
        match get_json(http_port, "/api/status") {
            // `session_loss` снимает сама библиотека в момент вердикта логина,
            // `last_error` — движок строкой позже, уже после возврата из
            // `login()`. Поэтому ждём оба поля пустыми, иначе ловим середину
            // восстановления и тест падает на исправном демоне.
            Ok(status)
                if status["session_drops"].as_u64() == Some(1)
                    && status["session_loss"].is_null()
                    && status["last_error"].is_null() =>
            {
                Ok(Some(status))
            }
            Ok(status) => Err(format!("сессия ещё не восстановлена: {status}")),
            Err(error) => Err(error),
        }
    })
    .unwrap_or_else(|error| panic!("сессия не восстановилась: {error}\n{}", daemon.dump()));
    assert!(
        status["last_error"].is_null(),
        "после восстановления причина потери должна сниматься: {status}"
    );
    eprintln!(
        "восстановление замечено за {} мс: session_drops=1, session_loss=null",
        restored_at.elapsed().as_millis()
    );

    // 5. Хвост не растёт: нового обрыва не было — новых потерь и логинов тоже.
    let quiet_until = Instant::now() + QUIET_PERIOD;
    let mut samples = 0u32;
    while Instant::now() < quiet_until {
        let text = http_get(http_port, "/api/metrics").unwrap_or_else(|error| {
            panic!(
                "HTTP отвалился после восстановления: {error}\n{}",
                daemon.dump()
            )
        });
        let drops = metric_value(&text, "slskrd_session_drops_total")
            .unwrap_or_else(|| panic!("нет метрики потерь в /api/metrics"));
        assert_eq!(drops, 1, "счётчик потерь вырос без нового обрыва");
        samples += 1;
        std::thread::sleep(POLL_INTERVAL);
    }
    assert_eq!(
        mock.logins(),
        logins_before + 1,
        "лишние переподключения без нового обрыва"
    );
    assert!(
        daemon.try_wait().is_none(),
        "демон умер после восстановления"
    );

    // 6. Причина и факт восстановления попали в журнал.
    let log = daemon.stdout();
    assert!(
        log.contains("session.dropped"),
        "в журнале нет события потери:\n{log}"
    );
    assert!(
        log.contains("session.reconnected"),
        "в журнале нет события восстановления:\n{log}"
    );
    eprintln!(
        "итог: session_drops=1, логинов на моке={}, замеров в хвосте={samples}",
        mock.logins()
    );
}

// ── демон ──────────────────────────────────────────────────────────────────

/// Демон под тестом: убивается в `Drop`, иначе `cargo test` повиснет.
struct Daemon {
    child: Child,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    dir: PathBuf,
}

impl Daemon {
    fn spawn(config_path: &Path, dir: &Path) -> Self {
        let stdout_path = dir.join("stdout.log");
        let stderr_path = dir.join("stderr.log");
        let stdout = std::fs::File::create(&stdout_path).expect("create stdout log");
        let stderr = std::fs::File::create(&stderr_path).expect("create stderr log");
        let child = Command::new(env!("CARGO_BIN_EXE_slskrd"))
            .arg(config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("spawn slskrd");
        Self {
            child,
            stdout_path,
            stderr_path,
            dir: dir.to_path_buf(),
        }
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn status_text(&mut self) -> String {
        self.try_wait()
            .map(|status| status.to_string())
            .unwrap_or_else(|| "ещё работает".to_owned())
    }

    fn stdout(&self) -> String {
        std::fs::read_to_string(&self.stdout_path).unwrap_or_default()
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn dump(&self) -> String {
        format!("stdout:\n{}\nstderr:\n{}", self.stdout(), self.stderr())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ── мок Soulseek ───────────────────────────────────────────────────────────

/// Минимальный сервер: на кадр логина (код 1) отвечает «успех» и держит
/// соединение, пока клиент сам его не закроет. Считает успешные логины —
/// это единственный признак «сессия действительно установлена», который
/// тест видит снаружи.
struct MockSoulseek {
    port: u16,
    logins: Arc<AtomicUsize>,
}

impl MockSoulseek {
    fn spawn() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock Soulseek");
        let port = listener.local_addr().expect("mock Soulseek address").port();
        let logins = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&logins);
        std::thread::Builder::new()
            .name("mock-soulseek".to_owned())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    let counter = Arc::clone(&counter);
                    std::thread::spawn(move || serve_login(stream, &counter));
                }
            })
            .expect("spawn mock Soulseek");
        Self { port, logins }
    }

    fn logins(&self) -> usize {
        self.logins.load(Ordering::SeqCst)
    }
}

fn serve_login(mut stream: TcpStream, logins: &AtomicUsize) {
    let Some(payload) = read_frame(&mut stream) else {
        return;
    };
    if payload.len() < 4
        || u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) != 1
    {
        return;
    }
    let greeting = b"session-loss-live mock";
    let mut body = Vec::with_capacity(9 + greeting.len());
    body.extend_from_slice(&1u32.to_le_bytes()); // код 1: ответ на login
    body.push(1); // 1 — успех
    body.extend_from_slice(&(greeting.len() as u32).to_le_bytes());
    body.extend_from_slice(greeting);
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(&body);
    if stream.write_all(&frame).is_err() || stream.flush().is_err() {
        return;
    }
    logins.fetch_add(1, Ordering::SeqCst);
    // Дальше клиент шлёт служебные кадры (порт, шары, статус). Их надо
    // вычитывать: иначе TCP-буфер заполнится и клиент встанет на записи.
    let mut sink = [0u8; 4096];
    loop {
        match stream.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn read_frame(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).ok()?;
    let size = u32::from_le_bytes(length) as usize;
    if size == 0 || size > 1 << 20 {
        return None;
    }
    let mut payload = vec![0u8; size];
    stream.read_exact(&mut payload).ok()?;
    Some(payload)
}

// ── TCP-прокси ─────────────────────────────────────────────────────────────

/// Прокси на loopback: демон думает, что говорит с Soulseek, а на самом деле
/// говорит с моком. `break_network` рвёт живые сокеты и закрывает ворота,
/// `restore` открывает их снова.
struct Proxy {
    port: u16,
    core: Arc<ProxyCore>,
}

struct ProxyCore {
    upstream: SocketAddr,
    /// `true` — форвардим; `false` — принимаем соединение и ждём (обрыв).
    open: Mutex<bool>,
    open_cv: Condvar,
    /// Клоны живых сокетов — чтобы разорвать их снаружи.
    sockets: Mutex<Vec<TcpStream>>,
}

impl Proxy {
    fn start(upstream_port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind proxy");
        let port = listener.local_addr().expect("proxy address").port();
        let core = Arc::new(ProxyCore {
            upstream: SocketAddr::from(([127, 0, 0, 1], upstream_port)),
            open: Mutex::new(true),
            open_cv: Condvar::new(),
            sockets: Mutex::new(Vec::new()),
        });
        let accept_core = Arc::clone(&core);
        std::thread::Builder::new()
            .name("proxy-accept".to_owned())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    let core = Arc::clone(&accept_core);
                    std::thread::spawn(move || forward(stream, &core));
                }
            })
            .expect("spawn proxy accept");
        Self { port, core }
    }

    /// Обрыв: живые соединения разрываются, новые принимаются, но вверх не
    /// уходят — для демона сервер перестал отвечать.
    fn break_network(&self) {
        *lock(&self.core.open) = false;
        let live: Vec<TcpStream> = std::mem::take(&mut *lock(&self.core.sockets));
        for socket in live {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// Сеть вернулась: ожидающие соединения получают апстрим.
    fn restore(&self) {
        *lock(&self.core.open) = true;
        self.core.open_cv.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn forward(stream: TcpStream, core: &ProxyCore) {
    if !wait_open(core) {
        return;
    }
    let Ok(upstream) = TcpStream::connect_timeout(&core.upstream, Duration::from_secs(2)) else {
        return;
    };
    let _ = stream.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let (Ok(client_read), Ok(upstream_read), Ok(client_mark), Ok(upstream_mark)) = (
        stream.try_clone(),
        upstream.try_clone(),
        stream.try_clone(),
        upstream.try_clone(),
    ) else {
        return;
    };
    lock(&core.sockets).extend([client_mark, upstream_mark]);

    let back = std::thread::spawn(move || pump(upstream_read, stream));
    pump(client_read, upstream);
    let _ = back.join();
}

/// Ждёт открытых ворот не дольше `GATE_LIMIT`: брошенное соединение не
/// должно оставить поток навсегда.
fn wait_open(core: &ProxyCore) -> bool {
    const GATE_LIMIT: Duration = Duration::from_secs(60);
    let until = Instant::now() + GATE_LIMIT;
    let mut open = lock(&core.open);
    while !*open {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let (guard, _) = core
            .open_cv
            .wait_timeout(open, left)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        open = guard;
    }
    true
}

/// Переливает байты в одну сторону; на EOF закрывает приёмник, чтобы вторая
/// сторона тоже увидела конец, а не висела.
fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 8192];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                if to.write_all(&buf[..read]).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = to.shutdown(Shutdown::Both);
}

// ── HTTP ───────────────────────────────────────────────────────────────────

/// Один GET с `X-Api-Key`; возвращает тело ответа. Любая ошибка — «ещё не
/// готово» и повторяется вызывающим.
fn http_get(port: u16, path: &str) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(300))
        .map_err(|error| format!("connect: {error}"))?;
    stream
        .set_read_timeout(Some(HTTP_TIMEOUT))
        .map_err(|error| format!("read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(HTTP_TIMEOUT))
        .map_err(|error| format!("write timeout: {error}"))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         X-Api-Key: {API_TOKEN}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write: {error}"))?;

    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => response.extend_from_slice(&buf[..read]),
            Err(error)
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut =>
            {
                return Err(format!("read: таймаут после {} байт", response.len()));
            }
            Err(error) => return Err(format!("read: {error}")),
        }
    }

    let text = String::from_utf8_lossy(&response);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "ответ без заголовков".to_owned())?;
    let status_line = head.lines().next().unwrap_or_default();
    if !status_line.contains(" 200") {
        return Err(format!("статус-строка: {status_line:?}"));
    }
    Ok(body.to_owned())
}

fn get_json(port: u16, path: &str) -> Result<serde_json::Value, String> {
    let body = http_get(port, path)?;
    serde_json::from_str(&body).map_err(|error| format!("json: {error}"))
}

/// Значение счётчика из текста `/api/metrics` (`name value`).
fn metric_value(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
}

/// Крутит пробу до дедлайна. `Ok(None)` — «ещё нет», `Err` — последняя
/// причина, которая попадёт в панику.
fn wait_for<T>(
    deadline: Duration,
    mut probe: impl FnMut() -> Result<Option<T>, String>,
) -> Result<T, String> {
    let start = Instant::now();
    let mut last = String::from("ни одной успешной попытки");
    while start.elapsed() < deadline {
        match probe() {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => last = "условие пока не выполнено".to_owned(),
            Err(error) => last = error,
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err(format!("не дождались за {:?}: {last}", deadline))
}

/// Свободный порт из 20000–30000. Уникальность для параллельных тестов даёт
/// seed из pid и счётчика, а `bind` отсекает уже занятые.
fn free_port() -> u16 {
    let step = PORT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let seed = (std::process::id() ^ step.wrapping_mul(2_654_435_761)) % 10_000;
    for attempt in 0..1000u32 {
        let port = 20_000 + (seed + attempt.wrapping_mul(7919)) % 10_000;
        if TcpListener::bind(("127.0.0.1", port as u16)).is_ok() {
            return port as u16;
        }
    }
    panic!("не нашлось свободного порта в 20000..30000");
}

fn unique_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("slskrd-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}
