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

use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Component, Path, PathBuf};

/// Максимальная глубина `destination` (альбом/диск/…). slskd принимает
/// произвольный относительный путь, но безграничная вложенность — это способ
/// уронить ФС или увести запись далеко вглубь.
const MAX_DEPTH: usize = 8;
/// Предел длины одного компонента имени.
const MAX_COMPONENT: usize = 200;
/// Сколько раз пробовать занять имя, прежде чем сдаться.
const MAX_NAME_ATTEMPTS: u64 = 64;
/// Предел длины имени файла на типовой Linux-ФС (`NAME_MAX`).
const NAME_MAX: usize = 255;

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
    let mut parts: Vec<&str> = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        // ⛔ Каждый компонент обрезаем по краям: нормализация обязана быть
        // идемпотентной (`f(f(x)) == f(x)`). Раньше тримилась только вся строка,
        // поэтому `./ x` сохранялось как ` x`, а лендинг повторно нормализовал
        // его в `x` — клиент искал файл по несуществующему пути.
        let part = part.trim();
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
    // ⛔ Проверка «диска Windows» шла по СЫРОМУ входу, до обрезки компонентов:
    // вход `.\x0c\x0c\x0c\\\x0ck:-` проходил (первый байт — точка), а
    // после нормализации становился `k:-` — то есть результат, который сама
    // функция на повторном проходе отвергает. Нормализация обязана быть
    // идемпотентной, поэтому проверяем ПЕРВЫЙ СОБРАННЫЙ компонент.
    if let Some(first) = parts.first() {
        let bytes = first.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            return Err("destination не должен быть путём Windows".to_owned());
        }
    }
    Ok(parts.join("/"))
}

/// Переложить принятый файл в `<root>/<destination>/`.
///
/// Возвращает итоговый путь. Все шаги идут через дескрипторы каталогов
/// (`openat`/`mkdirat`/`renameat` + `O_NOFOLLOW`), а не по склеенному пути:
/// каталог назначения принадлежит клиенту, его uid может там писать, поэтому
/// «создать по пути» от root позволяло клиенту подменить компонент симлинком и
/// получить запись или `chmod` в произвольное место.
///
/// Права: каталоги 0o755 и файл 0o644 с владельцем корня v0 (клиент). Прежние
/// 0o777 без sticky давали право удалять и подменять стейджинг любому uid.
pub fn land_in_destination(root: &str, destination: &str, file: &Path) -> Result<PathBuf, String> {
    // Пустой destination — сам корень v0: так ведёт себя slskd для клиентов,
    // которые папку не присылают вообще (голый массив `slskd_api`/soularr).
    let relative = if destination.trim().is_empty() {
        String::new()
    } else {
        normalize_destination(destination)?
    };
    let root_path = Path::new(root);
    std::fs::create_dir_all(root_path)
        .map_err(|error| format!("каталог v0 {}: {error}", root_path.display()))?;
    let root_real = std::fs::canonicalize(root_path)
        .map_err(|error| format!("каталог v0 {}: {error}", root_path.display()))?;
    let owner = {
        let meta = std::fs::metadata(&root_real)
            .map_err(|error| format!("каталог v0 {}: {error}", root_real.display()))?;
        (meta.uid(), meta.gid())
    };
    let mut dir = File::open(&root_real)
        .map_err(|error| format!("открыть {}: {error}", root_real.display()))?;
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        // Уже проверено normalize_destination: только Normal-компоненты.
        debug_assert!(matches!(
            Path::new(part).components().next(),
            Some(Component::Normal(_))
        ));
        dir = open_or_make_dir(&dir, part, owner)
            .map_err(|error| format!("каталог {part}: {error}"))?;
    }

    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "у принятого файла нет имени".to_owned())?;
    let target_name = publish(file, &dir, name, owner)?;
    // Запись имени в каталоге должна быть durable ДО статуса `succeeded`,
    // иначе после сбоя питания клиент увидит успех без файла.
    sync_dir(&dir)?;
    let directory = if relative.is_empty() {
        root_real.clone()
    } else {
        root_real.join(&relative)
    };
    Ok(directory.join(&target_name))
}

