use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bunker_core::{
    ClientMessage, Description, MAX_FRAME, MediaControl, Member, Profile, ROOM_CAPACITY,
    ROOMS_PATH, RoomError, ServerMessage, new_token, valid_token,
};
use tokio::{
    sync::{Semaphore, mpsc},
    time::{interval, timeout},
};

const MAX_ROOMS: usize = 128;
const MAX_CONNECTIONS: usize = 256;
const WRITE_TIMEOUT: Duration = Duration::from_secs(4);

pub struct Rooms {
    registry: Mutex<Registry>,
    connections: Arc<Semaphore>,
    grace: Duration,
}

struct Registry {
    next_id: u64,
    rooms: HashMap<String, Room>,
    upgrades: Rate,
}

struct Room {
    members: BTreeMap<u64, Entry>,
    vacant_since: Option<Instant>,
}

struct Entry {
    profile: Profile,
    outgoing: mpsc::Sender<ServerMessage>,
}

struct Membership {
    rooms: Arc<Rooms>,
    token: String,
    id: u64,
}

struct Rate {
    credit: f64,
    last: Instant,
}

impl Rate {
    fn new(burst: f64) -> Self {
        Self {
            credit: burst,
            last: Instant::now(),
        }
    }

    fn allow(&mut self, burst: f64, per_second: f64) -> bool {
        let now = Instant::now();
        self.credit = (self.credit + (now - self.last).as_secs_f64() * per_second).min(burst);
        self.last = now;
        if self.credit < 1.0 {
            return false;
        }
        self.credit -= 1.0;
        true
    }
}

impl Rooms {
    pub fn new(grace: Duration) -> Self {
        Self {
            registry: Mutex::new(Registry {
                next_id: 0,
                rooms: HashMap::new(),
                upgrades: Rate::new(40.0),
            }),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            grace,
        }
    }

    fn enter(
        self: &Arc<Self>,
        request: ClientMessage,
        outgoing: mpsc::Sender<ServerMessage>,
    ) -> Result<Membership, RoomError> {
        let (profile, token) = match request {
            ClientMessage::Create { profile } => (profile, None),
            ClientMessage::Join { profile, token } if valid_token(&token) => (profile, Some(token)),
            _ => return Err(RoomError::Invalid),
        };
        if !profile.is_valid() {
            return Err(RoomError::Invalid);
        }

        let mut registry = self.registry.lock().unwrap();
        registry.rooms.retain(|_, room| {
            room.vacant_since
                .is_none_or(|since| since.elapsed() < self.grace)
        });
        registry.next_id += 1;
        let id = registry.next_id;
        let token = match token {
            Some(token) => token,
            None if registry.rooms.len() < MAX_ROOMS => {
                let token = new_token().map_err(|_| RoomError::Busy)?;
                if registry.rooms.contains_key(&token) {
                    return Err(RoomError::Busy);
                }
                registry.rooms.insert(
                    token.clone(),
                    Room {
                        members: BTreeMap::new(),
                        vacant_since: None,
                    },
                );
                token
            }
            None => return Err(RoomError::Busy),
        };
        let room = registry.rooms.get_mut(&token).ok_or(RoomError::Missing)?;
        if room.members.len() >= ROOM_CAPACITY {
            return Err(RoomError::Full);
        }
        // The channel is new and guarantees Joined precedes the first roster.
        outgoing
            .try_send(ServerMessage::Joined {
                id,
                token: token.clone(),
            })
            .map_err(|_| RoomError::Busy)?;
        room.vacant_since = None;
        room.members.insert(id, Entry { profile, outgoing });
        room.publish_roster();
        Ok(Membership {
            rooms: self.clone(),
            token,
            id,
        })
    }
}

impl Room {
    fn publish_roster(&self) {
        let members: Vec<_> = self
            .members
            .iter()
            .map(|(&id, entry)| Member {
                id,
                profile: entry.profile.clone(),
            })
            .collect();
        for entry in self.members.values() {
            let _ = entry.outgoing.try_send(ServerMessage::Roster {
                members: members.clone(),
            });
        }
    }
}

impl Membership {
    fn media(&self, to: u64, control: MediaControl) {
        let registry = self.rooms.registry.lock().unwrap();
        let Some(room) = registry.rooms.get(&self.token) else {
            return;
        };
        if to == 0 {
            for (&id, entry) in &room.members {
                if id != self.id {
                    let _ = entry.outgoing.try_send(ServerMessage::Media {
                        from: self.id,
                        control,
                    });
                }
            }
        } else if to != self.id
            && let Some(peer) = room.members.get(&to)
        {
            let _ = peer.outgoing.try_send(ServerMessage::Media {
                from: self.id,
                control,
            });
        }
    }

