//! Watch together: the settings page, the start and join windows, the overlay (people, chat) and
//! the code that keeps a guest's player in step with the host.

use crate::party::{self, Follow, Media, Party, Profile};
use crate::party_crypto;
use crate::settings_screen::{caption, hairline, place, section, text_btn, toggle_row};
use crate::*;
use base64::Engine as _;
use std::sync::atomic::AtomicBool;


#[derive(PartialEq, Clone, Copy)]
pub(crate) enum Dialog {
    None,
    Start,
    Join,
    /// Shown once, right after a party starts: the ID and password to hand out.
    Created,
}

pub(crate) struct PartyUi {
    pub profile: Profile,
    pub party: Option<Party>,
    pub joining: Option<(mpsc::Receiver<Result<Party, String>>, Arc<AtomicBool>, String)>,
    pub error: String,
    pub dialog: Dialog,
    pub password: String,
    pub link: String,
    pub lock: bool,
    pub open_member: Option<String>,
    pub picked: String,
    pub finder: Option<party::Finder>,
    pub view: party::Snapshot,
    pub view_at: Instant,
    pub refreshed: Instant,
    pub followed: Option<Media>,
    pub rev_seen: u64,
    pub hub_open: bool,
    pub people_tab: bool,
    pub hub_pos: Option<Pos2>,
    pub was_playing: bool,
    pub typed: String,
    pub last_line: u64,
    pub unread: bool,
    pub toasts: Vec<(String, String, Instant)>,
    /// Started from the player: copy the password and say so once the party is up.
    pub announce: bool,
    /// Chat pinned to the corner (hidden while playing) instead of popping up on new messages.
    pub tex: HashMap<u32, (usize, TextureHandle)>,
    pub own_tex: Option<(usize, TextureHandle)>,
    pub nearby_tex: HashMap<String, (usize, TextureHandle)>,
}

impl PartyUi {
    pub(crate) fn new() -> Self {
        Self {
            profile: Profile::load(),
            party: None,
            joining: None,
            error: String::new(),
            dialog: Dialog::None,
            password: String::new(),
            link: String::new(),
            lock: false,
            open_member: None,
            picked: String::new(),
            finder: None,
            view: party::Snapshot::default(),
            view_at: Instant::now(),
            refreshed: Instant::now() - Duration::from_secs(5),
            followed: None,
            rev_seen: 0,
            hub_open: false,
            people_tab: false,
            hub_pos: None,
            was_playing: false,
            typed: String::new(),
            last_line: 0,
            unread: false,
            toasts: Vec::new(),
            announce: false,
            tex: HashMap::new(),
            own_tex: None,
            nearby_tex: HashMap::new(),
        }
    }
}

fn avatar_texture(ctx: &egui::Context, b64: &str, name: &str) -> Option<TextureHandle> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let ci = ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
    Some(ctx.load_texture(format!("avatar-{name}"), ci, egui::TextureOptions::LINEAR))
}

fn tint_for(name: &str) -> Color32 {
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    let pal = [
        Color32::from_rgb(92, 160, 255),
        Color32::from_rgb(178, 128, 255),
        Color32::from_rgb(255, 186, 80),
        Color32::from_rgb(70, 208, 190),
        Color32::from_rgb(240, 120, 150),
        Color32::from_rgb(112, 214, 124),
    ];
    pal[(h % pal.len() as u32) as usize]
}