/// Открыть существующий подкаталог, не разыменовывая симлинки.
fn open_dir(parent: &File, name: &str) -> std::io::Result<File> {
    let c_name = CString::new(name).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL в имени каталога")
    })?;
    // SAFETY: `parent` — открытый дескриптор каталога, он жив до конца вызова;
    // `c_name` — CString, NUL-терминированная и живёт до вызова; флаги — обычные
    // константы. Возвращённый fd проверяется на `< 0` сразу ниже.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` получен из `openat` выше и уже проверен на `>= 0`;
    // владение переходит в `File`, который закроет его ровно один раз.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Открыть подкаталог, создав его при отсутствии. Компонент-симлинк — ошибка.
fn open_or_make_dir(parent: &File, name: &str, owner: (u32, u32)) -> Result<File, String> {
    match open_dir(parent, name) {
        Ok(dir) => {
            // Каталог мог остаться от прежних версий с 0777: приводим режим и
            // владельца к норме при каждом лендинге, а не только при создании.
            set_handle_mode(&dir, 0o755)?;
            set_handle_owner(&dir, owner)?;
            return Ok(dir);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let c_name = CString::new(name).map_err(|_| "NUL в имени каталога".to_owned())?;
    // 0o700 на время создания: пока каталог не получил владельца, войти в него
    // не должен никто.
    // SAFETY: `parent` — открытый дескриптор, `c_name` — валидная CString;
    // дескриптор не закрывается во время вызова.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
        let error = std::io::Error::last_os_error();
        // Гонку проиграли — каталог создал кто-то другой; открываем как есть.
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("создать: {error}"));
        }
    }
    let dir = open_dir(parent, name).map_err(|error| error.to_string())?;
    set_handle_mode(&dir, 0o755)?;
    set_handle_owner(&dir, owner)?;
    Ok(dir)
}

fn set_handle_mode(file: &File, mode: u32) -> Result<(), String> {
    // SAFETY: `file` — открытый дескриптор, режим приводится к `mode_t`; вызов
    // не разыменовывает пользовательскую память.
    if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } != 0 {
        return Err(format!("права: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn set_handle_owner(file: &File, owner: (u32, u32)) -> Result<(), String> {
    // SAFETY: `file` — открытый дескриптор, uid/gid передаются числами.
    if unsafe { libc::fchown(file.as_raw_fd(), owner.0, owner.1) } != 0 {
        let error = std::io::Error::last_os_error();
        // Демон не root, а корень v0 чужой: оставляем текущего владельца, но
        // говорим об этом — иначе клиент молча не сможет убрать стейджинг.
        if error.raw_os_error() != Some(libc::EPERM) {
            return Err(format!("владелец: {error}"));
        }
        tracing::warn!(
            event = "v0.owner_unchanged",
            error = %error,
            "не удалось выставить владельца стейджинга"
        );
    }
    Ok(())
}

fn sync_dir(dir: &File) -> Result<(), String> {
    dir.sync_all()
        .map_err(|error| format!("fsync каталога: {error}"))
}

/// Опубликовать файл под первым свободным именем. Возвращает выбранное имя.
///
/// ⛔ Имя занимается атомарно самим переносом: `renameat2(RENAME_NOREPLACE)` (или
/// `linkat`, где NOREPLACE не поддержан). Под финальным именем никогда не
/// появляется ни пустой заглушки, ни недописанного файла — прежняя схема
/// «create_new-заглушка, потом переписать её» показывала клиенту нулевой файл всё
/// время копирования через границу ФС.
///
/// Права и владелец ставятся по дескриптору ДО публикации: path-основанные
/// `chmod`/`chown` шли бы по симлинку, подложенному клиентом.
fn publish(file: &Path, dir: &File, name: &str, owner: (u32, u32)) -> Result<String, String> {
    {
        let source = std::fs::File::open(file)
            .map_err(|error| format!("открыть {}: {error}", file.display()))?;
        set_handle_mode(&source, 0o644)?;
        set_handle_owner(&source, owner)?;
    }
    // Одна ФС: переносим готовый файл сразу под финальное имя.
    let mut crossing = false;
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let candidate = candidate_name(name, attempt);
        match place_path(file, dir, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if is_exists(&error) => continue,
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                crossing = true;
                break;
            }
            Err(error) => return Err(format!("перенос в {candidate}: {error}")),
        }
    }
    if !crossing {
        return Err(format!(
            "не удалось занять имя для {name}: {MAX_NAME_ATTEMPTS} попыток"
        ));
    }
    // Граница ФС: сначала заполняем скрытый временный файл рядом, затем занимаем
    // имя уже готовым содержимым.
    let temp_name = format!(".slskrd-{}.tmp", uuid::Uuid::new_v4().simple());
    let temp = create_at(dir, &temp_name, 0o600)?;
    let prepared = copy_into(file, &temp)
        .and_then(|()| set_handle_mode(&temp, 0o644))
        .and_then(|()| set_handle_owner(&temp, owner));
    let mut chosen: Option<String> = None;
    let mut failure: Option<String> = None;
    if let Err(error) = prepared {
        failure = Some(error);
    } else {
        for attempt in 0..MAX_NAME_ATTEMPTS {
            let candidate = candidate_name(name, attempt);
            match place_name(dir, &temp_name, &candidate) {
                Ok(()) => {
                    chosen = Some(candidate);
                    break;
                }
                Err(error) if is_exists(&error) => continue,
                Err(error) => {
                    failure = Some(format!("перенос в {candidate}: {error}"));
                    break;
                }
            }
        }
    }
    drop(temp);
    let Some(chosen) = chosen else {
        unlink_at(dir, &temp_name);
        return Err(failure.unwrap_or_else(|| {
            format!("не удалось занять имя для {name}: {MAX_NAME_ATTEMPTS} попыток")
        }));
    };
    std::fs::remove_file(file).map_err(|error| format!("удалить {}: {error}", file.display()))?;
    Ok(chosen)
}

