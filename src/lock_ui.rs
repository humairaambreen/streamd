//! The unlock screen and the optional storage passphrase (Settings → Storage).
use crate::settings_screen::{caption, row, text_btn};
use crate::{vault, StreamdApp};
use eframe::egui::{self, Align, Align2, Color32, FontId, Layout, Pos2, Rect, Vec2};
use std::sync::mpsc::{self, Receiver};
use zeroize::Zeroize;

const MIN_LEN: usize = 8;

#[derive(Default, Clone, Copy, PartialEq)]
enum Mode {
    #[default]
    Idle,
    Set,
    Change,
    Remove,
}

#[derive(Default)]
pub struct LockUi {
    input: String,
    error: String,
    unlocking: Option<Receiver<bool>>,
    asked_passkey: bool,
    mode: Mode,
    cur: String,
    new1: String,
    new2: String,
    reveal: bool,
    msg: String,
    saving: Option<Receiver<Result<(), String>>>,
}

impl LockUi {
    fn reset(&mut self) {
        self.mode = Mode::Idle;
        self.cur.zeroize();
        self.new1.zeroize();
        self.new2.zeroize();
        self.reveal = false;
        self.msg.clear();
    }
}

pub(crate) fn data_dir() -> std::path::PathBuf {
    crate::library_state_path().parent().map(std::path::PathBuf::from).unwrap_or_default()
}

pub(crate) fn field(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32, focus: bool, enabled: bool, secret: bool) -> egui::Response {
    let r = ui.add_enabled(
        enabled,
        egui::TextEdit::singleline(text)
            .password(secret)
            .hint_text(egui::RichText::new(hint).color(Color32::from_gray(90)))
            .text_color(Color32::WHITE)
            .font(FontId::proportional(14.0))
            .frame(false)
            .margin(egui::Margin::symmetric(0, 8))
            .desired_width(width),
    );
    let y = r.rect.bottom();
    ui.painter().hline(r.rect.x_range(), y, egui::Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, if r.has_focus() { 90 } else { 40 })));
    if focus {
        r.request_focus();
    }
    r
}