/// A round picture, or the person's initial on a colour when they have none.
pub(crate) fn draw_avatar(p: &egui::Painter, c: Pos2, r: f32, tex: Option<&TextureHandle>, name: &str, ring: Option<Color32>) {
    if let Some(t) = tex {
        let mut m = Mesh::with_texture(t.id());
        let n = 40;
        m.vertices.push(egui::epaint::Vertex { pos: c, uv: Pos2::new(0.5, 0.5), color: Color32::WHITE });
        for i in 0..=n {
            let a = i as f32 / n as f32 * std::f32::consts::TAU;
            let (s, co) = a.sin_cos();
            m.vertices.push(egui::epaint::Vertex {
                pos: Pos2::new(c.x + co * r, c.y + s * r),
                uv: Pos2::new(0.5 + co * 0.5, 0.5 + s * 0.5),
                color: Color32::WHITE,
            });
        }
        for i in 1..=n as u32 {
            m.add_triangle(0, i, i + 1);
        }
        p.add(Shape::mesh(m));
    } else {
        p.circle_filled(c, r, tint_for(name).gamma_multiply(0.85));
        let initial = name.chars().next().map(|ch| ch.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
        p.text(c, Align2::CENTER_CENTER, initial, FontId::proportional(r * 1.0), Color32::WHITE);
    }
    if let Some(col) = ring {
        p.circle_stroke(c, r, Stroke::new(1.5_f32, col));
    }
}

impl StreamdApp {
    fn own_avatar(&mut self, ctx: &egui::Context) -> Option<TextureHandle> {
        let key = self.pu.profile.avatar.len();
        if key == 0 {
            self.pu.own_tex = None;
            return None;
        }
        if self.pu.own_tex.as_ref().map(|(k, _)| *k) != Some(key) {
            self.pu.own_tex = avatar_texture(ctx, &self.pu.profile.avatar, "me").map(|t| (key, t));
        }
        self.pu.own_tex.as_ref().map(|(_, t)| t.clone())
    }

    fn member_avatar(&mut self, ctx: &egui::Context, id: u32, b64: &str) -> Option<TextureHandle> {
        if b64.is_empty() {
            return None;
        }
        if self.pu.tex.get(&id).map(|(k, _)| *k) != Some(b64.len()) {
            if let Some(t) = avatar_texture(ctx, b64, &id.to_string()) {
                self.pu.tex.insert(id, (b64.len(), t));
            }
        }
        self.pu.tex.get(&id).map(|(_, t)| t.clone())
    }

    fn nearby_avatar(&mut self, ctx: &egui::Context, key: &str, b64: &str) -> Option<TextureHandle> {
        if b64.is_empty() {
            return None;
        }
        if self.pu.nearby_tex.get(key).map(|(k, _)| *k) != Some(b64.len()) {
            if let Some(t) = avatar_texture(ctx, b64, key) {
                self.pu.nearby_tex.insert(key.to_string(), (b64.len(), t));
            }
        }
        self.pu.nearby_tex.get(key).map(|(_, t)| t.clone())
    }

    fn start_party(&mut self, password: String) {
        self.pu.error.clear();
        self.pu.profile.save();
        // Setting up can take a few seconds while the router is asked about forwarding.
        let (tx, rx) = mpsc::channel();
        let profile = self.pu.profile.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Party::host(&profile, &password).map_err(|e| format!("Could not start the party: {e}")));
        });
        self.pu.joining = Some((rx, Arc::new(AtomicBool::new(false)), String::new()));
    }

    pub(crate) fn leave_party(&mut self) {
        if self.pu.party.take().is_some() {
            self.pu.view = party::Snapshot::default();
            self.pu.followed = None;
            self.pu.rev_seen = 0;
            self.pu.toasts.clear();
            self.pu.hub_open = false;
            self.pu.people_tab = false;
            self.pu.tex.clear();
        }
    }

    fn join_party(&mut self, id: String, password: String) {
        self.pu.error.clear();
        self.pu.profile.save();
        let (tx, rx) = mpsc::channel();
        let profile = self.pu.profile.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Party::join_id(&id, &password, &profile));
        });
        self.pu.joining = Some((rx, Arc::new(AtomicBool::new(false)), String::new()));
    }

    pub(crate) fn open_start_dialog(&mut self) {
        self.pu.error.clear();
        self.pu.password = party_crypto::suggest_password();
        self.pu.lock = false;
        self.pu.dialog = Dialog::Start;
    }

    // ------------------------------------------------------------ settings page

    pub(crate) fn page_profile(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let before = self.pu.profile.clone();
        section(ui, "Your profile");
        let tex = self.own_avatar(ctx);
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 64.0), Sense::hover());
        draw_avatar(ui.painter(), Pos2::new(rect.left() + 26.0, rect.center().y), 24.0, tex.as_ref(), &self.pu.profile.display_name(), None);
        let name_r = Rect::from_min_max(Pos2::new(rect.left() + 64.0, rect.top() + 12.0), Pos2::new(rect.right() - 170.0, rect.bottom() - 12.0));
        place(ui, name_r, Layout::left_to_right(Align::Center), |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.pu.profile.name)
                    .hint_text("Your name")
                    .font(FontId::proportional(15.0))
                    .frame(false)
                    .char_limit(24)
                    .desired_width(name_r.width()),
            );
        });
        let (mut pick, mut clear) = (false, false);
        place(ui, rect, Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            pick = text_btn(ui, if tex.is_some() { "Change picture" } else { "Choose picture" }, Color32::WHITE);
            if tex.is_some() {
                clear = text_btn(ui, "Remove", Color32::from_gray(160));
            }
        });
        hairline(ui, rect);
        if pick {
            if let Some(p) = rfd::FileDialog::new().add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "gif", "bmp"]).pick_file() {
                if let Err(e) = self.pu.profile.set_avatar_from_file(&p) {
                    self.pu.error = e;
                }
            }
        }
        if clear {
            self.pu.profile.avatar.clear();
        }
        caption(ui, "This is the name and picture people see when you watch together.");
        if self.pu.profile != before {
            self.pu.profile.save();
        }
    }

    pub(crate) fn page_watch(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(p) = self.pu.party.as_ref() else {
            section(ui, "Watch together");
            ui.add_space(6.0);
            if bar_button(ui, "Start a party", false) {
                self.open_start_dialog();
            }
            ui.add_space(8.0);
            if bar_button(ui, "Join a friend's party", true) {
                self.pu.error.clear();
                self.pu.password.clear();
                self.pu.dialog = Dialog::Join;
            }
            return;
        };
        let (is_host, me, password, id) = (p.is_host(), p.me, p.password(), p.id());
        let snap = self.pu.view.clone();
        let host_name = snap.members.iter().find(|m| m.host).map(|m| m.name.clone()).unwrap_or_default();
        section(ui, if is_host { "Your party is open" } else { "You are in a party" });
        if !is_host {
            ui.label(egui::RichText::new(format!("Watching with {host_name}")).size(14.0).color(Color32::WHITE));
        }
        let share = |ui: &mut egui::Ui, label: &str, text: &str, what: &str, this: &mut Self| {
            ui.add_space(8.0);
            ui.label(egui::RichText::new(label).size(12.0).color(Color32::from_gray(130)));
            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 42.0), Sense::hover());
            ui.painter().text(Pos2::new(rect.left(), rect.center().y), Align2::LEFT_CENTER, text, FontId::monospace(17.0), Color32::WHITE);
            let mut copy = false;
            place(ui, rect, Layout::right_to_left(Align::Center), |ui| copy = text_btn(ui, "Copy", Color32::WHITE));
            hairline(ui, rect);
            if copy {
                ctx.copy_text(text.to_string());
                this.flash(format!("{what} copied"));
            }
        };
        if let Some(id) = &id {
            share(ui, "Party ID", id, "ID", self);
        }
        if let Some(pw) = &password {
            share(ui, "Password", pw, "Password", self);
        }
        section(ui, &format!("People here · {}", snap.members.len()));
        for m in &snap.members {
            let tex = self.member_avatar(ctx, m.id, &m.avatar);
            let sub = if m.host { "Host" } else if m.id == me { "You" } else { "" };
            person_row(ui, tex.as_ref(), &m.name, sub, |_| {});
        }
        ui.add_space(18.0);
        if text_btn(ui, if is_host { "Stop the party" } else { "Leave the party" }, Color32::from_rgb(255, 125, 115)) {
            self.leave_party();
        }
        ctx.request_repaint_after(Duration::from_millis(300));
    }

    /// The Start and Join windows. They open in the middle of whatever is on screen.
    pub(crate) fn party_dialogs(&mut self, ctx: &egui::Context) {
        if self.pu.dialog == Dialog::None {
            if self.pu.finder.is_some() && self.pu.party.is_none() {
                self.pu.finder = None;
            }
            return;
        }
        let busy = self.pu.joining.is_some();
        let scr = ctx.screen_rect();
        let (mut go, mut cancel) = (false, false);
        // A dim sheet over everything; clicking it closes the window.
        let dim = egui::Area::new(egui::Id::new("party_dim")).order(egui::Order::Foreground).fixed_pos(scr.min).show(ctx, |ui| {
            ui.set_clip_rect(scr);
            paint_frosted(ui.painter(), &self.blur, scr, [0.035, 0.035, 0.045, 0.9], 1.0, false);
            if ui.allocate_rect(scr, Sense::click()).clicked() && !busy {
                cancel = true;
            }
        });
        ctx.move_to_top(dim.response.layer_id);
        if ctx.input(|i| i.key_pressed(Key::Escape)) && !busy {
            cancel = true;
        }
        let frame = egui::Frame::NONE.fill(Color32::TRANSPARENT).inner_margin(egui::Margin::same(26));
        let win = egui::Area::new(egui::Id::new("party_dialog")).order(egui::Order::Foreground).anchor(Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(400.0);
                let x = Rect::from_center_size(Pos2::new(ui.max_rect().right() + 4.0, ui.cursor().top() - 4.0), Vec2::splat(28.0));
                let resp = ui.interact(x, ui.id().with("close"), Sense::click());
                crate::draw_close_x_small(ui.painter(), x, if resp.hovered() { Color32::WHITE } else { Color32::from_gray(170) });
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !busy {
                    cancel = true;
                }
                match self.pu.dialog {
                    Dialog::Start => {
                        ui.label(egui::RichText::new("Start a party").size(20.0).color(Color32::WHITE));
                        ui.add_space(8.0);
                        ui.add_space(10.0);
                        if toggle_row(ui, "Lock with a password", self.pu.lock, !busy) {
                            self.pu.lock = !self.pu.lock;
                        }
                        ui.add_space(6.0);
                        if self.pu.lock {
                            ui.label(egui::RichText::new("Password").size(12.0).color(Color32::from_gray(130)));
                            go |= input_with_action(ui, &mut self.pu.password, "", "Start party", busy);
                            ui.add_space(8.0);
                            if !busy && text_link(ui, "Make me a different one") {
                                self.pu.password = party_crypto::suggest_password();
                            }
                        } else {
                            ui.add_space(4.0);
                            go |= !busy && text_btn_big(ui, "Start party");
                        }
                    }
                    Dialog::Created => {
                        ui.label(egui::RichText::new("Your party is ready").size(20.0).color(Color32::WHITE));
                        ui.add_space(14.0);
                        let (id, pw) = self.pu.party.as_ref().map(|p| (p.id().unwrap_or_default(), p.password())).unwrap_or_default();
                        let line = |ui: &mut egui::Ui, label: &str, text: &str| {
                            ui.label(egui::RichText::new(label).size(12.0).color(Color32::from_gray(130)));
                            let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 40.0), Sense::hover());
                            ui.painter().text(Pos2::new(rect.left(), rect.center().y), Align2::LEFT_CENTER, text, FontId::monospace(18.0), Color32::WHITE);
                            place(ui, rect, Layout::right_to_left(Align::Center), |ui| {
                                if text_btn(ui, "Copy", Color32::WHITE) {
                                    ui.ctx().copy_text(text.to_string());
                                }
                            });
                            hairline(ui, rect);
                            ui.add_space(8.0);
                        };
                        line(ui, "Party ID", &id);
                        if let Some(pw) = &pw {
                            line(ui, "Password", pw);
                        }
                    }
                    _ => {
                        ui.label(egui::RichText::new("Join a party").size(20.0).color(Color32::WHITE));
                        ui.add_space(16.0);
                        if self.pu.finder.is_none() {
                            self.pu.finder = Some(party::Finder::start());
                        }
                        ctx.request_repaint_after(Duration::from_millis(500));
                        let nearby = self.pu.finder.as_ref().map(|f| f.list()).unwrap_or_default();
                        let typed = party::normalize_id(&self.pu.link);
                        if nearby.len() == 1 && self.pu.link.is_empty() {
                            self.pu.link = nearby[0].id.clone();
                        }
                        ui.label(egui::RichText::new("Party ID").size(12.0).color(Color32::from_gray(130)));
                        bar_input(ui, &mut self.pu.link, "like K7ZN-RQQ4", ui.available_width(), true, !busy);
                        if !nearby.is_empty() {
                            ui.add_space(14.0);
                            ui.label(egui::RichText::new("On this Wi-Fi").size(12.0).color(Color32::from_gray(130)));
                            for n in &nearby {
                                let on = !typed.is_empty() && typed == party::normalize_id(&n.id);
                                let tex = self.nearby_avatar(ctx, &n.key, &n.avatar);
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::click());
                                let shift = if on { 10.0 } else { 0.0 };
                                draw_avatar(ui.painter(), Pos2::new(rect.left() + 14.0 + shift, rect.center().y), 13.0, tex.as_ref(), &n.name, None);
                                let col = if on { Color32::WHITE } else if resp.hovered() { Color32::from_gray(210) } else { Color32::from_gray(150) };
                                let label = if n.locked { format!("{}'s party  ·  password", n.name) } else { format!("{}'s party", n.name) };
                                ui.painter().text(Pos2::new(rect.left() + 40.0 + shift, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(14.0), col);
                                hairline(ui, rect);
                                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !busy {
                                    self.pu.link = n.id.clone();
                                }
                            }
                        }
                        ui.add_space(14.0);
                        ui.add_space(4.0);
                        go |= input_with_action(ui, &mut self.pu.password, "Password, if there is one", "Join party", busy);
                    }
                }
                if !self.pu.error.is_empty() {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new(&self.pu.error).size(13.0).color(Color32::from_rgb(255, 140, 120)));
                }
                ui.add_space(18.0);
                if busy {
                    ctx.request_repaint_after(Duration::from_millis(250));
                    ui.label(egui::RichText::new(if self.pu.dialog == Dialog::Start { "Starting your party…" } else { "Joining…" }).size(14.0).color(Color32::WHITE));
                }
            });
        });
        ctx.move_to_top(win.response.layer_id);
        let go = go && !busy;
        if cancel {
            self.pu.dialog = Dialog::None;
            self.pu.announce = false;
            if self.pu.party.is_none() {
                self.pu.password.clear();
            }
            self.pu.error.clear();
            return;
        }
        if !go {
            return;
        }
        let pw = self.pu.password.trim().to_string();
        match self.pu.dialog {
            Dialog::Start if self.pu.lock && pw.chars().count() < 4 => self.pu.error = "Please use at least 4 letters or numbers.".into(),
            Dialog::Start => {
                self.pu.announce = true;
                self.start_party(if self.pu.lock { pw } else { String::new() });
            }
            _ if party::normalize_id(&self.pu.link).is_empty() => self.pu.error = "Please type the party ID your friend gave you.".into(),
            _ => self.join_party(self.pu.link.clone(), pw),
        }
    }

    // ------------------------------------------------------------ keeping everyone in step

    /// Picks up the result of hosting or joining, whichever page is open.
    fn poll_joining(&mut self, ctx: &egui::Context) {
        let Some((rx, _, _)) = &self.pu.joining else { return };
        ctx.request_repaint_after(Duration::from_millis(250));
        let Ok(res) = rx.try_recv() else { return };
        self.pu.joining = None;
        let mut show_ids = false;
        match res {
            Ok(p) => {
                self.pu.view = p.snapshot();
                self.pu.followed = None;
                self.pu.rev_seen = 0;
                self.pu.last_line = self.pu.view.chat.last().map_or(0, |l| l.id);
                if self.pu.announce {
                    self.pu.announce = false;
                    show_ids = p.is_host();
                }
                self.pu.party = Some(p);
                self.pu.finder = None;
                self.pu.dialog = if show_ids { Dialog::Created } else { Dialog::None };
                self.pu.password.clear();
                self.pu.link.clear();
                self.pu.picked.clear();
            }
            Err(e) => self.pu.error = e,
        }
    }

    pub(crate) fn party_tick(&mut self, ctx: &egui::Context) {
        self.poll_joining(ctx);
        if self.pu.party.is_none() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(200));
        if self.pu.party.as_ref().is_some_and(|p| p.connection_lost()) {
            let host_left = self.pu.view.ended;
            let removed = self.pu.party.as_ref().is_some_and(|p| p.was_removed());
            self.leave_party();
            self.home_toast = Some((if removed { "The host removed you from the party" } else if host_left { "The party ended" } else { "Lost connection to the party" }.into(), Instant::now()));
            return;
        }
        // Host: say what is playing.
        if self.pu.party.as_ref().is_some_and(|p| p.is_host()) {
            let vault_video = self.session.as_ref().is_some_and(|m| m.media_url.starts_with("sdvault://"));
            if vault_video {
                self.vault_party_prompt();
            }
            let (media, path) = if self.player_open && self.session.is_some() && !self.session_source.is_empty() && (!vault_video || self.vault_share_granted(vault_ui::Share::Party)) {
                let local = self.session.as_ref().is_some_and(|m| m.is_local);
                let title = if self.title.is_empty() { "Video".to_string() } else { self.title.clone() };
                if local {
                    (Some(Media { title, url: String::new(), hosted: true }), Some(PathBuf::from(&self.session_source)))
                } else {
                    (Some(Media { title, url: self.session_source.clone(), hosted: false }), None)
                }
            } else {
                (None, None)
            };
            if let Some(p) = &self.pu.party {
                p.publish(media, path, self.snap.position, self.snap.paused);
            }
        }
        // Refresh our copy of the room a few times a second.
        if self.pu.refreshed.elapsed() >= Duration::from_millis(150) {
            if let Some(p) = &self.pu.party {
                self.pu.view = p.snapshot();
            }
            self.pu.refreshed = Instant::now();
            self.pu.view_at = Instant::now();
            let fresh: Vec<party::Line> = self.pu.view.chat.iter().filter(|l| l.id > self.pu.last_line).cloned().collect();
            if let Some(last) = fresh.last() {
                self.pu.last_line = last.id;
            }
            let me = self.pu.party.as_ref().map_or(0, |p| p.me);
            for l in fresh {
                let who = self.pu.view.members.iter().find(|m| m.id == l.from).map(|m| m.name.clone()).unwrap_or_else(|| "Someone".into());
                if l.from != me && !self.pu.hub_open {
                    self.pu.unread = true;
                }
                self.pu.toasts.push((who, l.text, Instant::now()));
            }
            self.pu.toasts.retain(|t| t.2.elapsed() < Duration::from_secs(9));
            if self.pu.toasts.len() > 5 {
                let drop = self.pu.toasts.len() - 5;
                self.pu.toasts.drain(..drop);
            }
        }
        // Guest: open what the host opened, then follow the host's clock.
        let is_guest = self.pu.party.as_ref().is_some_and(|p| !p.is_host());
        if !is_guest {
            return;
        }
        let mut state = self.pu.view.state.clone();
        state.age_ms += self.pu.view_at.elapsed().as_millis() as u64;
        let Some(media) = state.media.clone() else { return };
        let target = if media.hosted { self.pu.party.as_ref().and_then(|p| p.hosted_url()).unwrap_or_default() } else { media.url.clone() };
        if self.pu.followed.as_ref() != Some(&media) {
            if self.opening.is_none() && self.source_rx.is_none() && !target.is_empty() {
                self.pu.followed = Some(media);
                self.pu.rev_seen = 0;
                self.pending_resume_pos = None;
                self.photo_viewer = None;
                self.url = target;
                self.start_open_url();
            }
            return;
        }
        if !self.player_open || self.opening.is_some() || self.session_source != target || self.snap.duration <= 0.0 {
            return;
        }
        let act = party::follow(&state, self.snap.position, self.snap.paused, self.pu.rev_seen);
        self.pu.rev_seen = state.rev;
        if let Some(mpv) = &self.mpv {
            match act {
                Follow::Nothing => {}
                Follow::Seek(t) => mpv.seek_absolute(t.max(0.0)),
                Follow::Pause(p) => mpv.set_paused(p),
            }
        }
    }

    // ------------------------------------------------------------ overlay

    /// The one small square: your face and the head count. Drag it anywhere; click and it opens
    /// into Chat and People. Returns (remove/ban, unban, leave, message to send).
    fn hub(&mut self, ctx: &egui::Context, view: &party::Snapshot, me: u32, is_host: bool, unread: bool) -> (Option<(u32, bool)>, Option<String>, bool, Option<String>) {
        let scr = ctx.screen_rect();
        let t = ctx.animate_bool_with_time(egui::Id::new("party_hub_t"), self.pu.hub_open, 0.2);
        let e = t * t * (3.0 - 2.0 * t);
        let size = Vec2::new(46.0 + 254.0 * e, 46.0 + 334.0 * e);
        let mut pos = self.pu.hub_pos.unwrap_or(Pos2::new(scr.right() - 62.0, scr.top() + 30.0));
        pos.x = pos.x.clamp(scr.left() + 4.0, (scr.right() - size.x - 4.0).max(scr.left() + 4.0));
        pos.y = pos.y.clamp(scr.top() + 4.0, (scr.bottom() - size.y - 4.0).max(scr.top() + 4.0));
        let txs: Vec<Option<TextureHandle>> = view.members.iter().map(|m| self.member_avatar(ctx, m.id, &m.avatar)).collect();
        let my = view.members.iter().position(|m| m.id == me);
        let banned = self.pu.party.as_ref().map(|p| p.banned()).unwrap_or_default();
        let party_id = self.pu.party.as_ref().and_then(|p| p.id());
        let name_of = |id: u32| view.members.iter().find(|m| m.id == id).map(|m| m.name.clone()).unwrap_or_else(|| "Someone".into());
        let (mut kick, mut unban, mut leave, mut send) = (None, None, false, None);
        let (mut open_member, mut typed) = (self.pu.open_member.clone(), std::mem::take(&mut self.pu.typed));
        let (mut drag, mut toggle, mut tab_people) = (Vec2::ZERO, false, self.pu.people_tab);
        let count = view.members.len();
        egui::Area::new(egui::Id::new("party_hub")).order(egui::Order::Foreground).fixed_pos(pos).show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::ZERO, Color32::from_rgba_unmultiplied(10, 10, 11, 215));
            if t < 0.4 {
                let resp = ui.interact(rect, ui.id().with("face"), Sense::click_and_drag());
                drag = resp.drag_delta();
                toggle = resp.clicked();
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let name = my.map(|i| view.members[i].name.as_str()).unwrap_or("?");
                draw_avatar(ui.painter(), rect.center(), 14.0, my.and_then(|i| txs[i].as_ref()), name, None);
                ui.painter().text(rect.right_bottom() - Vec2::new(4.0, 3.0), Align2::RIGHT_BOTTOM, count.to_string(), FontId::proportional(10.5), Color32::from_gray(200));
                if unread {
                    ui.painter().circle_filled(rect.right_top() + Vec2::new(-6.0, 6.0), 3.5, Color32::from_rgb(90, 210, 130));
                }
                return;
            }
            ui.set_opacity(((t - 0.4) / 0.6).clamp(0.0, 1.0));
            let head = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 40.0));
            let grab = ui.interact(head, ui.id().with("head"), Sense::click_and_drag());
            drag = grab.drag_delta();
            let dim = Color32::from_gray(130);
            place(ui, head.shrink2(Vec2::new(14.0, 0.0)), Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                if text_btn(ui, "Chat", if tab_people { dim } else { Color32::WHITE }) {
                    tab_people = false;
                }
                if text_btn(ui, &format!("People  {count}"), if tab_people { Color32::WHITE } else { dim }) {
                    tab_people = true;
                }
            });
            place(ui, head.shrink2(Vec2::new(14.0, 0.0)), Layout::right_to_left(Align::Center), |ui| {
                toggle = text_btn(ui, "Hide", dim);
            });
            hairline(ui, head);
            let body = Rect::from_min_max(rect.min + Vec2::new(14.0, 48.0), rect.max - Vec2::new(14.0, 44.0));
            place(ui, body, Layout::top_down(Align::Min), |ui| {
                if !tab_people {
                    chat_block(ui, view, &name_of, &mut typed, body.height() - 44.0, &mut send);
                    return;
                }
                egui::ScrollArea::vertical().id_salt("party_people_scroll").auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_width(body.width() - 6.0);
                    for (i, m) in view.members.iter().enumerate() {
                        let tag = if m.host { "host" } else if m.id == me { "you" } else { "" };
                        let can = is_host && !m.host && m.id != me;
                        match accordion_row(ui, txs[i].as_ref(), &m.name, tag, can, &mut open_member, &format!("m{}", m.id), &["Remove", "Ban"]) {
                            Some(0) => kick = Some((m.id, false)),
                            Some(1) => kick = Some((m.id, true)),
                            _ => {}
                        }
                    }
                    if is_host && !banned.is_empty() {
                        ui.add_space(12.0);
                        ui.label(egui::RichText::new("Banned").size(11.5).color(Color32::from_gray(120)));
                        for (k, name) in &banned {
                            if accordion_row(ui, None, name, "", true, &mut open_member, &format!("b{k}"), &["Unban"]) == Some(0) {
                                unban = Some(k.clone());
                            }
                        }
                    }
                });
            });
            let foot = Rect::from_min_size(Pos2::new(rect.left() + 14.0, rect.bottom() - 36.0), Vec2::new(rect.width() - 28.0, 30.0));
            place(ui, foot, Layout::left_to_right(Align::Center), |ui| {
                leave = text_btn(ui, if is_host { "Stop party" } else { "Leave party" }, Color32::from_rgb(255, 125, 115));
            });
            if let Some(id) = &party_id {
                place(ui, foot, Layout::right_to_left(Align::Center), |ui| {
                    if text_btn(ui, &format!("ID  {id}"), Color32::from_gray(170)) {
                        ui.ctx().copy_text(id.clone());
                    }
                });
            }
        });
        if drag != Vec2::ZERO {
            self.pu.hub_pos = Some(pos + drag);
        }
        if toggle {
            self.pu.hub_open = !self.pu.hub_open;
            self.pu.unread = false;
        }
        if tab_people != self.pu.people_tab {
            self.pu.open_member = None;
        } else {
            self.pu.open_member = open_member;
        }
        self.pu.people_tab = tab_people;
        self.pu.typed = typed;
        (kick, unban, leave, send)
    }

    pub(crate) fn party_overlay(&mut self, ctx: &egui::Context) {
        let scr = ctx.screen_rect();
        let bar = Rect::from_min_size(Pos2::new(scr.right() - 112.0, scr.top() + 30.0), Vec2::new(96.0, 28.0));
        if self.pu.party.is_none() {
            // No party yet: the eye starts one around whatever is playing.
            if self.player_open && self.pu.dialog == Dialog::None && !self.settings_open {
                if party_buttons(ctx, bar, None, false, false).0 {
                    self.pu.announce = true;
                    self.open_start_dialog();
                }
            }
            return;
        }
        let Some(p) = self.pu.party.as_ref() else { return };
        let (me, is_host) = (p.me, p.is_host());
        let view = self.pu.view.clone();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("party_paint")));
        if !is_host && view.state.media.is_none() {
            painter.text(Pos2::new(scr.center().x, scr.top() + 70.0), Align2::CENTER_CENTER, "Waiting for the host to play something…", FontId::proportional(14.0), Color32::from_white_alpha(170));
        }

        // "Always show the chat": the square opens by itself while nothing plays, and tucks away
        // when a video starts.
        let playing = self.player_open && !self.snap.paused;
        if playing != self.pu.was_playing {
            self.pu.hub_open = false;
        }
        self.pu.was_playing = playing;
        let (kick, unban, leave, send) = if playing { (None, None, false, None) } else { self.hub(ctx, &view, me, is_host, self.pu.unread) };
        if !self.pu.hub_open {
            let mut y = scr.bottom() - 130.0;
            for (who, text, t0) in self.pu.toasts.iter().rev().take(4) {
                let a = (1.0 - ((t0.elapsed().as_secs_f32() - 6.0) / 3.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);
                let g = painter.layout_no_wrap(format!("{who}  {text}"), FontId::proportional(13.0), Color32::from_white_alpha((a * 235.0) as u8));
                let bg = Rect::from_min_size(Pos2::new(scr.left() + 18.0, y - g.size().y - 6.0), g.size() + Vec2::new(18.0, 10.0));
                painter.rect_filled(bg, CornerRadius::ZERO, Color32::from_black_alpha((a * 150.0) as u8));
                painter.galley(bg.min + Vec2::new(9.0, 5.0), g, Color32::WHITE);
                y -= bg.height() + 4.0;
            }
        }
        if let Some(p) = self.pu.party.as_ref() {
            if let Some((id, ban)) = kick {
                p.kick(id, ban);
            }
            if let Some(k) = unban {
                p.unban(&k);
            }
            if let Some(t) = send {
                p.say(&t);
            }
        }
        if leave {
            self.leave_party();
        }
    }
}

