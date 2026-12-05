# Разработка

Сборка на stable Rust 1.100.1, закреплённом в `rust-toolchain.toml`. `Cargo.lock` входит в репозиторий. На Linux с системным Rust той же версии достаточно Cargo, rustfmt и Clippy. На Windows используйте MSVC toolchain и Windows SDK из Visual Studio Build Tools.

| Платформа | Зависимости сборки и запуска |
| --- | --- |
| Arch/Omarchy | `base-devel cmake clang pkgconf nasm alsa-lib pipewire libxkbcommon wayland`, графический Vulkan-драйвер и рабочая Wayland или X11 сессия. |
| Ubuntu 24.04 | Зависимости перечислены в CI. Для запуска требуется рабочая Wayland/X11 сессия и подходящий драйвер. |
| Windows x86_64 | C++ workload MSVC, Windows SDK, CMake. CPAL использует WASAPI. |
| Эксперимент LiveKit | SDK собирает C++ bindings и загружает отдельный архив libwebrtc. Linux требует совместимую цепочку C++; целевой Windows runtime требует отдельной проверки. |

`opusic-sys` собирает входящий в его пакет libopus через CMake. `openh264-sys2` собирает libopenh264 через C++-компилятор и использует nasm для ассемблерных оптимизаций на x86; без nasm сборка проходит, но кодирование 1080p60 не вытягивает (замер в TESTING). Для стандартного клиента LiveKit и GStreamer не требуются. Для `scripts/dev-pki.sh` и Direct smoke нужны Bash, Python 3 и OpenSSL.

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --workspace
scripts/direct-smoke.sh
```

CI повторяет сборку и тесты на Linux и Windows. Локальная настройка имени, языка и сети находится в `settings.toml` в пользовательском каталоге конфигурации Bunker. Переменная `BUNKER_SETTINGS` задаёт отдельный путь для экспериментов.
