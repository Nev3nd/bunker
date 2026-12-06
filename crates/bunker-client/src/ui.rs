use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, atomic::Ordering::Relaxed, mpsc},
    time::Duration,
};

use bunker_core::{
    AVATARS, ClientMessage, Invitation, Language, Profile, ROOM_CAPACITY, Resolution, Settings,
    VoiceMode, server_url, valid_name,
};
use bunker_network::{Options, Route, Status};
use eframe::egui::{
    self, Align, Button, Color32, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2,
};
use tokio::runtime::Runtime;

use crate::{
    call_ui::{self, Icon},
    chat::{self, Chat},
    locale::Text,
    video::{self, ShareState},
    voice::{Call, LocalAudio, MicTest},
};

const BACKGROUND: Color32 = Color32::from_rgb(25, 30, 37);
const RAIL: Color32 = Color32::from_rgb(15, 20, 26);
pub(crate) const PANEL: Color32 = Color32::from_rgb(31, 39, 47);
pub(crate) const BORDER: Color32 = Color32::from_rgb(52, 65, 73);
pub(crate) const ACCENT: Color32 = Color32::from_rgb(147, 222, 200);
pub(crate) const MUTED: Color32 = Color32::from_rgb(167, 184, 191);
pub(crate) const WARNING: Color32 = Color32::from_rgb(247, 162, 150);
const SELECTED: Color32 = Color32::from_rgb(44, 66, 66);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Page {
    Home,
    Profile,
    Modes,
    Settings,
    Room,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoomTab {
    Chat,
    Voice,
}

pub struct Bunker {
    path: PathBuf,
    settings: Settings,
    draft: Settings,
    ca_path: String,
    stun: String,
    turn: String,
    turn_user: String,
    turn_pass: String,
    page: Page,
    invite: String,
    focus_name: bool,
    emoji: egui::TextureHandle,
    devices: bunker_audio::DeviceList,
    device_scan: Option<mpsc::Receiver<anyhow::Result<bunker_audio::DeviceList>>>,
    mic_test: Option<MicTest>,
    error: Option<String>,
    copied: bool,
    call: Option<Call>,
    room_invite: Option<Invitation>,
    rejoining: Option<LocalAudio>,
    room_tab: RoomTab,
    chat: Chat,
    share: Option<video::Share>,
    watching: Option<u64>,
    expanded_video: bool,
    video_textures: BTreeMap<u64, (egui::TextureHandle, Arc<bunker_media::RgbaFrame>)>,
    runtime: Runtime,
}

impl Bunker {
    pub fn new(
        ctx: &egui::Context,
        path: PathBuf,
        settings: Settings,
        invite: String,
        runtime: Runtime,
    ) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BACKGROUND;
        visuals.extreme_bg_color = RAIL;
        visuals.selection.bg_fill = SELECTED;
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(46, 57, 65);
        visuals.widgets.inactive.weak_bg_fill = visuals.widgets.inactive.bg_fill;
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(58, 75, 79);
        visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
        visuals.widgets.active.bg_fill = SELECTED;
        visuals.widgets.active.weak_bg_fill = SELECTED;
        ctx.set_visuals(visuals);
        let pixels = image::load_from_memory(include_bytes!("../../../assets/bunker-emoji.png"))
            .expect("bundled emoji atlas")
            .into_rgba8();
        let size = [pixels.width() as usize, pixels.height() as usize];
        let emoji = ctx.load_texture(
            "emoji-avatars",
            egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_raw()),
            egui::TextureOptions::LINEAR,
        );
        let mut style = (*ctx.global_style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(12.0, 8.0);
        ctx.set_global_style(style);
        let page = if valid_name(&settings.name) {
            Page::Home
        } else {
            Page::Profile
        };
        Self {
            path,
            draft: settings.clone(),
            settings,
            ca_path: String::new(),
            stun: String::new(),
            turn: String::new(),
            turn_user: String::new(),
            turn_pass: String::new(),
            page,
            invite,
            focus_name: true,
            emoji,
            devices: Default::default(),
            device_scan: None,
            mic_test: None,
            error: None,
            copied: false,
            call: None,
            room_invite: None,
            rejoining: None,
            room_tab: RoomTab::Chat,
            chat: Chat::default(),
            share: None,
            watching: None,
            expanded_video: false,
            video_textures: BTreeMap::new(),
            runtime,
        }
    }

    fn t(&self, text: Text) -> &'static str {
        text.get(self.settings.language)
    }

    fn go(&mut self, page: Page) {
        self.error = None;
        self.mic_test = None;
        self.page = page;
    }

    fn go_back(&mut self) {
        self.go(if self.call.is_some() {
            Page::Room
        } else {
            Page::Home
        });
    }

    fn edit_profile(&mut self) {
        self.draft = self.settings.clone();
        self.focus_name = true;
        self.go(Page::Profile);
    }

    fn scan_devices(&mut self, ctx: &egui::Context) {
        let (send, receive) = mpsc::sync_channel(1);
        let ctx = ctx.clone();
        self.device_scan = Some(receive);
        std::thread::spawn(move || {
            let _ = send.send(bunker_audio::list_devices());
            ctx.request_repaint();
        });
    }

    fn edit_settings(&mut self, ctx: &egui::Context) {
        self.draft = self.settings.clone();
        self.ca_path = self
            .settings
            .trusted_ca
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.stun = self.settings.stun.clone().unwrap_or_default();
        self.turn = self.settings.turn.clone().unwrap_or_default();
        self.turn_user = self.settings.turn_user.clone().unwrap_or_default();
        self.turn_pass = self.settings.turn_pass.clone().unwrap_or_default();
        self.go(Page::Settings);
        self.scan_devices(ctx);
    }

    fn keep_settings(&mut self, settings: Settings) -> bool {
        if let Err(error) = settings.save(&self.path) {
            self.error = Some(error.to_string());
            return false;
        }
        self.settings = settings;
        if let Some(call) = &self.call {
            call.audio_settings.send_if_modified(|active| {
                if *active == self.settings.audio {
                    return false;
                }
                active.clone_from(&self.settings.audio);
                true
            });
        }
        if let Some(share) = &self.share {
            share
                .settings
                .send_replace(video::ShareConfig::from(&self.settings));
        }
        true
    }

    fn profile(&mut self, ui: &mut Ui) {
        let save =
            ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
        let new = !valid_name(&self.settings.name);
        heading(ui, self.t(if new { Text::First } else { Text::Profile }));
        ui.label(RichText::new(self.t(Text::ProfileNote)).color(MUTED));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            avatar(ui, &self.emoji, &self.draft.profile(), 48.0);
            let name_label = self.t(Text::Name);
            ui.vertical(|ui| {
                let name = field(ui, name_label, &mut self.draft.name, 32);
                if self.focus_name {
                    name.request_focus();
                }
                self.focus_name = false;
            });
        });
        ui.add_space(8.0);
        ui.label(self.t(Text::Avatar));
        ui.horizontal_wrapped(|ui| {
            for (index, &emoji) in AVATARS.iter().enumerate() {
                let picked = self.draft.avatar.as_deref() == Some(emoji);
                if ui
                    .add_sized(
                        [33.0, 32.0],
                        Button::image(
                            egui::Image::from_texture((self.emoji.id(), Vec2::splat(22.0)))
                                .uv(emoji_uv(index))
                                .alt_text(emoji),
                        )
                        .selected(picked),
                    )
                    .clicked()
                {
                    self.draft.avatar = Some(emoji.into());
                }
            }
        });
        if ui.button(self.t(Text::NoAvatar)).clicked() {
            self.draft.avatar = None;
        }
        if primary(ui, self.t(Text::SaveProfile)).clicked() || save {
            self.draft.name = self.draft.name.trim().to_owned();
            if !self.draft.profile().is_valid() {
                self.error = Some(self.t(Text::BadName).into());
            } else if self.keep_settings(self.draft.clone()) {
                self.go(Page::Home);
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context, join: bool) {
        let profile = self.settings.profile();
        if !profile.is_valid() {
            self.edit_profile();
            return;
        }
        let invitation = if join {
            let Ok(invitation) = Invitation::parse(&self.invite, &self.settings.server) else {
                self.error = Some(self.t(Text::BadInvite).into());
                return;
            };
            Some(invitation)
        } else {
            if server_url(&self.settings.server).is_err() {
                self.error = Some(self.t(Text::BadServer).into());
                return;
            }
            None
        };
        match self.open_call(ctx, invitation.as_ref(), LocalAudio::default()) {
            Ok(call) => {
                self.invite.clear();
                self.call = Some(call);
                self.room_invite = invitation;
                self.room_tab = RoomTab::Chat;
                self.chat = Chat::default();
                self.copied = false;
                self.go(Page::Room);
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn open_call(
        &self,
        ctx: &egui::Context,
        invite: Option<&Invitation>,
        local: LocalAudio,
    ) -> anyhow::Result<Call> {
        let profile = self.settings.profile();
        let (server, hello) = match invite {
            Some(invite) => (
                invite.server.clone(),
                ClientMessage::Join {
                    profile,
                    token: invite.token.clone(),
                },
            ),
            None => (
                server_url(&self.settings.server)?,
                ClientMessage::Create { profile },
            ),
        };
        let options = Options {
            server,
            hello,
            trusted_ca: self.settings.trusted_ca.clone(),
            stun: self.settings.stun.clone(),
            relay_only: false,
            turn: self.settings.turn.clone().map(|url| {
                (
                    url,
                    self.settings.turn_user.clone().unwrap_or_default(),
                    self.settings.turn_pass.clone().unwrap_or_default(),
                )
            }),
        };
        let ctx = ctx.clone();
        Call::spawn(
            &self.runtime,
            options,
            self.settings.audio.clone(),
            local,
            move || ctx.request_repaint(),
        )
    }

    fn clear_media(&mut self) {
        self.share = None;
        self.watching = None;
        self.expanded_video = false;
        self.video_textures.clear();
    }

    fn reconnect(&mut self) {
        if self.room_invite.is_some()
            && self.rejoining.is_none()
            && let Some(call) = &self.call
        {
            self.rejoining = Some(call.local_audio());
            call.close();
            self.clear_media();
            self.error = None;
        }
    }

    fn poll_reconnect(&mut self, ctx: &egui::Context) {
        if let (Some(local), Some(call), Some(invite)) =
            (self.rejoining, &self.call, &self.room_invite)
            && call.is_closed()
        {
            self.rejoining = None;
            self.chat.reconnect(&call.control);
            match self.open_call(ctx, Some(invite), local) {
                Ok(call) => self.call = Some(call),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::hover());
            let left = rect.left();
            let top = rect.top();
            let pos = |x, y| egui::pos2(left + x, top + y);
            ui.painter().add(egui::Shape::closed_line(
                vec![
                    pos(1.0, 10.0),
                    pos(11.0, 3.0),
                    pos(21.0, 10.0),
                    pos(21.0, 18.0),
                    pos(1.0, 18.0),
                ],
                Stroke::new(1.7, ACCENT),
            ));
            ui.painter()
                .line_segment([pos(8.0, 13.0), pos(14.0, 13.0)], Stroke::new(1.7, ACCENT));
            ui.label(RichText::new("BUNKER").strong().size(17.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if (matches!(self.page, Page::Modes | Page::Settings)
                    || self.page == Page::Profile && valid_name(&self.settings.name))
                    && ui.button(self.t(Text::Back)).clicked()
                {
                    self.go_back();
                }
            });
        });
        ui.separator();
    }

    fn home(&mut self, ui: &mut Ui) {
        heading(ui, self.t(Text::Home));
        ui.label(RichText::new(self.t(Text::HomeNote)).color(MUTED));
        card(ui, |ui| {
            ui.horizontal(|ui| {
                avatar(ui, &self.emoji, &self.settings.profile(), 38.0);
                ui.label(RichText::new(&self.settings.name).strong().size(17.0));
                if ui.button(self.t(Text::Profile)).clicked() {
                    self.edit_profile();
                }
            });
        });
        if primary(ui, self.t(Text::Create)).clicked()
            || ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::N))
        {
            self.go(Page::Modes);
        }
        ui.add_space(14.0);
        ui.separator();
        let label = self.t(Text::InviteField);
        let response = field(ui, label, &mut self.invite, 2048);
        if primary(ui, self.t(Text::Join)).clicked()
            || !self.invite.is_empty()
                && ui.input_mut(|input| {
                    input.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)
                })
            || response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))
        {
            self.start(ui.ctx(), true);
        }
    }

    fn modes(&mut self, ui: &mut Ui) {
        heading(ui, self.t(Text::Modes));
        let create_direct =
            ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
        for (title, description, ready) in [
            (Text::Server, Text::ServerDetail, false),
            (Text::Direct, Text::DirectDetail, true),
            (Text::Lan, Text::LanDetail, false),
        ] {
            card(ui, |ui| {
                ui.label(RichText::new(self.t(title)).strong().size(19.0));
                ui.label(self.t(description));
                ui.label(
                    RichText::new(self.t(if ready {
                        Text::DirectBuild
                    } else {
                        Text::Upcoming
                    }))
                    .color(if ready { ACCENT } else { MUTED }),
                );
                if ready && (primary(ui, self.t(Text::Create)).clicked() || create_direct) {
                    self.start(ui.ctx(), false);
                }
            });
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        heading(ui, self.t(Text::Settings));
        ui.label(RichText::new(self.t(Text::Identity)).strong());
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.draft.language, Language::English, "English");
            ui.selectable_value(&mut self.draft.language, Language::Russian, "Русский");
        });
        let language = self.draft.language;
        ui.add_space(10.0);
        ui.label(RichText::new(Text::Network.get(language)).strong());
        if self.call.is_some() {
            ui.label(RichText::new(Text::NetworkNextCall.get(language)).color(MUTED));
        }
        field(
            ui,
            Text::Endpoint.get(language),
            &mut self.draft.server,
            1024,
        );
        field(ui, Text::Ca.get(language), &mut self.ca_path, 1024);
        field(ui, Text::Stun.get(language), &mut self.stun, 512);
        field(ui, Text::Turn.get(language), &mut self.turn, 512);
        field(ui, Text::TurnUser.get(language), &mut self.turn_user, 128);
        input_field(
            ui,
            Text::TurnPass.get(language),
            egui::TextEdit::singleline(&mut self.turn_pass).password(true),
            128,
        );
        ui.separator();
        self.audio_settings(ui, language);
        ui.separator();
        ui.label(RichText::new(Text::ScreenSharing.get(language)).strong());
        let sound = &mut self.draft.share_audio_output;
        let no_sound = Text::NoShareAudio.get(language);
        let sound_label = match sound {
            None => no_sound,
            Some(id) => self
                .devices
                .1
                .iter()
                .find(|device| &device.id == id)
                .map_or(Text::MissingDevice.get(language), |device| {
                    device.label.as_str()
                }),
        };
        ui.horizontal(|ui| {
            ui.label(Text::ShareAudio.get(language));
            egui::ComboBox::from_id_salt("share-audio-output")
                .selected_text(sound_label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(sound, None, no_sound);
                    for device in &self.devices.1 {
                        if bunker_audio::explicit_output_id(&device.id).is_some() {
                            ui.selectable_value(sound, Some(device.id.clone()), &device.label);
                        }
                    }
                });
        });
        if sound.is_some() {
            ui.label(RichText::new(Text::SeparateShareAudio.get(language)).color(MUTED));
        }
        let share = &mut self.draft.share;
        ui.label(Text::Resolution.get(language));
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut share.resolution, Resolution::P480, "480p");
            ui.selectable_value(&mut share.resolution, Resolution::P720, "720p");
            ui.selectable_value(&mut share.resolution, Resolution::P1080, "1080p");
            ui.selectable_value(
                &mut share.resolution,
                Resolution::Native,
                Text::NativeRes.get(language),
            );
        });
        ui.horizontal(|ui| {
            ui.label(Text::Fps.get(language));
            ui.selectable_value(&mut share.fps, 15, "15");
            ui.selectable_value(&mut share.fps, 30, "30");
            ui.selectable_value(&mut share.fps, 60, "60");
        });
        ui.add(
            egui::Slider::new(&mut share.bitrate_kbps, 500..=20_000)
                .text(Text::Bitrate.get(language)),
        );
        if primary(ui, Text::Save.get(language)).clicked() {
            if server_url(self.draft.server.trim()).is_err() {
                self.error = Some(Text::BadServer.get(language).into());
            } else if !self.stun.trim().is_empty() && !self.stun.trim().starts_with("stun:") {
                self.error = Some(Text::BadStun.get(language).into());
            } else if !self.turn.trim().is_empty() && !self.turn.trim().starts_with("turn:") {
                self.error = Some(Text::BadTurn.get(language).into());
            } else {
                self.draft.name = self.draft.name.trim().to_owned();
                self.draft.server = self.draft.server.trim().to_owned();
                self.draft.trusted_ca =
                    (!self.ca_path.trim().is_empty()).then(|| PathBuf::from(self.ca_path.trim()));
                self.draft.stun =
                    (!self.stun.trim().is_empty()).then(|| self.stun.trim().to_owned());
                self.draft.turn =
                    (!self.turn.trim().is_empty()).then(|| self.turn.trim().to_owned());
                self.draft.turn_user =
                    (!self.turn_user.trim().is_empty()).then(|| self.turn_user.trim().to_owned());
                self.draft.turn_pass =
                    (!self.turn_pass.trim().is_empty()).then(|| self.turn_pass.trim().to_owned());
                if self.keep_settings(self.draft.clone()) {
                    self.go_back();
                }
            }
        }
    }

    fn poll_devices(&mut self) {
        if let Some(result) = self
            .device_scan
            .as_ref()
            .and_then(|scan| scan.try_recv().ok())
        {
            self.device_scan = None;
            match result {
                Ok(list) => self.devices = list,
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    fn audio_settings(&mut self, ui: &mut Ui, language: Language) {
        let t = |text: Text| text.get(language);
        ui.horizontal(|ui| {
            ui.label(RichText::new(t(Text::Audio)).strong());
            if ui.button(t(Text::Refresh)).clicked() {
                self.scan_devices(ui.ctx());
            }
        });
        let audio = &mut self.draft.audio;
        device_picker(
            ui,
            "mic",
            t(Text::Microphone),
            language,
            &self.devices.0,
            &mut audio.input,
        );
        device_picker(
            ui,
            "speaker",
            t(Text::Playback),
            language,
            &self.devices.1,
            &mut audio.output,
        );
        ui.add(
            egui::Slider::new(&mut audio.input_gain, 0.0..=2.0)
                .text(t(Text::InputGain))
                .fixed_decimals(2),
        );
        ui.add(
            egui::Slider::new(&mut audio.output_gain, 0.0..=2.0)
                .text(t(Text::OutputGain))
                .fixed_decimals(2),
        );
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut audio.mode, VoiceMode::Open, t(Text::OpenMic));
            ui.selectable_value(&mut audio.mode, VoiceMode::Activity, t(Text::Activity));
            ui.selectable_value(&mut audio.mode, VoiceMode::PushToTalk, t(Text::PushToTalk));
        });
        match audio.mode {
            VoiceMode::Activity => {
                ui.add(
                    egui::Slider::new(&mut audio.threshold_db, -70.0..=-15.0)
                        .text(t(Text::Threshold))
                        .fixed_decimals(0),
                );
            }
            VoiceMode::PushToTalk => {
                ui.label(t(Text::HoldV));
            }
            VoiceMode::Open => {}
        }
        if let Some(test) = &self.mic_test {
            match &*test.level.borrow() {
                Ok(level) => {
                    ui.add(
                        egui::ProgressBar::new(f32::from(*level) / 100.0)
                            .text(t(Text::InputSignal)),
                    );
                }
                Err(error) => {
                    ui.colored_label(WARNING, error);
                }
            }
            let mut listen = test.listen.load(Relaxed);
            if ui.checkbox(&mut listen, t(Text::Monitor)).changed() {
                test.listen.store(listen, Relaxed);
            }
            if listen {
                ui.label(t(Text::Headphones));
                if let Some(error) = &*test.playback_error.borrow() {
                    ui.colored_label(WARNING, format!("{} · {error}", t(Text::Playback)));
                }
            }
            if ui.button(t(Text::StopTest)).clicked() {
                self.mic_test = None;
            }
        } else if ui.button(t(Text::TestMic)).clicked() {
            let ctx = ui.ctx().clone();
            match MicTest::start(audio.clone(), move || ctx.request_repaint()) {
                Ok(test) => self.mic_test = Some(test),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }

    fn room(&mut self, ui: &mut Ui) {
        let Some(call) = self.call.as_ref() else {
            return;
        };
        let state = call.state.borrow().clone();
        if self.room_invite.is_none()
            && let Some(link) = &state.link
        {
            self.room_invite = Invitation::parse(link, &self.settings.server).ok();
        }
        if state.error.is_some() {
            self.clear_media();
        }
        if let Some(id) = self.watching
            && !state.sharing.contains(&id)
        {
            self.watching = None;
            self.expanded_video = false;
            self.video_textures.clear();
        }
        if self.expanded_video
            && let Some(id) = self.watching
        {
            if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                self.expanded_video = false;
            } else {
                egui::CentralPanel::default()
                    .frame(Frame::new().fill(RAIL))
                    .show(ui, |ui| {
                        self.screen_player(ui, &state, id, true);
                    });
                return;
            }
        }
        let status = if self.rejoining.is_some() {
            Text::Reconnecting
        } else if state.error.is_some() {
            Text::Error
        } else if !state.routes.is_empty() {
            Text::Connected
        } else if state.members.len() > 1 {
            Text::ConnectingMedia
        } else if state.link.is_some() {
            Text::Waiting
        } else {
            Text::ConnectingServer
        };
        let sidebar = ui.available_width() >= 830.0;
        let roster = ui.available_width() >= 1060.0;
        self.rail(ui);
        if sidebar {
            egui::Panel::left("room-channels")
                .exact_size(202.0)
                .resizable(false)
                .frame(Frame::new().fill(PANEL).inner_margin(Margin::same(13)))
                .show(ui, |ui| {
                    ui.label(RichText::new(self.t(Text::Room)).size(20.0).strong());
                    ui.label(RichText::new(self.t(Text::RoomDirect)).color(MUTED).small());
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new(self.t(Text::Channels))
                            .color(MUTED)
                            .small()
                            .strong(),
                    );
                    self.channels(ui, true);
                    ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                        ui.horizontal(|ui| {
                            avatar(ui, &self.emoji, &self.settings.profile(), 32.0);
                            ui.add(
                                egui::Label::new(RichText::new(&self.settings.name).strong())
                                    .truncate(),
                            );
                        });
                    });
                });
        }
        if roster {
            egui::Panel::right("room-members")
                .exact_size(209.0)
                .resizable(false)
                .frame(Frame::new().fill(PANEL).inner_margin(Margin::same(13)))
                .show(ui, |ui| self.members(ui, &state));
        }
        egui::Panel::top("room-header")
            .frame(
                Frame::new()
                    .fill(BACKGROUND)
                    .inner_margin(Margin::symmetric(16, 11)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let channel = match self.room_tab {
                        RoomTab::Chat => format!("#  {}", self.t(Text::Chat)),
                        RoomTab::Voice => self.t(Text::VoiceChannel).to_owned(),
                    };
                    let heading = ui.label(RichText::new(channel).size(19.0).strong());
                    if self.room_tab == RoomTab::Chat {
                        heading.on_hover_text(self.t(Text::ChatHistory));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(link) = state
                            .link
                            .as_ref()
                            .filter(|_| !state.signaling_lost && state.error.is_none())
                            && ui
                                .button(self.t(if self.copied {
                                    Text::Copied
                                } else {
                                    Text::Copy
                                }))
                                .clicked()
                        {
                            ui.ctx().copy_text(link.clone());
                            self.copied = true;
                        }
                        if !roster {
                            ui.menu_button(self.t(Text::Members), |ui| {
                                ui.set_width(178.0);
                                self.members(ui, &state);
                            });
                        }
                    });
                });
                if !sidebar {
                    ui.horizontal(|ui| self.channels(ui, false));
                }
                if let Some(error) = state.error.as_ref().or(self.error.as_ref()) {
                    ui.colored_label(WARNING, error);
                } else if state.signaling_lost {
                    ui.colored_label(WARNING, self.t(Text::Lost));
                }
            });
        let mut leave = false;
        egui::Panel::bottom("room-controls")
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(RAIL)
                    .inner_margin(Margin::symmetric(13, 9)),
            )
            .show(ui, |ui| {
                leave = self.call_controls(ui, &state, status);
            });
        if leave {
            self.clear_media();
            self.room_invite = None;
            self.rejoining = None;
            self.chat = Chat::default();
            self.call = None;
            self.go_back();
            return;
        }
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BACKGROUND))
            .show(ui, |ui| match self.room_tab {
                RoomTab::Chat => {
                    let call = self.call.as_ref().unwrap();
                    self.chat.show(
                        ui,
                        &call.control,
                        &state,
                        &self.emoji,
                        self.settings.language,
                        &self.runtime,
                    );
                }
                RoomTab::Voice => {
                    egui::ScrollArea::vertical()
                        .id_salt("room-voice")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            Frame::new().inner_margin(16).show(ui, |ui| {
                                self.room_media(ui, &state);
                                self.diagnostics(ui, &state);
                            });
                        });
                }
            });
    }

    fn rail(&mut self, ui: &mut Ui) {
        egui::Panel::left("bunker-rail")
            .exact_size(58.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(RAIL).inner_margin(Margin::same(9)))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    Frame::new().fill(ACCENT).corner_radius(12).show(ui, |ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::splat(35.0), egui::Sense::hover());
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "B",
                            egui::FontId::proportional(21.0),
                            RAIL,
                        );
                    });
                    ui.add_space(10.0);
                    if settings_button(ui, self.t(Text::Settings)).clicked() {
                        self.edit_settings(ui.ctx());
                    }
                });
            });
    }

    fn channels(&mut self, ui: &mut Ui, stack: bool) {
        for (tab, text, prefix) in [
            (RoomTab::Chat, Text::Chat, "#"),
            (RoomTab::Voice, Text::VoiceChannel, "~"),
        ] {
            let selected = self.room_tab == tab;
            let name = format!("{prefix}  {}", self.t(text));
            let mut button =
                Button::new(RichText::new(name).color(if selected { ACCENT } else { MUTED }))
                    .selected(selected);
            if stack {
                button = button.min_size(Vec2::new(ui.available_width(), 33.0));
            }
            if ui.add(button).clicked() {
                self.room_tab = tab;
                if tab == RoomTab::Chat {
                    self.expanded_video = false;
                }
            }
        }
    }

    fn members(&self, ui: &mut Ui, state: &Status) {
        let Some(call) = self.call.as_ref() else {
            return;
        };
        let levels = call.levels.borrow().clone();
        ui.label(
            RichText::new(format!(
                "{}  {}/{}",
                self.t(Text::Members),
                state.members.len(),
                ROOM_CAPACITY
            ))
            .small()
            .color(MUTED)
            .strong(),
        );
        ui.add_space(8.0);
        for member in &state.members {
            ui.push_id(member.id, |ui| {
                ui.horizontal(|ui| {
                    avatar(ui, &self.emoji, &member.profile, 29.0);
                    let own = state.own_id == Some(member.id);
                    let label_width = ui.available_width() - if own { 0.0 } else { 42.0 };
                    ui.allocate_ui(Vec2::new(label_width, 32.0), |ui| {
                        ui.set_width(label_width);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let speaking = levels.speaking.contains(&member.id);
                        let text = if own {
                            Text::You
                        } else if speaking {
                            Text::Speaking
                        } else if let Some(route) = state.routes.get(&member.id) {
                            match route {
                                Route::Direct => Text::RouteDirect,
                                Route::Relayed => Text::RouteRelay,
                                Route::Unknown => Text::RouteUnknown,
                            }
                        } else if state.failed.contains(&member.id) {
                            Text::PeerFailed
                        } else {
                            Text::ConnectingMedia
                        };
                        ui.add(
                            egui::Label::new(RichText::new(&member.profile.name).strong())
                                .truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(self.t(text)).small().color(if speaking {
                                    ACCENT
                                } else {
                                    MUTED
                                }),
                            )
                            .truncate(),
                        );
                    });
                    if !own {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.menu_button("...", |ui| {
                                let mut gains = call.gains.lock().unwrap();
                                let volume = gains.entry(member.id).or_default();
                                ui.label(self.t(Text::PeerGain));
                                ui.add(
                                    egui::Slider::new(&mut volume.gain, 0.0..=2.0)
                                        .fixed_decimals(2),
                                );
                                if ui
                                    .button(self.t(if volume.muted {
                                        Text::PeerUnmute
                                    } else {
                                        Text::PeerMute
                                    }))
                                    .clicked()
                                {
                                    volume.muted = !volume.muted;
                                }
                                ui.separator();
                                ui.label(self.t(Text::SystemSound));
                                ui.add(
                                    egui::Slider::new(&mut volume.system_gain, 0.0..=2.0)
                                        .fixed_decimals(2),
                                );
                                if ui
                                    .button(self.t(if volume.system_muted {
                                        Text::SystemUnmute
                                    } else {
                                        Text::SystemMute
                                    }))
                                    .clicked()
                                {
                                    volume.system_muted = !volume.system_muted;
                                }
                            })
                            .response
                            .on_hover_text(self.t(Text::PeerGain));
                        });
                    }
                });
            });
        }
    }

    fn call_controls(&mut self, ui: &mut Ui, state: &Status, status: Text) -> bool {
        let call = self.call.as_ref().unwrap();
        let controls = call.controls.clone();
        let network = call.control.clone();
        let local = call.local_audio();
        let sharing = self.share.as_ref().is_some_and(|share| {
            matches!(
                *share.state.borrow(),
                ShareState::Requesting | ShareState::Active
            )
        });
        let enabled = state.own_id.is_some()
            && self.rejoining.is_none()
            && state.error.is_none()
            && !call.is_closed();
        let can_rejoin = self.room_invite.is_some()
            && self.rejoining.is_none()
            && (state.own_id.is_some() || state.error.is_some());
        let color = if state.error.is_some() || state.signaling_lost {
            WARNING
        } else {
            ACCENT
        };
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(self.t(status)).color(color).small().strong());
        });

        let labels = [
            Text::CallMic,
            Text::CallPlayback,
            Text::CallShare,
            Text::CallShareSound,
            Text::Reconnect,
            Text::Leave,
        ]
        .map(|text| self.t(text));
        let row_width = labels
            .iter()
            .map(|label| call_ui::action_width(ui, label))
            .sum::<f32>()
            + ui.spacing().item_spacing.x * (labels.len() - 1) as f32;
        let inset = ((ui.available_width() - row_width) / 2.0).max(0.0);
        let mut leave = false;
        ui.horizontal_wrapped(|ui| {
            if inset > 0.0 {
                ui.add_space((inset - ui.spacing().item_spacing.x).max(0.0));
            }
            let mic_hint = self.t(if local.muted {
                Text::Unmute
            } else {
                Text::Mute
            });
            if call_ui::action(ui, Icon::Mic, labels[0], mic_hint, enabled, local.muted).clicked() {
                controls.muted.store(!local.muted, Relaxed);
            }
            let playback_hint = self.t(if local.deafened {
                Text::Undeafen
            } else {
                Text::Deafen
            });
            if call_ui::action(
                ui,
                Icon::Speaker,
                labels[1],
                playback_hint,
                enabled,
                local.deafened,
            )
            .clicked()
            {
                controls.deafened.store(!local.deafened, Relaxed);
            }
            let share_hint = self.t(if sharing {
                Text::StopShare
            } else {
                Text::Share
            });
            let share_enabled = sharing || enabled && !state.signaling_lost;
            if call_ui::action(
                ui,
                Icon::Screen,
                labels[2],
                share_hint,
                share_enabled,
                sharing,
            )
            .clicked()
            {
                if sharing {
                    self.share = None;
                } else {
                    let ctx = ui.ctx().clone();
                    self.error = None;
                    match video::start(
                        &self.runtime,
                        video::ShareConfig::from(&self.settings),
                        network,
                        move || ctx.request_repaint(),
                    ) {
                        Ok(share) => {
                            self.share = Some(share);
                            self.room_tab = RoomTab::Voice;
                        }
                        Err(error) => self.error = Some(error.to_string()),
                    }
                }
            }

            let sound = call_ui::action(
                ui,
                Icon::ScreenSound,
                labels[3],
                self.t(Text::ShareAudio),
                enabled,
                self.settings.share_audio_output.is_some(),
            );
            if sound.clicked() {
                self.scan_devices(ui.ctx());
            }
            egui::Popup::menu(&sound).show(|ui| self.share_sound_menu(ui));
            if call_ui::action(ui, Icon::Reconnect, labels[4], labels[4], can_rejoin, false)
                .clicked()
            {
                self.reconnect();
            }
            leave = call_ui::action(ui, Icon::Leave, labels[5], labels[5], true, false).clicked();
        });
        leave
    }

    fn share_sound_menu(&mut self, ui: &mut Ui) {
        let call_output = self
            .settings
            .audio
            .output
            .as_deref()
            .and_then(bunker_audio::explicit_output_id);
        let mut selected = self.settings.share_audio_output.clone();
        ui.selectable_value(&mut selected, None, self.t(Text::NoShareAudio));
        if let Some(call_output) = call_output {
            for device in &self.devices.1 {
                if bunker_audio::explicit_output_id(&device.id).is_some_and(|id| id != call_output)
                {
                    ui.selectable_value(&mut selected, Some(device.id.clone()), &device.label);
                }
            }
        } else {
            ui.label(self.t(Text::ChoosePlayback));
            if ui.button(self.t(Text::Settings)).clicked() {
                self.edit_settings(ui.ctx());
                ui.close();
                return;
            }
        }
        if self.device_scan.is_some() {
            ui.spinner();
        }
        if selected != self.settings.share_audio_output {
            let mut settings = self.settings.clone();
            settings.share_audio_output = selected;
            if self.keep_settings(settings) {
                ui.close();
            }
        }
    }

    fn diagnostics(&self, ui: &mut Ui, state: &Status) {
        if state.members.len() > 1 {
            ui.collapsing(self.t(Text::Diagnostics), |ui| {
                for member in state
                    .members
                    .iter()
                    .filter(|member| state.own_id != Some(member.id))
                {
                    let stats = state.stats.get(&member.id).cloned().unwrap_or_default();
                    let ms = if self.settings.language == Language::Russian {
                        "мс"
                    } else {
                        "ms"
                    };
                    ui.label(RichText::new(&member.profile.name).strong());
                    if let Some(reason) = state.peer_errors.get(&member.id) {
                        ui.colored_label(WARNING, reason);
                    }
                    if state.routes.contains_key(&member.id) {
                        ui.label(format!(
                            "RTT {}  ·  {} {}  ·  {} {}  ·  Opus",
                            measured(stats.rtt_ms, ms),
                            self.t(Text::Jitter),
                            measured(stats.jitter_ms, ms),
                            self.t(Text::PacketLoss),
                            measured(stats.loss_percent, "%")
                        ));
                    }
                    let sdp = state.sdp.get(&member.id).copied().unwrap_or_default();
                    ui.label(
                        RichText::new(format!(
                            "ICE {} · SDP sent {} recv {}",
                            stats.ice.connection, sdp.sent, sdp.recv
                        ))
                        .color(MUTED)
                        .small(),
                    );
                    for line in stats
                        .ice
                        .local
                        .iter()
                        .map(|line| format!("local {line}"))
                        .chain(stats.ice.remote.iter().map(|line| format!("remote {line}")))
                        .chain(stats.ice.pairs.iter().map(|line| format!("pair {line}")))
                    {
                        ui.label(RichText::new(line).monospace().small().color(MUTED));
                    }
                }
            });
        }
    }

    fn room_media(&mut self, ui: &mut Ui, state: &Status) {
        if let Some(id) = self.watching {
            self.screen_player(ui, state, id, false);
            ui.add_space(12.0);
        }
        self.call_stage(ui, state);
        let call = self.call.as_ref().unwrap();
        let levels = call.levels.borrow().clone();
        ui.horizontal_wrapped(|ui| {
            if let Some(error) = &levels.input_error {
                ui.colored_label(WARNING, format!("{} · {error}", self.t(Text::Microphone)));
            } else if !call.controls.muted.load(Relaxed) {
                ui.add(
                    egui::ProgressBar::new(f32::from(levels.input_percent) / 100.0)
                        .desired_width(160.0)
                        .text(self.t(Text::InputSignal)),
                );
            }
            if self.settings.audio.mode == VoiceMode::PushToTalk {
                ui.label(RichText::new(self.t(Text::HoldV)).color(MUTED));
            }
        });
        if let Some(error) = &levels.output_error {
            ui.colored_label(WARNING, format!("{} · {error}", self.t(Text::Playback)));
        }
        if let Some(share) = &self.share {
            match share.state.borrow().clone() {
                ShareState::Requesting => {
                    ui.label(RichText::new(self.t(Text::SharePick)).color(MUTED));
                }
                ShareState::Error(error) => {
                    ui.colored_label(WARNING, error);
                }
                ShareState::Active => {
                    if state.watchers.is_empty() {
                        ui.label(RichText::new(self.t(Text::NoViewers)).color(MUTED));
                    }
                    if self.settings.share_audio_output.is_none() {
                        ui.label(RichText::new(self.t(Text::NoShareAudio)).color(MUTED));
                    }
                }
                ShareState::Stopped => {}
            }
            if let Some(error) = share.system_error.borrow().clone() {
                ui.colored_label(WARNING, error);
            }
        }
    }

    fn call_stage(&mut self, ui: &mut Ui, state: &Status) {
        let call = self.call.as_ref().unwrap();
        let levels = call.levels.borrow().clone();
        let muted = call.controls.muted.load(Relaxed);
        let mut members = state.members.iter().collect::<Vec<_>>();
        members.sort_by_key(|member| state.own_id != Some(member.id));
        let mut selected = self.watching;
        let compact = selected.is_some();
        let width = ui.available_width();
        let columns = ((width / 154.0) as usize)
            .clamp(1, 3)
            .min(members.len().max(1));
        let gap = ui.spacing().item_spacing.x;
        let tile_width = ((width - gap * (columns - 1) as f32) / columns as f32).min(248.0);
        for row in members.chunks(columns) {
            let row_width =
                row.len() as f32 * tile_width + row.len().saturating_sub(1) as f32 * gap;
            ui.horizontal_top(|ui| {
                ui.add_space(((width - row_width) / 2.0).max(0.0));
                for member in row {
                    ui.push_id(member.id, |ui| {
                        let own = state.own_id == Some(member.id);
                        let speaking = if own {
                            !muted && levels.own_speaking
                        } else {
                            levels.speaking.contains(&member.id)
                        };
                        let active = state.sharing.contains(&member.id) && !own;
                        let viewing = self.watching == Some(member.id);
                        let caption = if speaking {
                            Text::Speaking
                        } else if own {
                            if muted { Text::MicMuted } else { Text::You }
                        } else if state.failed.contains(&member.id) {
                            Text::PeerFailed
                        } else if state.routes.contains_key(&member.id) {
                            Text::Connected
                        } else {
                            Text::ConnectingMedia
                        };
                        Frame::new()
                            .fill(if speaking { SELECTED } else { PANEL })
                            .stroke(Stroke::new(
                                1.0,
                                if speaking {
                                    ACCENT.gamma_multiply(0.55)
                                } else {
                                    BORDER
                                },
                            ))
                            .corner_radius(13)
                            .inner_margin(10)
                            .show(ui, |ui| {
                                let inner_width = (tile_width - 22.0).max(0.0);
                                ui.set_width(inner_width);
                                let height = if compact { 112.0 } else { 142.0 };
                                ui.allocate_ui_with_layout(
                                    Vec2::new(inner_width, height),
                                    Layout::top_down(Align::Center),
                                    |ui| {
                                        ui.set_min_height(height);
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        ui.add_space(4.0);
                                        let diameter = if compact { 46.0 } else { 68.0 };
                                        let rect =
                                            avatar(ui, &self.emoji, &member.profile, diameter);
                                        ui.painter().circle_stroke(
                                            rect.center(),
                                            diameter / 2.0 + 3.0,
                                            Stroke::new(
                                                if speaking { 3.0 } else { 1.0 },
                                                if speaking { ACCENT } else { BORDER },
                                            ),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&member.profile.name).strong(),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&member.profile.name);
                                        if active {
                                            if ui
                                                .button(self.t(if viewing {
                                                    Text::StopWatch
                                                } else {
                                                    Text::Watch
                                                }))
                                                .clicked()
                                            {
                                                selected = (!viewing).then_some(member.id);
                                            }
                                        } else {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(self.t(caption)).small().color(
                                                        if speaking { ACCENT } else { MUTED },
                                                    ),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    },
                                );
                            });
                    });
                }
            });
        }
        if self.watching != selected {
            if let Some(old) = self.watching {
                call.control.watch(old, false);
            }
            if let Some(next) = selected {
                call.control.watch(next, true);
            }
            self.watching = selected;
            self.video_textures.clear();
        }
    }

    fn screen_player(&mut self, ui: &mut Ui, state: &Status, id: u64, expanded: bool) {
        let call = self.call.as_ref().unwrap();
        let stats = call.video_stats.lock().unwrap().get(&id).copied();
        let mut toggle_expand = false;
        let mut show_controls = |ui: &mut Ui| {
            ui.horizontal_wrapped(|ui| {
                if let Some(member) = state.members.iter().find(|member| member.id == id) {
                    ui.label(RichText::new(&member.profile.name).strong());
                }
                if let Some(stats) = stats {
                    let stale = stats
                        .last
                        .is_some_and(|last| last.elapsed() > Duration::from_secs(3));
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                    if stale {
                        ui.colored_label(WARNING, self.t(Text::StalledVideo));
                    } else {
                        let unit = if self.settings.language == Language::Russian {
                            "Мбит/с"
                        } else {
                            "Mbps"
                        };
                        ui.label(
                            RichText::new(format!(
                                "{}×{} · {:.0} fps · {:.1} {unit}",
                                stats.width,
                                stats.height,
                                stats.fps,
                                stats.kbps / 1000.0
                            ))
                            .color(MUTED)
                            .small(),
                        );
                    }
                }
                let mut gains = call.gains.lock().unwrap();
                let volume = gains.entry(id).or_default();
                if ui
                    .button(self.t(if volume.system_muted {
                        Text::SystemUnmute
                    } else {
                        Text::SystemMute
                    }))
                    .clicked()
                {
                    volume.system_muted = !volume.system_muted;
                }
                toggle_expand = ui
                    .button(self.t(if expanded {
                        Text::ExitFullscreen
                    } else {
                        Text::Fullscreen
                    }))
                    .clicked();
            });
        };
        if expanded {
            egui::Panel::bottom("expanded-screen-controls")
                .resizable(false)
                .frame(
                    Frame::new()
                        .fill(PANEL)
                        .inner_margin(Margin::symmetric(14, 8)),
                )
                .show(ui, show_controls);
        } else {
            show_controls(ui);
        }
        let max_height = if expanded {
            ui.available_height()
        } else {
            ui.ctx().viewport_rect().height() * 0.52
        };
        let available = Vec2::new(ui.available_width(), max_height).max(Vec2::splat(1.0));
        let frame = call.video.lock().unwrap().get(&id).cloned();
        let Some(frame) = frame else {
            ui.label(RichText::new(self.t(Text::WaitingVideo)).color(MUTED));
            if toggle_expand {
                self.expanded_video = !expanded;
            }
            return;
        };
        let image = || {
            egui::ColorImage::from_rgba_unmultiplied(
                [frame.width as usize, frame.height as usize],
                &frame.data,
            )
        };
        let (texture, displayed) = self.video_textures.entry(id).or_insert_with(|| {
            (
                ui.ctx()
                    .load_texture(format!("video-{id}"), image(), egui::TextureOptions::LINEAR),
                frame.clone(),
            )
        });
        if !Arc::ptr_eq(displayed, &frame) {
            texture.set(image(), egui::TextureOptions::LINEAR);
            *displayed = frame.clone();
        }
        let original = Vec2::new(frame.width as f32, frame.height as f32);
        let scale = (available.x / original.x).min(available.y / original.y);
        let drawn = original * scale;
        let stage = if expanded {
            available
        } else {
            Vec2::new(available.x, drawn.y)
        };
        let (rect, response) = ui.allocate_exact_size(stage, egui::Sense::click());
        ui.painter()
            .rect_filled(rect, if expanded { 0 } else { 9 }, RAIL);
        let fit = egui::Rect::from_center_size(rect.center(), drawn);
        egui::Image::from_texture((texture.id(), drawn))
            .corner_radius(if expanded { 0 } else { 8 })
            .paint_at(ui, fit);
        if response.double_clicked() || toggle_expand {
            self.expanded_video = !expanded;
        }
    }
}

