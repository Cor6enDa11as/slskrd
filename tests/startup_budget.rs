//! Бюджет «старт до `/api/status` ≤ 1 с» из таблицы ROADMAP.
//!
//! Меряется путь живого бинаря, а не роутер, собранный внутри теста: только
//! процесс проходит всё, что видит оператор после `systemctl restart` —
//! чтение конфига, восстановление состояния, вход в сеть и `bind` HTTP.
//!
//! ⛔ Почему тесту нужен mock Soulseek-сервер. В `src/main.rs` HTTP-листенер
//! занимается ПОСЛЕ `Engine::start`, а он синхронно делает `connect()` +
//! `login()` (`src/engine.rs`). Без ответа сервера процесс завершается с
//! кодом 3 и `/api/status` не поднимается вовсе — «замерить» это можно было бы
//! только таймаутом ожидания, а не бюджетом. Поэтому тест поднимает на
//! loopback минимальный сервер: принимает кадр логина (код 1) и отвечает
//! «успех» (код 1, байт 1, приветствие), после чего просто дренирует сокет.
//! Это ровно тот минимум, который нужен библиотеке, чтобы сессия считалась
//! живой; поиск, пиры и передачи не участвуют.
//!
//! Порт HTTP выбирается из 20000–30000 по уникальному для процесса и вызова
//! seed'у и проверяется `TcpListener::bind`, чтобы не пересечься с соседним
//! тестом при параллельном прогоне.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Бюджет ROADMAP: старт до первого успешного `GET /api/status`.
const STARTUP_BUDGET: Duration = Duration::from_secs(1);
/// Потолок ожидания готовности: бюджет нарушен задолго до него, но тест
/// обязан завершиться сам, а не висеть до таймаута джобы.
const READY_DEADLINE: Duration = Duration::from_secs(10);
const API_TOKEN: &str = "startup-budget-token";
/// Бюджет ROADMAP: RSS в простое ≤ 40 МБ.
const RSS_BUDGET_MB: u64 = 40;
/// Бюджет ROADMAP: потоков в простое ≤ 12. Замер на этой сборке — 6 (плюс
/// accept-поток mock-сервера), на проде 0.12.8 — 9–11, так что запас есть и
/// гейт ловит именно регрессию, а не шум.
const THREADS_BUDGET: u64 = 12;

static PORT_SEQUENCE: AtomicU32 = AtomicU32::new(0);

#[test]
fn startup_reaches_api_status_within_budget() {
    let soulseek_port = spawn_mock_soulseek();
    let http_port = free_port();
    let dir = unique_dir("startup-budget");
    let config_path = dir.join("slskrd.toml");
    let state_dir = dir.join("state");
    let download_dir = dir.join("downloads");
    std::fs::create_dir_all(&state_dir).expect("create state dir");
    std::fs::create_dir_all(&download_dir).expect("create download dir");

    let config = format!(
        "username = \"startup-budget\"\n\
         password = \"startup-budget\"\n\
         server_address = \"127.0.0.1:{soulseek_port}\"\n\
         listen_port = 0\n\
         http_bind = \"127.0.0.1:{http_port}\"\n\
         api_token = \"{API_TOKEN}\"\n\
         state_dir = \"{}\"\n\
         download_dir = \"{}\"\n",
        state_dir.display(),
        download_dir.display(),
    );
    std::fs::write(&config_path, config).expect("write config");

    // stderr — в файл: на падении его содержимое уходит в сообщение теста,
    // иначе причина (например «движок не стартовал») теряется.
    let log_path = dir.join("stderr.log");
    let log = std::fs::File::create(&log_path).expect("create log file");

    let started = Instant::now();
    let child = Command::new(env!("CARGO_BIN_EXE_slskrd"))
        .arg(&config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn slskrd");
    let mut guard = ChildGuard {
        child,
        log_path,
        dir,
    };

    let mut attempt = probe_status(http_port);
    while let Err(error) = attempt {
        if let Some(status) = guard.try_wait() {
            panic!(
                "slskrd завершился до готовности HTTP ({status}); последняя ошибка: {error}\n\
                 stderr:\n{}",
                guard.log()
            );
        }
        if started.elapsed() > READY_DEADLINE {
            panic!(
                "/api/status не ответил за {} с; последняя ошибка: {error}\n\
                 stderr:\n{}",
                READY_DEADLINE.as_secs(),
                guard.log()
            );
        }
        std::thread::sleep(Duration::from_millis(2));
        attempt = probe_status(http_port);
    }
    let elapsed = started.elapsed();

    eprintln!(
        "startup to /api/status: {} ms (budget {} ms)",
        elapsed.as_millis(),
        STARTUP_BUDGET.as_millis()
    );
    assert!(
        elapsed <= STARTUP_BUDGET,
        "старт до /api/status {} ms > бюджета {} ms",
        elapsed.as_millis(),
        STARTUP_BUDGET.as_millis()
    );

    // Бюджеты «лёгкости» меряются на том же живом процессе, что только что
    // ответил: иначе они проверяли бы цифры из чужого окружения.
    let pid = guard.child.id();
    let rss_mb = proc_status_kb(pid, "VmRSS")
        .map(|kb| kb / 1024)
        .unwrap_or(0);
    let threads = proc_status_kb(pid, "Threads").unwrap_or(0);
    eprintln!(
        "idle budgets: RSS {rss_mb} MB (budget {RSS_BUDGET_MB}), threads {threads} (budget {THREADS_BUDGET})"
    );
    assert!(rss_mb > 0, "не удалось прочитать VmRSS процесса {pid}");
    assert!(
        rss_mb <= RSS_BUDGET_MB,
        "RSS в простое {rss_mb} MB > бюджета {RSS_BUDGET_MB} MB"
    );
    assert!(
        threads <= THREADS_BUDGET,
        "потоков в простое {threads} > бюджета {THREADS_BUDGET}"
    );
}

/// Поле из `/proc/<pid>/status` числом (kB для памяти, штуки для `Threads`).
fn proc_status_kb(pid: u32, field: &str) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(field) {
            return rest
                .trim_start_matches(':')
                .split_whitespace()
                .next()
                .and_then(|value| value.parse().ok());
        }
    }
    None
}

