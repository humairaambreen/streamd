//! Full-screen settings: Personalisation, Casting, AI Features, Storage, About.

use crate::*;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsPage {
    #[default]
    Personalisation,
    Profile,
    Casting,
    WatchTogether,
    AiFeatures,
    Storage,
    Privacy,
    About,
}

impl SettingsPage {
    const ALL: [SettingsPage; 8] = [
        SettingsPage::Personalisation,
        SettingsPage::Profile,
        SettingsPage::Casting,
        SettingsPage::WatchTogether,
        SettingsPage::AiFeatures,
        SettingsPage::Storage,
        SettingsPage::Privacy,
        SettingsPage::About,
    ];
    fn title(self) -> &'static str {
        match self {
            SettingsPage::Personalisation => "Personalisation",
            SettingsPage::Profile => "Profile",
            SettingsPage::Casting => "Casting",
            SettingsPage::WatchTogether => "Watch Together",
            SettingsPage::AiFeatures => "AI Features",
            SettingsPage::Storage => "Storage",
            SettingsPage::Privacy => "Privacy",
            SettingsPage::About => "About",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cat {
    Cache,
    Models,
    Work,
    Thumbs,
    Library,
}

impl Cat {
    fn color(self) -> Color32 {
        match self {
            Cat::Cache => Color32::from_rgb(92, 160, 255),
            Cat::Models => Color32::from_rgb(178, 128, 255),
            Cat::Work => Color32::from_rgb(255, 186, 80),
            Cat::Thumbs => Color32::from_rgb(70, 208, 190),
            Cat::Library => Color32::from_rgb(112, 214, 124),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Cat::Cache => "Streaming cache",
            Cat::Models => "AI models",
            Cat::Work => "AI working files",
            Cat::Thumbs => "Thumbnails",
            Cat::Library => "Library videos & photos",
        }
    }
    fn blurb(self) -> &'static str {
        match self {
            Cat::Cache => "Parts of online videos kept so they resume without re-downloading",
            Cat::Models => "On-device dubbing models. Needed for AI dubbing",
            Cat::Work => "Temporary audio, voices and finished dubs",
            Cat::Thumbs => "Card pictures and seek-bar previews. Rebuilt automatically",
            Cat::Library => "Files you saved offline or added from this computer",
        }
    }
}

#[derive(Default, Clone)]
pub struct StorageReport {
    pub categories: Vec<(Cat, u64, Option<PathBuf>)>,
}

fn dir_size(p: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

pub fn media_cache_dir() -> PathBuf {
    library_state_path().with_file_name("media-cache")
}

pub fn scan_storage(library_files: Vec<(String, PathBuf)>) -> StorageReport {
    let cache = media_cache_dir();
    let thumbs = thumb_cache_dir();
    let models = ai::ai_models_dir();
    let work = ai::ai_cache_dir();
    let mut local = 0u64;
    for (_, path) in library_files {
        if let Ok(m) = std::fs::metadata(&path) {
            if m.is_file() {
                local += m.len();
            }
        }
    }
    let mut categories = vec![
        (Cat::Cache, dir_size(&cache), Some(cache)),
        (Cat::Models, dir_size(&models), None),
        (Cat::Work, dir_size(&work), Some(work)),
        (Cat::Thumbs, dir_size(&thumbs), Some(thumbs)),
        (Cat::Library, local, None),
    ];
    categories.sort_by(|a, b| b.1.cmp(&a.1));
    StorageReport { categories }
}

// ---------- widgets ----------

const BG: Color32 = Color32::from_rgb(14, 14, 15);
const CARD_PAPER: Color32 = Color32::from_rgb(232, 232, 227);
const ROW_H: f32 = 40.0;
const HAIR: Color32 = Color32::from_rgba_premultiplied(14, 14, 14, 14);

pub(crate) fn hairline(ui: &egui::Ui, rect: Rect) {
    ui.painter()
        .hline(rect.x_range(), rect.bottom(), Stroke::new(1.0_f32, HAIR));
}

/// Lays content out inside an already-allocated rect without moving the parent's cursor
/// (`scope_builder` would rewind it and make the following rows overlap).
pub(crate) fn place(ui: &mut egui::Ui, rect: Rect, layout: Layout, add: impl FnOnce(&mut egui::Ui)) {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    add(&mut child);
}

/// A label on the left and whatever `right` adds, right-aligned, on one line.
pub(crate) fn row(ui: &mut egui::Ui, label: &str, label_col: Color32, right: impl FnOnce(&mut egui::Ui)) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, ROW_H), Sense::hover());
    ui.painter().text(
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.0),
        label_col,
    );
    place(ui, rect, Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
        right(ui)
    });
    hairline(ui, rect);
}