/// Имя кандидата: первая попытка — исходное, дальше «тики»-копии как у slskd.
fn candidate_name(name: &str, attempt: u64) -> String {
    if attempt == 0 {
        name.to_owned()
    } else {
        ticks_copy(name, attempt)
    }
}

fn is_exists(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::AlreadyExists
}

/// `renameat2(RENAME_NOREPLACE)`; `Ok(false)` — ядро/ФС такой флаг не знает.
fn rename_noreplace(
    from_dir: libc::c_int,
    from: &CString,
    to_dir: libc::c_int,
    to: &CString,
) -> std::io::Result<bool> {
    // Значение флага из <linux/fs.h>; libc-константа есть не во всех сборках.
    const RENAME_NOREPLACE: libc::c_long = 1;
    // SAFETY: сырой `syscall` нужен только из-за отсутствия libc-обёртки для
    // `renameat2`; аргументы — целые и два живых CString, формат совпадает с
    // `renameat2(2)`.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_dir as libc::c_long,
            from.as_ptr(),
            to_dir as libc::c_long,
            to.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOSYS) | Some(libc::EINVAL) => Ok(false),
        _ => Err(error),
    }
}

/// Занять имя готовым файлом (одна ФС). `linkat` — запасной путь: он тоже
/// никогда не перезаписывает цель.
fn place_path(source: &Path, dir: &File, name: &str) -> std::io::Result<()> {
    let src = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL в пути"))?;
    let dst = CString::new(name)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL в имени"))?;
    if rename_noreplace(libc::AT_FDCWD, &src, dir.as_raw_fd(), &dst)? {
        return Ok(());
    }
    // SAFETY: `src`/`dst` — живые CString, `dir` — открытый дескриптор;
    // `linkat` не создаёт ссылку поверх существующего файла и не разыменовывает
    // пользовательскую память.
    if unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            src.as_ptr(),
            dir.as_raw_fd(),
            dst.as_ptr(),
            0,
        )
    } == 0
    {
        return std::fs::remove_file(source);
    }
    Err(std::io::Error::last_os_error())
}