/// Гарантированно убивает дочерний процесс: иначе `cargo test` в CI повиснет
/// на живой демоне, даже если ассерт уже упал.
struct ChildGuard {
    child: Child,
    log_path: PathBuf,
    dir: PathBuf,
}

impl ChildGuard {
    fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Один минимальный HTTP/1.1 запрос. `Ok(())` — получен `200` с телом
/// `/api/status`; любая другая ошибка означает «ещё не готов» и повторяется.
fn probe_status(port: u16) -> Result<(), String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(200))
        .map_err(|error| format!("connect: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let request = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         X-Api-Key: {API_TOKEN}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write: {error}"))?;

    let needle = b"\"slskrd\"";
    let mut response = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                response.extend_from_slice(&buf[..read]);
                if response
                    .windows(needle.len())
                    .any(|window| window == needle)
                {
                    break;
                }
            }
            // Таймаут чтения — не повод падать: ответ мог прийти без закрытия
            // соединения, разбираем то, что успели прочитать.
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(error) => return Err(format!("read: {error}")),
        }
    }

    let text = String::from_utf8_lossy(&response);
    let status_line = text.lines().next().unwrap_or("");
    if !status_line.contains(" 200") {
        return Err(format!("статус-строка: {status_line:?}"));
    }
    if !text.contains("\"service\":\"slskrd\"") {
        return Err("тело без \"service\":\"slskrd\"".to_owned());
    }
    Ok(())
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

/// Минимальный Soulseek-сервер: отвечает «login ok» на кадр кода 1 и держит
/// соединение, пока клиент сам его не закроет.
fn spawn_mock_soulseek() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock Soulseek");
    let port = listener.local_addr().expect("mock Soulseek address").port();
    std::thread::Builder::new()
        .name("mock-soulseek".to_owned())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let login = read_frame(&mut stream).filter(|payload| {
                    payload.len() >= 4
                        && u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) == 1
                });
                if login.is_some() {
                    let greeting = b"startup-budget mock";
                    let mut body = Vec::with_capacity(9 + greeting.len());
                    body.extend_from_slice(&1u32.to_le_bytes()); // код 1: ответ на login
                    body.push(1); // 1 — успех
                    body.extend_from_slice(&(greeting.len() as u32).to_le_bytes());
                    body.extend_from_slice(greeting);
                    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
                    frame.extend_from_slice(&body);
                    let _ = stream.write_all(&frame);
                    let _ = stream.flush();
                }
                // Дальше клиент шлёт служебные кадры (порт, шары, статус).
                // Их надо вычитывать: иначе TCP-буфер заполнится и клиент
                // встанет на записи, так и не дойдя до HTTP.
                std::thread::spawn(move || {
                    let mut sink = [0u8; 4096];
                    while let Ok(read) = stream.read(&mut sink) {
                        if read == 0 {
                            break;
                        }
                    }
                });
            }
        })
        .expect("spawn mock Soulseek");
    port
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

fn unique_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("slskrd-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}
