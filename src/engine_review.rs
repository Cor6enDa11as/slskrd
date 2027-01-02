//! Small, network-free policies extracted for regression testing.
use super::*;
use crate::state::{peer_rank, DownloadRecord, PeerStats};
use std::collections::BTreeMap;

/// Человекочитаемое имя каталога загрузки: `<название файла у пира> [<8 симв. id>]`.
///
/// ⛔ Раньше каталог назывался голым UUID (`download_dir/<id>`): владелец в
/// файловом менеджере видел стену из `00f9cc56-…` и не понимал, что скачал.
/// Хвост `[id8]` при этом обязателен: по нему каталог находится, и он же
/// разводит одноимённые файлы разных загрузок.
pub(super) fn transfer_dir_base(id: &str, remote_path: &str) -> String {
    let tail = remote_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(remote_path);
    let stem = tail
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .filter(|stem| !stem.is_empty())
        .unwrap_or(tail);
    format!("{} [{}]", sanitize_dir_component(stem), id_tag(id))
}

/// Короткая метка загрузки (первые 8 символов id).
fn id_tag(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Убрать из компонента пути то, что нельзя в имени файла или что может
/// сыграть роль пути. Имя приходит от пира, поэтому режем всё опасное.
fn sanitize_dir_component(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    let mut name: String = trimmed.chars().take(80).collect();
    if name.is_empty() {
        name = "download".to_owned();
    }
    name
}

/// Имя маркера, по которому каталог находят: полный id записи. Восемь символов
/// в имени каталога не уникальны (uuid v4 их совпадение хоть и маловероятно,
/// но два id могут делить префикс), поэтому владение проверяем по маркеру.
const TRANSFER_MARKER: &str = ".slskrd-transfer";

fn write_marker(dir: &std::path::Path, id: &str) -> std::io::Result<()> {
    std::fs::write(dir.join(TRANSFER_MARKER), id)
}

/// Существующий каталог этой загрузки (включая `… [id8-2]` при коллизии имён).
///
/// Ищем по метке в хвосте имени, а владение сверяем по маркеру: одного префикса
/// id мало, два разных id могут начинаться одинаково.
pub(super) fn existing_transfer_directory(
    root: &std::path::Path,
    id: &str,
) -> Option<std::path::PathBuf> {
    // Старые загрузки лежат в `download_dir/<id>` (голый uuid) — их тоже узнаём.
    let legacy = root.join(id);
    if legacy.is_dir() {
        return Some(legacy);
    }
    let tag = format!("[{}", id_tag(id));
    std::fs::read_dir(root).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?.to_owned();
        let start = name.rfind(&tag)?;
        let after = &name[start + tag.len()..];
        let closed = after.strip_prefix(']').is_some()
            || after.strip_suffix(']').is_some_and(|digits| {
                digits
                    .strip_prefix('-')
                    .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
            });
        if !closed || !entry.path().is_dir() {
            return None;
        }
        // Маркер пишется при создании; старые/чужие каталоги без маркера не
        // отбрасываем, а отвергаем только явно чужой (другой полный id).
        let marker_ok = std::fs::read_to_string(entry.path().join(TRANSFER_MARKER))
            .map_or(true, |owner| owner.trim() == id);
        marker_ok.then(|| entry.path())
    })
}

pub(super) fn transfer_directory(root: &str, id: &str, remote_path: &str) -> std::path::PathBuf {
    let root_path = std::path::Path::new(root);
    if let Some(existing) = existing_transfer_directory(root_path, id) {
        return existing;
    }
    root_path.join(transfer_dir_base(id, remote_path))
}

/// Создать каталог загрузки, не перетирая чужой с тем же именем трека.
///
/// Коллизия возможна, когда два пира отдают один и тот же basename: uuid в
/// хвосте делает её почти невозможной, но проверка бесплатна — `mkdir`
/// атомарно отвечает `AlreadyExists`, и мы просто берём следующий суффикс.
pub(super) fn create_transfer_directory(
    root: &str,
    id: &str,
    remote_path: &str,
) -> std::io::Result<std::path::PathBuf> {
    let root_path = std::path::Path::new(root);
    if let Some(existing) = existing_transfer_directory(root_path, id) {
        return Ok(existing);
    }
    let base = transfer_dir_base(id, remote_path);
    for attempt in 0..64u32 {
        let candidate = if attempt == 0 {
            root_path.join(&base)
        } else {
            // `Название [id8-2]`, `… [id8-3]` — метка остаётся в хвосте.
            root_path.join(base.replace(&format!("]"), &format!("-{attempt}]")))
        };
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                write_marker(&candidate, id)?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("не удалось занять имя каталога загрузки для {base}"),
    ))
}

