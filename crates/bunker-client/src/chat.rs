use std::{
    collections::BTreeMap,
    fs::File,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bunker_core::{
    ChatContent, ChatHistory, ChatImage, ChatReject, Language, MAX_CHAT_CHARS,
    MAX_CHAT_IMAGE_BYTES, MAX_CHAT_IMAGE_EDGE,
};
use bunker_network::{Control, Status};
use eframe::egui::{
    self, ColorImage, Context, Frame, Id, Margin, RichText, ScrollArea, TextEdit, TextureHandle,
    Ui, Vec2,
};
use image::{ImageFormat, ImageReader, Limits};
use tokio::runtime::Runtime;

use crate::{
    locale::Text,
    ui::{ACCENT, BORDER, MUTED, PANEL, WARNING, avatar},
};

const INPUT_BYTES: usize = 24 * 1024 * 1024;
const PREVIEW_EDGE: f32 = 460.0;
type ImageJob = mpsc::Receiver<Result<Option<ChatImage>, Text>>;

#[derive(Default)]
pub struct Chat {
    draft: ChatContent,
    preparing: Option<ImageJob>,
    thumbnails: BTreeMap<u64, Option<TextureHandle>>,
    nonce: u64,
    pending: bool,
    error: Option<Text>,
}

pub fn composer_id() -> Id {
    Id::unique("bunker-chat-composer")
}

impl Chat {
    pub fn reconnect(&mut self, control: &Control) {
        self.update_receipt(control.chat.borrow().receipt);
        if self.pending {
            self.pending = false;
            self.error = Some(Text::ChatRetry);
        }
    }

    fn update_receipt(&mut self, receipt: Option<(u64, Result<(), ChatReject>)>) {
        if self.pending
            && let Some((nonce, result)) = receipt
            && nonce == self.nonce
        {
            self.pending = false;
            match result {
                Ok(()) => self.draft = ChatContent::default(),
                Err(reason) => {
                    self.error = Some(match reason {
                        ChatReject::Invalid => Text::ChatInvalid,
                        ChatReject::RateLimited => Text::ChatRate,
                        ChatReject::Busy => Text::ChatRetry,
                    });
                }
            }
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        control: &Control,
        room: &Status,
        avatars: &TextureHandle,
        language: Language,
        runtime: &Runtime,
    ) {
        let t = |text: Text| text.get(language);
        let state = control.chat.borrow().clone();
        self.update_receipt(state.receipt);
        if let Some(result) = self
            .preparing
            .as_ref()
            .and_then(|job| match job.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(Text::ChatImageError)),
                Err(mpsc::TryRecvError::Empty) => None,
            })
        {
            self.preparing = None;
            match result {
                Ok(Some(image)) => self.draft.image = Some(image),
                Ok(None) => {}
                Err(error) => self.error = Some(error),
            }
        }
        let compose = state.available && !self.pending;
        if compose
            && self.preparing.is_none()
            && let Some(path) = ui.input(|input| {
                input
                    .raw
                    .dropped_files
                    .first()
                    .map(|file| file.path().to_owned())
            })
        {
            self.attach(Some(path), runtime, ui.ctx(), language);
        }
        egui::Panel::bottom("chat-composer")
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(16, 11)),
            )
            .show(ui, |ui| {
                let warning = if room.signaling_lost || room.error.is_some() {
                    Some(Text::ChatOffline)
                } else if room.own_id.is_some() && !state.available {
                    Some(Text::ChatUnavailable)
                } else {
                    self.error
                };
                if let Some(warning) = warning {
                    ui.colored_label(WARNING, t(warning));
                }
                if self.preparing.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(t(Text::ChatPreparing));
                    });
                }
                if let Some((width, height)) = self
                    .draft
                    .image
                    .as_ref()
                    .map(|image| (image.width, image.height))
                {
                    ui.horizontal(|ui| {
                        ui.label(format!("{} · {width} × {height}", t(Text::ChatImage)));
                        if ui
                            .add_enabled(compose, egui::Button::new("×"))
                            .on_hover_text(t(Text::ChatRemove))
                            .clicked()
                        {
                            self.draft.image = None;
                        }
                    });
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            compose && self.preparing.is_none(),
                            egui::Button::new("+").min_size(Vec2::splat(35.0)),
                        )
                        .on_hover_text(t(Text::ChatAttach))
                        .clicked()
                    {
                        self.attach(None, runtime, ui.ctx(), language);
                    }
                    let id = composer_id();
                    let enter = compose
                        && ui.memory(|memory| memory.has_focus(id))
                        && ui.input_mut(|input| {
                            !input.modifiers.shift
                                && input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                        });
                    let send = if self.pending {
                        Text::ChatSending
                    } else {
                        Text::ChatSend
                    };
                    let send_width = ui
                        .painter()
                        .layout_no_wrap(
                            t(send).to_owned(),
                            egui::TextStyle::Button.resolve(ui.style()),
                            ACCENT,
                        )
                        .size()
                        .x
                        + 24.0;
                    let width =
                        (ui.available_width() - send_width - ui.spacing().item_spacing.x - 6.0)
                            .max(85.0);
                    let edit = ui
                        .allocate_ui(Vec2::new(width, 35.0), |ui| {
                            ui.set_width(width);
                            ScrollArea::vertical()
                                .id_salt("chat-draft-scroll")
                                .min_scrolled_height(0.0)
                                .max_height(90.0)
                                .show(ui, |ui| {
                                    ui.add_enabled(
                                        compose,
                                        TextEdit::multiline(&mut self.draft.text)
                                            .id(id)
                                            .desired_rows(1)
                                            .desired_width(width - 20.0)
                                            .char_limit(MAX_CHAT_CHARS)
                                            .margin(Margin::symmetric(10, 7))
                                            .hint_text(t(Text::ChatWrite)),
                                    )
                                })
                                .inner
                        })
                        .inner;
                    let can_send = compose
                        && self.preparing.is_none()
                        && (!self.draft.text.trim().is_empty() || self.draft.image.is_some());
                    let clicked = ui
                        .add_enabled(
                            can_send,
                            egui::Button::new(t(send)).min_size(Vec2::new(send_width, 32.0)),
                        )
                        .clicked();
                    if can_send && (clicked || enter) {
                        self.nonce += 1;
                        self.draft.text = self.draft.text.trim().to_owned();
                        if control.post_chat(self.nonce, self.draft.clone()) {
                            self.pending = true;
                            self.error = None;
                        } else {
                            self.error = Some(Text::ChatRetry);
                        }
                        edit.request_focus();
                    }
                });
            });
        self.history(ui, &state.history, avatars, language);
    }

    fn history(
        &mut self,
        ui: &mut Ui,
        history: &ChatHistory,
        avatars: &TextureHandle,
        language: Language,
    ) {
        let messages = history.messages();
        self.thumbnails
            .retain(|id, _| messages.iter().any(|message| message.id == *id));
        ScrollArea::vertical()
            .id_salt("chat-history")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                Frame::new()
                    .inner_margin(Margin::symmetric(19, 16))
                    .show(ui, |ui| {
                        if messages.is_empty() {
                            ui.label(
                                RichText::new(Text::ChatTitle.get(language))
                                    .size(24.0)
                                    .strong(),
                            );
                            ui.label(RichText::new(Text::ChatEmpty.get(language)).color(MUTED));
                        }
                        for message in messages {
                            ui.push_id(message.id, |ui| {
                                ui.horizontal_top(|ui| {
                                    avatar(ui, avatars, &message.author, 33.0);
                                    ui.vertical(|ui| {
                                        ui.set_min_width(0.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(RichText::new(&message.author.name).strong());
                                            if let Some(time) =
                                                chrono::DateTime::from_timestamp(message.sent_at, 0)
                                            {
                                                let local = time.with_timezone(&chrono::Local);
                                                ui.label(
                                                    RichText::new(
                                                        local.format("%H:%M").to_string(),
                                                    )
                                                    .small()
                                                    .color(MUTED),
                                                )
                                                .on_hover_text(
                                                    local.format("%d.%m.%Y %H:%M:%S").to_string(),
                                                );
                                            }
                                        });
                                        if !message.content.text.is_empty() {
                                            ui.add(
                                                egui::Label::new(&message.content.text)
                                                    .wrap()
                                                    .selectable(true),
                                            );
                                        }
                                        if let Some(image) = &message.content.image {
                                            self.image(ui, message.id, image, language);
                                        }
                                    });
                                });
                            });
                            ui.add_space(6.0);
                        }
                    });
            });
    }

    fn image(&mut self, ui: &mut Ui, id: u64, image: &ChatImage, language: Language) {
        let size = Vec2::new(image.width as f32, image.height as f32);
        let factor = (ui.available_width().min(PREVIEW_EDGE) / size.x)
            .min(320.0 / size.y)
            .min(1.0);
        let (rect, response) = ui.allocate_exact_size(size * factor, egui::Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let texture = self.thumbnails.entry(id).or_insert_with(|| {
            let pixels = thumbnail(image)?;
            Some(ui.ctx().load_texture(
                format!("chat-image-{id}"),
                pixels,
                egui::TextureOptions::LINEAR,
            ))
        });
        if let Some(texture) = texture {
            egui::Image::from_texture((texture.id(), rect.size()))
                .corner_radius(6)
                .paint_at(ui, rect);
            response.on_hover_text(format!("{} × {}", image.width, image.height));
        } else {
            ui.painter().rect_filled(rect, 5, BORDER);
            response.on_hover_text(Text::ChatImageError.get(language));
        }
    }

    fn attach(
        &mut self,
        path: Option<PathBuf>,
        runtime: &Runtime,
        ctx: &Context,
        language: Language,
    ) {
        self.error = None;
        let (send, receive) = mpsc::sync_channel(1);
        let ctx = ctx.clone();
        runtime.spawn(async move {
            let result = async {
                let path = match path {
                    Some(path) => Some(path),
                    None => pick_image(Text::ChatAttach.get(language)).await?,
                };
                let Some(path) = path else { return Ok(None) };
                tokio::task::spawn_blocking(move || prepare(&path))
                    .await
                    .map_err(|_| Text::ChatImageError)?
                    .map(Some)
            }
            .await;
            let _ = send.send(result);
            ctx.request_repaint();
        });
        self.preparing = Some(receive);
    }
}