impl eframe::App for Bunker {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll_devices();
        self.poll_reconnect(ctx);
        if let Some(call) = &self.call {
            let typing = ctx.memory(|memory| memory.has_focus(chat::composer_id()));
            let held = !typing
                && ctx.input(|input| {
                    input.focused
                        && input.viewport().minimized != Some(true)
                        && input.key_down(egui::Key::V)
                });
            call.controls.ptt.store(held, Relaxed);
        }
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        if (matches!(self.page, Page::Modes | Page::Settings)
            || self.page == Page::Profile && valid_name(&self.settings.name))
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.go_back();
        }
        if self.page == Page::Room {
            self.room(ui);
        } else {
            if self.page == Page::Home {
                self.rail(ui);
            }
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BACKGROUND).inner_margin(Margin::same(24)))
                .show(ui, |ui| {
                    self.header(ui);
                    egui::ScrollArea::vertical()
                        .id_salt(self.page)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_max_width(670.0);
                            ui.add_space(12.0);
                            match self.page {
                                Page::Home => self.home(ui),
                                Page::Profile => self.profile(ui),
                                Page::Modes => self.modes(ui),
                                Page::Settings => self.settings(ui),
                                Page::Room => {}
                            }
                            if let Some(error) = &self.error {
                                ui.colored_label(WARNING, error);
                            }
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new(format!("Bunker {}", env!("CARGO_PKG_VERSION")))
                                    .color(MUTED)
                                    .small(),
                            );
                        });
                });
        }
    }
}

