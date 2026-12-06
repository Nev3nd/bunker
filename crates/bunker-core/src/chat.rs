use std::{collections::VecDeque, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::Profile;

pub const ROOM_CHAT_HEADER: &str = "x-bunker-room-chat";
pub const ROOM_CHAT_VERSION: &str = "1";
pub const MAX_CHAT_FRAME: usize = 512 * 1024;
pub const MAX_CHAT_CHARS: usize = 2000;
pub const MAX_CHAT_IMAGE_BYTES: usize = 360 * 1024;
pub const MAX_CHAT_IMAGE_EDGE: u32 = 1280;
pub const CHAT_HISTORY_COUNT: usize = 64;
pub const CHAT_HISTORY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatImage {
    pub width: u32,
    pub height: u32,
    /// Base64-encoded JPEG, normalized by the sending client.
    pub jpeg: Arc<str>,
}

impl ChatImage {
    pub fn is_valid(&self) -> bool {
        let body = self.jpeg.trim_end_matches('=');
        (1..=MAX_CHAT_IMAGE_EDGE).contains(&self.width)
            && (1..=MAX_CHAT_IMAGE_EDGE).contains(&self.height)
            && self.jpeg.len() <= MAX_CHAT_IMAGE_BYTES.div_ceil(3) * 4
            && self.jpeg.len().is_multiple_of(4)
            && self.jpeg.len() - body.len() <= 2
            && body.starts_with("/9j/")
            && body
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChatContent {
    pub text: String,
    pub image: Option<ChatImage>,
}

impl ChatContent {
    pub fn is_valid(&self) -> bool {
        (self.image.is_some() || !self.text.trim().is_empty())
            && self.text.chars().count() <= MAX_CHAT_CHARS
            && self
                .text
                .chars()
                .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            && self.image.as_ref().is_none_or(ChatImage::is_valid)
    }
}

#[derive(Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: u64,
    pub nonce: u64,
    pub author_id: u64,
    pub author: Profile,
    pub sent_at: i64,
    pub content: ChatContent,
}

impl ChatMessage {
    fn size(&self) -> usize {
        self.content.text.len()
            + self
                .content
                .image
                .as_ref()
                .map_or(0, |image| image.jpeg.len())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatReject {
    Invalid,
    RateLimited,
    Busy,
}

#[derive(Clone, Default)]
pub struct ChatHistory {
    messages: VecDeque<Arc<ChatMessage>>,
    bytes: usize,
}

impl ChatHistory {
    pub fn push(&mut self, message: Arc<ChatMessage>) {
        if self
            .messages
            .back()
            .is_some_and(|last| last.id >= message.id)
        {
            return;
        }
        self.bytes += message.size();
        self.messages.push_back(message);
        while self.messages.len() > CHAT_HISTORY_COUNT || self.bytes > CHAT_HISTORY_BYTES {
            self.bytes -= self.messages.pop_front().unwrap().size();
        }
    }

    pub fn messages(&self) -> &VecDeque<Arc<ChatMessage>> {
        &self.messages
    }
}
