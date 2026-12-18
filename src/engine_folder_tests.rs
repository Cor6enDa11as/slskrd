//! Оффлайн-тесты фичи папок: склейка SOULSEEK-путей и маппинг DTO
//! атрибутов вендора. Сетевые ветки (листинг/заказ живому пиру) здесь
//! не тестируются — см. `slskrd-tests-and-queue.md` про границы офлайн-покрытия.

use super::*;
use soulseek_rs::{SharedDirectory, SharedFileEntry};

/// Порядок склейки удалённого пути: разделитель Soulseek — бэкслеш, и
/// хвостовой разделитель папки не должен удваиваться: пир получил бы
/// `dir\\file.flac` с лишним разделителем или пустой компонентой.
#[test]
fn folder_path_join() {
    assert_eq!(
        join_peer_path("shared\\Korn\\(1994) Korn", "1-01 Blind.flac"),
        "shared\\Korn\\(1994) Korn\\1-01 Blind.flac"
    );
    assert_eq!(
        join_peer_path("shared\\Korn\\(1994) Korn\\", "1-01 Blind.flac"),
        "shared\\Korn\\(1994) Korn\\1-01 Blind.flac"
    );
    assert_eq!(
        join_peer_path("shared\\Korn\\(1994) Korn\\\\", "x.flac"),
        "shared\\Korn\\(1994) Korn\\x.flac"
    );
}

/// Маппинг атрибутов: код 0 = битрейт кбит/с, код 1 = длительность в секундах;
/// необъявленный пиром атрибут — `None`, а не ноль (ноль выглядел бы как
/// «бесплатный битрейт» в фильтрах).
#[test]
fn folder_entries_maps_attributes_by_code() {
    let directories = vec![SharedDirectory {
        name: "shared\\Korn\\(1994) Korn".into(),
        files: vec![
            SharedFileEntry {
                name: "1-01 Blind.flac".into(),
                size: 32_373_872,
                attributes: vec![(1, 268), (0, 1028), (2, 0), (4, 44_100), (5, 16)],
            },
            SharedFileEntry {
                name: "cover.jpg".into(),
                size: 120_500,
                attributes: vec![],
            },
        ],
    }];
    let entries = folder_entries(directories);
    assert_eq!(entries.len(), 1);
    let folder = &entries[0];
    assert_eq!(folder.name, "shared\\Korn\\(1994) Korn");
    assert_eq!(folder.files.len(), 2);
    assert_eq!(folder.files[0].size, 32_373_872);
    assert_eq!(folder.files[0].bitrate_kbps, Some(1028));
    assert_eq!(folder.files[0].duration_seconds, Some(268));
    assert_eq!(folder.files[0].vbr, Some(false));
    assert_eq!(folder.files[0].sample_rate_hz, Some(44_100));
    assert_eq!(folder.files[0].bit_depth, Some(16));
    assert_eq!(
        folder.files[0].audio_attribs(),
        crate::state::AudioAttribs {
            bitrate: Some(1028),
            duration: Some(268),
            vbr: Some(false),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
        }
    );
    assert_eq!(folder.files[1].bitrate_kbps, None);
    assert_eq!(folder.files[1].duration_seconds, None);
    assert_eq!(folder.files[1].vbr, None);
    assert_eq!(folder.files[1].sample_rate_hz, None);
    assert_eq!(folder.files[1].bit_depth, None);
}

/// Не-аудиофайлы папки в заказ не идут: счётчик `total_files` считает всё,
/// `audio_files` — только то, что могло быть заказано.
#[test]
fn is_audio_file_filters_folder_order_candidates() {
    for name in [
        "1-01 Blind.flac",
        "track.MP3",
        "booklet.m4a",
        "x.OGG",
        "y.opus",
        "audio.wav",
    ] {
        assert!(
            crate::audio::is_audio(name),
            "{name} должен считаться аудио"
        );
    }
    for name in ["cover.jpg", "notes.txt", "cue.cue", "playlist.m3u"] {
        assert!(!crate::audio::is_audio(name), "{name} не аудио");
    }
}

