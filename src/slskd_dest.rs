//! Стейджинг slskd-совместимого API (`/api/v0`).
//!
//! slskd кладёт принятый файл в `<downloads>/<destination>/<basename>`, и
//! клиент (Soulbeet) ищет его именно там, на своём смонтированном
//! `DOWNLOAD_PATH`. Наш движок качает в изолированный `download_dir/<id>`,
//! поэтому после приёмки файл переезжает в v0-корень по `destination`.
//!
//! ⛔ Переезд выполняется ДО того, как запись станет `succeeded`: клиент
//! опрашивает статус и сразу ищет файл на диске, окна «уже готово, ещё не
//! там» быть не должно.
//!
//! ⛔ Имя в каталоге назначения занимается атомарно (`create_new` = O_EXCL) и
//! только потом заполняется. Проверка `exists()` + `rename` давала гонку: два
//! одновременных завершения с одним basename оба видели «свободно», и второй
//! `rename` молча затирал уже принятый файл (нашли Gemini, Qwen и ChatGPT
//! независимо).

use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// Максимальная глубина `destination` (альбом/диск/…). slskd принимает
/// произвольный относительный путь, но безграничная вложенность — это способ
/// уронить ФС или увести запись далеко вглубь.
const MAX_DEPTH: usize = 8;
/// Предел длины одного компонента имени.
const MAX_COMPONENT: usize = 200;
/// Сколько раз пробовать занять имя, прежде чем сдаться.
const MAX_NAME_ATTEMPTS: u64 = 64;

/// Проверить и нормализовать `destination` из батча.
///
/// Разрешён только ОТНОСИТЕЛЬНЫЙ путь: пустые компоненты и `.` схлопываются
/// (Windows-клиенты присылают `\\`), `..`, абсолютные пути и NUL отвергаются.
/// Ошибка — текст для ответа клиенту.
pub fn normalize_destination(destination: &str) -> Result<String, String> {
    let trimmed = destination.trim();
    if trimmed.is_empty() {
        return Err("пустой destination".to_owned());
    }
    // ⛔ Абсолютный путь и диск Windows не «нормализуются» в относительный:
    // `/etc` после схлопывания пустых компонент выглядел бы как `etc`.
    if trimmed.starts_with(['/', '\\']) {
        return Err("destination должен быть относительным".to_owned());
    }
    if trimmed.as_bytes().get(1) == Some(&b':')
        && trimmed
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
    {
        return Err("destination не должен быть путём Windows".to_owned());
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err("destination не должен содержать `..`".to_owned());
        }
        if part.contains('\0') {
            return Err("destination содержит NUL".to_owned());
        }
        if part.len() > MAX_COMPONENT {
            return Err("компонент destination слишком длинный".to_owned());
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return Err("пустой destination".to_owned());
    }
    if parts.len() > MAX_DEPTH {
        return Err("destination слишком глубокий".to_owned());
    }
    Ok(parts.join("/"))
}

/// Переложить принятый файл в `<root>/<destination>/`.
///
/// Возвращает итоговый путь. Имя публикуется атомарно: `create_new` занимает
/// имя (O_EXCL), затем файл переименовывается на эту зарезервированную
/// заглушку. Параллельный лендинг того же basename получает `AlreadyExists` и
/// берёт «тики»-копию, как это делает slskd.
///
/// ⛔ Каталог назначения может быть симлинком наружу: после `create_dir_all`
/// канонизируем и требуем, чтобы он лежал внутри канонического корня.
/// Остаточная TOCTOU-щель между canonicalize и rename закрывается владением:
/// корень v0 — каталог root:root, менять его содержимое посторонний uid не может.
pub fn land_in_destination(root: &str, destination: &str, file: &Path) -> Result<PathBuf, String> {
    let relative = normalize_destination(destination)?;
    let root_path = Path::new(root);
    std::fs::create_dir_all(root_path)
        .map_err(|error| format!("каталог v0 {}: {error}", root_path.display()))?;
    let root_real = std::fs::canonicalize(root_path)
        .map_err(|error| format!("каталог v0 {}: {error}", root_path.display()))?;

    let mut dir = root_path.to_path_buf();
    for part in relative.split('/') {
        // Уже проверено normalize_destination: только Normal-компоненты.
        debug_assert!(matches!(
            Path::new(part).components().next(),
            Some(Component::Normal(_))
        ));
        dir.push(part);
    }
    std::fs::create_dir_all(&dir).map_err(|error| format!("создать {}: {error}", dir.display()))?;
    let dir_real = std::fs::canonicalize(&dir)
        .map_err(|error| format!("создать {}: {error}", dir.display()))?;
    if !dir_real.starts_with(&root_real) {
        return Err(format!("destination вне корня v0: {}", dir_real.display()));
    }
    // Клиент (Soulbeet) работает под своим uid: без права записи в каталог он
    // не сможет ни забрать файл, ни убрать стейджинг после импорта.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir_real, std::fs::Permissions::from_mode(0o777))
            .map_err(|error| format!("права {}: {error}", dir_real.display()))?;
    }

    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "у принятого файла нет имени".to_owned())?;
    let target = reserve_name(&dir_real, name)?;

    if let Err(error) = publish(file, &target) {
        // Зарезервированную пустую заглушку не оставляем: иначе следующий
        // лендинг увидит «занято» и создаст лишнюю ticks-копию.
        let _ = std::fs::remove_file(&target);
        return Err(error);
    }
    // Файл в стейджинге читает клиент под другим uid: права выставляем явно,
    // а не наследуем от каталога движка.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .map_err(|error| format!("права {}: {error}", target.display()))?;
    }
    #[cfg(unix)]
    if let Some(parent) = target.parent() {
        if let Ok(directory) = std::fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(target)
}

