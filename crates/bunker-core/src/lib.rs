use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

mod chat;
pub use chat::*;

pub const DEFAULT_SERVER: &str = "wss://127.0.0.1:7443/v3/rooms";
pub const ROOMS_PATH: &str = "/v3/rooms";
pub const AVATARS: &[&str] = &[
    "😀", "😎", "🙂", "😉", "😺", "😈", "👻", "🤖", "🦊", "🦉", "🐱", "🐶", "🐼", "🐸", "🐙", "🦄",
    "🔥", "⭐", "🌙", "☀", "⚡", "🚀", "🎮", "💎",
];
pub const ROOM_CAPACITY: usize = 6;
pub const MAX_FRAME: usize = 24 * 1024;
pub const MAX_SDP: usize = 16 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    English,
    Russian,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    Open,
    #[default]
    Activity,
    PushToTalk,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub input: Option<String>,
    pub output: Option<String>,
    pub input_gain: f32,
    pub output_gain: f32,
    pub threshold_db: f32,
    pub mode: VoiceMode,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
            input_gain: 1.0,
            output_gain: 1.0,
            threshold_db: -45.0,
            mode: VoiceMode::Activity,
        }
    }
}

impl AudioSettings {
    fn normalize(&mut self) {
        self.input_gain = if self.input_gain.is_finite() {
            self.input_gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.output_gain = if self.output_gain.is_finite() {
            self.output_gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.threshold_db = if self.threshold_db.is_finite() {
            self.threshold_db.clamp(-70.0, -15.0)
        } else {
            -45.0
        };
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    P480,
    P720,
    P1080,
    Native,
}

impl Resolution {
    /// Fit the source into the preset, keeping aspect and even dimensions.
    pub fn target(self, width: u32, height: u32) -> (u32, u32) {
        let cap = match self {
            Self::P480 => 480,
            Self::P720 => 720,
            Self::P1080 => 1080,
            Self::Native => return (width & !1, height & !1),
        };
        let wide = cap * 16 / 9;
        let (max_width, max_height) = if width >= height {
            (wide, cap)
        } else {
            (cap, wide)
        };
        let scale = (f64::from(max_width) / f64::from(width))
            .min(f64::from(max_height) / f64::from(height))
            .min(1.0);
        (
            ((f64::from(width) * scale).round() as u32) & !1,
            ((f64::from(height) * scale).round() as u32) & !1,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShareSettings {
    pub resolution: Resolution,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

impl Default for ShareSettings {
    fn default() -> Self {
        Self {
            resolution: Resolution::P1080,
            fps: 60,
            bitrate_kbps: 10_000,
        }
    }
}

impl ShareSettings {
    pub fn for_relay(mut self) -> Self {
        if matches!(self.resolution, Resolution::P1080 | Resolution::Native) {
            self.resolution = Resolution::P720;
        }
        self.fps = self.fps.min(30);
        self.bitrate_kbps = self.bitrate_kbps.min(2500);
        self
    }

    fn normalize(&mut self) {
        self.fps = self.fps.clamp(1, 60);
        self.bitrate_kbps = self.bitrate_kbps.clamp(500, 20_000);
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub name: String,
    pub avatar: Option<String>,
    pub language: Language,
    pub server: String,
    pub trusted_ca: Option<PathBuf>,
    pub stun: Option<String>,
    pub turn: Option<String>,
    pub turn_user: Option<String>,
    pub turn_pass: Option<String>,
    pub audio: AudioSettings,
    pub share: ShareSettings,
    pub share_audio_output: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: String::new(),
            avatar: None,
            language: Language::English,
            server: DEFAULT_SERVER.into(),
            trusted_ca: None,
            stun: None,
            turn: None,
            turn_user: None,
            turn_pass: None,
            audio: AudioSettings::default(),
            share: ShareSettings::default(),
            share_audio_output: None,
        }
    }
}

impl Settings {
    pub fn profile(&self) -> Profile {
        Profile {
            name: self.name.clone(),
            avatar: self.avatar.clone(),
        }
    }

    pub fn path() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("BUNKER_SETTINGS") {
            return Ok(path.into());
        }
        let dirs =
            directories::ProjectDirs::from("", "", "Bunker").context("No settings directory")?;
        Ok(dirs.config_dir().join("settings.toml"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(content) => {
                let mut settings: Self = toml::from_str(&content)?;
                for old in ["/v1/rooms", "/v2/rooms"] {
                    if let Some(server) = settings.server.strip_suffix(old) {
                        settings.server = format!("{server}{ROOMS_PATH}");
                    }
                }
                settings.audio.normalize();
                settings.share.normalize();
                Ok(settings)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.chars().count() <= 32
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

pub fn new_token() -> Result<String> {
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn valid_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub fn server_url(input: &str) -> Result<Url> {
    let url = Url::parse(input).map_err(|_| anyhow::anyhow!("Invalid signaling URL"))?;
    ensure!(
        url.scheme() == "wss"
            && url.host().is_some()
            && url.path() == ROOMS_PATH
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Expected wss://host[:port]/v3/rooms"
    );
    Ok(url)
}

pub struct Invitation {
    pub server: Url,
    pub token: String,
}

impl Invitation {
    pub fn parse(input: &str, fallback: &str) -> Result<Self> {
        let input = input.trim();
        ensure!(input.len() <= 2048, "Invitation is too long");
        if valid_token(input) {
            return Ok(Self {
                server: server_url(fallback)?,
                token: input.into(),
            });
        }
        let url = Url::parse(input).map_err(|_| anyhow::anyhow!("Invalid invitation"))?;
        let token = url.path().trim_start_matches('/');
        ensure!(
            url.scheme() == "bunker"
                && url.host_str() == Some("join")
                && valid_token(token)
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && url.fragment().is_none(),
            "Invalid invitation"
        );
        let mut query = url.query_pairs();
        let (key, endpoint) = query.next().context("Missing invitation server")?;
        ensure!(
            key == "server" && query.next().is_none(),
            "Invalid invitation"
        );
        Ok(Self {
            server: server_url(&endpoint)?,
            token: token.into(),
        })
    }

    pub fn link(&self) -> String {
        let mut link = Url::parse("bunker://join/").expect("static invitation scheme");
        link.set_path(&self.token);
        link.query_pairs_mut()
            .append_pair("server", self.server.as_str());
        link.into()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

impl Profile {
    pub fn is_valid(&self) -> bool {
        valid_name(&self.name)
            && self
                .avatar
                .as_deref()
                .is_none_or(|emoji| AVATARS.contains(&emoji))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: u64,
    pub profile: Profile,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    ChatPost {
        nonce: u64,
        content: ChatContent,
    },
    Create {
        profile: Profile,
    },
    Join {
        profile: Profile,
        token: String,
    },
    Signal {
        to: u64,
        description: Description,
    },
    /// `to == 0` broadcasts the control to every other member.
    Media {
        to: u64,
        control: MediaControl,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Chat {
        message: std::sync::Arc<ChatMessage>,
    },
    ChatRejected {
        nonce: u64,
        reason: ChatReject,
    },
    Joined {
        id: u64,
        token: String,
    },
    Roster {
        members: Vec<Member>,
    },
    Signal {
        from: u64,
        description: Description,
    },
    Media {
        from: u64,
        control: MediaControl,
    },
    Error {
        code: RoomError,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaControl {
    Subscribe,
    Unsubscribe,
    Sharing(bool),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomError {
    Invalid,
    Missing,
    Full,
    Busy,
    RateLimited,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "sdp", rename_all = "snake_case")]
pub enum Description {
    Offer(String),
    Answer(String),
}

impl Description {
    pub fn valid_size(&self) -> bool {
        let (Self::Offer(sdp) | Self::Answer(sdp)) = self;
        !sdp.is_empty() && sdp.len() <= MAX_SDP
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_presets_keep_aspect_and_use_standard_landscape_dimensions() {
        assert_eq!(Resolution::P1080.target(2560, 1440), (1920, 1080));
        assert_eq!(Resolution::P720.target(1920, 1080), (1280, 720));
        assert_eq!(Resolution::P480.target(1080, 1920), (480, 852));
        assert_eq!(Resolution::P1080.target(640, 480), (640, 480));
        let relay = ShareSettings::default().for_relay();
        assert_eq!((relay.fps, relay.bitrate_kbps), (30, 2500));
        assert_eq!(relay.resolution.target(1920, 1080), (1280, 720));
    }

    #[test]
    fn invite_roundtrip_and_rejects_plaintext() {
        let token = new_token().unwrap();
        assert_ne!(token, new_token().unwrap());
        let invite = Invitation {
            token,
            server: server_url(DEFAULT_SERVER).unwrap(),
        };
        let decoded = Invitation::parse(&invite.link(), "").unwrap();
        assert_eq!(decoded.server, invite.server);
        assert!(decoded.token == invite.token);
        assert!(Invitation::parse(&invite.token, "ws://localhost/v2/rooms").is_err());
        assert!(Invitation::parse(&format!("{}&server=a", invite.link()), "").is_err());
    }

    #[test]
    fn settings_roundtrip_and_missing_file_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/settings.toml");
        let mut settings = Settings::load(&path).unwrap();
        assert!(settings.name.is_empty());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "name = 'Лена'\nserver = 'wss://m.example/v1/rooms'\n",
        )
        .unwrap();
        settings = Settings::load(&path).unwrap();
        assert_eq!(settings.name, "Лена");
        assert_eq!(settings.server, "wss://m.example/v3/rooms");
        fs::write(&path, "server = 'wss://m.example/v2/rooms'\n").unwrap();
        assert_eq!(
            Settings::load(&path).unwrap().server,
            "wss://m.example/v3/rooms"
        );
        assert!(settings.avatar.is_none());
        settings.avatar = Some("🦊".into());
        settings.language = Language::Russian;
        settings.save(&path).unwrap();
        settings.name = "Аня".into();
        settings.save(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.name, "Аня");
        assert_eq!(loaded.avatar.as_deref(), Some("🦊"));
        assert!(loaded.profile().is_valid());
        for avatar in ["", "hi", "😀🦉", "😀\n"] {
            let profile = Profile {
                name: "Аня".into(),
                avatar: Some(avatar.into()),
            };
            assert!(!profile.is_valid());
        }
        assert!(loaded.language == Language::Russian);
    }
}
