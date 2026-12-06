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
use bunker_network::{Options, Route};
use eframe::egui::{
    self, Align, Button, Color32, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2,
};
use tokio::runtime::Runtime;

use crate::{
    locale::Text,
    video::{self, ShareState},
    voice::{Call, MicTest},
};

const BACKGROUND: Color32 = Color32::from_rgb(20, 23, 28);
const PANEL: Color32 = Color32::from_rgb(30, 35, 42);
const BORDER: Color32 = Color32::from_rgb(56, 65, 77);
const ACCENT: Color32 = Color32::from_rgb(159, 190, 218);
const MUTED: Color32 = Color32::from_rgb(167, 180, 193);
const WARNING: Color32 = Color32::from_rgb(241, 161, 142);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Page {
    Home,
    Profile,
    Modes,
    Settings,
    Room,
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
    share: Option<video::Share>,
    watching: Option<u64>,
    fullscreen: bool,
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
        visuals.extreme_bg_color = PANEL;
        visuals.selection.bg_fill = Color32::from_rgb(66, 94, 122);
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
            share: None,
            watching: None,
            fullscreen: false,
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
        let (server, hello) = if join {
            let Ok(invitation) = Invitation::parse(&self.invite, &self.settings.server) else {
                self.error = Some(self.t(Text::BadInvite).into());
                return;
            };
            (
                invitation.server,
                ClientMessage::Join {
                    profile,
                    token: invitation.token,
                },
            )
        } else {
            let Ok(server) = server_url(&self.settings.server) else {
                self.error = Some(self.t(Text::BadServer).into());
                return;
            };
            (server, ClientMessage::Create { profile })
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
        match Call::spawn(
            &self.runtime,
            options,
            self.settings.audio.clone(),
            move || ctx.request_repaint(),
        ) {
            Ok(call) => {
                self.invite.clear();
                self.call = Some(call);
                self.copied = false;
                self.go(Page::Room);
            }
            Err(error) => self.error = Some(error.to_string()),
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
                if matches!(self.page, Page::Home | Page::Room)
                    && ui.button(self.t(Text::Settings)).clicked()
                {
                    self.edit_settings(ui.ctx());
                }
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

    fn audio_settings(&mut self, ui: &mut Ui, language: Language) {
        let t = |text: Text| text.get(language);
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
        heading(ui, self.t(Text::Room));
        ui.label(RichText::new(self.t(Text::RoomDirect)).color(MUTED));
        let status = if state.error.is_some() {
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
        ui.label(RichText::new(self.t(status)).color(ACCENT).strong());
        if let Some(error) = &state.error {
            ui.colored_label(WARNING, error);
        }
        if state.signaling_lost {
            ui.colored_label(WARNING, self.t(Text::Lost));
        }
        let levels = call.levels.borrow().clone();
        if self.settings.audio.mode == VoiceMode::PushToTalk {
            ui.label(self.t(Text::HoldV));
        }
        if !levels.backend.is_empty() {
            ui.label(RichText::new(levels.backend).color(MUTED));
        }
        if let Some(error) = &levels.input_error {
            ui.colored_label(WARNING, format!("{} · {error}", self.t(Text::Microphone)));
        } else if call.controls.muted.load(Relaxed) {
            ui.label(self.t(Text::MicMuted));
        } else {
            ui.add(
                egui::ProgressBar::new(f32::from(levels.input_percent) / 100.0)
                    .text(self.t(Text::InputSignal)),
            );
        }
        if let Some(error) = &levels.output_error {
            ui.colored_label(WARNING, format!("{} · {error}", self.t(Text::Playback)));
        }
        if let Some(link) = state
            .link
            .filter(|_| !state.signaling_lost && state.error.is_none())
            && ui
                .button(self.t(if self.copied {
                    Text::Copied
                } else {
                    Text::Copy
                }))
                .clicked()
        {
            ui.ctx().copy_text(link);
            self.copied = true;
        }
        if !state.members.is_empty() {
            card(ui, |ui| {
                ui.label(
                    RichText::new(format!(
                        "{}  {}/{}",
                        self.t(Text::Members),
                        state.members.len(),
                        ROOM_CAPACITY
                    ))
                    .strong(),
                );
                for member in &state.members {
                    ui.push_id(member.id, |ui| {
                        ui.horizontal(|ui| {
                            avatar(ui, &self.emoji, &member.profile, 30.0);
                            ui.label(RichText::new(&member.profile.name).strong());
                            if state.own_id == Some(member.id) {
                                ui.label(RichText::new(self.t(Text::You)).color(MUTED));
                                return;
                            }
                            if levels.speaking.contains(&member.id) {
                                ui.label(RichText::new(self.t(Text::Speaking)).color(ACCENT));
                            }
                            if let Some(route) = state.routes.get(&member.id) {
                                ui.label(
                                    RichText::new(self.t(match route {
                                        Route::Direct => Text::RouteDirect,
                                        Route::Relayed => Text::RouteRelay,
                                        Route::Unknown => Text::RouteUnknown,
                                    }))
                                    .color(MUTED),
                                );
                            } else if state.failed.contains(&member.id) {
                                ui.colored_label(WARNING, self.t(Text::PeerFailed));
                            }
                            ui.menu_button(self.t(Text::PeerGain), |ui| {
                                let mut gains = call.gains.lock().unwrap();
                                let volume = gains.entry(member.id).or_default();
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
                            });
                        });
                    });
                }
            });
        }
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
        if state.error.is_some() {
            self.share = None;
        }
        let stop_share = self.t(Text::StopShare);
        let share_label = self.t(Text::Share);
        ui.horizontal_wrapped(|ui| {
            if self.share.is_some() {
                if ui.button(stop_share).clicked() {
                    self.share = None;
                }
            } else if ui.button(share_label).clicked() {
                let ctx = ui.ctx().clone();
                match video::start(
                    &self.runtime,
                    video::ShareConfig::from(&self.settings),
                    call.control.clone(),
                    move || ctx.request_repaint(),
                ) {
                    Ok(share) => self.share = Some(share),
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
        });
        if let Some(share) = &self.share {
            match share.state.borrow().clone() {
                ShareState::Requesting => {
                    ui.label(RichText::new(self.t(Text::SharePick)).color(MUTED));
                }
                ShareState::Error(error) => {
                    ui.colored_label(WARNING, error);
                }
                ShareState::Active => {
                    if call.state.borrow().watchers.is_empty() {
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
        let sharing: Vec<u64> = state
            .sharing
            .iter()
            .copied()
            .filter(|id| state.own_id != Some(*id))
            .collect();
        if let Some(id) = self.watching
            && !state.sharing.contains(&id)
        {
            call.control.watch(id, false);
            self.watching = None;
        }
        if !sharing.is_empty() {
            let watch_label = self.t(Text::Watch);
            let stop_watch = self.t(Text::StopWatch);
            ui.horizontal_wrapped(|ui| {
                for id in &sharing {
                    let name = state
                        .members
                        .iter()
                        .find(|member| member.id == *id)
                        .map(|member| member.profile.name.clone())
                        .unwrap_or_default();
                    let active = self.watching == Some(*id);
                    let label =
                        format!("{name}: {}", if active { stop_watch } else { watch_label });
                    if ui.button(label).clicked() {
                        if active {
                            call.control.watch(*id, false);
                            self.watching = None;
                        } else {
                            if let Some(old) = self.watching {
                                call.control.watch(old, false);
                            }
                            call.control.watch(*id, true);
                            self.watching = Some(*id);
                        }
                    }
                }
            });
        }
        self.video_textures
            .retain(|id, _| self.watching == Some(*id));
        if let Some(id) = self.watching {
            let frame = call.video.lock().unwrap().get(&id).cloned();
            if let Some(frame) = frame {
                let image = || {
                    egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.data,
                    )
                };
                let (texture, displayed) = self.video_textures.entry(id).or_insert_with(|| {
                    (
                        ui.ctx().load_texture(
                            format!("video-{id}"),
                            image(),
                            egui::TextureOptions::LINEAR,
                        ),
                        frame.clone(),
                    )
                });
                if !Arc::ptr_eq(displayed, &frame) {
                    texture.set(image(), egui::TextureOptions::LINEAR);
                    *displayed = frame.clone();
                }
                let aspect = frame.width as f32 / frame.height.max(1) as f32;
                let mut width = ui.available_width().min(640.0);
                let mut height = width / aspect;
                if height > 360.0 {
                    height = 360.0;
                    width = height * aspect;
                }
                ui.add(egui::Image::from_texture((
                    texture.id(),
                    Vec2::new(width, height),
                )));
                if let Some(stats) = call.video_stats.lock().unwrap().get(&id) {
                    let stale = stats
                        .last
                        .is_some_and(|last| last.elapsed() > Duration::from_secs(3));
                    if stale {
                        ui.colored_label(WARNING, self.t(Text::StalledVideo));
                    } else {
                        ui.ctx().request_repaint_after(Duration::from_secs(1));
                    }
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
                            if stale { 0.0 } else { stats.fps },
                            if stale { 0.0 } else { stats.kbps / 1000.0 }
                        ))
                        .color(MUTED)
                        .small(),
                    );
                }
                if ui.button(self.t(Text::Fullscreen)).clicked() {
                    self.fullscreen = true;
                }
            } else {
                ui.label(RichText::new(self.t(Text::WaitingVideo)).color(MUTED));
            }
        }
        ui.add_space(12.0);
        ui.separator();
        let mut leave = false;
        ui.horizontal_wrapped(|ui| {
            let mute = call.controls.muted.load(Relaxed);
            let deafen = call.controls.deafened.load(Relaxed);
            ui.add_enabled_ui(state.error.is_none(), |ui| {
                if ui
                    .button(self.t(if mute { Text::Unmute } else { Text::Mute }))
                    .clicked()
                {
                    call.controls.muted.store(!mute, Relaxed);
                }
                if ui
                    .button(self.t(if deafen { Text::Undeafen } else { Text::Deafen }))
                    .clicked()
                {
                    call.controls.deafened.store(!deafen, Relaxed);
                }
            });
            leave = ui
                .button(RichText::new(self.t(Text::Leave)).color(WARNING))
                .clicked();
        });
        if leave {
            self.share = None;
            self.watching = None;
            self.fullscreen = false;
            self.video_textures.clear();
            self.call = None;
            self.go_back();
        }
    }
}

impl eframe::App for Bunker {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if let Some(call) = &self.call {
            let held = ctx.input(|input| {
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
                            Page::Room => self.room(ui),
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
        if self.fullscreen
            && let Some(id) = self.watching
            && let Some(texture) = self
                .video_textures
                .get(&id)
                .map(|(texture, _)| texture.id())
            && let Some((width, height)) = self.call.as_ref().and_then(|call| {
                call.video
                    .lock()
                    .unwrap()
                    .get(&id)
                    .map(|frame| (frame.width, frame.height))
            })
        {
            let mut close = false;
            ui.ctx().show_viewport_immediate(
                egui::ViewportId::from_hash_of("bunker-fullscreen"),
                egui::ViewportBuilder::default()
                    .with_title("Bunker — screen")
                    .with_fullscreen(true),
                |viewport_ui, _| {
                    egui::CentralPanel::default()
                        .frame(Frame::new().fill(BACKGROUND))
                        .show(viewport_ui, |ui| {
                            let size = ui.available_size();
                            let aspect = width as f32 / height.max(1) as f32;
                            let mut fit_w = size.x;
                            let mut fit_h = fit_w / aspect;
                            if fit_h > size.y {
                                fit_h = size.y;
                                fit_w = fit_h * aspect;
                            }
                            ui.centered_and_justified(|ui| {
                                ui.add(egui::Image::from_texture((
                                    texture,
                                    Vec2::new(fit_w, fit_h),
                                )));
                            });
                            if ui
                                .button(Text::ExitFullscreen.get(self.settings.language))
                                .clicked()
                                || ui.input(|input| input.key_pressed(egui::Key::Escape))
                            {
                                close = true;
                            }
                        });
                },
            );
            if close {
                self.fullscreen = false;
            }
        }
    }
}

fn heading(ui: &mut Ui, label: &str) {
    ui.heading(RichText::new(label).size(27.0).strong());
}

fn primary(ui: &mut Ui, label: &str) -> egui::Response {
    ui.add(Button::new(RichText::new(label).strong().color(BACKGROUND)).fill(ACCENT))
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

fn avatar(ui: &mut Ui, texture: &egui::TextureHandle, profile: &Profile, size: f32) {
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