impl StreamdApp {
    /// Full-window screen shown while a passphrase is set and hasn't been entered.
    pub(crate) fn draw_unlock(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.lock.unlocking {
            match rx.try_recv() {
                Ok(true) => {
                    self.lock.unlocking = None;
                    self.lock.input.zeroize();
                    self.locked = false;
                    self.after_unlock(ctx);
                    ctx.request_repaint();
                    return;
                }
                Ok(false) => {
                    self.lock.unlocking = None;
                    self.lock.error = "That isn't the right passphrase.".into();
                    self.lock.input.zeroize();
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(60)),
                Err(_) => self.lock.unlocking = None,
            }
        }
        let dir = data_dir();
        let passkey = vault::has_passkey(&dir) && crate::biometric::available();
        let mut use_passkey = passkey && !self.lock.asked_passkey;
        self.lock.asked_passkey = true;
        let busy = self.lock.unlocking.is_some();
        let mut go = false;
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(Color32::BLACK)).show(ctx, |ui| {
            let rect = ui.max_rect();
            let c = Pos2::new(rect.center().x, rect.top() + rect.height() * 0.36);
            let p = ui.painter().clone();
            p.text(c, Align2::CENTER_CENTER, "streamd", FontId::proportional(24.0), Color32::WHITE);
            p.text(c + Vec2::new(0.0, 30.0), Align2::CENTER_CENTER, "Enter your passphrase to open your library", FontId::proportional(12.5), Color32::from_gray(130));
            let w = 280.0;
            let input = Rect::from_min_size(Pos2::new(c.x - w / 2.0, c.y + 52.0), Vec2::new(w, 40.0));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(input));
            let r = field(&mut child, &mut self.lock.input, "Passphrase", w, !busy, !busy, true);
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                go = true;
            }
            let line = c.y + 104.0;
            if busy {
                p.text(Pos2::new(c.x, line + 10.0), Align2::CENTER_CENTER, "Unlocking…", FontId::proportional(12.5), Color32::from_gray(150));
            } else if !self.lock.error.is_empty() {
                p.text(Pos2::new(c.x, line + 10.0), Align2::CENTER_CENTER, &self.lock.error, FontId::proportional(12.5), Color32::from_rgb(235, 90, 90));
            }
            let btn = Rect::from_center_size(Pos2::new(c.x, line + 44.0), Vec2::new(120.0, 30.0));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(btn).layout(Layout::top_down(Align::Center)));
            if !busy && text_btn(&mut child, "Unlock", Color32::WHITE) {
                go = true;
            }
            if passkey {
                let btn2 = Rect::from_center_size(Pos2::new(c.x, line + 76.0), Vec2::new(220.0, 30.0));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(btn2).layout(Layout::top_down(Align::Center)));
                if !busy && text_btn(&mut child, &format!("Use {}", crate::biometric::label()), Color32::from_gray(190)) {
                    use_passkey = true;
                }
            }
        });
        if use_passkey && !busy {
            self.lock.error.clear();
            let (tx, rx) = mpsc::channel();
            self.lock.unlocking = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(vault::unlock_with_passkey(&data_dir()).is_ok());
            });
        }
        if go && !busy && !self.lock.input.is_empty() {
            self.lock.error.clear();
            let pass = std::mem::take(&mut self.lock.input);
            let (tx, rx) = mpsc::channel();
            self.lock.unlocking = Some(rx);
            std::thread::spawn(move || {
                let mut pass = pass;
                let ok = vault::unlock(&data_dir(), &pass).is_ok();
                pass.zeroize();
                let _ = tx.send(ok);
            });
        }
    }

    /// The "Lock" section of Settings → Privacy: passphrase, and the device passkey when there is one.
    pub(crate) fn passphrase_rows(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if let Some(rx) = &self.lock.saving {
            match rx.try_recv() {
                Ok(res) => {
                    self.lock.saving = None;
                    match res {
                        Ok(()) => self.lock.reset(),
                        Err(e) => self.lock.msg = e,
                    }
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(80)),
                Err(_) => self.lock.saving = None,
            }
        }
        let dir = data_dir();
        let has = vault::has_passphrase(&dir);
        let busy = self.lock.saving.is_some();
        let mut next: Option<Mode> = None;
        row(ui, "Passphrase", Color32::WHITE, |ui| {
            if self.lock.mode == Mode::Idle && !busy {
                if has {
                    if text_btn(ui, "Remove", Color32::from_rgb(235, 90, 90)) {
                        next = Some(Mode::Remove);
                    }
                    if text_btn(ui, "Change", Color32::from_gray(210)) {
                        next = Some(Mode::Change);
                    }
                } else if text_btn(ui, "Set", Color32::from_gray(210)) {
                    next = Some(Mode::Set);
                }
            }
        });
        if let Some(m) = next {
            self.lock.reset();
            self.lock.mode = m;
        }
        if self.lock.mode != Mode::Idle {
            let w = ui.available_width().min(340.0);
            let secret = !self.lock.reveal;
            let mode = self.lock.mode;
            if matches!(mode, Mode::Change | Mode::Remove) {
                field(ui, &mut self.lock.cur, "Current passphrase", w, false, !busy, secret);
            }
            if matches!(mode, Mode::Set | Mode::Change) {
                field(ui, &mut self.lock.new1, &format!("New passphrase ({MIN_LEN} or more characters)"), w, false, !busy, secret);
                field(ui, &mut self.lock.new2, "Type it again", w, false, !busy, secret);
            }
            ui.add_space(6.0);
            let (mut save, mut cancel) = (false, false);
            ui.horizontal(|ui| {
                let label = match (busy, mode) {
                    (true, _) => "Working…",
                    (_, Mode::Remove) => "Remove passphrase",
                    _ => "Save",
                };
                save = !busy && text_btn(ui, label, if mode == Mode::Remove { Color32::from_rgb(235, 90, 90) } else { Color32::WHITE });
                if !busy && text_btn(ui, if self.lock.reveal { "Hide" } else { "Show" }, Color32::from_gray(150)) {
                    self.lock.reveal = !self.lock.reveal;
                }
                cancel = !busy && text_btn(ui, "Cancel", Color32::from_gray(150));
            });
            if cancel {
                self.lock.reset();
            } else if save {
                self.lock.msg.clear();
                let (cur, new) = (self.lock.cur.clone(), self.lock.new1.clone());
                let bad = match mode {
                    Mode::Set | Mode::Change if new.chars().count() < MIN_LEN => Some(format!("Use at least {MIN_LEN} characters.")),
                    Mode::Set | Mode::Change if new != self.lock.new2 => Some("The two don't match.".to_string()),
                    Mode::Change | Mode::Remove if cur.is_empty() => Some("Enter your current passphrase.".to_string()),
                    _ => None,
                };
                if let Some(b) = bad {
                    self.lock.msg = b;
                } else {
                    let (tx, rx) = mpsc::channel();
                    self.lock.saving = Some(rx);
                    let dir = dir.clone();
                    std::thread::spawn(move || {
                        let (mut cur, mut new) = (cur, new);
                        let res = match mode {
                            Mode::Set => vault::set_passphrase(&dir, &new).map_err(|e| e.to_string()),
                            Mode::Change => vault::change_passphrase(&dir, &cur, &new).map_err(|_| "That isn't your current passphrase.".to_string()),
                            Mode::Remove => {
                                if vault::verify_passphrase(&dir, &cur) {
                                    vault::remove_passphrase(&dir).map_err(|e| e.to_string())
                                } else {
                                    Err("That isn't your current passphrase.".to_string())
                                }
                            }
                            Mode::Idle => Ok(()),
                        };
                        cur.zeroize();
                        new.zeroize();
                        let _ = tx.send(res);
                    });
                }
            }
        }
        // Passkey: only on devices that have a fingerprint or face check.
        if crate::biometric::available() {
            let has_key = vault::has_passkey(&dir);
            let label = crate::biometric::label();
            let mut toggle = false;
            row(ui, label, Color32::WHITE, |ui| {
                if !has {
                    ui.label(egui::RichText::new("Set a passphrase first").size(12.5).color(Color32::from_gray(110)));
                } else if !busy {
                    toggle = text_btn(ui, if has_key { "Turn off" } else { "Turn on" }, if has_key { Color32::from_gray(210) } else { Color32::WHITE });
                }
            });
            if toggle {
                if has_key {
                    vault::disable_passkey(&dir);
                } else {
                    let (tx, rx) = mpsc::channel();
                    self.lock.saving = Some(rx);
                    let dir = dir.clone();
                    std::thread::spawn(move || {
                        let res = if crate::biometric::authenticate("Turn on unlocking with your device") {
                            vault::enable_passkey(&dir).map_err(|e| e.to_string())
                        } else {
                            Err("It wasn't confirmed.".to_string())
                        };
                        let _ = tx.send(res);
                    });
                }
            }
        }
        if !self.lock.msg.is_empty() {
            ui.add_space(2.0);
            ui.label(egui::RichText::new(&self.lock.msg).size(12.0).color(Color32::from_rgb(235, 90, 90)));
        }
        if has {
            caption(ui, "Asked for each time streamd opens. If you forget it, what streamd sealed can't be recovered.");
        }
    }
}