fn reader(bytes: &[u8], format: ImageFormat, edge: u32) -> ImageReader<Cursor<&[u8]>> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(edge);
    limits.max_image_height = Some(edge);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    reader
}

fn prepare(path: &Path) -> Result<ChatImage, Text> {
    let mut data = Vec::new();
    let metadata = std::fs::metadata(path).map_err(|_| Text::ChatImageError)?;
    if !metadata.is_file() || metadata.len() > INPUT_BYTES as u64 {
        return Err(Text::ChatImageLarge);
    }
    File::open(path)
        .map_err(|_| Text::ChatImageError)?
        .take(INPUT_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| Text::ChatImageError)?;
    if data.len() > INPUT_BYTES {
        return Err(Text::ChatImageLarge);
    }
    prepare_bytes(&data)
}

pub(crate) fn prepare_bytes(data: &[u8]) -> Result<ChatImage, Text> {
    let format = image::guess_format(data).map_err(|_| Text::ChatImageError)?;
    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png) {
        return Err(Text::ChatImageError);
    }
    let decoded = reader(data, format, 8192).decode().map_err(|error| {
        if matches!(error, image::ImageError::Limits(_)) {
            Text::ChatImageLarge
        } else {
            Text::ChatImageError
        }
    })?;
    let thumb = if decoded.width().max(decoded.height()) > MAX_CHAT_IMAGE_EDGE {
        decoded.thumbnail(MAX_CHAT_IMAGE_EDGE, MAX_CHAT_IMAGE_EDGE)
    } else {
        decoded
    }
    .into_rgba8();
    let rgb = image::RgbImage::from_fn(thumb.width(), thumb.height(), |x, y| {
        let [r, g, b, alpha] = thumb.get_pixel(x, y).0;
        let blend = |color| {
            ((u16::from(color) * u16::from(alpha) + 255 * u16::from(255 - alpha)) / 255) as u8
        };
        image::Rgb([blend(r), blend(g), blend(b)])
    });
    for (edge, quality) in [
        (MAX_CHAT_IMAGE_EDGE, 85),
        (MAX_CHAT_IMAGE_EDGE, 66),
        (900, 70),
    ] {
        let scaled;
        let pixels = if rgb.width().max(rgb.height()) <= edge {
            &rgb
        } else {
            let factor = f64::from(edge) / f64::from(rgb.width().max(rgb.height()));
            scaled = image::imageops::thumbnail(
                &rgb,
                (f64::from(rgb.width()) * factor).round().max(1.0) as u32,
                (f64::from(rgb.height()) * factor).round().max(1.0) as u32,
            );
            &scaled
        };
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
            .encode_image(pixels)
            .map_err(|_| Text::ChatImageError)?;
        if jpeg.len() <= MAX_CHAT_IMAGE_BYTES {
            return Ok(ChatImage {
                width: pixels.width(),
                height: pixels.height(),
                jpeg: Arc::from(STANDARD.encode(jpeg)),
            });
        }
    }
    Err(Text::ChatImageLarge)
}