/// Two small buttons on a dark pill: the eye (who is watching, with a count) and chat. Before a
/// party exists only the eye shows, and it starts one.
fn party_buttons(ctx: &egui::Context, r: Rect, count: Option<usize>, unread: bool, chat_on: bool) -> (bool, bool) {
    let (mut eye, mut chat) = (false, false);
    let r = if count.is_some() { r } else { Rect::from_min_size(Pos2::new(r.right() - 60.0, r.top()), Vec2::new(60.0, r.height())) };
    egui::Area::new(egui::Id::new("party_eye")).order(egui::Order::Foreground).fixed_pos(r.min).show(ctx, |ui| {
        let (rect, _) = ui.allocate_exact_size(r.size(), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(14), Color32::from_black_alpha(140));
        let eye_rect = Rect::from_min_size(rect.min, Vec2::new(60.0, rect.height()));
        let resp = ui.interact(eye_rect, ui.id().with("eye"), Sense::click());
        let col = if resp.hovered() || count.is_some() { Color32::WHITE } else { Color32::from_white_alpha(170) };
        let c = Pos2::new(eye_rect.left() + 17.0, eye_rect.center().y);
        let st = Stroke::new(1.5_f32, col);
        let pts = |sign: f32| (0..=16).map(|i| {
            let t = i as f32 / 16.0;
            Pos2::new(c.x - 11.0 + 22.0 * t, c.y + sign * 6.5 * (std::f32::consts::PI * t).sin())
        }).collect::<Vec<_>>();
        ui.painter().add(Shape::line(pts(-1.0), st));
        ui.painter().add(Shape::line(pts(1.0), st));
        ui.painter().circle_stroke(c, 3.2, st);
        if let Some(n) = count {
            ui.painter().text(Pos2::new(eye_rect.left() + 35.0, eye_rect.center().y), Align2::LEFT_CENTER, n.to_string(), FontId::proportional(14.0), col);
        }
        eye = resp.on_hover_text(if count.is_some() { "Who is watching" } else { "Watch together" }).on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
        if count.is_some() {
            let cr = Rect::from_min_size(Pos2::new(rect.left() + 60.0, rect.top()), Vec2::new(36.0, rect.height()));
            let resp = ui.interact(cr, ui.id().with("chat"), Sense::click());
            let col = if resp.hovered() || chat_on { Color32::WHITE } else { Color32::from_white_alpha(170) };
            let b = Rect::from_center_size(cr.center() - Vec2::new(2.0, 1.0), Vec2::new(16.0, 11.0));
            ui.painter().rect_stroke(b, CornerRadius::same(3), Stroke::new(1.5_f32, col), egui::StrokeKind::Middle);
            ui.painter().add(Shape::line(vec![Pos2::new(b.left() + 3.5, b.bottom()), Pos2::new(b.left() + 3.5, b.bottom() + 4.0), Pos2::new(b.left() + 8.0, b.bottom())], Stroke::new(1.5_f32, col)));
            if unread {
                ui.painter().circle_filled(Pos2::new(b.right() + 1.0, b.top() - 1.0), 3.5, Color32::from_rgb(112, 214, 124));
            }
            chat = resp.on_hover_text("Chat").on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
        }
    });
    (eye, chat)
}