/// Занять имя готовым временным файлом внутри того же каталога (граница ФС).
fn place_name(dir: &File, from: &str, to: &str) -> std::io::Result<()> {
    let src = CString::new(from)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL в имени"))?;
    let dst = CString::new(to)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL в имени"))?;
    if rename_noreplace(dir.as_raw_fd(), &src, dir.as_raw_fd(), &dst)? {
        return Ok(());
    }
    // SAFETY: `src`/`dst` — живые CString в одном каталоге `dir`, оба
    // дескриптора открыты; вызов не разыменовывает пользовательскую память.
    if unsafe {
        libc::linkat(
            dir.as_raw_fd(),
            src.as_ptr(),
            dir.as_raw_fd(),
            dst.as_ptr(),
            0,
        )
    } == 0
    {
        unlink_at(dir, from);
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

fn create_at(dir: &File, name: &str, mode: u32) -> Result<File, String> {
    let name = CString::new(name).map_err(|_| "NUL в имени файла".to_owned())?;
    // SAFETY: `dir` — открытый дескриптор, `name` — валидная CString; режим
    // приводится к `mode_t`. Результат проверяется на `< 0` сразу ниже.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::mode_t,
        )
    };
    if fd < 0 {
        return Err(format!(
            "создать временный файл: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `fd` проверен на `>= 0`; владение переходит в `File`.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unlink_at(dir: &File, name: &str) {
    if let Ok(name) = CString::new(name) {
        // SAFETY: `dir` — открытый дескриптор, `name` — валидная CString.
        unsafe {
            libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0);
        }
    }
}

/// Скопировать исходник в дескриптор заглушки (переход через границу ФС).
fn copy_into(from: &Path, to: &File) -> Result<(), String> {
    let mut source = std::fs::File::open(from)
        .map_err(|error| format!("открыть {}: {error}", from.display()))?;
    let mut target = to;
    target
        .set_len(0)
        .map_err(|error| format!("усечь стейджинг: {error}"))?;
    std::io::copy(&mut source, &mut target).map_err(|error| format!("копировать: {error}"))?;
    target.flush().map_err(|error| format!("flush: {error}"))?;
    target
        .sync_all()
        .map_err(|error| format!("fsync стейджинга: {error}"))?;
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
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    };
    // ⛔ Суффикс и расширение важнее хвоста имени: basename от пира бывает до
    // ~241 байта (вендор добавляет к нему `.hash.part`), и «+19 байт» выводило
    // компонент за NAME_MAX. Тогда вторая доставка с тем же именем падала
    // ENAMETOOLONG, хотя файл уже скачан.
    let suffix = 1 + stamp.len() + ext.map_or(0, |ext| ext.len() + 1);
    let stem = truncate_utf8(stem, NAME_MAX.saturating_sub(suffix));
    match ext {
        Some(ext) => format!("{stem}_{stamp}.{ext}"),
        None => format!("{stem}_{stamp}"),
    }
}

/// Обрезать строку до `budget` байт по границе символа (имена — UTF-8).
fn truncate_utf8(text: &str, budget: usize) -> &str {
    if text.len() <= budget {
        return text;
    }
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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
        let root = std::env::temp_dir().join(format!("slskrd-{tag}-{}", uuid::Uuid::new_v4()));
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

    /// ⛔ Найдено фаззером (таргет `destination`): вход, где первый компонент
    /// после обрезки пуст, а второй образует «диск Windows» (`k:-`). Раньше
    /// функция возвращала результат, который сама же отвергала на повторе.
    #[test]
    fn windows_like_first_component_is_rejected() {
        assert!(normalize_destination(".\u{0c}\u{0c}\u{0c}\\\u{0c}k:-").is_err());
        assert!(normalize_destination("C:/music").is_err());
        assert!(normalize_destination("c:").is_err());
        // Обычный текст с точкой в имени компонента остаётся законным.
        assert_eq!(
            normalize_destination("Artist./Album").unwrap(),
            "Artist./Album"
        );
    }

    /// Нормализация обязана быть идемпотентной: ровно это значение уходит в
    /// запись и повторно нормализуется при лендинге (`f(f(x)) == f(x)`).
    #[test]
    fn destination_normalization_is_idempotent() {
        for sample in [
            "./ x",
            " x",
            "a/ /b",
            "Artist\\Album ",
            " . / a ",
            "Artist/Album/CD1",
            "a/./b//c",
            // ⛔ Найдено фаззером: первый компонент после обрезки становится
            // пустым (`.` + переводы страницы), второй — `k:-`, то есть
            // «диск Windows». Раньше функция возвращала `k:-`, а собственный
            // повторный проход его отвергал — нормализация была не идемпотентна.
            ".\u{0c}\u{0c}\u{0c}\\\u{0c}k:-",
        ] {
            let Ok(once) = normalize_destination(sample) else {
                continue;
            };
            let twice = normalize_destination(&once).expect("повторная нормализация");
            assert_eq!(once, twice, "не идемпотентно для {sample:?}");
            assert!(!once.split('/').any(|part| part != part.trim()), "{once:?}");
        }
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
        let leftovers: Vec<_> = std::fs::read_dir(landed.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".slskrd-"))
            .collect();
        assert!(leftovers.is_empty(), "временные файлы: {leftovers:?}");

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

    /// Клиент без destination (голый массив `slskd_api`) получает файл в корне
    /// v0 — как у slskd, а не «успех без файла нигде».
    #[test]
    fn landing_without_destination_goes_to_the_root() {
        let root = scratch("root-landing");
        let staged = root.join("stage");
        std::fs::create_dir_all(&staged).unwrap();
        let file = staged.join("song.flac");
        std::fs::write(&file, b"fLaC").unwrap();
        let landed = land_in_destination(root.join("dl").to_str().unwrap(), "", &file).unwrap();
        assert_eq!(landed, root.join("dl").join("song.flac"));
        assert_eq!(std::fs::read(&landed).unwrap(), b"fLaC");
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

    /// Каталоги и файл принадлежат клиенту (владельцу корня v0) и не открыты
    /// всему миру: прежние 0o777 без sticky позволяли любому uid подменять
    /// стейджинг, а это и включало подмену заглушки симлинком.
    #[cfg(unix)]
    #[test]
    fn landing_sets_client_owned_modes() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("perms");
        let staged = root.join("stage");
        std::fs::create_dir_all(&staged).unwrap();
        let file = staged.join("a.flac");
        std::fs::write(&file, b"fLaC").unwrap();
        let landed = land_in_destination(root.join("dl").to_str().unwrap(), "A/B", &file).unwrap();
        let meta = std::fs::metadata(&landed).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o644);
        let dir_meta = std::fs::metadata(landed.parent().unwrap()).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o755);
        let root_meta = std::fs::metadata(root.join("dl")).unwrap();
        assert_eq!(
            (dir_meta.uid(), dir_meta.gid()),
            (root_meta.uid(), root_meta.gid()),
            "каталог отдан владельцу корня v0"
        );
        assert_eq!(
            (meta.uid(), meta.gid()),
            (root_meta.uid(), root_meta.gid()),
            "файл отдан владельцу корня v0"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Симлинк внутри корня не должен уводить лендинг за его пределы.
    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_root_is_refused() {
        let root = scratch("symlink-escape");
        let downloads = root.join("dl");
        std::fs::create_dir_all(downloads.join("Album")).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, downloads.join("Album").join("escape")).unwrap();

        let staged = root.join("stage");
        std::fs::create_dir_all(&staged).unwrap();
        let file = staged.join("x.flac");
        std::fs::write(&file, b"fLaC").unwrap();
        let error = land_in_destination(downloads.to_str().unwrap(), "Album/escape/deeper", &file)
            .unwrap_err();
        assert!(error.contains("каталог"), "{error}");
        assert!(
            !outside.join("deeper").exists(),
            "каталог не должен появиться за корнем"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Симлинк с именем будущего файла не должен становиться целью записи:
    /// заглушка занимается через O_EXCL, поэтому берётся ticks-копия.
    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_never_receives_the_payload() {
        let root = scratch("symlink-file");
        let downloads = root.join("dl");
        std::fs::create_dir_all(downloads.join("Album")).unwrap();
        let outside = root.join("outside.flac");
        std::fs::write(&outside, b"not ours").unwrap();
        std::os::unix::fs::symlink(&outside, downloads.join("Album").join("x.flac")).unwrap();

        let staged = root.join("stage");
        std::fs::create_dir_all(&staged).unwrap();
        let file = staged.join("x.flac");
        std::fs::write(&file, b"fLaC").unwrap();
        let landed = land_in_destination(downloads.to_str().unwrap(), "Album", &file).unwrap();
        assert_ne!(landed, downloads.join("Album").join("x.flac"));
        assert_eq!(std::fs::read(&landed).unwrap(), b"fLaC");
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"not ours",
            "цель симлинка не тронута"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// «Тики»-копия длинного basename обязана влезать в NAME_MAX.
    #[test]
    fn ticks_copy_fits_name_max() {
        let long = format!("{}.flac", "я".repeat(120)); // 240 байт кириллицы
        assert!(long.len() > 200);
        let copy = ticks_copy(&long, 1);
        assert!(copy.len() <= NAME_MAX, "{} байт", copy.len());
        assert!(copy.ends_with(".flac"), "{copy}");
        assert!(copy.is_char_boundary(copy.len() - 5), "имя осталось UTF-8");
        let stamp = copy.rsplit('_').next().unwrap().trim_end_matches(".flac");
        assert_eq!(stamp.len(), 18, "{copy}");
    }
}
