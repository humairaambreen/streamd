//! Grid layout for the home screen: every item, folders included, as a tile in a scrolling grid.

use crate::*;

const HOME_BG: Color32 = Color32::from_rgb(14, 14, 15);
const INK: Color32 = Color32::from_rgb(20, 20, 22);
const TILE_EMPTY: Color32 = Color32::from_rgb(37, 37, 40);

fn mode_path() -> PathBuf {
    library_state_path().with_file_name("layout")
}

pub(crate) fn load_mode() -> bool {
    std::fs::read_to_string(mode_path()).map_or(false, |s| s.trim() == "grid")
}

pub(crate) fn save_mode(grid: bool) {
    let _ = std::fs::write(mode_path(), if grid { "grid" } else { "carousel" });
}

/// What the user did in the grid this frame. `draw_home` handles these the same way it handles
/// the carousel's actions.
#[derive(Default)]
pub(crate) struct GridActions {
    pub open: Option<(LibraryItem, bool, bool)>,
    /// Where the opened tile sits on screen, so the player can grow out of it.
    pub open_rect: Option<Rect>,
    pub enter: Option<usize>,
    pub pick: bool,
    pub add_home: Option<LibraryItem>,
    pub reveal: Option<String>,
    pub remove: Option<usize>,
    /// A locked-folder action: (what, library index). See `vault_req` in `draw_home`.
    pub vault: Option<(u8, usize)>,
}

fn clip(ui: &egui::Ui, text: &str, size: f32, max_w: f32) -> String {
    let font = FontId::proportional(size);
    let width = |s: &str| ui.painter().layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE).size().x;
    if width(text) <= max_w {
        return text.to_owned();
    }
    let mut s: String = text.chars().collect();
    while !s.is_empty() && width(&format!("{s}…")) > max_w {
        s.pop();
    }
    format!("{}…", s.trim_end())
}