/// Recent messages and a line to type in.
fn chat_block(ui: &mut egui::Ui, view: &party::Snapshot, name_of: &dyn Fn(u32) -> String, typed: &mut String, height: f32, send: &mut Option<String>) {
    egui::ScrollArea::vertical().id_salt("party_chat_scroll").stick_to_bottom(true).min_scrolled_height(height).max_height(height).auto_shrink([false, false]).show(ui, |ui| {
        if view.chat.is_empty() {
            ui.label(egui::RichText::new("Say hi. Everyone in the party sees this.").size(12.0).color(Color32::from_gray(130)));
        }
        for l in view.chat.iter() {
            ui.horizontal_wrapped(|ui| {
                let who = name_of(l.from);
                ui.label(egui::RichText::new(&who).size(12.5).strong().color(tint_for(&who)));
                ui.label(egui::RichText::new(&l.text).size(12.5).color(Color32::from_gray(225)));
            });
        }
    });
    ui.add_space(6.0);
    let r = ui.add(egui::TextEdit::singleline(typed).hint_text(egui::RichText::new("Message").color(Color32::from_gray(95))).text_color(Color32::WHITE).frame(false).margin(egui::Margin::symmetric(0, 6)).desired_width(f32::INFINITY).font(FontId::proportional(13.0)));
    ui.painter().hline(r.rect.x_range(), r.rect.bottom(), Stroke::new(1.0_f32, Color32::from_white_alpha(if r.has_focus() { 150 } else { 60 })));
    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
        let t = typed.trim().to_string();
        if !t.is_empty() {
            *send = Some(t);
        }
        typed.clear();
        r.request_focus();
    }
}