fn thumbnail(image: &ChatImage) -> Option<ColorImage> {
    let data = STANDARD.decode(image.jpeg.as_bytes()).ok()?;
    let pixels = reader(&data, ImageFormat::Jpeg, MAX_CHAT_IMAGE_EDGE)
        .decode()
        .ok()?;
    if pixels.width() != image.width || pixels.height() != image.height {
        return None;
    }
    let pixels = if pixels.width().max(pixels.height()) > PREVIEW_EDGE as u32 {
        pixels.thumbnail(PREVIEW_EDGE as u32, PREVIEW_EDGE as u32)
    } else {
        pixels
    }
    .into_rgba8();
    Some(ColorImage::from_rgba_unmultiplied(
        [pixels.width() as usize, pixels.height() as usize],
        pixels.as_raw(),
    ))
}

#[cfg(target_os = "linux")]
async fn pick_image(title: &str) -> Result<Option<PathBuf>, Text> {
    use ashpd::desktop::{
        ResponseError,
        file_chooser::{FileFilter, SelectedFiles},
    };

    let result = SelectedFiles::open_file()
        .title(title)
        .modal(true)
        .filter(
            FileFilter::new("PNG / JPEG")
                .mimetype("image/png")
                .mimetype("image/jpeg"),
        )
        .send()
        .await
        .map_err(|_| Text::ChatImageError)?
        .response();
    match result {
        Ok(files) => {
            let uri = files.uris().first().ok_or(Text::ChatImageError)?;
            url::Url::parse(uri.as_str())
                .ok()
                .and_then(|url| url.to_file_path().ok())
                .map(Some)
                .ok_or(Text::ChatImageError)
        }
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => Ok(None),
        Err(_) => Err(Text::ChatImageError),
    }
}