    fn signal(&self, to: u64, description: Description) {
        let kind = match &description {
            Description::Offer(_) => "offer",
            Description::Answer(_) => "answer",
        };
        let len = match &description {
            Description::Offer(sdp) | Description::Answer(sdp) => sdp.len(),
        };
        eprintln!(
            "debug signal from={} to={to} kind={kind} len={len} valid={} order_ok={}",
            self.id,
            description.valid_size(),
            matches!(&description, Description::Offer(_)) == (self.id < to)
        );
        if to == self.id
            || !description.valid_size()
            || matches!(&description, Description::Offer(_)) != (self.id < to)
        {
            eprintln!("debug signal dropped from={} to={to}", self.id);
            return;
        }
        let registry = self.rooms.registry.lock().unwrap();
        if let Some(peer) = registry
            .rooms
            .get(&self.token)
            .and_then(|room| room.members.get(&to))
        {
            let sent = peer.outgoing.try_send(ServerMessage::Signal {
                from: self.id,
                description,
            });
            eprintln!(
                "debug signal forwarded from={} to={to} ok={}",
                self.id,
                sent.is_ok()
            );
        } else {
            eprintln!("debug signal no target member from={} to={to}", self.id);
        }
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        let mut registry = self.rooms.registry.lock().unwrap();
        if let Some(room) = registry.rooms.get_mut(&self.token) {
            room.members.remove(&self.id);
            if room.members.is_empty() {
                room.vacant_since = Some(Instant::now());
            } else {
                room.publish_roster();
            }
        }
    }
}

pub fn router(rooms: Arc<Rooms>) -> Router {
    Router::new()
        .route(ROOMS_PATH, get(upgrade))
        .with_state(rooms)
}

async fn upgrade(
    State(rooms): State<Arc<Rooms>>,
    headers: HeaderMap,
    socket: WebSocketUpgrade,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = rooms.connections.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !rooms.registry.lock().unwrap().upgrades.allow(40.0, 10.0) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    socket
        .max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .read_buffer_size(4096)
        .write_buffer_size(4096)
        .max_write_buffer_size(MAX_FRAME * 2)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            session(socket, rooms).await;
        })
}

async fn send(socket: &mut WebSocket, message: ServerMessage) -> anyhow::Result<()> {
    let payload = serde_json::to_string(&message)?;
    timeout(WRITE_TIMEOUT, socket.send(Message::Text(payload.into()))).await??;
    Ok(())
}

async fn session(mut socket: WebSocket, rooms: Arc<Rooms>) {
    let Ok(Some(Ok(Message::Text(text)))) = timeout(Duration::from_secs(5), socket.recv()).await
    else {
        return;
    };
    let (outgoing, mut messages) = mpsc::channel(32);
    let member = match serde_json::from_str(&text)
        .map_err(|_| RoomError::Invalid)
        .and_then(|request| rooms.enter(request, outgoing))
    {
        Ok(member) => member,
        Err(code) => {
            let _ = send(&mut socket, ServerMessage::Error { code }).await;
            return;
        }
    };
    let mut remaining = Rate::new(16.0);
    let mut heartbeat = interval(Duration::from_secs(10));
    let mut last_input = Instant::now();
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                let Some(Ok(frame)) = incoming else { break };
                last_input = Instant::now();
                if !remaining.allow(16.0, 4.0) {
                    let _ = send(&mut socket, ServerMessage::Error { code: RoomError::RateLimited }).await;
                    break;
                }
                match frame {
                    Message::Text(payload) => match serde_json::from_str(&payload) {
                        Ok(ClientMessage::Signal { to, description }) => member.signal(to, description),
                        Ok(ClientMessage::Media { to, control }) => member.media(to, control),
                        _ => break,
                    },
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Binary(_) => break,
                }
            }
            Some(message) = messages.recv() => {
                if send(&mut socket, message).await.is_err() { break }
            }
            _ = heartbeat.tick() => {
                if last_input.elapsed() >= Duration::from_secs(30)
                    || !matches!(timeout(WRITE_TIMEOUT, socket.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_capacity_and_grace() {
        let rooms = Arc::new(Rooms::new(Duration::from_secs(30)));
        let profile = Profile {
            name: "Test".into(),
            avatar: Some("🦉".into()),
        };
        let (tx, _rx) = mpsc::channel(4);
        let host = rooms
            .enter(
                ClientMessage::Create {
                    profile: profile.clone(),
                },
                tx,
            )
            .ok()
            .unwrap();
        let token = host.token.clone();
        let join = || ClientMessage::Join {
            profile: profile.clone(),
            token: token.clone(),
        };
        let mut guests = Vec::new();
        let mut inboxes = Vec::new();
        for _ in 1..ROOM_CAPACITY {
            let (tx, rx) = mpsc::channel(16);
            guests.push(rooms.enter(join(), tx).ok().unwrap());
            inboxes.push(rx);
        }
        let (tx, _rx3) = mpsc::channel(4);
        assert!(matches!(rooms.enter(join(), tx), Err(RoomError::Full)));
        drop(host);
        drop(guests);
        let (tx, _rx4) = mpsc::channel(4);
        let returning = rooms.enter(join(), tx).ok().unwrap();
        drop(returning);
        rooms
            .registry
            .lock()
            .unwrap()
            .rooms
            .get_mut(&token)
            .unwrap()
            .vacant_since = Some(Instant::now() - Duration::from_secs(31));
        let (tx, _rx5) = mpsc::channel(4);
        assert!(matches!(rooms.enter(join(), tx), Err(RoomError::Missing)));
    }
}