/// An avatar, a name, a small note under it, and whatever the caller puts on the right.
fn person_row(ui: &mut egui::Ui, tex: Option<&TextureHandle>, name: &str, note: &str, right: impl FnOnce(&mut egui::Ui)) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 52.0), Sense::hover());
    draw_avatar(ui.painter(), Pos2::new(rect.left() + 18.0, rect.center().y), 18.0, tex, name, None);
    ui.painter().text(Pos2::new(rect.left() + 48.0, rect.center().y - 8.0), Align2::LEFT_CENTER, name, FontId::proportional(14.0), Color32::WHITE);
    ui.painter().text(Pos2::new(rect.left() + 48.0, rect.center().y + 10.0), Align2::LEFT_CENTER, note, FontId::proportional(12.0), Color32::from_gray(140));
    place(ui, rect, Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        right(ui);
    });
    hairline(ui, rect);
}

/// A plain row in the settings style: the words on the left, an arrow on the right, a thin line
/// underneath.
fn bar_button(ui: &mut egui::Ui, label: &str, _quiet: bool) -> bool {
    let w = ui.available_width().min(460.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 52.0), Sense::click());
    let col = if resp.hovered() { Color32::WHITE } else { Color32::from_gray(215) };
    ui.painter().text(Pos2::new(rect.left(), rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(14.5), col);
    let c = Pos2::new(rect.right() - 10.0, rect.center().y);
    let st = Stroke::new(1.5_f32, col);
    ui.painter().line_segment([Pos2::new(c.x - 8.0, c.y), Pos2::new(c.x + 6.0, c.y)], st);
    ui.painter().add(Shape::line(vec![Pos2::new(c.x + 1.0, c.y - 5.0), Pos2::new(c.x + 6.0, c.y), Pos2::new(c.x + 1.0, c.y + 5.0)], st));
    hairline(ui, rect);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// Typing happens on a thin line, not in a box.
fn bar_input(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32, mono: bool, enabled: bool) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::hover());
    let mut out = None;
    place(ui, rect, Layout::left_to_right(Align::Center), |ui| {
        ui.visuals_mut().selection.bg_fill = Color32::from_rgba_unmultiplied(77, 148, 255, 70);
        let font = if mono { FontId::monospace(15.0) } else { FontId::proportional(15.0) };
        out = Some(ui.add_enabled(
            enabled,
            egui::TextEdit::singleline(text).hint_text(egui::RichText::new(hint).color(Color32::from_gray(90))).text_color(Color32::WHITE).font(font).frame(false).margin(egui::Margin::symmetric(0, 8)).desired_width(rect.width()),
        ));
    });
    let r = out.unwrap();
    let line = if r.has_focus() { Color32::from_white_alpha(200) } else { Color32::from_white_alpha(70) };
    ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0_f32, line));
    r
}

