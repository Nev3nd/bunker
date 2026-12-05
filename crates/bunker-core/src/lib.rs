use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use url::Url;

pub const DEFAULT_SERVER: &str = "wss://127.0.0.1:7443/v1/rooms";
pub const ROOM_CAPACITY: usize = 2;
pub const MAX_FRAME: usize = 24 * 1024;
pub const MAX_SDP: usize = 16 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    English,
    Russian,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub name: String,
    pub language: Language,
    pub server: String,
    pub trusted_ca: Option<PathBuf>,
    pub stun: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: String::new(),
            language: Language::English,
            server: DEFAULT_SERVER.into(),
            trusted_ca: None,
            stun: None,
        }
    }
}

impl Settings {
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
            Ok(content) => Ok(toml::from_str(&content)?),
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
            && url.path() == "/v1/rooms"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Expected wss://host[:port]/v1/rooms"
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
pub struct Member {
    pub id: u64,
    pub name: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Create { name: String },
    Join { name: String, token: String },
    Signal { to: u64, description: Description },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Joined { id: u64, token: String },
    Roster { members: Vec<Member> },
    Signal { from: u64, description: Description },
    Error { code: RoomError },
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
        assert!(Invitation::parse(&invite.token, "ws://localhost/v1/rooms").is_err());
        assert!(Invitation::parse(&format!("{}&server=a", invite.link()), "").is_err());
    }

    #[test]
    fn settings_roundtrip_and_missing_file_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/settings.toml");
        let mut settings = Settings::load(&path).unwrap();
        assert!(settings.name.is_empty());
        settings.name = "Лена".into();
        settings.language = Language::Russian;
        settings.save(&path).unwrap();
        settings.name = "Аня".into();
        settings.save(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.name, "Аня");
        assert!(loaded.language == Language::Russian);
    }
}