pub(super) fn fail_start(state: &State, store: &Store, id: &str, reason: &str) {
    state.update_download(id, |record| {
        if matches!(record.status.as_str(), "queued" | "running") {
            record.status = "failed".to_owned();
            record.error = Some(reason.to_owned());
        }
    });
    let _ = persist_state(state, store);
}

pub(super) fn finish_completed(
    state: &State,
    id: &str,
    dir: &str,
    wait: std::time::Duration,
    v0_root: &str,
) {
    let Some(record) = state.begin_finalization(id) else {
        return;
    };
    struct FinalizationGuard<'a>(&'a State, &'a str);
    impl Drop for FinalizationGuard<'_> {
        fn drop(&mut self) {
            self.0.end_finalization(self.1);
        }
    }
    let _guard = FinalizationGuard(state, id);
    let tail = record
        .remote_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default();
    let deadline = std::time::Instant::now() + wait;
    let found = loop {
        if !state
            .download(id)
            .is_some_and(|r| matches!(r.status.as_str(), "queued" | "running"))
        {
            return;
        }
        let exact = std::path::Path::new(dir).join(tail);
        // The library writes exactly the remote basename inside this transfer's
        // private directory. A suffix match can belong to an unrelated file.
        let found = if !tail.is_empty() && exact.is_file() {
            Some(exact)
        } else {
            None
        };
        if found.is_some() || std::time::Instant::now() >= deadline {
            break found;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let outcome = match found {
        None => Err(format!("файла в стоке нет; искали {tail:?}")),
        Some(file) => {
            if record.expected_size == 0 {
                warn!("[library] {id}: размер неизвестен — целостность по размеру НЕ проверена");
            }
            verify_download_sized(&file, record.expected_size)
                .map_err(|reason| format!("повреждённый файл: {reason}"))
                .and_then(|()| {
                    std::fs::metadata(&file)
                        .map(|meta| (file, meta.len()))
                        .map_err(|e| format!("нет файла: {e}"))
                })
        }
    };
    // v0-загрузки (заказ через `/api/v0`) принадлежат стейджингу slskd:
    // клиент ищет файл в `<v0_root>/<destination>/<basename>`. Переезд — ДО
    // фиксации `succeeded`, иначе клиент увидел бы «готово» без файла.
    // Ошибка переезда — честный провал передачи, а не успех с файлом не там.
    let outcome = match outcome {
        Ok((file, size)) => match record.destination.as_deref() {
            Some(destination) => {
                // ⛔ В тексте ошибки не было пути к уже скачанному файлу: запись
                // становилась `failed` с `local_path: None`, а целый файл
                // оставался в каталоге передачи, о котором API не знает. Оператор
                // должен видеть, где он лежит, и не качать заново.
                let staged = file.display().to_string();
                crate::slskd_dest::land_in_destination(v0_root, destination, &file)
                    .map(|landed| (landed, size))
                    .map_err(|error| format!("v0-стейджинг: {error} (файл: {staged})"))
            }
            None => Ok((file, size)),
        },
        Err(reason) => Err(reason),
    };
    // Commit path, bytes and terminal status together. Cancellation before
    // the claim wins; once claimed, do not interrupt file validation.
    // Duplicate Completed cannot count twice.
    let succeeded = state
        .update_download_with(id, |record| {
            if !matches!(record.status.as_str(), "queued" | "running") {
                return false;
            }
            match &outcome {
                Ok((file, size)) => {
                    record.local_path = Some(file.to_string_lossy().into_owned());
                    record.size = *size;
                    record.bytes_downloaded = *size;
                    record.error = None;
                    record.status = "succeeded".to_owned();
                    true
                }
                Err(reason) => {
                    record.status = "failed".to_owned();
                    record.local_path = None;
                    record.error = Some(reason.clone());
                    let reason_code = crate::state::classify_download_error(Some(reason.as_str()));
                    warn!(
                        event = "download.failed",
                        download_id = %id,
                        reason_code = %reason_code,
                        error = %reason,
                        "[library] {id}: {reason}"
                    );
                    false
                }
            }
        })
        .unwrap_or(false);
    if succeeded {
        state.bump_completed();
        info!(event = "download.succeeded", download_id = %id, "[library] готово: {id}");
        if record.destination.is_some() {
            // Файл переехал в v0-стейджинг; пустая изолированная папка больше
            // не нужна.
            // Файл переехал в стейджинг, в каталоге его уже нет.
            cleanup_transfer_dir(dir, id, "succeeded", 0);
        }
    } else if state
        .download(id)
        .is_some_and(|record| record.status == "failed")
    {
        // ⛔ На провале каталог передачи оставался навсегда: каждый ретрай
        // создаёт свой каталог, ошибка `remove_dir` глушилась, и `download_dir`
        // рос без единой записи в журнале. Файл провалившейся передачи никому не
        // принадлежит — убираем.
        cleanup_transfer_dir(dir, id, "failed", record.size);
    }
}

/// Убрать изолированный каталог передачи. Ошибки не глотаем: молчаливый
/// ENOTEMPTY — это рост `download_dir`, который никто не заметит.
fn cleanup_transfer_dir(dir: &str, id: &str, outcome: &str, keep_if_size: u64) {
    // ⛔ Полный файл не удаляем: провал мог случиться на переезде в стейджинг
    // (нет места, нет прав), и тогда это единственная копия — путь к ней записан
    // в текст ошибки. Убираем только мусор и недокачанные обрывки.
    if keep_if_size > 0 {
        let full_file_present = std::fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                entry
                    .metadata()
                    .map(|meta| meta.is_file() && meta.len() == keep_if_size)
                    .unwrap_or(false)
            });
        if full_file_present {
            warn!(
                event = "transfer.cleanup_skipped",
                download_id = %id,
                outcome = %outcome,
                dir = %dir,
                "каталог оставлен: в нём целый файл передачи"
            );
            return;
        }
    }
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            event = "transfer.cleanup_failed",
            download_id = %id,
            outcome = %outcome,
            dir = %dir,
            error = %error,
            "не удалось убрать каталог передачи"
        ),
    }
}