/// Занять имя в каталоге атомарно. Возвращает созданный пустой файл-заглушку.
///
/// ⛔ `exists()` + `rename` — гонка: между проверкой и переименованием второй
/// писатель успевает на то же имя, и `rename` затирает чужой файл. `create_new`
/// (O_EXCL) — проверка, которая действительно атомарна.
fn reserve_name(dir: &Path, name: &str) -> Result<PathBuf, String> {
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let candidate = if attempt == 0 {
            dir.join(name)
        } else {
            dir.join(ticks_copy(name, attempt))
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("занять {}: {error}", candidate.display())),
        }
    }
    Err(format!(
        "не удалось занять имя для {name}: {MAX_NAME_ATTEMPTS} попыток"
    ))
}

/// Опубликовать файл под уже зарезервированным именем.
///
/// На одной ФС — `rename` поверх собственной заглушки (атомарно и без
/// перезаписи чужого). На разных ФС — копия в заглушку, fsync и удаление
/// исходника; при ошибке заглушку убирает вызывающий.
fn publish(file: &Path, target: &Path) -> Result<(), String> {
    match std::fs::rename(file, target) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            copy_into(file, target)?;
            std::fs::remove_file(file)
                .map_err(|error| format!("удалить {}: {error}", file.display()))
        }
        Err(error) => Err(format!("перенос в {}: {error}", target.display())),
    }
}

fn copy_into(from: &Path, to: &Path) -> Result<(), String> {
    let mut source = std::fs::File::open(from)
        .map_err(|error| format!("открыть {}: {error}", from.display()))?;
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(to)
        .map_err(|error| format!("открыть {}: {error}", to.display()))?;
    std::io::copy(&mut source, &mut target)
        .map_err(|error| format!("копировать в {}: {error}", to.display()))?;
    target
        .flush()
        .and_then(|()| target.sync_all())
        .map_err(|error| format!("sync {}: {error}", to.display()))?;
    Ok(())
}

/// Копия имени с суффиксом «тиков», как их пишет slskd.
///
/// ⛔ Это НЕ `unix_nanos` (с 2026 года — 19 цифр): клиент распознаёт копию по
/// ровно 18 цифрам (`is_ticks_copy`), а `{nanos:018}` задаёт лишь минимальную
/// ширину и не обрезает. Считаем настоящие .NET ticks — 100-нс интервалы от
/// 0001-01-01 (смещение до эпохи Unix — 62 135 596 800 с).
fn ticks_copy(name: &str, attempt: u64) -> String {
    let ticks = dotnet_ticks().saturating_add(attempt.saturating_mul(10_000));
    let stamp = format!("{ticks:018}");
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}_{stamp}.{ext}"),
        _ => format!("{name}_{stamp}"),
    }
}