/// None-атрибуты сериализуются «absent» (ключа нет), не «null» — контракт
/// MCP-описания slskrd_folder_contents («either may be absent»), иначе агент
/// не отличает «пир не объявил» от «значение есть» (ревью Qwen №11).
#[test]
fn folder_file_none_attributes_are_absent_in_json() {
    use crate::state::FolderFile;
    let none = FolderFile {
        name: "track.flac".into(),
        size: 1,
        bitrate_kbps: None,
        duration_seconds: None,
        vbr: None,
        sample_rate_hz: None,
        bit_depth: None,
    };
    let json = serde_json::to_value(&none).unwrap();
    assert!(
        json.get("bitrate_kbps").is_none(),
        "None-битрейт обязан отсутствовать, а не быть null: {json}"
    );
    assert!(
        json.get("duration_seconds").is_none(),
        "None-длительность обязана отсутствовать, а не быть null: {json}"
    );
    let some = FolderFile {
        name: "track.mp3".into(),
        size: 1,
        bitrate_kbps: Some(320),
        duration_seconds: Some(187),
        vbr: Some(true),
        sample_rate_hz: Some(44_100),
        bit_depth: Some(16),
    };
    let json = serde_json::to_value(&some).unwrap();
    assert_eq!(json["bitrate_kbps"], 320);
    assert_eq!(json["duration_seconds"], 187);
    assert_eq!(json["vbr"], true);
    assert_eq!(json["sample_rate_hz"], 44_100);
    assert_eq!(json["bit_depth"], 16);
}

/// Дренаж прошлого ответа обязан случиться ДО отправки нового запроса:
/// аккумулятор вендора переживает наш таймаут (TTL 10 мин), и первый же
/// take() без дрена вернул бы запоздалый листинг прошлой операции как
/// свежий (ревью Qwen).
#[test]
fn wait_peer_listing_drains_before_request() {
    let mut client = Client::with_settings(ClientSettings::new("offline", "unused"));
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    let drains = std::cell::Cell::new(0usize);
    let seen_at_request = std::cell::Cell::new(None::<usize>);
    let result = wait_peer_listing(
        &mut client,
        |_c| {
            seen_at_request.set(Some(drains.get()));
            Err("стоп".into())
        },
        |_c| {
            drains.set(drains.get() + 1);
            None
        },
        "peer",
        "листинг",
        std::time::Duration::from_millis(200),
        &operation,
    );
    assert!(result.is_err());
    assert_eq!(
        seen_at_request.get(),
        Some(1),
        "запрос ушёл ровно после одного дрена, не раньше и не позже"
    );
    assert_eq!(drains.get(), 1, "дренаж только один: перед запросом");
}

/// Дренированный хвост НЕ выдаётся за ответ: он отбрасывается, а свежий
/// результат приходит только из новой пары «запрос → take».
#[test]
fn wait_peer_listing_discards_drained_stale_answer() {
    let mut client = Client::with_settings(ClientSettings::new("offline", "unused"));
    let control = WorkerControl::default();
    let operation = Operation {
        control: &control,
        request: None,
    };
    let scripted = std::cell::RefCell::new(vec![
        Some(vec![SharedDirectory {
            name: "old\\\\album".into(),
            files: vec![],
        }]),
        None,
        Some(vec![SharedDirectory {
            name: "new\\\\album".into(),
            files: vec![],
        }]),
    ]);
    let result = wait_peer_listing(
        &mut client,
        |_| Ok(()),
        |_c| scripted.borrow_mut().remove(0),
        "peer",
        "листинг",
        std::time::Duration::from_secs(2),
        &operation,
    );
    let directories = result.expect("свежий ответ должен приехать");
    assert_eq!(directories[0].name, "new\\\\album");
}