fn heading(ui: &mut Ui, label: &str) {
    ui.heading(RichText::new(label).size(27.0).strong());
}

fn primary(ui: &mut Ui, label: &str) -> egui::Response {
    ui.add(Button::new(RichText::new(label).strong().color(BACKGROUND)).fill(ACCENT))
}

fn settings_button(ui: &mut Ui, label: &str) -> egui::Response {
    let response = ui.add(Button::new("").min_size(Vec2::splat(33.0)));
    let style = ui.style().interact(&response);
    let center = response.rect.center();
    let stroke = Stroke::new(1.4, style.fg_stroke.color);
    ui.painter().circle_stroke(center, 5.8, stroke);
    ui.painter().circle_stroke(center, 2.3, stroke);
    for step in 0..8 {
        let direction = Vec2::angled(step as f32 * std::f32::consts::FRAC_PI_4);
        ui.painter()
            .line_segment([center + direction * 5.8, center + direction * 8.0], stroke);
    }
    response.on_hover_text(label)
}

fn field(ui: &mut Ui, label: &str, value: &mut String, length: usize) -> egui::Response {
    input_field(ui, label, egui::TextEdit::singleline(value), length)
}

fn input_field(
    ui: &mut Ui,
    label: &str,
    editor: egui::TextEdit<'_>,
    length: usize,
) -> egui::Response {
    let caption = ui.label(label);
    let response = ui.add(
        editor
            .desired_width(ui.available_width().min(560.0))
            .char_limit(length)
            .margin(Margin::symmetric(10, 8)),
    );
    response.labelled_by(caption.id)
}

