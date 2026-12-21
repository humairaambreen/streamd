//! The torrent window (add a magnet link or `.torrent`, pick what to watch or save) and the right-click
//! menus that open it.
use crate::lock_ui::field;
use crate::settings_screen::{caption, text_btn};
use crate::torrent::{self, Input, Meta};
use crate::{paint_frosted, StreamdApp};
use eframe::egui::{self, Align2, Color32, Key, Pos2, Rect, Sense, Vec2};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
enum Stage {
    #[default]
    Closed,
    Input,
    Resolving,
    Pick { meta: Meta, sel: usize },
}

enum Go {
    Watch(String, String),
    Saving(Save),
    Failed(String),
}

struct Save {
    name: String,
    handle: Arc<librqbit::ManagedTorrent>,
    dest: PathBuf,
}

/// What the right-click menu is for.
#[derive(Clone, PartialEq)]
pub enum Scope {
    Home,
    /// An open locked folder (library source).
    Vault(String),
}

#[derive(Default)]
pub struct TorrentUi {
    stage: Stage,
    text: String,
    error: String,
    resolving: Option<Receiver<Result<Meta, String>>>,
    going: Option<Receiver<Go>>,
    saves: Vec<Save>,
    /// Where a right-click menu is open, and for what.
    pub menu: Option<(Pos2, Scope, Instant)>,
}

