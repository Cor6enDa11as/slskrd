//! Модули `slskrd`.
//!
//! ⚠️ Модули объявлены И здесь (для тестов), И в `main.rs` (для бинарника):
//! так `cargo` собирает их дважды, но инкрементальная сборка это терпит.
//! Обращаться друг к другу они должны как `crate::state`, а не `slskrd::state`:
//! в дереве бинарника второго имени нет.

pub mod audio;
pub mod config;
pub mod engine;
pub mod partial_identity;
pub mod slskd_dest;
pub mod state;
pub mod store;