pub(crate) fn value(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(12.5)
            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 150)),
    );
}

pub(crate) fn caption(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(text)
            .size(11.5)
            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
    );
}

pub(crate) fn section(ui: &mut egui::Ui, text: &str) {
    ui.add_space(18.0);
    ui.label(
        egui::RichText::new(text)
            .size(12.0)
            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 110)),
    );
    ui.add_space(2.0);
}

/// Square-cornered switch. Returns true when clicked.
fn toggle(ui: &mut egui::Ui, on: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(40.0, 20.0), Sense::click());
    const PAD: f32 = 1.0;
    const KNOB: f32 = 18.0;
    let t = ui.ctx().animate_bool_with_time(resp.id, on, 0.14);
    let track = Color32::from_rgba_unmultiplied(255, 255, 255, (40.0 + 195.0 * t) as u8);
    ui.painter().rect_filled(rect, CornerRadius::ZERO, track);
    let knob = Rect::from_min_size(
        Pos2::new(rect.left() + PAD + t * (rect.width() - 2.0 * PAD - KNOB), rect.top() + PAD),
        Vec2::splat(KNOB),
    );
    let k = (255.0 - 242.0 * t) as u8;
    ui.painter()
        .rect_filled(knob, CornerRadius::ZERO, Color32::from_rgb(k, k, k + (t * 2.0) as u8));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

pub(crate) fn toggle_row(ui: &mut egui::Ui, label: &str, on: bool, enabled: bool) -> bool {
    let mut clicked = false;
    let col = if enabled { Color32::WHITE } else { Color32::from_gray(110) };
    row(ui, label, col, |ui| {
        clicked = toggle(ui, on) && enabled;
    });
    clicked
}

/// Whole-row button: label, optional right hint, then an icon drawn by `icon`.
pub(crate) fn link_row(
    ui: &mut egui::Ui,
    label: &str,
    label_col: Color32,
    hint: &str,
    icon: fn(&egui::Painter, Rect, Color32),
) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, ROW_H), Sense::click());
    let hot = resp.hovered();
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.painter().text(
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.0),
        if hot { lighten(label_col) } else { label_col },
    );
    let icon_r = Rect::from_center_size(Pos2::new(rect.right() - 12.0, rect.center().y), Vec2::new(20.0, 20.0));
    icon(ui.painter(), icon_r, Color32::from_rgba_unmultiplied(255, 255, 255, 190));
    if !hint.is_empty() {
        ui.painter().text(
            Pos2::new(rect.right() - 30.0, rect.center().y),
            Align2::RIGHT_CENTER,
            hint,
            FontId::proportional(12.5),
            Color32::from_rgba_unmultiplied(255, 255, 255, 140),
        );
    }
    hairline(ui, rect);
    resp.clicked()
}

/// Hover feedback without any box: the text just gets brighter.
fn lighten(c: Color32) -> Color32 {
    let up = |v: u8| v.saturating_add(40);
    Color32::from_rgb(up(c.r()), up(c.g()), up(c.b()))
}

pub(crate) fn text_btn(ui: &mut egui::Ui, text: &str, col: Color32) -> bool {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(12.5), col);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(4.0, 6.0), Sense::click());
    let c = if resp.hovered() { lighten(col) } else { col };
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(12.5), c);
    resp.clicked()
}

/// Arrow leaving a baseline (open in browser).
fn draw_external_arrow(p: &egui::Painter, r: Rect, col: Color32) {
    let c = r.center();
    let st = Stroke::new(1.5_f32, col);
    let tip = Pos2::new(c.x + 6.0, c.y - 5.0);
    let knee = Pos2::new(c.x - 1.0, c.y + 4.0);
    p.line_segment([Pos2::new(c.x - 8.0, c.y + 4.0), knee], st);
    p.line_segment([knee, tip], st);
    p.line_segment([tip, Pos2::new(tip.x - 5.0, tip.y + 0.5)], st);
    p.line_segment([tip, Pos2::new(tip.x - 0.5, tip.y + 5.0)], st);
}

fn bytes(b: u64) -> String {
    ai::fmt_bytes_short(b)
}