fn menu_item(ui: &mut egui::Ui, text: &str, col: Color32) -> bool {
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(13.0).color(col))
            .frame(false)
            .min_size(Vec2::new(150.0, 26.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

impl StreamdApp {
    pub(crate) fn draw_grid(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        items: &[LibraryItem],
        in_search: bool,
        in_folder: Option<usize>,
        interactive: bool,
    ) -> GridActions {
        let mut act = GridActions::default();
        let root = !in_search && in_folder.is_none();
        let settings_up = self.settings_open || self.settings_t > 0.02;
        let ctx = ui.ctx().clone();
        let mut top = rect.top() + if in_folder.is_some() { 64.0 } else { 24.0 };

        // The "paste a link or open a file" bar, in the same look as the carousel's first card.
        if root {
            let bw = (rect.width() - 80.0).min(640.0);
            let bar = Rect::from_min_size(Pos2::new(rect.center().x - bw / 2.0, top), Vec2::new(bw, 44.0));
            let plus = Rect::from_min_size(Pos2::new(bar.right() - 44.0, bar.top()), Vec2::splat(44.0));
            ui.painter().rect_filled(bar, CornerRadius::ZERO, Color32::WHITE);
            let input = Rect::from_min_max(bar.min, Pos2::new(plus.left(), bar.bottom()));
            if !interactive {
                ui.painter().text(
                    Pos2::new(bar.left() + 14.0, bar.center().y),
                    Align2::LEFT_CENTER,
                    "Paste a link or open a file",
                    FontId::proportional(14.0),
                    Color32::from_gray(110),
                );
            }
            if interactive {
            ui.scope_builder(egui::UiBuilder::new().max_rect(input), |ui| {
                ui.visuals_mut().override_text_color = Some(INK);
                ui.visuals_mut().selection.bg_fill = Color32::from_rgba_unmultiplied(77, 148, 255, 70);
                let te = egui::TextEdit::singleline(&mut self.url)
                    .hint_text(egui::RichText::new("Paste a link or open a file").color(Color32::from_gray(110)))
                    .font(FontId::proportional(14.0))
                    .frame(false)
                    .margin(Margin::symmetric(14, 12))
                    .desired_width(input.width());
                let resp = ui.add_sized(input.size(), te);
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    self.grid_origin = None;
                    self.start_open_url();
                }
            });
            }
            let resp = if interactive {
                ui.interact(plus, egui::Id::new("grid_plus"), Sense::click())
            } else {
                ui.interact(plus, egui::Id::new("grid_plus_static"), Sense::hover())
            };
            ui.painter().rect_filled(plus, CornerRadius::ZERO, Color32::from_gray(52));
            if self.url.trim().is_empty() {
                let (c, arm) = (plus.center(), 7.0);
                let st = Stroke::new(2.0_f32, Color32::WHITE);
                ui.painter().line_segment([Pos2::new(c.x, c.y - arm), Pos2::new(c.x, c.y + arm)], st);
                ui.painter().line_segment([Pos2::new(c.x - arm, c.y), Pos2::new(c.x + arm, c.y)], st);
            } else {
                draw_play(ui.painter(), plus, Color32::WHITE);
            }
            if interactive && resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                if self.url.trim().is_empty() {
                    act.pick = true;
                } else {
                    self.grid_origin = None;
                    self.start_open_url();
                }
            }
            top = bar.bottom() + 10.0;
            for msg in [self.mpv_err.clone(), (!self.err_msg.is_empty()).then(|| self.err_msg.clone())].into_iter().flatten() {
                ui.painter().text(
                    Pos2::new(bar.left(), top),
                    Align2::LEFT_TOP,
                    msg,
                    FontId::proportional(12.5),
                    Color32::from_gray(210),
                );
                top += 18.0;
            }
            top += 14.0;
        }

        // Tile sizes
        let margin = 40.0;
        let gap = 24.0;
        let avail = (rect.width() - 2.0 * margin).max(200.0);
        let cols = (((avail + gap) / (230.0 + gap)).floor() as usize).max(2);
        let cell_w = (avail - gap * (cols as f32 - 1.0)) / cols as f32;
        let thumb_h = cell_w * 9.0 / 16.0;
        let cell_h = thumb_h + 46.0;
        let pitch = cell_h + gap;
        let rows = items.len().div_ceil(cols);
        let area = Rect::from_min_max(Pos2::new(rect.left(), top), rect.max);
        let mut visible = (0usize, 0usize);

        // Arrow keys move an active tile that looks exactly like a hovered one; Enter opens it.
        let mut scroll_to: Option<usize> = None;
        let mut enter_pressed = false;
        if interactive && !items.is_empty() {
            let ptr = ctx.input(|i| i.pointer.hover_pos());
            if ptr != self.grid_last_ptr {
                if self.grid_last_ptr.is_some() {
                    self.grid_kb = false;
                }
                self.grid_last_ptr = ptr;
            }
            if !settings_up && !ctx.wants_keyboard_input() {
                let (l, r, u, d, e) = ctx.input(|i| {
                    (
                        i.key_pressed(Key::ArrowLeft),
                        i.key_pressed(Key::ArrowRight),
                        i.key_pressed(Key::ArrowUp),
                        i.key_pressed(Key::ArrowDown),
                        i.key_pressed(Key::Enter),
                    )
                });
                let last = items.len() - 1;
                if l || r || u || d {
                    let next = match self.grid_sel.filter(|s| *s <= last) {
                        None => 0,
                        Some(s) => {
                            if l {
                                s.saturating_sub(1)
                            } else if r {
                                (s + 1).min(last)
                            } else if u {
                                if s >= cols { s - cols } else { s }
                            } else if s + cols <= last {
                                s + cols
                            } else {
                                s
                            }
                        }
                    };
                    self.grid_sel = Some(next);
                    self.grid_kb = true;
                    scroll_to = Some(next);
                    ctx.request_repaint();
                }
                enter_pressed = e && self.grid_kb && self.grid_sel.is_some();
            }
        }
        let (sel_now, kb_now) = (self.grid_sel, self.grid_kb);
        let mut hovered_idx: Option<usize> = None;
        let mut scroll_y = self.grid_scroll;
        let static_offset = self.grid_scroll;

        ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
            let mut sa = egui::ScrollArea::vertical()
                .id_salt("home_grid")
                .auto_shrink([false, false])
                .enable_scrolling(interactive && !settings_up);
            if !interactive {
                sa = sa.vertical_scroll_offset(static_offset);
            }
            sa.show_viewport(ui, |ui, vp| {
                    scroll_y = vp.min.y;
                    let (content, _) = ui.allocate_exact_size(
                        Vec2::new(area.width(), rows as f32 * pitch + 70.0),
                        Sense::hover(),
                    );
                    let tile_pos = |i: usize| {
                        Pos2::new(
                            content.left() + margin + (i % cols) as f32 * (cell_w + gap),
                            content.top() + 12.0 + (i / cols) as f32 * pitch,
                        )
                    };
                    if let Some(s) = scroll_to {
                        ui.scroll_to_rect(Rect::from_min_size(tile_pos(s), Vec2::new(cell_w, cell_h)).expand(14.0), None);
                    }
                    if enter_pressed {
                        if let Some(s) = sel_now.filter(|s| *s < items.len()) {
                            let it = &items[s];
                            if it.kind == MediaKind::Folder {
                                if !in_search {
                                    act.enter = Some(s);
                                }
                            } else {
                                act.open = Some((it.clone(), false, false));
                                act.open_rect = Some(Rect::from_min_size(tile_pos(s), Vec2::new(cell_w, thumb_h)));
                            }
                        }
                    }
                    let row_lo = (vp.min.y / pitch).floor().max(0.0) as usize;
                    let row_hi = ((vp.max.y / pitch).ceil() as usize + 1).min(rows);
                    visible = (row_lo * cols, row_hi * cols);
                    for i in (row_lo * cols)..(row_hi * cols).min(items.len()) {
                        let it = &items[i];
                        let (row, col) = (i / cols, i % cols);
                        let pos = Pos2::new(
                            content.left() + margin + col as f32 * (cell_w + gap),
                            content.top() + 12.0 + row as f32 * pitch,
                        );
                        let thumb = Rect::from_min_size(pos, Vec2::new(cell_w, thumb_h));
                        let cell = Rect::from_min_size(pos, Vec2::new(cell_w, cell_h));
                        let resp = if interactive {
                            ui.interact(cell, egui::Id::new(("grid_cell", i)), Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                        } else {
                            ui.interact(cell, egui::Id::new(("grid_cell_static", i)), Sense::hover())
                        };
                        if interactive && resp.hovered() {
                            hovered_idx = Some(i);
                        }
                        let hot = interactive && (resp.hovered() || (kb_now && sel_now == Some(i)));
                        let is_folder = it.kind == MediaKind::Folder;
                        let p = ui.painter();
                        // A locked folder never shows a picture, whatever else may have been stored for it.
                        let vault_id = if is_folder { vault_ui::folder_id(&it.source) } else { None };
                        let tex = if vault_id.is_some() {
                            None
                        } else if is_folder {
                            it.poster_thumb.as_ref().or(it.resume_thumb.as_ref())
                        } else {
                            it.resume_thumb.as_ref().or(it.poster_thumb.as_ref())
                        };
                        p.rect_filled(thumb, CornerRadius::ZERO, TILE_EMPTY);
                        if let Some(t) = tex {
                            let a = t.aspect_ratio();
                            let want = 16.0 / 9.0;
                            let uv = if a > want {
                                let w = want / a;
                                Rect::from_min_max(Pos2::new(0.5 - w / 2.0, 0.0), Pos2::new(0.5 + w / 2.0, 1.0))
                            } else {
                                let h = a / want;
                                Rect::from_min_max(Pos2::new(0.0, 0.5 - h / 2.0), Pos2::new(1.0, 0.5 + h / 2.0))
                            };
                            p.image(t.id(), thumb, uv, Color32::WHITE);
                        } else {
                            let col = Color32::from_rgba_unmultiplied(255, 255, 255, 70);
                            let r = Rect::from_center_size(thumb.center(), Vec2::splat(30.0));
                            if let Some(vid) = vault_id {
                                draw_lock_icon(p, thumb.center() - Vec2::new(0.0, 6.0), 14.0, Color32::from_gray(190), vault_store::is_open(vid));
                            } else if is_folder {
                                draw_folder_small(p, r, col);
                            } else {
                                draw_play(p, r, col);
                            }
                        }
                        if let Some(vid) = vault_id {
                            let label = if vault_store::is_open(vid) { "Unlocked" } else { "Locked" }.to_string();
                            let g = p.layout_no_wrap(label.clone(), FontId::proportional(11.5), Color32::WHITE);
                            let chip = Rect::from_min_size(Pos2::new(thumb.left(), thumb.bottom() - 22.0), Vec2::new(g.size().x + 16.0, 22.0));
                            p.rect_filled(chip, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(0, 0, 0, 150));
                            p.text(chip.center(), Align2::CENTER_CENTER, label, FontId::proportional(11.5), Color32::WHITE);
                        } else if is_folder {
                            let label = format!("{} items", it.children.len());
                            let g = p.layout_no_wrap(label.clone(), FontId::proportional(11.5), Color32::WHITE);
                            let chip = Rect::from_min_size(
                                Pos2::new(thumb.left(), thumb.bottom() - 22.0),
                                Vec2::new(g.size().x + 16.0, 22.0),
                            );
                            p.rect_filled(chip, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(0, 0, 0, 150));
                            p.text(chip.center(), Align2::CENTER_CENTER, label, FontId::proportional(11.5), Color32::WHITE);
                        } else if it.duration > 1.0 && it.position > 0.5 {
                            let frac = (it.position / it.duration).clamp(0.0, 1.0) as f32;
                            let bar = Rect::from_min_size(Pos2::new(thumb.left(), thumb.bottom() - 3.0), Vec2::new(thumb.width(), 3.0));
                            p.rect_filled(bar, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(0, 0, 0, 160));
                            p.rect_filled(
                                Rect::from_min_size(bar.min, Vec2::new(bar.width() * frac, 3.0)),
                                CornerRadius::ZERO,
                                Color32::WHITE,
                            );
                        }
                        if hot {
                            p.rect_stroke(thumb, CornerRadius::ZERO, Stroke::new(1.5_f32, Color32::WHITE), egui::StrokeKind::Inside);
                        }
                        let name = clip(ui, &it.name, 13.5, cell_w);
                        let p = ui.painter();
                        p.text(
                            Pos2::new(thumb.left(), thumb.bottom() + 10.0),
                            Align2::LEFT_TOP,
                            name,
                            FontId::proportional(13.5),
                            Color32::WHITE,
                        );
                        let sub = match it.kind {
                            MediaKind::Folder if vault_id.is_some() => "Private folder".to_string(),
                            MediaKind::Folder => "Folder".to_string(),
                            MediaKind::Photo => "Photo".to_string(),
                            MediaKind::Audio if it.position > 0.5 => format!("Audio · at {}", fmt_time(it.position)),
                            MediaKind::Audio => "Audio".to_string(),
                            MediaKind::Video if is_channel(it) => "Live channel".to_string(),
                            MediaKind::Video if it.position > 0.5 => format!("Video · at {}", fmt_time(it.position)),
                            MediaKind::Video => "Video".to_string(),
                        };
                        p.text(
                            Pos2::new(thumb.left(), thumb.bottom() + 28.0),
                            Align2::LEFT_TOP,
                            sub,
                            FontId::proportional(11.5),
                            Color32::from_rgba_unmultiplied(255, 255, 255, 120),
                        );

                        if resp.clicked() {
                            if is_folder {
                                if !in_search {
                                    act.enter = Some(i);
                                }
                            } else {
                                act.open = Some((it.clone(), false, false));
                                act.open_rect = Some(thumb);
                            }
                        }
                        if interactive {
                        resp.context_menu(|ui| {
                            ui.set_min_width(160.0);
                            if menu_item(ui, if is_folder { "Open folder" } else { "Open" }, Color32::WHITE) {
                                if is_folder {
                                    if !in_search {
                                        act.enter = Some(i);
                                    }
                                } else {
                                    act.open = Some((it.clone(), false, false));
                                    act.open_rect = Some(thumb);
                                }
                                ui.close_menu();
                            }
                            if let Some(vid) = vault_id.filter(|_| root) {
                                if vault_store::is_open(vid) && menu_item(ui, "Lock now", Color32::WHITE) {
                                    act.vault = Some((2, i));
                                    ui.close_menu();
                                }
                                if menu_item(ui, "Delete…", Color32::from_rgb(255, 110, 110)) {
                                    act.vault = Some((4, i));
                                    ui.close_menu();
                                }
                                return;
                            }
                            if is_folder && root && !in_search && menu_item(ui, "Lock…", Color32::WHITE) {
                                act.vault = Some((0, i));
                                ui.close_menu();
                            }
                            if is_folder && root && !in_search && menu_item(ui, "Export as .streamd…", Color32::WHITE) {
                                act.vault = Some((6, i));
                                ui.close_menu();
                            }
                            if is_folder && root && !it.children.is_empty() && menu_item(ui, "Slideshow", Color32::WHITE) {
                                act.enter = Some(i);
                                act.open = it.children.first().cloned().map(|c| (c, false, true));
                                ui.close_menu();
                            }
                            if !is_folder && it.position > 0.1 && menu_item(ui, "Start over", Color32::WHITE) {
                                act.open = Some((it.clone(), true, false));
                                act.open_rect = Some(thumb);
                                ui.close_menu();
                            }
                            if (in_folder.is_some() || in_search) && !is_folder && menu_item(ui, "Add to Home", Color32::WHITE) {
                                act.add_home = Some(it.clone());
                                ui.close_menu();
                            }
                            if it.is_local && menu_item(ui, "Show in folder", Color32::from_gray(225)) {
                                act.reveal = Some(it.source.clone());
                                ui.close_menu();
                            }
                            if !in_search && menu_item(ui, "Remove", Color32::from_rgb(255, 110, 110)) {
                                act.remove = Some(if root { i + 1 } else { i });
                                ui.close_menu();
                            }
                        });
                        }
                    }
                });
        });

        if interactive {
            if let Some(h) = hovered_idx {
                if !self.grid_kb {
                    self.grid_sel = Some(h);
                }
            }
            self.grid_scroll = scroll_y;
        }
        self.hydrate_range(items, visible.0, visible.1, &ctx);
        act
    }

    /// The items the grid shows right now, the same ones `draw_home` would hand it.
    pub(crate) fn grid_items(&self) -> (Vec<LibraryItem>, bool, Option<usize>) {
        let in_search = self.search_open && !self.search_query.trim().is_empty();
        let in_folder = if in_search { None } else { self.active_folder };
        let items = if in_search {
            search_library(&self.library, self.search_query.trim())
        } else if let Some(fi) = in_folder {
            self.folder_ref(fi).map(|f| f.children.clone()).unwrap_or_default()
        } else {
            self.library.clone()
        };
        (items, in_search, in_folder)
    }

    /// A still picture of the grid, used behind the open/close animation so the carousel never
    /// shows up in between.
    pub(crate) fn paint_grid_stage(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        let fill = self.bg_surface.solid.unwrap_or(HOME_BG);
        ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
        if let Some(wp) = self.bg_surface.current_tex(ctx).cloned() {
            let base = fit_aspect_rect(rect, wp.aspect_ratio());
            let cover = (rect.width() / base.width()).max(rect.height() / base.height()).max(1.0);
            let wr = Rect::from_center_size(rect.center(), base.size() * cover);
            ui.painter().image(wp.id(), wr, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            ui.painter().rect_filled(rect, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(0, 0, 0, 75));
        }
        let (items, in_search, in_folder) = self.grid_items();
        self.draw_grid(ui, rect, &items, in_search, in_folder, false);
    }
}

/// A catalog entry that points at a stream rather than a file, like a TV channel.
fn is_channel(it: &LibraryItem) -> bool {
    it.catalog_origin && crate::is_stream_url(&it.source)
}