fn size(n: u64) -> String {
    let n = n as f64;
    if n >= 1e9 {
        format!("{:.1} GB", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.0} MB", n / 1e6)
    } else {
        format!("{:.0} KB", n / 1e3)
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

impl StreamdApp {
    pub(crate) fn torrent_open_dialog(&mut self) {
        self.tor.stage = Stage::Input;
        self.tor.error.clear();
    }

    pub(crate) fn torrent_add_magnet(&mut self, link: String) {
        self.tor.error.clear();
        self.tor.stage = Stage::Resolving;
        let (tx, rx) = mpsc::channel();
        self.tor.resolving = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(torrent::inspect(Input::Magnet(link)));
        });
    }

    pub(crate) fn torrent_add_file(&mut self, path: &std::path::Path) {
        match std::fs::metadata(path) {
            Ok(m) if m.len() <= 16 << 20 => {}
            _ => {
                self.vui_toast_text("That doesn't look like a torrent file.");
                return;
            }
        }
        let Ok(bytes) = std::fs::read(path) else {
            self.vui_toast_text("Couldn't read that file.");
            return;
        };
        self.tor.error.clear();
        self.tor.stage = Stage::Resolving;
        let (tx, rx) = mpsc::channel();
        self.tor.resolving = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(torrent::inspect(Input::File(bytes)));
        });
    }

    fn vui_toast_text(&mut self, t: &str) {
        self.home_toast = Some((t.to_string(), Instant::now()));
    }

    fn play_torrent(&mut self, url: String, name: String) {
        self.err_msg.clear();
        self.destroy_active_session();
        self.queue.clear();
        self.queue_idx = 0;
        let meta = crate::engine::SessionMeta {
            id: format!("torrent_{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())),
            name,
            media_url: url,
            page_origin: None,
            previews: None,
            is_local: false,
        };
        self.activate_session(meta, false);
    }

    pub(crate) fn torrent_window(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.tor.resolving {
            match rx.try_recv() {
                Ok(Ok(meta)) => {
                    let sel = meta.default_file();
                    self.tor.stage = Stage::Pick { meta, sel };
                    self.tor.resolving = None;
                }
                Ok(Err(e)) => {
                    self.tor.error = e;
                    self.tor.stage = Stage::Input;
                    self.tor.resolving = None;
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(200)),
                Err(_) => self.tor.resolving = None,
            }
        }
        if let Some(rx) = &self.tor.going {
            match rx.try_recv() {
                Ok(Go::Watch(url, name)) => {
                    self.tor.going = None;
                    self.tor.stage = Stage::Closed;
                    self.play_torrent(url, name);
                }
                Ok(Go::Saving(s)) => {
                    self.tor.going = None;
                    self.tor.stage = Stage::Closed;
                    self.vui_toast_text(&format!("Saving {}", s.name));
                    self.tor.saves.push(s);
                }
                Ok(Go::Failed(e)) => {
                    self.tor.going = None;
                    self.tor.error = e;
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(150)),
                Err(_) => self.tor.going = None,
            }
        }
        self.torrent_saves_overlay(ctx);
        self.home_menu(ctx);
        if matches!(self.tor.stage, Stage::Closed) {
            return;
        }
        let busy = self.tor.going.is_some();
        let scr = ctx.screen_rect();
        let mut close = false;
        let dim = egui::Area::new(egui::Id::new("torrent_dim")).order(egui::Order::Foreground).fixed_pos(scr.min).show(ctx, |ui| {
            ui.set_clip_rect(scr);
            paint_frosted(ui.painter(), &self.blur, scr, [0.035, 0.035, 0.045, 0.94], 1.0, false);
            if ui.allocate_rect(scr, Sense::click()).clicked() {
                close = true;
            }
        });
        ctx.move_to_top(dim.response.layer_id);
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            close = true;
        }
        let mut action: Option<u8> = None; // 1 continue, 2 choose file, 3 watch, 4 save selected, 5 save all
        let mut pick_sel: Option<usize> = None;
        let frame = egui::Frame::NONE.fill(Color32::TRANSPARENT).inner_margin(egui::Margin::same(26));
        let win = egui::Area::new(egui::Id::new("torrent_dialog")).order(egui::Order::Foreground).anchor(Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(460.0);
                let x = Rect::from_center_size(Pos2::new(ui.max_rect().right() + 4.0, ui.cursor().top() - 4.0), Vec2::splat(28.0));
                let resp = ui.interact(x, ui.id().with("close"), Sense::click());
                crate::draw_close_x_small(ui.painter(), x, if resp.hovered() { Color32::WHITE } else { Color32::from_gray(170) });
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    close = true;
                }
                let w = ui.available_width();
                match &self.tor.stage {
                    Stage::Input => {
                        ui.label(egui::RichText::new("Add a torrent").size(20.0).color(Color32::WHITE));
                        ui.add_space(10.0);
                        caption(ui, "Paste a magnet link or the address of a .torrent file, or choose one from your computer. Torrents share your IP address with the other people downloading.");
                        ui.add_space(8.0);
                        let r = field(ui, &mut self.tor.text, "magnet:?xt=…", w, true, true, false);
                        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            action = Some(1);
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if text_btn(ui, "Continue", Color32::WHITE) {
                                action = Some(1);
                            }
                            if text_btn(ui, "Choose a .torrent file…", Color32::from_gray(190)) {
                                action = Some(2);
                            }
                        });
                    }
                    Stage::Resolving => {
                        ui.label(egui::RichText::new("Finding the torrent…").size(20.0).color(Color32::WHITE));
                        ui.add_space(8.0);
                        caption(ui, "Looking for people who have it. A magnet link can take up to a minute.");
                    }
                    Stage::Pick { meta, sel } => {
                        ui.label(egui::RichText::new(clip(&meta.name, 48)).size(20.0).color(Color32::WHITE));
                        ui.add_space(8.0);
                        egui::ScrollArea::vertical().max_height(230.0).show(ui, |ui| {
                            for f in &meta.files {
                                let on = f.idx == *sel;
                                let (r, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
                                if on || resp.hovered() {
                                    ui.painter().rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(255, 255, 255, if on { 28 } else { 14 }));
                                }
                                ui.painter().text(Pos2::new(r.left() + 8.0, r.center().y), Align2::LEFT_CENTER, clip(&f.name, 46), egui::FontId::proportional(13.0), if on { Color32::WHITE } else { Color32::from_gray(190) });
                                ui.painter().text(Pos2::new(r.right() - 8.0, r.center().y), Align2::RIGHT_CENTER, size(f.len), egui::FontId::proportional(12.0), Color32::from_gray(130));
                                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                    pick_sel = Some(f.idx);
                                }
                            }
                        });
                        ui.add_space(8.0);
                        if busy {
                            ui.label(egui::RichText::new("Starting…").size(12.5).color(Color32::from_gray(170)));
                        } else {
                            ui.horizontal(|ui| {
                                if text_btn(ui, "Watch", Color32::WHITE) {
                                    action = Some(3);
                                }
                                if text_btn(ui, "Save this file", Color32::from_gray(210)) {
                                    action = Some(4);
                                }
                                if meta.files.len() > 1 && text_btn(ui, "Save everything", Color32::from_gray(210)) {
                                    action = Some(5);
                                }
                            });
                        }
                    }
                    Stage::Closed => {}
                }
                if !self.tor.error.is_empty() {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(&self.tor.error).size(12.5).color(Color32::from_rgb(235, 90, 90)));
                }
            })
        });
        ctx.move_to_top(win.response.layer_id);
        if let (Some(i), Stage::Pick { sel, .. }) = (pick_sel, &mut self.tor.stage) {
            *sel = i;
        }
        if close {
            self.tor.stage = Stage::Closed;
            self.tor.resolving = None;
            self.tor.error.clear();
            return;
        }
        match action {
            Some(1) => {
                let t = self.tor.text.trim().to_string();
                if t.starts_with("magnet:") || t.starts_with("http://") || t.starts_with("https://") {
                    self.tor.text.clear();
                    self.torrent_add_magnet(t);
                } else {
                    self.tor.error = "That doesn't look like a magnet link.".into();
                }
            }
            Some(2) => {
                if let Some(p) = rfd::FileDialog::new().add_filter("torrent", &["torrent"]).pick_file() {
                    self.torrent_add_file(&p);
                }
            }
            Some(a @ 3..=5) => {
                let Stage::Pick { meta, sel } = &self.tor.stage else { return };
                let (meta, sel) = (meta.clone(), *sel);
                let files: Vec<usize> = if a == 5 { meta.files.iter().map(|f| f.idx).collect() } else { vec![sel] };
                let name = meta.files.get(sel).map(|f| f.name.rsplit('/').next().unwrap_or("video").to_string()).unwrap_or_default();
                let dest = if a == 3 {
                    None
                } else {
                    match rfd::FileDialog::new().set_title("Save the download to").pick_folder() {
                        Some(d) => Some(d),
                        None => return,
                    }
                };
                self.tor.error.clear();
                let (tx, rx) = mpsc::channel();
                self.tor.going = Some(rx);
                let ctx2 = ctx.clone();
                std::thread::spawn(move || {
                    let out = dest.clone().unwrap_or_else(torrent::cache_dir);
                    let go = match torrent::start(&meta.bytes, files, Some(out)) {
                        Err(e) => Go::Failed(e),
                        Ok(h) => match dest {
                            Some(d) => Go::Saving(Save { name: meta.name.clone(), handle: h, dest: d }),
                            None => match torrent::watch_url(h, sel, &name) {
                                Some(u) => Go::Watch(u, name),
                                None => Go::Failed("Couldn't start playing it.".into()),
                            },
                        },
                    };
                    let _ = tx.send(go);
                    ctx2.request_repaint();
                });
            }
            _ => {}
        }
    }

    /// A small line per download that is being saved.
    fn torrent_saves_overlay(&mut self, ctx: &egui::Context) {
        if self.tor.saves.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        let mut finished = Vec::new();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("torrent_saves")));
        let scr = ctx.screen_rect();
        for (i, s) in self.tor.saves.iter().enumerate() {
            let (done, total, speed, fin) = torrent::progress(&s.handle);
            if fin {
                finished.push(i);
                continue;
            }
            let pct = if total > 0 { done * 100 / total } else { 0 };
            let line = format!("{}  ·  {pct}%  ·  {}/s", clip(&s.name, 36), size(speed as u64));
            painter.text(Pos2::new(scr.left() + 20.0, scr.bottom() - 18.0 - i as f32 * 20.0), Align2::LEFT_BOTTOM, line, egui::FontId::proportional(12.5), Color32::from_gray(190));
        }
        for i in finished.into_iter().rev() {
            let s = self.tor.saves.remove(i);
            self.vui_toast_text(&format!("Saved {} to {}", s.name, s.dest.display()));
        }
    }

    /// Right-click on an empty part of the library: make or add things.
    pub(crate) fn home_menu(&mut self, ctx: &egui::Context) {
        let Some((pos, scope, opened)) = self.tor.menu.clone() else { return };
        let busy = self.vui.is_busy() || !matches!(self.tor.stage, Stage::Closed);
        if busy {
            self.tor.menu = None;
            return;
        }
        let mut pick: Option<u8> = None;
        let items: Vec<(u8, &str, Color32)> = match &scope {
            Scope::Home => vec![
                (1, "New private folder", Color32::WHITE),
                (2, "Add a folder…", Color32::WHITE),
                (3, "Add torrent or magnet…", Color32::WHITE),
                (4, "Open a .streamd file…", Color32::WHITE),
            ],
            Scope::Vault(_) => vec![
                (10, "Add files…", Color32::WHITE),
                (11, "Add a folder…", Color32::WHITE),
                (12, "Change password…", Color32::WHITE),
                (13, "Remove password…", Color32::WHITE),
                (14, "Export as .streamd…", Color32::WHITE),
                (15, "Lock now", Color32::WHITE),
                (16, "Delete this folder…", Color32::from_rgb(255, 110, 110)),
            ],
        };
        let w = 210.0;
        let h = items.len() as f32 * 30.0 + 16.0;
        let scr = ctx.screen_rect();
        let at = Pos2::new(pos.x.min(scr.right() - w - 8.0), pos.y.min(scr.bottom() - h - 8.0));
        let area = egui::Area::new(egui::Id::new("home_menu")).order(egui::Order::Tooltip).fixed_pos(at).show(ctx, |ui| {
            let rect = Rect::from_min_size(at, Vec2::new(w, h));
            paint_frosted(ui.painter(), &self.blur, rect, [0.06, 0.06, 0.075, 0.96], 1.0, false);
            ui.painter().rect_stroke(rect, 0.0, egui::Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 30)), egui::StrokeKind::Inside);
            ui.allocate_rect(rect, Sense::hover());
            let mut y = at.y + 8.0;
            for (id, label, col) in &items {
                let r = Rect::from_min_size(Pos2::new(at.x, y), Vec2::new(w, 30.0));
                let resp = ui.interact(r, egui::Id::new(("home_menu_item", *id)), Sense::click());
                if resp.hovered() {
                    ui.painter().rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18));
                }
                ui.painter().text(Pos2::new(r.left() + 14.0, r.center().y), Align2::LEFT_CENTER, *label, egui::FontId::proportional(13.0), *col);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    pick = Some(*id);
                }
                y += 30.0;
            }
        });
        let outside = ctx.input(|i| i.pointer.any_pressed()) && opened.elapsed() > Duration::from_millis(120) && ctx.pointer_interact_pos().is_some_and(|p| !area.response.rect.contains(p));
        if outside || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.tor.menu = None;
            return;
        }
        let Some(id) = pick else { return };
        self.tor.menu = None;
        let vault_src = match &scope {
            Scope::Vault(s) => Some(s.clone()),
            Scope::Home => None,
        };
        match (id, vault_src) {
            (1, _) => self.vui.ask(crate::vault_ui::Dlg::New),
            (2, _) => {
                if let Some(d) = rfd::FileDialog::new().pick_folder() {
                    self.add_folder(d, ctx);
                }
            }
            (3, _) => self.torrent_open_dialog(),
            (4, _) => {
                if let Some(p) = rfd::FileDialog::new().add_filter("streamd", &["streamd"]).pick_file() {
                    self.open_special(&p);
                }
            }
            (10, Some(src)) => {
                if let Some(fi) = self.library.iter().position(|x| x.source == src) {
                    self.vault_add_files(fi, ctx);
                }
            }
            (11, Some(src)) => {
                if let (Some(fi), Some(d)) = (self.library.iter().position(|x| x.source == src), rfd::FileDialog::new().pick_folder()) {
                    self.vault_import_paths(fi, vec![d], ctx);
                }
            }
            (12, Some(src)) => self.vui.ask(crate::vault_ui::Dlg::Change(src)),
            (13, Some(src)) => self.vui.ask(crate::vault_ui::Dlg::Remove(src)),
            (14, Some(src)) => self.vui.ask(crate::vault_ui::Dlg::Export(src)),
            (15, Some(src)) => {
                if let Some(fi) = self.library.iter().position(|x| x.source == src) {
                    self.lock_folder_now(fi);
                }
            }
            (16, Some(src)) => self.vui.ask(crate::vault_ui::Dlg::Delete(src)),
            _ => {}
        }
    }
}
