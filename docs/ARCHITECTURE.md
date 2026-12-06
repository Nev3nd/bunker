# Архитектура

- `bunker-core` — TOML, локальный профиль, приглашения и протокол WSS v3.
- `bunker-server` — Axum WSS, реестр комнат в памяти и маршрутизация SDP и медиа-контролей между участниками. Сюда не поступает RTP.
- `bunker-network` — сессия, TLS, обмен SDP, webrtc-rs и адаптеры Opus/RTP и H264/RTP для Direct. Каждая пара участников имеет отдельную задачу ICE/SDP и ограниченные очереди аудио и видео. UI получает события комнаты, выбранный путь ICE и списки подписок.
- `bunker-audio` — CPAL, Opus, последовательность RTP и компенсация коротких потерь. PCM-контракт — mono f32 48 кГц, фреймы по 960 сэмплов.
- `bunker-capture` — захват экрана: на Linux только PipeWire node, выданный порталом ScreenCast; контракт кадров — 32-битные RGB-строки в ограниченной очереди.
- `bunker-media` — программный H264 (openh264) поверх Annex-B access units и конвертации BGRx→I420→RGBA.
- `bunker-client` — egui, управление жизненным циклом звонка и связка аудио с сетевой сессией через ограниченные очереди.

## Голос

CPAL колбэк сводит вход в моно и пишет PCM в предвыделенное SPSC-кольцо. Голосовой поток применяет gain, VAD или локальный PTT и кодирует один Opus-фрейм на каждые 20 мс. Голосовой гейт использует задержку на один фрейм для начала речи, гистерезис и удержание около 200 мс. Сетевая задача передаёт фрейм через ограниченную очередь каждой активной пары. Отказ одного соединения не завершает остальную комнату.

Для каждого собеседника работает отдельный Opus-декодер с компенсацией коротких пропусков. Голосовой поток сводит дорожки с индивидуальными уровнями, применяет общую громкость и помещает PCM в ограниченный буфер воспроизведения. UI получает события комнаты, выборки исходного уровня и сетевую статистику. Начальные параметры — 32 кбит/с и глубина предварительного буфера выхода 40 мс. Адаптация битрейта, полноценный reordering/jitter buffer и коррекция дрейфа остаются задачами тестирования и стабилизации.

Контракт для Server останется на уровне PCM. LiveKit публикует аудио через `NativeAudioSource` с PCM i16 и возвращает PCM через `NativeAudioStream`. В SFU-адаптере надо конвертировать f32/i16 и использовать кодирование, jitter buffer и PLC LiveKit, избегая двойного Opus. CPAL, mute, VAD/PTT и микшер останутся общими. В UI будут общие события о комнате, участнике и медиа, при этом протоколы SDP и токены LiveKit разделены. LAN должен переиспользовать Direct и запустить WSS в процессе хоста. Общий trait вводится с появлением второго рабочего адаптера.

## Библиотеки

Проверенные метаданные Cargo: eframe 0.38.0 MIT/Apache-2.0, CPAL 0.18.2 Apache-2.0, opus 0.4.0 MIT/Apache-2.0 с libopus под BSD-3-Clause, webrtc-rs/rtc 0.21.2 MIT/Apache-2.0, официальный LiveKit Rust SDK 0.12.2 Apache-2.0, Axum 0.8 MIT и Tokio 1.x MIT. Перед упаковкой артефактов требуется учёт лицензий транзитивных зависимостей, включая нативный архив LiveKit. Системы проверяются по матрице в TESTING, наличие API не заменяет тест на ОС. [eframe](https://github.com/emilk/egui/tree/main/crates/eframe) · [CPAL](https://github.com/RustAudio/cpal) · [webrtc-rs](https://github.com/webrtc-rs/webrtc) · [LiveKit Rust SDK](https://github.com/livekit/rust-sdks)

Нативный libwebrtc из SDK исследуется отдельно за Cargo feature. `Room::connect` работает с сервером LiveKit, а эксперимент обращается к низкоуровневому API WebRTC из SDK. Он проверяет границу медиатранспорта, оставляя серверные протоколы независимыми.

## Экран и системный звук

Видео идёт второй дорожкой H264 на том же PeerConnection, что и голос, системный звук демонстрации — третьей дорожкой Opus с track id `system`. Отправитель кодирует только при активных подписчиках и шлёт кадры и звук лишь им; зритель управляет подпиской контролами `Media` протокола v3 (`subscribe`, `unsubscribe`, широковещательный `sharing`). Приёмная сторона депакетизирует RTP (FU-A/STAP-A) и собирает access units по marker-биту и timestamp. Дорожки различаются по track id, потому что webrtc-rs вызывает on_track при первом RTP-пакете, а не в порядке m-line. Программный openh264 собран без nasm с запасным C++-кодом; аппаратные пути и адаптация битрейта — отдельные задачи.

Системный звук Linux читается из monitor выбранного выхода PipeWire. Windows использует WASAPI loopback выбранного render endpoint через CPAL. Оба тракта передают моно f32 48 кГц в предварительно выделенное SPSC-кольцо.

В Wayland сначала открыть `CreateSession → SelectSources → Start → OpenPipeWireRemote` и читать только выданные portal FD/PipeWire node. На Hyprland портал в живой сессии сообщил маску источников 7. Перед выбором энкодера нужно проверить форматы и DMA-BUF, затем измерить стоимость копирования и кодирования на целевом GPU. На Windows проверить WGC и запасной DXGI на Windows 10/11, включая игровые окна. [ScreenCast portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) · [Windows Graphics Capture](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture)

Получение системного звука идёт отдельным трактом. По умолчанию этот тракт выключен. Для передачи звука пользователь указывает отдельные выходы для звонка и демонстрации. На Linux Sink monitor выбирается через PipeWire с `stream.capture.sink` и явным `target.object`. При исчезновении цели захват не переключается на общий выход. Для выборочного звука понадобится разрешённая политикой WirePlumber привязка к потокам конкретных приложений. [Свойства потоков PipeWire](https://docs.pipewire.org/group__pw__keys.html)

На Windows базовый вариант — WASAPI loopback выбранного render endpoint. Process loopback подключается с Windows build 20348 и позволяет включать или исключать дерево процессов. Для более ранних билдов остаётся захват endpoint. Проверьте два сценария отдельно, включая исключение самого звонка из демонстрации. Микрофон остаётся отдельной дорожкой. [WASAPI loopback](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording) · [Microsoft Application Loopback](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/)