fn extension(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

pub(super) fn retry_query(record: &DownloadRecord) -> String {
    record
        .query
        .as_deref()
        .filter(|q| !q.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let name = record
                .remote_path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&record.remote_path);
            name.rsplit_once('.')
                .map(|(stem, _)| stem)
                .unwrap_or(name)
                .to_owned()
        })
}

fn retry_track_key(path: &str) -> Vec<String> {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    // ⛔ У дотфайла (`.flac`) `rsplit_once('.')` даёт пустой stem, и identity
    // схлопывалась в пустой список: кандидаты отсекались, автоподбор не
    // срабатывал. Пустой левой части не доверяем — берём имя целиком.
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    };
    // Conservative filename identity: never infer a track from a broad query.
    // Keep numbers, artists, versions and editions; a false negative is safer
    // than silently substituting another track or live/remastered version.
    stem.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) fn retry_candidates(
    record: &DownloadRecord,
    hits: Vec<SearchHit>,
    peers: &BTreeMap<String, PeerStats>,
) -> Vec<SearchHit> {
    // Preserve the original format. Do not silently downgrade a failed FLAC.
    let ext = extension(&record.remote_path);
    let expected = record.expected_size;
    let expected_duration = record.attribs.duration;
    let identity = retry_track_key(&record.remote_path);
    let mut candidates: Vec<_> = hits
        .into_iter()
        .filter(|h| h.free_slot && h.user != record.user)
        .filter(|h| !peers.get(&h.user).is_some_and(|stats| stats.banned))
        // ⛔ `!ext.is_empty()` отсекал ВСЕХ: файл без расширения («song») или
        // дотфайл (`.flac`, у которого stem пуст) не получал ни одного
        // кандидата, и автоподбор тихо не срабатывал при живых кандидатах.
        .filter(|h| extension(&h.path) == ext)
        .filter(|h| retry_track_key(&h.path) == identity)
        // Медианная длительность из записи — фильтр против live/обрезанных
        // версий: неизвестная длительность кандидата не отсеивается.
        .filter(|h| {
            expected_duration.is_none_or(|expected_duration| {
                h.attribs
                    .duration
                    .is_none_or(|duration| duration.abs_diff(expected_duration) <= 10)
            })
        })
        .collect();
    candidates.sort_by(|a, b| {
        let exact = |h: &SearchHit| expected > 0 && h.size == expected;
        exact(b)
            .cmp(&exact(a))
            .then(
                peer_rank(peers.get(&b.user), b.speed.unwrap_or(0))
                    .total_cmp(&peer_rank(peers.get(&a.user), a.speed.unwrap_or(0))),
            )
            .then(b.attribs.is_cd_quality().cmp(&a.attribs.is_cd_quality()))
    });
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture {
        state: State,
        dir: std::path::PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            // ⛔ `env::var("TMPDIR").expect(...)` роняла ВЕСЬ модуль там, где
            // переменная не выставлена (обычный шелл, минимальный CI-образ).
            let dir = std::env::temp_dir().join(format!("slskrd-review-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let state = State::default();
            state.begin_or_reuse("id".into(), "old", "Music\\song.flac", 8);
            state.update_download("id", |r| r.status = "running".into());
            Self { state, dir }
        }
        fn complete(&self) {
            finish_completed(
                &self.state,
                "id",
                self.dir.to_str().unwrap(),
                std::time::Duration::ZERO,
                "/nonexistent-v0",
            );
        }
        fn record(&self) -> DownloadRecord {
            self.state.download("id").unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn hit(user: &str, path: &str, size: u64, speed: u64) -> SearchHit {
        SearchHit {
            user: user.into(),
            path: path.into(),
            size,
            free_slot: true,
            speed: Some(speed),
            attribs: Default::default(),
            queue_length: 0,
            locked_file_count: 0,
        }
    }
    /// Человекочитаемое имя каталога: `<трек> [<id8>]`, с разведением коллизий.
    #[test]
    fn transfer_directory_is_named_after_the_track() {
        let f = Fixture::new();
        let root = f.dir.as_path();
        let a = create_transfer_directory(
            root.to_str().unwrap(),
            "c0ffee00-0000-0000-0000-000000000001",
            "Music\\Korn\\01 Blind.flac",
        )
        .unwrap();
        let b = create_transfer_directory(
            root.to_str().unwrap(),
            "c0ffee00-0000-0000-0000-000000000002",
            "Music\\Korn\\01 Blind.flac",
        )
        .unwrap();
        assert_eq!(
            a.file_name().unwrap().to_str().unwrap(),
            "01 Blind [c0ffee00]"
        );
        assert_eq!(
            b.file_name().unwrap().to_str().unwrap(),
            "01 Blind [c0ffee00-1]"
        );
        assert_ne!(a, b);
        // Повтор для той же записи возвращает УЖЕ созданный каталог (тот же id).
        let again = create_transfer_directory(
            root.to_str().unwrap(),
            "c0ffee00-0000-0000-0000-000000000001",
            "Music\\Korn\\01 Blind.flac",
        )
        .unwrap();
        assert_eq!(again, a);
        // Поиск по метке находит каталог даже при коллизии.
        assert_eq!(
            existing_transfer_directory(root, "c0ffee00-0000-0000-0000-000000000002"),
            Some(b)
        );
    }

    #[test]
    fn transfer_directory_strips_path_separators_from_remote_names() {
        assert_eq!(
            transfer_dir_base("deadbeef-0000", "a/b\\c:d*e?.flac"),
            "c_d_e_ [deadbeef]"
        );
        assert_eq!(
            transfer_dir_base("deadbeef-0000", "  ..  .flac"),
            "download [deadbeef]"
        );
    }

    #[test]
    fn each_transfer_has_an_isolated_output_directory() {
        let first = transfer_directory("/downloads", "id-a-uuid", "music\\song-a.flac");
        let second = transfer_directory("/downloads", "id-b-uuid", "music\\song-a.flac");
        assert_ne!(first, second);
        assert_eq!(
            first,
            std::path::PathBuf::from("/downloads/song-a [id-a-uui]")
        );
    }
    #[test]
    fn unrelated_suffix_file_is_not_accepted() {
        let f = Fixture::new();
        std::fs::write(f.dir.join("someone-else-song.flac"), b"fLaC1234").unwrap();
        f.complete();
        assert_eq!(f.record().status, "failed");
        assert!(f.record().local_path.is_none());
    }
    #[test]
    fn same_basename_in_other_transfer_is_not_accepted() {
        let f = Fixture::new();
        let mine =
            create_transfer_directory(f.dir.to_str().unwrap(), "id", "Music\\song.flac").unwrap();
        let other = create_transfer_directory(f.dir.to_str().unwrap(), "other", "Music\\song.flac")
            .unwrap();
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("song.flac"), b"fLaC1234").unwrap();
        finish_completed(
            &f.state,
            "id",
            mine.to_str().unwrap(),
            std::time::Duration::ZERO,
            "/nonexistent-v0",
        );
        assert_eq!(f.record().status, "failed");
        assert!(f.record().local_path.is_none());
    }
    /// ⛔ Каталог провалившейся передачи оставался навсегда: каждый ретрай
    /// создаёт свой, а `remove_dir` глушил ошибку. Файл провала никому не нужен.
    #[test]
    fn failed_transfer_directory_is_removed() {
        let f = Fixture::new();
        let dir =
            create_transfer_directory(f.dir.to_str().unwrap(), "id", "Music\\song.flac").unwrap();
        // Усечённый файл: проверка размера не пройдёт.
        std::fs::write(dir.join("song.flac"), b"fLaC").unwrap();
        finish_completed(
            &f.state,
            "id",
            dir.to_str().unwrap(),
            std::time::Duration::ZERO,
            "/nonexistent-v0",
        );
        assert_eq!(f.record().status, "failed");
        assert!(
            !dir.exists(),
            "каталог провалившейся передачи обязан быть убран"
        );
    }

    #[test]
    fn missing_file_fails_instead_of_claiming_success() {
        let f = Fixture::new();
        f.complete();
        assert_eq!(f.record().status, "failed");
        assert!(f.record().local_path.is_none());
        assert!(f.record().error.unwrap().contains("файла в стоке нет"));
        assert_eq!(f.state.completed_total(), 0);
    }
    #[test]
    fn verified_file_commits_path_and_counts_only_once() {
        let f = Fixture::new();
        std::fs::write(f.dir.join("song.flac"), b"fLaC1234").unwrap();
        f.complete();
        f.complete();
        assert_eq!(f.record().status, "succeeded");
        assert!(f.record().local_path.is_some());
        assert_eq!(f.record().bytes_downloaded, 8);
        assert_eq!(f.state.completed_total(), 1);
    }
    #[test]
    fn truncated_file_is_not_success() {
        let f = Fixture::new();
        std::fs::write(f.dir.join("song.flac"), b"fLaC").unwrap();
        f.complete();
        assert_eq!(f.record().status, "failed");
        assert_eq!(f.state.completed_total(), 0);
    }
    #[test]
    fn terminal_record_is_untouched() {
        let f = Fixture::new();
        f.state.cancel_result("id", "cancel".into());
        std::fs::write(f.dir.join("song.flac"), b"fLaC1234").unwrap();
        f.complete();
        assert_eq!(f.record().status, "cancelled");
        assert_eq!(f.state.completed_total(), 0);
    }
    #[test]
    fn waiting_does_not_publish_success_and_protects_rename() {
        let f = Fixture::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                finish_completed(
                    &f.state,
                    "id",
                    f.dir.to_str().unwrap(),
                    std::time::Duration::from_secs(2),
                    "/nonexistent-v0",
                )
            });
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert_eq!(f.record().status, "running");
            assert!(f.record().local_path.is_none());
            assert_eq!(
                f.state.cancel_result("id", "cancel".into()),
                CancelOutcome::AlreadyFinished
            );
            assert!(!f
                .state
                .finish_if_running("id", "failed", Some("stalled".into())));
            std::fs::write(f.dir.join("song.flac"), b"fLaC1234").unwrap();
        });
        assert_eq!(f.record().status, "succeeded");
    }
    #[test]
    fn rename_after_completed_is_awaited() {
        let f = Fixture::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(30));
                std::fs::write(f.dir.join("song.flac"), b"fLaC1234").unwrap();
            });
            finish_completed(
                &f.state,
                "id",
                f.dir.to_str().unwrap(),
                std::time::Duration::from_secs(2),
                "/nonexistent-v0",
            );
        });
        assert_eq!(f.record().status, "succeeded");
    }
    #[test]
    fn retry_uses_original_query_or_portable_basename() {
        let f = Fixture::new();
        let mut r = f.record();
        assert_eq!(retry_query(&r), "song");
        r.query = Some("artist song".into());
        assert_eq!(retry_query(&r), "artist song");
    }
    #[test]
    fn retry_preserves_format_and_prefers_exact_size_then_speed() {
        let f = Fixture::new();
        let r = f.record();
        let candidates = retry_candidates(
            &r,
            vec![
                hit("old", "song.flac", 8, 999),
                hit("mp3", "song.mp3", 8, 999),
                hit("fast", "song.flac", 9, 999),
                hit("slow", "song.FLAC", 8, 1),
                hit("best", "song.flac", 8, 10),
            ],
            &BTreeMap::new(),
        );
        assert_eq!(
            candidates
                .iter()
                .map(|h| h.user.as_str())
                .collect::<Vec<_>>(),
            vec!["best", "slow", "fast"]
        );
    }
    #[test]
    fn retry_candidates_veto_duration_outliers_and_prefer_cd() {
        let f = Fixture::new();
        let mut parent = f.record();
        parent.attribs.duration = Some(200);
        let mut live = hit("live", "song.flac", 8, 100);
        live.attribs.duration = Some(420);
        let mut cd = hit("cd", "song.flac", 8, 100);
        cd.attribs.duration = Some(201);
        cd.attribs.sample_rate = Some(44_100);
        cd.attribs.bit_depth = Some(16);
        let mut hires = hit("hires", "song.flac", 8, 100);
        hires.attribs.duration = Some(199);
        hires.attribs.sample_rate = Some(96_000);
        hires.attribs.bit_depth = Some(24);
        let candidates = retry_candidates(&parent, vec![live, hires, cd], &BTreeMap::new());
        assert!(candidates.iter().all(|h| h.user != "live"));
        assert_eq!(
            candidates
                .iter()
                .map(|h| h.user.as_str())
                .collect::<Vec<_>>(),
            vec!["cd", "hires"]
        );
    }
    #[test]
    fn retry_candidates_skip_banned_and_rank_by_reputation() {
        let f = Fixture::new();
        let r = f.record();
        let mut peers = BTreeMap::new();
        peers.insert(
            "banned".to_owned(),
            PeerStats {
                succeeded: 10,
                banned: true,
                ..Default::default()
            },
        );
        peers.insert(
            "bad".to_owned(),
            PeerStats {
                attempts: 10,
                succeeded: 1,
                failed: 9,
                avg_speed_bps: 1_000_000.0,
                ..Default::default()
            },
        );
        peers.insert(
            "good".to_owned(),
            PeerStats {
                attempts: 10,
                succeeded: 10,
                avg_speed_bps: 1_000_000.0,
                ..Default::default()
            },
        );
        let candidates = retry_candidates(
            &r,
            vec![
                hit("banned", "song.flac", 8, 5_000),
                hit("bad", "song.flac", 8, 5_000),
                hit("good", "song.flac", 8, 1_000),
            ],
            &peers,
        );
        assert!(candidates.iter().all(|h| h.user != "banned"));
        assert_eq!(
            candidates
                .iter()
                .map(|h| h.user.as_str())
                .collect::<Vec<_>>(),
            vec!["good", "bad"]
        );
    }
    #[test]
    fn failed_start_is_persisted_with_query_and_releases_slot() {
        let f = Fixture::new();
        let store = Store::new(&f.dir);
        f.state.set_query("id", "artist song");
        fail_start(&f.state, &store, "id", "spawn download watcher: EAGAIN");
        assert_eq!(f.state.active_count(), 0);
        let r = store.load().unwrap().pop().unwrap();
        assert_eq!(r.status, "failed");
        assert_eq!(r.query.as_deref(), Some("artist song"));
        assert!(r.error.unwrap().contains("EAGAIN"));
    }
}
