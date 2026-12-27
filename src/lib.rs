//! Модули `slskrd`.
//!
//! ⚠️ Модули объявлены И здесь (для тестов), И в `main.rs` (для бинарника):
//! так `cargo` собирает их дважды, но инкрементальная сборка это терпит.
//! Обращаться друг к другу они должны как `crate::state`, а не `slskrd::state`:
//! в дереве бинарника второго имени нет.

#![allow(
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::ptr_arg,
    clippy::explicit_counter_loop
)]

#[cfg(not(unix))]
compile_error!(
    "slskrd supports Unix platforms only (Linux, macOS, BSD): transfer admission uses openat/flock"
);

pub mod audio;
pub mod config;
pub mod engine;
pub mod events;
pub mod partial_identity;
pub mod slskd_dest;
pub mod state;
pub mod store;
pub mod totp;
pub mod track;
pub mod webhook_outbox;