fn card(ui: &mut Ui, draw: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(8)
        .inner_margin(16)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            draw(ui);
        });
}

fn emoji_uv(index: usize) -> egui::Rect {
    let columns = 8;
    let rows = AVATARS.len().div_ceil(columns);
    let cell = Vec2::new(1.0 / columns as f32, 1.0 / rows as f32);
    let start = egui::pos2(
        (index % columns) as f32 * cell.x,
        (index / columns) as f32 * cell.y,
    );
    egui::Rect::from_min_size(start, cell)
}

pub(crate) fn avatar(
    ui: &mut Ui,
    texture: &egui::TextureHandle,
    profile: &Profile,
    size: f32,
) -> egui::Rect {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), size / 2.0, Color32::from_rgb(43, 61, 77));
    let index = profile
        .avatar
        .as_deref()
        .and_then(|emoji| AVATARS.iter().position(|&item| item == emoji));
    if let Some(index) = index {
        let bounds = egui::Rect::from_center_size(rect.center(), Vec2::splat(size * 0.66));
        ui.painter()
            .image(texture.id(), bounds, emoji_uv(index), Color32::WHITE);
    } else {
        let initial = profile
            .name
            .chars()
            .next()
            .map(|ch| ch.to_uppercase().collect::<String>());
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            initial.as_deref().unwrap_or("●"),
            egui::FontId::proportional(size * 0.51),
            ACCENT,
        );
    }
    rect
}

fn device_picker(
    ui: &mut Ui,
    id: &str,
    label: &str,
    language: Language,
    devices: &[bunker_audio::DeviceInfo],
    selected: &mut Option<String>,
) {
    let default = Text::DefaultDevice.get(language);
    let name = selected.as_ref().map_or(default, |id| {
        devices
            .iter()
            .find(|device| &device.id == id)
            .map_or(Text::MissingDevice.get(language), |device| {
                device.label.as_str()
            })
    });
    egui::ComboBox::from_id_salt(id)
        .selected_text(name)
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, default);
            for device in devices {
                ui.selectable_value(selected, Some(device.id.clone()), &device.label);
            }
        })
        .response
        .on_hover_text(label);
    ui.label(RichText::new(label).color(MUTED).small());
}

fn measured(value: Option<f64>, unit: &str) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.1} {unit}"))
}
