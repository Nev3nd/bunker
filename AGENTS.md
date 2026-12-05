# Bunker

- Целевые платформы x86_64 Windows 10/11 и Linux с Wayland в приоритете. Rust stable, нативный egui/wgpu и Cargo Workspace.
- Текущий срез — Direct на двух участников через Axum WSS и webrtc-rs. UI показывает статус остальных режимов. Общая схема и ссылки на API в `docs/ARCHITECTURE.md`.
- Сначала проверяйте работу голоса. Обычный вход в комнату идёт через `bunker-client/src/voice.rs` и `bunker-network::Session`. Отправляйте медиа через WebRTC. RT-колбэки используют предвыделенные SPSC-буферы.
- Сигнализация требует rustls и проверку имени сервера. Не передавайте содержимое звонков, приглашения, SDP или секреты в журнал. LiveKit SDK подключён как эксперимент, его ключи должны остаться в серверной части.
- Перед коммитом запускайте fmt, Clippy, workspace tests и Direct smoke. Фиксируйте версии и реальный охват проверок в `docs/TESTING.md`. Wayland и устройства проверяйте в живой сессии, Windows — на целевой ОС.
- Следуйте SemVer и Conventional Commits. Ведите CHANGELOG.md и ROADMAP.md. Публикация и развёртывание требуют разрешения владельца.