fn dotnet_ticks() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let ticks = (nanos / 100) + 621_355_968_000_000_000u128;
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::var_os("BH_AGENT_WORKSPACE")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("slskrd-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn destination_normalizes_separators_and_dots() {
        assert_eq!(normalize_destination("Album [x]").unwrap(), "Album [x]");
        assert_eq!(
            normalize_destination(r"Album [x]\CD1").unwrap(),
            "Album [x]/CD1"
        );
        assert_eq!(normalize_destination("Album//CD1/.").unwrap(), "Album/CD1");
        assert_eq!(normalize_destination(" a/ ").unwrap(), "a");
        assert!(normalize_destination(" /a/ ").is_err(), "абсолютный путь");
    }

    #[test]
    fn destination_rejects_traversal_and_empty() {
        for bad in ["", "   ", "..", "a/../b", "/etc", r"C:\Windows", "a/\0b"] {
            assert!(
                normalize_destination(bad).is_err(),
                "{bad:?} должен быть отвергнут"
            );
        }
        assert!(normalize_destination(&"a/".repeat(MAX_DEPTH + 1)).is_err());
    }

    #[test]
    fn landing_moves_the_file_into_the_destination_folder() {
        let root = scratch("land");
        let staged = root.join("stage").join("id-1");
        std::fs::create_dir_all(&staged).unwrap();
        let file = staged.join("01 - Track.flac");
        std::fs::write(&file, b"fLaCdata").unwrap();

        let landed = land_in_destination(
            root.join("downloads").to_str().unwrap(),
            r"Album [abcd]\CD1",
            &file,
        )
        .unwrap();
        assert_eq!(
            landed,
            root.join("downloads")
                .join("Album [abcd]")
                .join("CD1")
                .join("01 - Track.flac")
        );
        assert_eq!(std::fs::read(&landed).unwrap(), b"fLaCdata");
        assert!(!file.exists(), "исходник переехал, не скопирован");

        // Повторное имя получает «тики» из 18 цифр.
        let again = staged.join("01 - Track.flac");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(&again, b"fLaC2").unwrap();
        let second = land_in_destination(
            root.join("downloads").to_str().unwrap(),
            "Album [abcd]/CD1",
            &again,
        )
        .unwrap();
        assert_ne!(second, landed);
        assert_eq!(second.parent(), landed.parent());
        let name = second.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("01 - Track_"), "{name}");
        assert!(name.ends_with(".flac"), "{name}");
        assert_eq!(std::fs::read(&second).unwrap(), b"fLaC2");

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// ⛔ Регресс гонки, найденной тремя ревью: параллельные лендинги с одним
    /// basename не должны затирать друг друга — оба файла обязаны выжить.
    #[test]
    fn concurrent_landings_with_same_basename_keep_every_file() {
        let root = scratch("race");
        let downloads = root.join("downloads");
        let mut handles = Vec::new();
        for n in 0..8u32 {
            let downloads = downloads.clone();
            let staged = root.join(format!("stage-{n}"));
            std::fs::create_dir_all(&staged).unwrap();
            let payload = format!("payload-{n}");
            let file = staged.join("same.flac");
            std::fs::write(&file, payload.as_bytes()).unwrap();
            handles.push(std::thread::spawn(move || {
                land_in_destination(downloads.to_str().unwrap(), "Album [x]", &file).unwrap()
            }));
        }
        // Перезапись проявилась бы как чужой payload под нашим путём.
        let mut payloads: Vec<String> = Vec::new();
        for handle in handles {
            let landed = handle.join().unwrap();
            payloads.push(std::fs::read_to_string(landed).unwrap());
        }
        payloads.sort();
        let mut expected: Vec<String> = (0..8u32).map(|n| format!("payload-{n}")).collect();
        expected.sort();
        assert_eq!(payloads, expected, "ни один принятый файл не потерян");

        let names = std::fs::read_dir(downloads.join("Album [x]"))
            .unwrap()
            .count();
        assert_eq!(names, 8, "каждому файлу — своё имя");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ticks_copy_has_eighteen_digits() {
        let name = ticks_copy("01 - Track.flac", 0);
        let stem = name.strip_prefix("01 - Track_").unwrap();
        let digits = stem.strip_suffix(".flac").unwrap();
        assert_eq!(digits.len(), 18, "{name}");
        assert!(digits.bytes().all(|b| b.is_ascii_digit()), "{name}");
    }

    #[cfg(unix)]
    #[test]
    fn landing_sets_readable_file_and_writable_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("perms");
        let staged = root.join("stage");
        std::fs::create_dir_all(&staged).unwrap();
        let file = staged.join("a.flac");
        std::fs::write(&file, b"fLaC").unwrap();
        let landed = land_in_destination(root.join("dl").to_str().unwrap(), "A/B", &file).unwrap();
        let mode = std::fs::metadata(&landed).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let dir_mode = std::fs::metadata(landed.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode, 0o777,
            "клиент под своим uid должен писать в каталог"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
