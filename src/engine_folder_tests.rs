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
                attributes: vec![(1, 268), (0, 1028)],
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
    assert_eq!(folder.files[1].bitrate_kbps, None);
    assert_eq!(folder.files[1].duration_seconds, None);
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
    ] {
        assert!(is_audio_file(name), "{name} должен считаться аудио");
    }
    for name in ["cover.jpg", "notes.txt", "cue.cue", "playlist.m3u"] {
        assert!(!is_audio_file(name), "{name} не аудио");
    }
}
