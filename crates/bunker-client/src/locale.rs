use bunker_core::Language;

macro_rules! catalog {
    ($($key:ident: $en:literal, $ru:literal;)*) => {
        #[derive(Clone, Copy)]
        pub enum Text { $($key,)* }

        impl Text {
            pub fn get(self, language: Language) -> &'static str {
                match (self, language) {
                    $((Self::$key, Language::English) => $en,
                    (Self::$key, Language::Russian) => $ru,)*
                }
            }
        }
    };
}

catalog! {
    Chat: "chat", "чат";
    ChatTitle: "Room chat", "Чат комнаты";
    VoiceChannel: "Voice and screen", "Голос и экран";
    Reconnect: "Reconnect", "Переподключиться";
    Reconnecting: "Reconnecting to the room…", "Переподключаемся к комнате…";
    CallMic: "Mic", "Микрофон";
    CallPlayback: "Playback", "Звук звонка";
    CallShare: "Screen", "Экран";
    CallShareSound: "Share sound", "Звук показа";
    ChoosePlayback: "Select a separate call output in Settings.", "Выберите отдельный выход звонка в настройках.";
    Channels: "Channels", "Каналы";
    ChatEmpty: "Start the conversation with a message or an image.", "Напишите первое сообщение или добавьте изображение.";
    ChatHistory: "Temporary room history", "Временная история комнаты";
    ChatWrite: "Message the room", "Сообщение в комнату";
    ChatAttach: "Attach a PNG or JPEG", "Прикрепить PNG или JPEG";
    ChatSend: "Send", "Отправить";
    ChatSending: "Sending…", "Отправка…";
    ChatRemove: "Remove attachment", "Убрать вложение";
    ChatPreparing: "Preparing image…", "Подготовка изображения…";
    ChatImage: "Image", "Изображение";
    ChatImageError: "Could not open this PNG or JPEG.", "Не удалось открыть этот PNG или JPEG.";
    ChatImageLarge: "Image exceeds the file or size limit.", "Изображение превышает допустимый размер.";
    ChatUnavailable: "Room chat requires a Bunker 0.4.0 signaling server.", "Для чата нужен сервер сигнализации Bunker 0.4.0.";
    ChatRate: "Too many messages. Try again in a moment.", "Слишком много сообщений. Повторите через секунду.";
    ChatInvalid: "Check the message text and attachment.", "Проверьте текст сообщения и вложение.";
    ChatRetry: "Message could not be sent. Try again.", "Не удалось отправить сообщение. Попробуйте ещё раз.";
    ChatOffline: "Chat is offline. Your draft is still here.", "Чат недоступен. Черновик сохранён в этом окне.";
    Settings: "Settings", "Настройки";
    Back: "Back", "Назад";
    Home: "Voice rooms", "Голосовые комнаты";
    HomeNote: "Open a room or use an invitation.", "Создайте комнату или войдите по приглашению.";
    Profile: "Profile", "Профиль";
    First: "Set up your profile", "Создайте профиль";
    Avatar: "Emoji avatar", "Эмодзи для аватара";
    NoAvatar: "Use initial", "Использовать инициал";
    ProfileNote: "Saved on this device. Your name and avatar are shared when you enter a room.", "Профиль хранится на этом устройстве. Имя и аватар передаются при входе в комнату.";
    SaveProfile: "Save profile", "Сохранить профиль";
    You: "You", "Вы";
    Audio: "Voice and sound", "Голос и звук";
    Microphone: "Microphone", "Микрофон";
    Playback: "Playback device", "Устройство воспроизведения";
    ShareAudio: "Screen share sound", "Звук демонстрации";
    NoShareAudio: "Without sound", "Без звука";
    SeparateShareAudio: "Choose different playback devices for the call and screen share.", "Выберите разные устройства для звонка и звука демонстрации.";
    NetworkNextCall: "Network changes apply to the next call.", "Сетевые настройки применятся при следующем входе.";
    DefaultDevice: "System default", "Системное по умолчанию";
    MissingDevice: "Device unavailable", "Устройство недоступно";
    Refresh: "Refresh devices", "Обновить устройства";
    InputGain: "Microphone gain", "Громкость микрофона";
    OutputGain: "Playback volume", "Громкость воспроизведения";
    Threshold: "Sensitivity (dBFS)", "Чувствительность (дБFS)";
    OpenMic: "Open microphone", "Открытый микрофон";
    Activity: "Voice activity", "Активация голосом";
    PushToTalk: "Push-to-talk", "Нажми и говори";
    HoldV: "Hold V to talk while Bunker is focused.", "Удерживайте V в активном окне Bunker.";
    TestMic: "Test microphone", "Проверить микрофон";
    StopTest: "Stop test", "Остановить тест";
    Monitor: "Play the test back", "Прослушивать себя";
    Headphones: "Use headphones to avoid feedback.", "Используйте наушники, чтобы избежать обратной связи.";
    InputSignal: "Input level", "Уровень микрофона";
    MicMuted: "Microphone is off", "Микрофон выключен";
    PeerGain: "Volume", "Громкость";
    PeerMute: "Mute locally", "Заглушить у себя";
    PeerUnmute: "Unmute locally", "Вернуть звук участника";
    PeerFailed: "Voice unavailable", "Голос недоступен";
    Diagnostics: "Connection details", "Параметры соединения";
    Jitter: "Jitter", "Джиттер";
    PacketLoss: "Packet loss", "Потери пакетов";
    Speaking: "Speaking", "Говорит";
    Name: "Display name", "Отображаемое имя";
    Create: "Create room", "Создать комнату";
    Join: "Join room", "Подключиться";
    InviteField: "Invitation link or code", "Ссылка или код приглашения";
    Modes: "Connection mode", "Режим подключения";
    Server: "Server", "Server";
    ServerDetail: "A self-hosted SFU forwards media. Each sender uploads one stream, and the room depends on the server.", "Свой SFU пересылает медиа. Отправитель загружает один поток, работа комнаты зависит от сервера.";
    Direct: "Direct", "Direct";
    DirectDetail: "A signaling server introduces peers. They exchange voice directly when their networks allow it.", "Сервер сигнализации знакомит участников. Голос идёт напрямую, если это позволяют их сети.";
    DirectBuild: "Up to 6 participants", "До 6 участников";
    Lan: "LAN", "LAN";
    LanDetail: "A participant hosts signaling on a local or virtual network. Guests need a route to the host.", "Участник запускает сигнализацию в локальной или виртуальной сети. Гостям нужен сетевой маршрут до хоста.";
    Upcoming: "In development", "В разработке";
    Identity: "General", "Общие";
    Network: "Network", "Сеть";
    Endpoint: "Signaling address (WSS)", "Адрес сигнализации (WSS)";
    Ca: "Private CA certificate path (optional)", "Путь к сертификату частного УЦ (необязательно)";
    Stun: "STUN address (optional)", "Адрес STUN (необязательно)";
    Save: "Save settings", "Сохранить настройки";
    BadName: "Enter a display name of 1–32 characters.", "Введите отображаемое имя от 1 до 32 символов.";
    BadInvite: "Check the invitation link or code.", "Проверьте ссылку или код приглашения.";
    BadServer: "Use wss://host[:port]/v3/rooms for signaling.", "Укажите адрес сигнализации в формате wss://host[:порт]/v3/rooms.";
    BadStun: "Use stun:host:port for STUN.", "Укажите STUN в формате stun:хост:порт.";
    Turn: "TURN address (optional)", "Адрес TURN (необязательно)";
    TurnUser: "TURN user", "Пользователь TURN";
    TurnPass: "TURN password", "Пароль TURN";
    BadTurn: "Use turn:host:port for TURN.", "Укажите TURN в формате turn:хост:порт.";
    Room: "Voice room", "Голосовая комната";
    RoomDirect: "Direct mode · Opus", "Режим Direct · Opus";
    Members: "Participants", "Участники";
    Copy: "Copy invitation", "Копировать приглашение";
    Copied: "Invitation copied", "Приглашение скопировано";
    ConnectingServer: "Connecting to signaling…", "Подключение к серверу сигнализации…";
    Waiting: "Waiting for a participant", "Ожидаем участника";
    ConnectingMedia: "Establishing WebRTC…", "Устанавливаем WebRTC…";
    Connected: "Connection established", "Соединение установлено";
    Lost: "Signaling disconnected", "Связь с сервером сигнализации потеряна";
    RouteDirect: "Direct media route", "Прямой маршрут медиа";
    RouteRelay: "TURN relay", "Через TURN";
    RouteUnknown: "Media route unidentified", "Маршрут медиа не определён";
    Mute: "Mute mic", "Выключить микрофон";
    Unmute: "Enable mic", "Включить микрофон";
    Deafen: "Mute playback", "Выключить звук";
    Undeafen: "Enable playback", "Включить звук";
    Leave: "Leave", "Выйти";
    Error: "Connection error", "Ошибка подключения";
    Share: "Share screen", "Демонстрация экрана";
    StopShare: "Stop sharing", "Остановить демонстрацию";
    SharePick: "Choose a screen or window in the portal dialog.", "Выберите экран или окно в диалоге портала.";
    NoViewers: "Nobody is watching yet.", "Пока никто не смотрит.";
    Watch: "Watch", "Смотреть";
    StopWatch: "Stop watching", "Не смотреть";
    Fullscreen: "Fullscreen", "На весь экран";
    ExitFullscreen: "Exit fullscreen", "Выйти из полного экрана";
    ScreenSharing: "Screen sharing", "Демонстрация экрана";
    Resolution: "Resolution", "Разрешение";
    NativeRes: "Native", "Исходное";
    Fps: "Frame rate", "Частота кадров";
    Bitrate: "Bitrate (kbps)", "Битрейт (кбит/с)";
    WaitingVideo: "Waiting for video…", "Ожидаем видео…";
    StalledVideo: "Waiting for new frames…", "Ожидаем новые кадры…";
    SystemSound: "Stream sound", "Звук демонстрации";
    SystemMute: "Mute stream sound", "Заглушить звук демонстрации";
    SystemUnmute: "Unmute stream sound", "Вернуть звук демонстрации";
}
