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
    Settings: "Settings", "Настройки";
    Back: "Back", "Назад";
    Home: "Voice rooms", "Голосовые комнаты";
    HomeNote: "Open a room or use an invitation.", "Создайте комнату или войдите по приглашению.";
    First: "Choose a display name", "Выберите отображаемое имя";
    Name: "Display name", "Отображаемое имя";
    Create: "Create room", "Создать комнату";
    Join: "Join room", "Подключиться";
    InviteField: "Invitation link or code", "Ссылка или код приглашения";
    Modes: "Connection mode", "Режим подключения";
    Server: "Server", "Server";
    ServerDetail: "A self-hosted SFU forwards media. Each sender uploads one stream, and the room depends on the server.", "Свой SFU пересылает медиа. Отправитель загружает один поток, работа комнаты зависит от сервера.";
    Direct: "Direct", "Direct";
    DirectDetail: "A signaling server introduces peers. They exchange voice directly when their networks allow it.", "Сервер сигнализации знакомит участников. Голос идёт напрямую, если это позволяют их сети.";
    DirectBuild: "Voice prototype · 2 participants", "Голосовой прототип · 2 участника";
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
    BadServer: "Use wss://host[:port]/v1/rooms for signaling.", "Укажите адрес сигнализации в формате wss://host[:порт]/v1/rooms.";
    BadStun: "Use stun:host:port for STUN.", "Укажите STUN в формате stun:хост:порт.";
    Room: "Voice room", "Голосовая комната";
    RoomDirect: "Direct mode · Opus", "Режим Direct · Opus";
    Members: "Participants", "Участники";
    Copy: "Copy invitation", "Копировать приглашение";
    Copied: "Invitation copied", "Приглашение скопировано";
    ConnectingServer: "Connecting to signaling…", "Подключение к серверу сигнализации…";
    Waiting: "Waiting for a participant", "Ожидаем участника";
    ConnectingMedia: "Establishing WebRTC…", "Устанавливаем WebRTC…";
    Connected: "Voice connected", "Голос подключён";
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
}
