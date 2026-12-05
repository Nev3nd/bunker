# Архитектура

- `bunker-core` — TOML, приглашения и версионированный протокол сигнализации.
- `bunker-server` — Axum WSS, реестр комнат в памяти и маршрутизация SDP между участниками. Сюда не поступает RTP.
- `bunker-network` — сессия, TLS, обмен SDP, webrtc-rs и адаптер Opus/RTP для Direct. UI получает события комнаты и выбранный путь ICE.
- `bunker-audio` — CPAL, Opus, последовательность RTP и компенсация коротких потерь. PCM-контракт — mono f32 48 кГц, фреймы по 960 сэмплов.
- `bunker-client` — egui, управление жизненным циклом звонка и связка аудио с сетевой сессией через ограниченные очереди.

## Голос

CPAL колбэк пишет PCM в предвыделенное SPSC-кольцо. Колбэк сводит каналы устройства в моно при записи в кольцо. Отдельный поток обработки кодирует фреймы по 20 мс. Сетевая задача публикует готовые Opus фреймы. Приёмная сторона отслеживает порядковые номера RTP, использует PLC Opus на коротких пропусках и кладёт PCM в ограниченный буфер воспроизведения. UI работает по событиям сессии. Параметры 32 кбит/с и глубина предварительного буфера 40 мс начальные. Адаптация битрейта, полноценный reordering/jitter buffer и коррекция дрейфа остаются задачами фазы Voice.

Контракт для Server останется на уровне PCM. LiveKit публикует аудио через `NativeAudioSource` с PCM i16 и возвращает PCM через `NativeAudioStream`. В SFU-адаптере надо конвертировать f32/i16 и использовать кодирование, jitter buffer и PLC LiveKit, избегая двойного Opus. CPAL, mute, VAD/PTT и микшер останутся общими. В UI будут общие события о комнате, участнике и медиа, при этом протоколы SDP и токены LiveKit разделены. LAN должен переиспользовать Direct и запустить WSS в процессе хоста. Общий trait вводится с появлением второго рабочего адаптера.

## Библиотеки

Проверенные метаданные Cargo: eframe 0.38.0 MIT/Apache-2.0, CPAL 0.18.2 Apache-2.0, opus 0.4.0 MIT/Apache-2.0 с libopus под BSD-3-Clause, webrtc-rs/rtc 0.21.2 MIT/Apache-2.0, официальный LiveKit Rust SDK 0.12.2 Apache-2.0, Axum 0.8 MIT и Tokio 1.x MIT. Перед упаковкой артефактов требуется учёт лицензий транзитивных зависимостей, включая нативный архив LiveKit. Системы проверяются по матрице в TESTING, наличие API не заменяет тест на ОС. [eframe](https://github.com/emilk/egui/tree/main/crates/eframe) · [CPAL](https://github.com/RustAudio/cpal) · [webrtc-rs](https://github.com/webrtc-rs/webrtc) · [LiveKit Rust SDK](https://github.com/livekit/rust-sdks)

Нативный libwebrtc из SDK исследуется отдельно за Cargo feature. `Room::connect` работает с сервером LiveKit, а эксперимент обращается к низкоуровневому API WebRTC из SDK. Он проверяет границу медиатранспорта, оставляя серверные протоколы независимыми.

## Экран и системный звук

В Wayland сначала открыть `CreateSession → SelectSources → Start → OpenPipeWireRemote` и читать только выданные portal FD/PipeWire node. На Hyprland портал в живой сессии сообщил маску источников 7. Перед выбором энкодера нужно проверить форматы и DMA-BUF, затем измерить стоимость копирования и кодирования на целевом GPU. На Windows проверить WGC и запасной DXGI на Windows 10/11, включая игровые окна. [ScreenCast portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) · [Windows Graphics Capture](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture)

Получение системного звука идёт отдельным трактом. На Linux Sink monitor выбирается через PipeWire с `stream.capture.sink` и явным `target.object`. Для выборочного звука понадобится разрешённая политикой WirePlumber привязка к потокам конкретных приложений. На стенде доступен также GStreamer `pipewiresrc` 1.6.12 для экспериментов с кадрами портала. [Свойства потоков PipeWire](https://docs.pipewire.org/group__pw__keys.html)

На Windows базовый вариант — WASAPI loopback выбранного render endpoint. Process loopback подключается с Windows build 20348 и позволяет включать или исключать дерево процессов. Для более ранних билдов остаётся захват endpoint. Проверьте два сценария отдельно, включая исключение самого звонка из демонстрации. Микрофон остаётся отдельной дорожкой. [WASAPI loopback](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording) · [Microsoft Application Loopback](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/)
