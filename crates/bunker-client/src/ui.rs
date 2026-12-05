use std::{path::PathBuf, sync::atomic::Ordering::Relaxed};

use bunker_core::{
    ClientMessage, Invitation, Language, ROOM_CAPACITY, Settings, server_url, valid_name,
};
use bunker_network::{Options, Route};
use eframe::egui::{
    self, Align, Button, Color32, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2,
};
use tokio::runtime::Runtime;

use crate::{locale::Text, voice::Call};

const BACKGROUND: Color32 = Color32::from_rgb(20, 23, 28);
const PANEL: Color32 = Color32::from_rgb(30, 35, 42);
const BORDER: Color32 = Color32::from_rgb(56, 65, 77);
const ACCENT: Color32 = Color32::from_rgb(159, 190, 218);
const MUTED: Color32 = Color32::from_rgb(167, 180, 193);
const WARNING: Color32 = Color32::from_rgb(241, 161, 142);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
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
    page: Page,
    invite: String,
    focus_name: bool,
    error: Option<String>,
    copied: bool,
    call: Option<Call>,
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
        let mut style = (*ctx.global_style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(12.0, 8.0);
        ctx.set_global_style(style);
        Self {
            path,
            draft: settings.clone(),
            settings,
            ca_path: String::new(),
            stun: String::new(),
            page: Page::Home,
            invite,
            focus_name: true,
            error: None,
            copied: false,
            call: None,
            runtime,
        }
    }

    fn t(&self, text: Text) -> &'static str {
        text.get(self.settings.language)
    }

    fn go(&mut self, page: Page) {
        self.error = None;
        self.page = page;
    }

    fn edit_settings(&mut self) {
        self.draft = self.settings.clone();
        self.ca_path = self
            .settings
            .trusted_ca
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.stun = self.settings.stun.clone().unwrap_or_default();
        self.go(Page::Settings);
    }

    fn keep_settings(&mut self, settings: Settings) -> bool {
        if let Err(error) = settings.save(&self.path) {
            self.error = Some(error.to_string());
            return false;
        }
        self.settings = settings;
        true
    }

    fn persist_name(&mut self) -> bool {
        let name = self.settings.name.trim();
        if !valid_name(name) {
            self.error = Some(self.t(Text::BadName).into());
            return false;
        }
        let mut settings = self.settings.clone();
        settings.name = name.to_owned();
        self.keep_settings(settings)
    }

    fn start(&mut self, ctx: &egui::Context, join: bool) {
        if !self.persist_name() {
            return;
        }
        let name = self.settings.name.clone();
        let (server, hello) = if join {
            let Ok(invitation) = Invitation::parse(&self.invite, &self.settings.server) else {
                self.error = Some(self.t(Text::BadInvite).into());
                return;
            };
            (
                invitation.server,
                ClientMessage::Join {
                    name,
                    token: invitation.token,
                },
            )
        } else {
            let Ok(server) = server_url(&self.settings.server) else {
                self.error = Some(self.t(Text::BadServer).into());
                return;
            };
            (server, ClientMessage::Create { name })
        };
        let options = Options {
            server,
            hello,
            trusted_ca: self.settings.trusted_ca.clone(),
            stun: self.settings.stun.clone(),
        };
        let ctx = ctx.clone();
        match Call::spawn(&self.runtime, options, move || ctx.request_repaint()) {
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
                if self.page == Page::Home && ui.button(self.t(Text::Settings)).clicked() {
                    self.edit_settings();
                }
                if matches!(self.page, Page::Modes | Page::Settings)
                    && ui.button(self.t(Text::Back)).clicked()
                {
                    self.go(Page::Home);
                }
            });
        });
        ui.separator();
    }

    fn home(&mut self, ui: &mut Ui) {
        let nameless = self.settings.name.trim().is_empty();
        heading(ui, self.t(if nameless { Text::First } else { Text::Home }));
        ui.label(RichText::new(self.t(Text::HomeNote)).color(MUTED));
        ui.add_space(12.0);
        let name_label = self.t(Text::Name);
        let name = field(ui, name_label, &mut self.settings.name, 32);
        if self.focus_name && nameless {
            name.request_focus();
        }
        self.focus_name = false;
        if name.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            self.persist_name();
        }
        ui.add_space(8.0);
        if (primary(ui, self.t(Text::Create)).clicked()
            || ui.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::N)))
            && self.persist_name()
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
        let name = Text::Name.get(self.draft.language);
        field(ui, name, &mut self.draft.name, 32);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.draft.language, Language::English, "English");
            ui.selectable_value(&mut self.draft.language, Language::Russian, "Русский");
        });
        let language = self.draft.language;
        ui.add_space(10.0);
        ui.label(RichText::new(Text::Network.get(language)).strong());
        field(
            ui,
            Text::Endpoint.get(language),
            &mut self.draft.server,
            1024,
        );
        field(ui, Text::Ca.get(language), &mut self.ca_path, 1024);
        field(ui, Text::Stun.get(language), &mut self.stun, 512);
        if primary(ui, Text::Save.get(language)).clicked() {
            if !valid_name(self.draft.name.trim()) {
                self.error = Some(Text::BadName.get(language).into());
            } else if server_url(self.draft.server.trim()).is_err() {
                self.error = Some(Text::BadServer.get(language).into());
            } else if !self.stun.trim().is_empty() && !self.stun.trim().starts_with("stun:") {
                self.error = Some(Text::BadStun.get(language).into());
            } else {
                self.draft.name = self.draft.name.trim().to_owned();
                self.draft.server = self.draft.server.trim().to_owned();
                self.draft.trusted_ca =
                    (!self.ca_path.trim().is_empty()).then(|| PathBuf::from(self.ca_path.trim()));
                self.draft.stun =
                    (!self.stun.trim().is_empty()).then(|| self.stun.trim().to_owned());
                if self.keep_settings(self.draft.clone()) {
                    self.go(Page::Home);
                }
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
        } else if state.connected.is_some() {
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
        if let Some(route) = state.connected {
            ui.label(self.t(match route {
                Route::Direct => Text::RouteDirect,
                Route::Relayed => Text::RouteRelay,
                Route::Unknown => Text::RouteUnknown,
            }));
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
                    ui.label(&member.name);
                }
            });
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
            self.call = None;
            self.go(Page::Home);
        }
    }
}

impl eframe::App for Bunker {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        if matches!(self.page, Page::Modes | Page::Settings)
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.go(Page::Home);
        }
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BACKGROUND).inner_margin(Margin::same(24)))
            .show(ui, |ui| {
                self.header(ui);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_max_width(670.0);
                        ui.add_space(12.0);
                        match self.page {
                            Page::Home => self.home(ui),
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
    }
}

fn heading(ui: &mut Ui, label: &str) {
    ui.heading(RichText::new(label).size(27.0).strong());
}

fn primary(ui: &mut Ui, label: &str) -> egui::Response {
    ui.add(Button::new(RichText::new(label).strong().color(BACKGROUND)).fill(ACCENT))
}

fn field(ui: &mut Ui, label: &str, value: &mut String, length: usize) -> egui::Response {
    let caption = ui.label(label);
    let response = ui.add(
        egui::TextEdit::singleline(value)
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