#[cfg(target_os = "windows")]
async fn pick_image(title: &str) -> Result<Option<PathBuf>, Text> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
        OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let title: Vec<_> = title.encode_utf16().chain([0]).collect();
    tokio::task::spawn_blocking(move || {
        let filter: Vec<_> = "PNG / JPEG\0*.png;*.jpg;*.jpeg\0\0"
            .encode_utf16()
            .collect();
        let mut path = vec![0_u16; 32768];
        let mut dialog = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            lpstrFile: path.as_mut_ptr(),
            nMaxFile: path.len() as u32,
            lpstrTitle: title.as_ptr(),
            lpstrFilter: filter.as_ptr(),
            Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY,
            ..Default::default()
        };
        // The dialog writes at most nMaxFile UTF-16 code units into path.
        if unsafe { GetOpenFileNameW(&mut dialog) } != 0 {
            let end = path
                .iter()
                .position(|&ch| ch == 0)
                .ok_or(Text::ChatImageError)?;
            Ok(Some(PathBuf::from(OsString::from_wide(&path[..end]))))
        } else if unsafe { CommDlgExtendedError() } == 0 {
            Ok(None)
        } else {
            Err(Text::ChatImageError)
        }
    })
    .await
    .map_err(|_| Text::ChatImageError)?
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
async fn pick_image(_: &str) -> Result<Option<PathBuf>, Text> {
    Err(Text::ChatImageError)
}