impl StreamdApp {
    pub(crate) fn settings_screen(&mut self, ctx: &egui::Context) {
        self.updater.check_once();
        if self.settings_t <= 0.02 {
            self.cast_scanned = false;
            self.hub.loaded = false;
            return;
        }
        self.poll_storage(ctx);
        if self.storage.is_none() && self.storage_rx.is_none() {
            self.refresh_storage();
        }
        let sa = smoothstep(self.settings_t);
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        if self.settings_page_t < 1.0 {
            self.settings_page_t = (self.settings_page_t + dt / 0.22).min(1.0);
            ctx.request_repaint();
        }
        let pe = 0.35 + 0.65 * smoothstep(self.settings_page_t);
        let pk_a = smoothstep(self.picker_t);
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("settings_screen"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                ui.set_clip_rect(screen);
                paint_frosted(ui.painter(), &self.blur, screen, [0.035, 0.035, 0.045, 0.86], sa, false);
                // Swallow clicks so nothing behind the overlay reacts.
                let _ = ui.interact(screen, egui::Id::new("settings_shield"), Sense::click_and_drag());
                ui.set_opacity(sa);

                let width = (screen.width() - 80.0).min(900.0);
                let left = screen.center().x - width / 2.0;
                let top = screen.top() + 88.0;
                let bottom = screen.bottom() - 48.0;
                let side_w = 190.0;
                let side = Rect::from_min_max(Pos2::new(left, top), Pos2::new(left + side_w, bottom));
                let body = Rect::from_min_max(
                    Pos2::new(left + side_w + 48.0, top),
                    Pos2::new(left + width, bottom),
                );

                // Sidebar
                ui.scope_builder(egui::UiBuilder::new().max_rect(side), |ui| {
                    ui.label(egui::RichText::new("Settings").size(22.0).color(Color32::WHITE));
                    ui.add_space(14.0);
                    for page in SettingsPage::ALL {
                        let active = self.settings_page == page;
                        let (r, resp) = ui.allocate_exact_size(Vec2::new(side_w, 32.0), Sense::click());
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        ui.painter().text(
                            Pos2::new(r.left(), r.center().y),
                            Align2::LEFT_CENTER,
                            page.title(),
                            FontId::proportional(14.0),
                            if active {
                                Color32::WHITE
                            } else if resp.hovered() {
                                Color32::from_gray(215)
                            } else {
                                Color32::from_gray(125)
                            },
                        );
                        if page == SettingsPage::About
                            && matches!(self.updater.state(), update::UpdateState::Available(_) | update::UpdateState::Ready)
                        {
                            let w = ui.painter().layout_no_wrap(page.title().to_owned(), FontId::proportional(14.0), Color32::WHITE).size().x;
                            ui.painter().rect_filled(
                                Rect::from_center_size(Pos2::new(r.left() + w + 12.0, r.center().y), Vec2::splat(7.0)),
                                CornerRadius::ZERO,
                                Color32::from_rgb(112, 214, 124),
                            );
                        }
                        if resp.clicked() && self.settings_page != page {
                            self.settings_page = page;
                            self.settings_page_t = 0.0;
                            self.color_picker_target = None;
                            if page == SettingsPage::Storage {
                                self.refresh_storage();
                            }
                            if page == SettingsPage::AiFeatures {
                                self.hub.loaded = false;
                            }
                        }
                    }
                });

                // Close
                let close_r = Rect::from_center_size(
                    Pos2::new(left + width - 12.0, top - 28.0),
                    Vec2::new(28.0, 28.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(close_r), |ui| {
                    if icon_btn(ui, Vec2::new(28.0, 28.0), draw_close_x_small)
                        .on_hover_text("Close (Esc)")
                        .clicked()
                    {
                        self.settings_open = false;
                        self.color_picker_target = None;
                    }
                });

                // Body: a plain fade when the page changes (no sliding).
                ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                    ui.set_opacity(sa * pe);
                    ui.label(
                        egui::RichText::new(self.settings_page.title())
                            .size(22.0)
                            .color(Color32::WHITE),
                    );
                    ui.add_space(6.0);
                    let mut scroll = egui::ScrollArea::vertical()
                        .id_salt(self.settings_page as u8)
                        .auto_shrink([false, false]);
                    if self.settings_page_t < 0.1 {
                        scroll = scroll.vertical_scroll_offset(0.0);
                    }
                    scroll.show(ui, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
                            ui.set_width(body.width() - 12.0);
                            match self.settings_page {
                                SettingsPage::Personalisation => self.page_personalisation(ui, ctx, sa, pk_a),
                                SettingsPage::Profile => self.page_profile(ui, ctx),
                                SettingsPage::Casting => self.page_casting(ui, ctx),
                                SettingsPage::WatchTogether => self.page_watch(ui, ctx),
                                SettingsPage::AiFeatures => self.ai_page(ctx, ui),
                                SettingsPage::Storage => self.page_storage(ui, ctx),
                                SettingsPage::Privacy => self.page_privacy(ui, ctx),
                                SettingsPage::About => self.page_about(ui, ctx),
                            }
                        });
                });
            });
    }

    fn page_personalisation(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, sa: f32, pk_a: f32) {
        section(ui, "Surfaces");
        for is_bg in [true, false] {
            let label = if is_bg { "Background" } else { "Card Wallpaper" };
            row(ui, label, Color32::WHITE, |ui| {
                let set = if is_bg { self.bg_surface.is_set() } else { self.card_surface.is_set() };
                if set && icon_btn(ui, Vec2::new(22.0, 22.0), draw_close_x_small).on_hover_text("Reset").clicked() {
                    if is_bg {
                        self.bg_surface = SurfaceMedia::none();
                    } else {
                        self.card_surface = SurfaceMedia::none();
                    }
                    if self.color_picker_target == Some(is_bg) {
                        self.color_picker_target = None;
                    }
                }
                if icon_btn(ui, Vec2::new(24.0, 24.0), draw_folder_small).on_hover_text("Choose media").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_file() {
                        if is_bg {
                            self.bg_surface.solid = None;
                        } else {
                            self.card_surface.solid = None;
                        }
                        self.load_surface_async(p, is_bg, ctx);
                    }
                }
                if icon_btn(ui, Vec2::new(24.0, 24.0), draw_palette_small).on_hover_text("Pick color").clicked() {
                    if self.color_picker_target == Some(is_bg) {
                        self.color_picker_target = None;
                    } else {
                        let cur = if is_bg {
                            self.bg_surface.solid.unwrap_or(BG)
                        } else {
                            self.card_surface.solid.unwrap_or(CARD_PAPER)
                        };
                        let (h, s, v) = rgb_to_hsv(cur);
                        self.picker_h = h;
                        self.picker_s = s;
                        self.picker_v = v;
                        self.picker_hex = format!("#{:02X}{:02X}{:02X}", cur.r(), cur.g(), cur.b());
                        self.color_picker_target = Some(is_bg);
                    }
                }
            });
            if self.color_picker_visual == Some(is_bg) {
                ui.add_space(6.0);
                let row_w = ui.available_width().min(420.0);
                self.picker_block(ui, row_w, sa, pk_a);
                ui.add_space(6.0);
            }
        }
        section(ui, "Layout");
        if toggle_row(ui, "Show as a grid", self.grid_mode, true) {
            self.grid_mode = !self.grid_mode;
            grid::save_mode(self.grid_mode);
        }
        section(ui, "Saving");
        let audio = crate::offline::audio_only();
        row(ui, "Save for offline as", Color32::WHITE, |ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            if text_btn(ui, "Audio only", if audio { Color32::WHITE } else { Color32::from_gray(130) }) {
                crate::offline::set_audio_only(true);
            }
            if text_btn(ui, "Video", if audio { Color32::from_gray(130) } else { Color32::WHITE }) {
                crate::offline::set_audio_only(false);
            }
        });
        caption(ui, "Used by Save Offline while watching. Live streams can't be saved, and direct files are saved as they are.");
        section(ui, "Reflections");
        if toggle_row(ui, "Reflections", self.show_reflections, true) {
            self.show_reflections = !self.show_reflections;
        }
        if toggle_row(ui, "Soft reflection edges", self.soft_reflection_edges, self.show_reflections) {
            self.soft_reflection_edges = !self.soft_reflection_edges;
        }
    }

    fn picker_block(&mut self, ui: &mut egui::Ui, row_w: f32, sa: f32, pk_a: f32) {
    // Smoothly morphing HSV Gradient + Hex Color Picker
    if pk_a > 0.02 {
        if let Some(is_bg) = self.color_picker_visual {
            let pk_h = 108.0 * pk_a;
            let (pk_rect, _) =
                ui.allocate_exact_size(Vec2::new(row_w, pk_h), Sense::hover());
            ui.scope_builder(egui::UiBuilder::new().max_rect(pk_rect), |ui| {
                ui.set_clip_rect(pk_rect);
                ui.set_opacity(sa * pk_a);
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                let mut changed = false;
                // 1. Full-spectrum rainbow Hue bar
                let hue_stops = [
                    Color32::from_rgb(255, 0, 0),
                    Color32::from_rgb(255, 255, 0),
                    Color32::from_rgb(0, 255, 0),
                    Color32::from_rgb(0, 255, 255),
                    Color32::from_rgb(0, 0, 255),
                    Color32::from_rgb(255, 0, 255),
                    Color32::from_rgb(255, 0, 0),
                ];
                if let Some(h) = color_gradient_bar(
                    ui,
                    row_w,
                    self.picker_h,
                    0.0,
                    1.0,
                    &hue_stops,
                ) {
                    self.picker_h = h;
                    changed = true;
                }
                // 2. Saturation bar (gray -> pure hue)
                let sat_lo =
                    hsv_to_rgb(self.picker_h, 0.0, self.picker_v.max(0.25));
                let sat_hi =
                    hsv_to_rgb(self.picker_h, 1.0, self.picker_v.max(0.25));
                if let Some(s) = color_gradient_bar(
                    ui,
                    row_w,
                    self.picker_s,
                    0.0,
                    1.0,
                    &[sat_lo, sat_hi],
                ) {
                    self.picker_s = s;
                    changed = true;
                }
                // 3. Brightness / Value bar (black -> full color)
                let val_hi = hsv_to_rgb(self.picker_h, self.picker_s, 1.0);
                if let Some(v) = color_gradient_bar(
                    ui,
                    row_w,
                    self.picker_v,
                    0.02,
                    1.0,
                    &[Color32::BLACK, val_hi],
                ) {
                    self.picker_v = v;
                    changed = true;
                }
                let mut col =
                    hsv_to_rgb(self.picker_h, self.picker_s, self.picker_v);
                if changed {
                    self.picker_hex = format!(
                        "#{:02X}{:02X}{:02X}",
                        col.r(),
                        col.g(),
                        col.b()
                    );
                }
                // 4. Live swatch + editable #RRGGBB hex input
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let (sw_r, _) = ui.allocate_exact_size(
                        Vec2::new(22.0, 22.0),
                        Sense::hover(),
                    );
                    ui.painter().rect_filled(sw_r, CornerRadius::ZERO, col);
                    let hex_w = row_w - 30.0;
                    let hex_r = Rect::from_min_size(
                        ui.cursor().min,
                        Vec2::new(hex_w, 22.0),
                    );
                    ui.painter().rect_filled(
                        hex_r,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 16),
                    );
                    let hex_resp = ui.add_sized(
                        Vec2::new(hex_w, 22.0),
                        egui::TextEdit::singleline(&mut self.picker_hex)
                            .hint_text("#RRGGBB")
                            .font(FontId::proportional(12.0))
                            .frame(false)
                            .margin(Margin::symmetric(8, 3)),
                    );
                    if hex_resp.changed() {
                        if let Some(parsed) = parse_hex_color(&self.picker_hex)
                        {
                            let (h, s, v) = rgb_to_hsv(parsed);
                            self.picker_h = h;
                            self.picker_s = s;
                            self.picker_v = v;
                            col = parsed;
                            changed = true;
                        }
                    }
                });
                if changed && self.color_picker_target.is_some() {
                    if is_bg {
                        self.bg_surface.frames.clear();
                        self.bg_surface.solid = Some(col);
                    } else {
                        self.card_surface.frames.clear();
                        self.card_surface.solid = Some(col);
                    }
                }
            });
        }
    }

    }

    fn page_casting(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let has_video = self.session.is_some();
        if !has_video {
            self.cast_screen_mode = true;
        }
        section(ui, "Show on a TV");
        if !self.cast_msg.is_empty() {
            let m = self.cast_msg.clone();
            ui.label(egui::RichText::new(m).size(12.5).color(Color32::from_rgb(255, 140, 120)));
            ui.add_space(4.0);
        }

        if self.cast_mirror_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
            let mut cancel = false;
            row(ui, "Connecting…", Color32::WHITE, |ui| {
                cancel = text_btn(ui, "Cancel", Color32::from_gray(200));
            });
            if cancel {
                self.stop_cast_out();
            }
        } else if let Some(out) = &self.cast_out {
            let mirroring = self.cast_mirror.is_some();
            let label = format!("{} {}", if mirroring { "Showing your screen on" } else { "Playing on" }, out.device.name);
            let (mut stop, mut pause, mut resume) = (false, false, false);
            row(ui, &label, Color32::WHITE, |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                stop = text_btn(ui, "Stop", Color32::from_rgb(255, 125, 115));
                if !mirroring {
                    resume = text_btn(ui, "Resume", Color32::from_gray(210));
                    pause = text_btn(ui, "Pause", Color32::from_gray(210));
                }
            });
            if let Some(e) = out.error() {
                ui.label(egui::RichText::new(e).size(12.5).color(Color32::from_rgb(255, 140, 120)));
            }
            if mirroring {
                caption(ui, "The TV is a few seconds behind, and there is no sound.");
            }
            if pause {
                out.send(cast_send::SendCmd::Pause);
            }
            if resume {
                out.send(cast_send::SendCmd::Resume);
            }
            if stop {
                self.stop_cast_out();
            }
        } else {
            if has_video {
                row(ui, "Send", Color32::WHITE, |ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    let (v, sc) = if self.cast_screen_mode {
                        (Color32::from_gray(120), Color32::WHITE)
                    } else {
                        (Color32::WHITE, Color32::from_gray(120))
                    };
                    if text_btn(ui, "Entire screen", sc) {
                        self.cast_screen_mode = true;
                    }
                    if text_btn(ui, "This video", v) {
                        self.cast_screen_mode = false;
                    }
                });
            }
            let mut chosen = None;
            for d in &self.cast_devices {
                if link_row(ui, &d.name, Color32::WHITE, d.protocol(), draw_chevron_right) {
                    chosen = Some(d.clone());
                }
            }
            if self.cast_scan.is_some() {
                ctx.request_repaint_after(Duration::from_millis(200));
                row(ui, "Looking for TVs…", Color32::from_gray(170), |_| {});
            } else {
                let label = if self.cast_scanned { "Search again" } else { "Search for TVs" };
                let hint = if self.cast_scanned { "" } else { "On your Wi-Fi" };
                if link_row(ui, label, Color32::WHITE, hint, draw_chevron_right) {
                    self.open_cast_picker();
                }
                if self.cast_scanned && self.cast_devices.is_empty() {
                    caption(ui, "No TVs found. Make sure the TV is on and on the same Wi-Fi.");
                }
            }
            if let Some(d) = chosen {
                if self.cast_screen_mode {
                    self.start_mirror_out(d);
                } else {
                    self.start_cast_out(d);
                }
            }
        }

        section(ui, "Let other devices cast here");
        let on = self.cast.is_some();
        if toggle_row(ui, "Receive casts", on, true) {
            self.toggle_cast();
        }
        if let Some(c) = &self.cast {
            let (addr, code) = (c.address.trim_start_matches("http://").to_string(), c.code.clone());
            row(ui, "Address", Color32::WHITE, |ui| value(ui, &addr));
            row(ui, "Code", Color32::WHITE, |ui| value(ui, &code));
            caption(ui, "In a casting app such as BubbleUPnP or VLC, pick “streamd”.");
        }
    }

    pub(crate) fn refresh_storage(&mut self) {
        fn walk(items: &[LibraryItem], out: &mut Vec<(String, PathBuf)>) {
            for it in items {
                if it.is_local && it.kind != MediaKind::Folder {
                    out.push((it.name.clone(), PathBuf::from(&it.source)));
                }
                walk(&it.children, out);
            }
        }
        let mut files = Vec::new();
        walk(&self.library, &mut files);
        let (tx, rx) = mpsc::channel();
        self.storage_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(scan_storage(files));
        });
    }

    fn poll_storage(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.storage_rx {
            match rx.try_recv() {
                Ok(r) => {
                    self.storage = Some(r);
                    self.storage_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(150)),
                Err(mpsc::TryRecvError::Disconnected) => self.storage_rx = None,
            }
        }
    }

    fn page_privacy(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        section(ui, "Encryption");
        let working = crate::secure::progress();
        if toggle_row(ui, "Encrypt everything streamd stores", crate::secure::enabled(), working.is_none()) {
            crate::secure::set_enabled(!crate::secure::enabled());
        }
        hairline_below(ui);
        if let Some((done, total)) = working {
            caption(ui, &format!("{} {done} of {total}", if crate::secure::enabled() { "Encrypting" } else { "Decrypting" }));
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        section(ui, "Lock");
        self.passphrase_rows(ui, ctx);
        section(ui, "Locked folders");
        let relock = crate::vault_ui::relock_on_leave();
        if toggle_row(ui, "Lock a folder when I leave it", relock, true) {
            crate::vault_ui::set_relock_on_leave(!relock);
            if !relock {
                // Turning it on locks anything left open right away.
                self.vault_housekeeping();
            }
        }
        hairline_below(ui);
        caption(ui, if relock {
            "A locked folder closes as soon as you go back out of it."
        } else {
            "Folders you open stay open until you choose Lock now, or quit or restart streamd."
        });
    }

    fn page_storage(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        let Some(rep) = self.storage.clone() else {
            caption(ui, "Measuring…");
            return;
        };
        let total: u64 = rep.categories.iter().map(|c| c.1).sum();
        let idle = self.session.is_none() && self.opening.is_none();
        let dubbing = self.ai.pipeline_rx.is_some();
        let can_clear = |cat: &Cat| match cat {
            Cat::Cache | Cat::Thumbs => idle,
            Cat::Work => !dubbing,
            _ => false,
        };
        let reclaimable: u64 = rep.categories.iter().filter(|c| can_clear(&c.0)).map(|c| c.1).sum();

        // Total on the left, the one-tap cleanup on the right.
        let w = ui.available_width();
        let (head, _) = ui.allocate_exact_size(Vec2::new(w, 66.0), Sense::hover());
        ui.painter().text(Pos2::new(head.left(), head.top() + 26.0), Align2::LEFT_CENTER, bytes(total), FontId::proportional(30.0), Color32::WHITE);
        ui.painter().text(Pos2::new(head.left(), head.top() + 54.0), Align2::LEFT_CENTER, "used by streamd", FontId::proportional(12.5), Color32::from_rgba_unmultiplied(255, 255, 255, 130));
        let mut clear_temp = false;
        place(ui, Rect::from_min_size(head.min, Vec2::new(w, 40.0)), Layout::right_to_left(Align::Center), |ui| {
            if reclaimable > 0 {
                clear_temp = text_btn(ui, &format!("Clear temporary files  ·  {}", bytes(reclaimable)), Color32::WHITE);
            } else {
                ui.label(egui::RichText::new("No temporary files to clear").size(12.5).color(Color32::from_gray(110)));
            }
        });

        // One coloured bar. Tiny categories still keep a visible sliver.
        let (bar, _) = ui.allocate_exact_size(Vec2::new(w, 12.0), Sense::hover());
        ui.painter().rect_filled(bar, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(255, 255, 255, 14));
        if total > 0 {
            let live: Vec<_> = rep.categories.iter().filter(|c| c.1 > 0).collect();
            let gap = 2.0;
            let usable = bar.width() - gap * live.len().saturating_sub(1) as f32;
            let min_w = 5.0;
            let frac = |c: &&(Cat, u64, Option<PathBuf>)| usable * c.1 as f32 / total as f32;
            let tiny = live.iter().filter(|c| frac(c) < min_w).count() as f32;
            let big_sum: f32 = live.iter().filter(|c| frac(c) >= min_w).map(|c| c.1 as f32).sum();
            let room = usable - tiny * min_w;
            let mut x = bar.left();
            for c in &live {
                let cw = if frac(c) < min_w { min_w } else { room * c.1 as f32 / big_sum };
                ui.painter().rect_filled(Rect::from_min_size(Pos2::new(x, bar.top()), Vec2::new(cw, bar.height())), CornerRadius::ZERO, c.0.color());
                x += cw + gap;
            }
            if let Some(top) = live.first() {
                let pct = (top.1 as f64 / total as f64 * 100.0).round();
                if pct >= 60.0 {
                    caption(ui, &format!("{} take up {pct:.0}% of this.", top.0.name()));
                }
            }
        }
        ui.add_space(10.0);

        let mut clear: Option<PathBuf> = None;
        let (mut manage_models, mut clear_library) = (false, false);
        for (cat, size, path) in &rep.categories {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 62.0), Sense::hover());
            ui.painter().rect_filled(Rect::from_min_size(Pos2::new(rect.left(), rect.top() + 15.0), Vec2::splat(10.0)), CornerRadius::ZERO, cat.color());
            ui.painter().text(Pos2::new(rect.left() + 22.0, rect.top() + 20.0), Align2::LEFT_CENTER, cat.name(), FontId::proportional(14.0), Color32::WHITE);
            ui.painter().text(Pos2::new(rect.left() + 22.0, rect.top() + 43.0), Align2::LEFT_CENTER, cat.blurb(), FontId::proportional(12.0), Color32::from_rgba_unmultiplied(255, 255, 255, 115));
            let right = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.top() + 40.0));
            place(ui, right, Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(16.0, 0.0);
                ui.label(egui::RichText::new(bytes(*size)).size(14.0).color(Color32::WHITE));
                match cat {
                    Cat::Models => manage_models = text_btn(ui, "Manage", Color32::from_gray(210)),
                    Cat::Library => clear_library = text_btn(ui, "Clear", Color32::from_gray(210)),
                    _ if *size > 0 && can_clear(cat) => {
                        if text_btn(ui, "Clear", Color32::from_gray(210)) {
                            clear = path.clone();
                        }
                    }
                    _ => {}
                }
            });
            hairline(ui, rect);
        }
        if !idle {
            caption(ui, "Close the open video to clear the streaming cache and thumbnails.");
        }
        if dubbing {
            caption(ui, "A dub is running, so its working files can't be cleared yet.");
        }

        if manage_models {
            self.settings_page = SettingsPage::AiFeatures;
            self.settings_page_t = 0.0;
            self.hub.loaded = false;
        }
        if clear_library {
            self.settings_open = false;
            self.clear_confirm_since = Some(Instant::now());
            self.clear_confirm_clicks = 0;
        }
        let mut to_clear: Vec<PathBuf> = clear.into_iter().collect();
        if clear_temp {
            to_clear = rep.categories.iter().filter(|c| can_clear(&c.0)).filter_map(|c| c.2.clone()).collect();
        }
        if !to_clear.is_empty() {
            for p in to_clear {
                let _ = std::fs::remove_dir_all(&p);
                let _ = std::fs::create_dir_all(&p);
            }
            self.refresh_storage();
        }
    }

    fn page_about(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use update::UpdateState as U;
        section(ui, "streamd");
        row(ui, "Created by", Color32::WHITE, |ui| value(ui, "Humaira Ambreen"));
        row(ui, "Version", Color32::WHITE, |ui| value(ui, &update::current_version()));
        if link_row(ui, "GitHub repository", Color32::WHITE, "", draw_external_arrow) {
            ctx.open_url(egui::OpenUrl::new_tab("https://github.com/humairaambreen/streamd"));
        }

        if crate::assoc::needed() {
            section(ui, "File types");
            if link_row(ui, "Open .streamd, .torrent and magnet links with streamd", Color32::WHITE, "", draw_chevron_right) {
                crate::assoc::register();
            }
            if let Some(msg) = crate::assoc::last_result() {
                caption(ui, &msg);
            }
        }

        section(ui, "Updates");
        let st = self.updater.state();
        match st {
            U::Idle | U::UpToDate => {
                let hint = if st == U::UpToDate { "You have the latest version" } else { "" };
                if link_row(ui, "Check for updates", Color32::WHITE, hint, draw_chevron_right) {
                    self.updater.check();
                }
            }
            U::Checking => {
                ctx.request_repaint_after(Duration::from_millis(150));
                row(ui, "Checking for updates…", Color32::from_gray(190), |_| {});
            }
            U::Available(rel) => {
                row(ui, &format!("Version {} is available", rel.version), Color32::WHITE, |_| {});
                if !rel.notes.is_empty() {
                    caption(ui, &rel.notes);
                }
                match &rel.asset {
                    Some(a) => {
                        if link_row(ui, "Download and install", Color32::WHITE, &bytes(a.size), draw_chevron_right) {
                            self.updater.install();
                        }
                    }
                    None => {
                        caption(ui, "There is no automatic download for this computer yet.");
                    }
                }
                if link_row(ui, "View on GitHub", Color32::from_gray(190), "", draw_external_arrow) {
                    ctx.open_url(egui::OpenUrl::new_tab(rel.page.clone()));
                }
            }
            U::Downloading { got, total } => {
                ctx.request_repaint_after(Duration::from_millis(100));
                let pct = if total > 0 { got as f64 / total as f64 * 100.0 } else { 0.0 };
                let mut cancel = false;
                row(ui, &format!("Downloading…  {pct:.0}%"), Color32::WHITE, |ui| {
                    cancel = text_btn(ui, "Cancel", Color32::from_gray(200));
                });
                if cancel {
                    self.updater.cancel();
                }
            }
            U::Installing => {
                ctx.request_repaint_after(Duration::from_millis(150));
                row(ui, "Installing…", Color32::WHITE, |_| {});
            }
            U::Ready => {
                row(ui, "Update installed", Color32::WHITE, |_| {});
                if link_row(ui, "Restart streamd", Color32::WHITE, "", draw_chevron_right) {
                    self.save_library();
                    update::restart();
                }
            }
            U::Failed(msg) => {
                ui.label(egui::RichText::new(msg).size(12.5).color(Color32::from_rgb(255, 140, 120)));
                ui.add_space(4.0);
                if link_row(ui, "Try again", Color32::WHITE, "", draw_chevron_right) {
                    self.updater.check();
                }
            }
        }
    }
}

/// A thin rule under the row just drawn, like the other settings rows.
fn hairline_below(ui: &mut egui::Ui) {
    let r = ui.min_rect();
    hairline(ui, Rect::from_min_max(Pos2::new(r.left(), r.bottom() - 1.0), Pos2::new(r.right(), r.bottom())));
}