/// The line to type on, with its action in words beside it. True when pressed or Enter is hit.
fn input_with_action(ui: &mut egui::Ui, text: &mut String, hint: &str, action: &str, busy: bool) -> bool {
    let mut go = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        let r = bar_input(ui, text, hint, ui.available_width() - 110.0, true, !busy);
        go |= r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        go |= text_btn_big(ui, action);
    });
    go
}

/// Plain text you can press, sized to read comfortably.
fn text_btn_big(ui: &mut egui::Ui, label: &str) -> bool {
    let g = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(13.5), Color32::WHITE);
    let (rect, resp) = ui.allocate_exact_size(g.size() + Vec2::new(8.0, 10.0), Sense::click());
    let col = if resp.hovered() { Color32::WHITE } else { Color32::from_gray(185) };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, label, FontId::proportional(13.5), col);
    if resp.hovered() {
        ui.painter().hline(rect.x_range().shrink(4.0), rect.bottom() - 4.0, Stroke::new(1.0_f32, col));
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn text_link(ui: &mut egui::Ui, label: &str) -> bool {
    text_btn_big(ui, label)
}

/// A person, with their options opening underneath when pressed, like the other lists in the app.
/// Returns which option was pressed.
#[allow(clippy::too_many_arguments)]
fn accordion_row(ui: &mut egui::Ui, tex: Option<&TextureHandle>, name: &str, tag: &str, can_open: bool, open: &mut Option<String>, key: &str, actions: &[&str]) -> Option<usize> {
    let is_open = open.as_deref() == Some(key);
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 38.0), if can_open { Sense::click() } else { Sense::hover() });
    let t = ui.ctx().animate_bool_with_time(resp.id.with("acc"), is_open, 0.18);
    draw_avatar(ui.painter(), Pos2::new(rect.left() + 13.0, rect.center().y), 12.0, tex, name, None);
    let col = if can_open && (resp.hovered() || is_open) { Color32::WHITE } else { Color32::from_gray(225) };
    ui.painter().text(Pos2::new(rect.left() + 34.0, rect.center().y), Align2::LEFT_CENTER, name, FontId::proportional(13.0), col);
    let right = rect.right() - if can_open { 20.0 } else { 4.0 };
    if !tag.is_empty() {
        ui.painter().text(Pos2::new(right, rect.center().y), Align2::RIGHT_CENTER, tag, FontId::proportional(11.5), Color32::from_gray(120));
    }
    if can_open {
        let c = Pos2::new(rect.right() - 8.0, rect.center().y);
        let s = 1.0 - 2.0 * t;
        let st = Stroke::new(1.3_f32, Color32::from_gray(150));
        ui.painter().add(Shape::line(vec![Pos2::new(c.x - 4.0, c.y - 2.0 * s), Pos2::new(c.x, c.y + 2.0 * s), Pos2::new(c.x + 4.0, c.y - 2.0 * s)], st));
        if resp.clicked() {
            *open = if is_open { None } else { Some(key.to_string()) };
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    let mut picked = None;
    if t > 0.01 {
        let (arect, _) = ui.allocate_exact_size(Vec2::new(w, 32.0 * t), Sense::hover());
        if t > 0.9 {
            place(ui, Rect::from_min_size(arect.min + Vec2::new(34.0, 0.0), Vec2::new(w - 34.0, 32.0)), Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 18.0;
                for (i, a) in actions.iter().enumerate() {
                    let c = if *a == "Ban" { Color32::from_rgb(255, 125, 115) } else { Color32::from_gray(210) };
                    if text_btn(ui, a, c) {
                        picked = Some(i);
                    }
                }
            });
        }
    }
    if picked.is_some() {
        *open = None;
    }
    picked
}
