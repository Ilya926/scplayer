#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

mod api;
mod audio;
mod auth;
mod config;
mod fmp4;
mod model;
mod rpc;
mod wave;

use api::Api;
use audio::{Cmd, Event, Player};
use config::Config;
use eframe::egui;
use model::{Library, Track};
use rpc::{Rpc, RpcMsg};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        mpsc::{channel, Receiver, Sender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

enum Msg {
    LoggedIn(Result<(), String>),
    Library(Library),
    Search(Vec<Track>),
    Wave(Vec<Track>),
    Status(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Wave,
    Likes,
    Playlists,
    Search,
}

#[derive(Default)]
struct Clock {
    base: Duration,
    since: Option<Instant>,
}
impl Clock {
    fn restart(&mut self) {
        self.base = Duration::ZERO;
        self.since = Some(Instant::now());
    }
    fn pause(&mut self) {
        if let Some(s) = self.since.take() {
            self.base += s.elapsed();
        }
    }
    fn resume(&mut self) {
        if self.since.is_none() {
            self.since = Some(Instant::now());
        }
    }
    fn elapsed(&self) -> Duration {
        self.base + self.since.map(|s| s.elapsed()).unwrap_or_default()
    }
}

fn fmt_time(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

struct App {
    api: Arc<Api>,
    cfg: Config,
    player: Player,
    audio_rx: Receiver<Event>,
    rpc: Rpc,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,

    lib: Library,
    liked: HashSet<u64>,
    tab: Tab,
    selected_pl: usize,
    search: String,
    results: Vec<Track>,

    now: Option<Track>,
    clock: Clock,
    paused: bool,
    loading: bool,
    queue: VecDeque<Track>,
    errors_in_row: u8,

    wave_on: bool,
    wave_queue: VecDeque<Track>,
    wave_fetching: bool,
    wave_waiting: bool,
    wave_seen: HashSet<u64>,
    wave_skips: HashMap<String, u32>,
    wave_blocked: HashSet<String>,

    logging_in: bool,
    syncing: bool,
    last_sync: Instant,
    status: String,
}

impl App {
    fn new() -> Self {
        let cfg = config::load_config();
        let api = Arc::new(Api::new(cfg.clone()));
        let (atx, audio_rx) = channel();
        let player = Player::spawn(api.clone(), atx, cfg.volume);
        let rpc = Rpc::spawn(&cfg.discord_app_id);
        let (tx, rx) = channel();
        let lib = Library::load();
        let liked = lib.liked_ids();
        let mut app = Self {
            api,
            cfg,
            player,
            audio_rx,
            rpc,
            tx,
            rx,
            lib,
            liked,
            tab: Tab::Wave,
            selected_pl: 0,
            search: String::new(),
            results: vec![],
            now: None,
            clock: Clock::default(),
            paused: false,
            loading: false,
            queue: VecDeque::new(),
            errors_in_row: 0,
            wave_on: false,
            wave_queue: VecDeque::new(),
            wave_fetching: false,
            wave_waiting: false,
            wave_seen: HashSet::new(),
            wave_skips: HashMap::new(),
            wave_blocked: HashSet::new(),
            logging_in: false,
            syncing: false,
            last_sync: Instant::now(),
            status: String::new(),
        };
        if app.api.is_logged_in() {
            app.start_sync();
        }
        app
    }

    // ---------- сеть в фоне ----------
    fn start_login(&mut self) {
        self.logging_in = true;
        let (api, tx) = (self.api.clone(), self.tx.clone());
        thread::spawn(move || {
            let r = api.login().map_err(|e| e.to_string());
            let _ = tx.send(Msg::LoggedIn(r));
        });
    }

    fn start_sync(&mut self) {
        if self.syncing {
            return;
        }
        self.syncing = true;
        self.last_sync = Instant::now();
        let (api, tx) = (self.api.clone(), self.tx.clone());
        thread::spawn(move || match model::pull(&api) {
            Ok(l) => {
                let _ = tx.send(Msg::Library(l));
            }
            Err(e) => {
                let _ = tx.send(Msg::Status(format!("Синхронизация не удалась: {e}")));
            }
        });
    }

    fn start_search(&mut self) {
        let q = self.search.trim().to_string();
        if q.is_empty() {
            return;
        }
        let (api, tx) = (self.api.clone(), self.tx.clone());
        thread::spawn(move || match api.search(&q) {
            Ok(r) => {
                let _ = tx.send(Msg::Search(r));
            }
            Err(e) => {
                let _ = tx.send(Msg::Status(format!("Поиск: {e}")));
            }
        });
    }

    fn fetch_wave(&mut self) {
        if self.wave_fetching {
            return;
        }
        self.wave_fetching = true;
        let (api, tx) = (self.api.clone(), self.tx.clone());
        let likes = self.lib.likes.clone();
        let seen = self.wave_seen.clone();
        let blocked = self.wave_blocked.clone();
        thread::spawn(move || {
            let batch = wave::build_batch(&api, &likes, &seen, &blocked);
            let _ = tx.send(Msg::Wave(batch));
        });
    }

    // ---------- плеер ----------
    fn start_track(&mut self, t: Track) {
        self.loading = true;
        self.status = format!("Загрузка: {}", t.title);
        self.player.send(Cmd::Play(t));
    }

    fn play_from(&mut self, list: Vec<Track>, i: usize) {
        self.wave_on = false;
        self.queue = list.iter().skip(i + 1).cloned().collect();
        if let Some(t) = list.get(i).cloned() {
            self.start_track(t);
        }
    }

    fn start_wave(&mut self) {
        if self.lib.likes.is_empty() {
            self.status = "Для «Моей волны» нужны лайки: поставь несколько треков".into();
            return;
        }
        self.wave_on = true;
        self.wave_queue.clear();
        self.wave_waiting = true;
        self.status = "Собираю волну…".into();
        self.fetch_wave();
    }

    fn next(&mut self) {
        let t = if self.wave_on {
            if self.wave_queue.len() < 4 {
                self.fetch_wave();
            }
            self.wave_queue.pop_front()
        } else {
            self.queue.pop_front()
        };
        match t {
            Some(t) => self.start_track(t),
            None => {
                if self.wave_on && self.wave_fetching {
                    self.wave_waiting = true; // дождёмся пачки
                } else {
                    self.stop();
                }
            }
        }
    }

    fn user_skip(&mut self) {
        if self.wave_on && self.clock.elapsed() < Duration::from_secs(30) {
            if let Some(t) = &self.now {
                let a = t.artist().to_string();
                let n = self.wave_skips.entry(a.clone()).or_insert(0);
                *n += 1;
                if *n >= 2 {
                    self.wave_blocked.insert(a);
                }
            }
        }
        self.next();
    }

    fn stop(&mut self) {
        self.player.send(Cmd::Stop);
        self.now = None;
        self.paused = false;
        self.loading = false;
        self.wave_waiting = false;
        self.clock = Clock::default();
        self.rpc.send(RpcMsg::Clear);
    }

    fn toggle_pause(&mut self) {
        let Some(t) = self.now.clone() else { return };
        if self.paused {
            self.player.send(Cmd::Resume);
            self.clock.resume();
            self.paused = false;
            self.send_playing(&t);
        } else {
            self.player.send(Cmd::Pause);
            self.clock.pause();
            self.paused = true;
            self.rpc.send(RpcMsg::Paused {
                title: t.title.clone(),
                artist: t.artist().to_string(),
                art: t.art_big(),
            });
        }
    }

    fn send_playing(&self, t: &Track) {
        self.rpc.send(RpcMsg::Playing {
            title: t.title.clone(),
            artist: t.artist().to_string(),
            art: t.art_big(),
            url: t.permalink_url.clone(),
            pos_ms: self.clock.elapsed().as_millis() as u64,
            dur_ms: t.duration,
        });
    }

    fn toggle_like(&mut self, t: &Track) {
        let (api, id, urn) = (self.api.clone(), t.id, t.urn());
        if self.liked.remove(&id) {
            self.lib.likes.retain(|x| x.id != id);
            thread::spawn(move || {
                let _ = api.unlike(&urn);
            });
        } else {
            self.liked.insert(id);
            self.lib.likes.insert(0, t.clone());
            thread::spawn(move || {
                let _ = api.like(&urn);
            });
        }
        self.lib.save();
    }

    // ---------- входящие сообщения ----------
    fn poll(&mut self) {
        while let Ok(ev) = self.audio_rx.try_recv() {
            match ev {
                Event::Started(t) => {
                    self.loading = false;
                    self.paused = false;
                    self.errors_in_row = 0;
                    self.status.clear();
                    self.clock.restart();
                    self.wave_seen.insert(t.id);
                    self.send_playing(&t);
                    self.now = Some(t);
                }
                Event::Ended => self.next(),
                Event::Error(e) => {
                    self.status = e;
                    self.errors_in_row += 1;
                    if self.errors_in_row < 3 {
                        self.next();
                    } else {
                        self.stop();
                    }
                }
            }
        }
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::LoggedIn(r) => {
                    self.logging_in = false;
                    match r {
                        Ok(()) => self.start_sync(),
                        Err(e) => self.status = format!("Вход: {e}"),
                    }
                }
                Msg::Library(l) => {
                    self.liked = l.liked_ids();
                    self.lib = l;
                    self.syncing = false;
                    if self.selected_pl >= self.lib.playlists.len() {
                        self.selected_pl = 0;
                    }
                }
                Msg::Search(r) => self.results = r,
                Msg::Wave(b) => {
                    self.wave_fetching = false;
                    let empty = b.is_empty();
                    self.wave_queue.extend(b);
                    if self.wave_on && self.wave_waiting {
                        if let Some(t) = self.wave_queue.pop_front() {
                            self.wave_waiting = false;
                            self.start_track(t);
                        } else if empty {
                            self.wave_waiting = false;
                            self.status = "Волна ничего не нашла — поставь больше лайков".into();
                        }
                    }
                }
                Msg::Status(s) => {
                    self.syncing = false;
                    self.status = s;
                }
            }
        }
    }

    fn current_list(&self) -> &[Track] {
        match self.tab {
            Tab::Likes => &self.lib.likes,
            Tab::Playlists => self
                .lib
                .playlists
                .get(self.selected_pl)
                .map(|p| p.tracks.as_slice())
                .unwrap_or(&[]),
            Tab::Search => &self.results,
            Tab::Wave => &[],
        }
    }
}

/// Виртуализированный список: рисуются только видимые строки → мало CPU и ОЗУ
fn track_list(ui: &mut egui::Ui, tracks: &[Track], liked: &HashSet<u64>, now_id: Option<u64>) -> (Option<usize>, Option<usize>) {
    let mut play = None;
    let mut like = None;
    let row_h = ui.text_style_height(&egui::TextStyle::Body) + ui.spacing().item_spacing.y + 4.0;
    egui::ScrollArea::vertical().auto_shrink([false; 2]).show_rows(ui, row_h, tracks.len(), |ui, range| {
        for i in range {
            let t = &tracks[i];
            ui.horizontal(|ui| {
                let heart = if liked.contains(&t.id) { "♥" } else { "♡" };
                if ui.small_button(heart).clicked() {
                    like = Some(i);
                }
                let label = format!("{} — {}", t.artist(), t.title);
                let resp = ui.selectable_label(now_id == Some(t.id), label);
                if resp.clicked() {
                    play = Some(i);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.weak(fmt_time(Duration::from_millis(t.duration)));
                });
            });
        }
    });
    (play, like)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll();
        if self.api.is_logged_in() && !self.syncing && self.last_sync.elapsed() > Duration::from_secs(600) {
            self.start_sync();
        }

        if !self.api.is_logged_in() {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(80.0);
                    ui.heading("SC Player");
                    ui.add_space(12.0);
                    if self.cfg.client_id.is_empty() || self.cfg.client_secret.is_empty() {
                        ui.label("Впиши client_id и client_secret приложения SoundCloud в файл:");
                        ui.monospace(config::config_dir().join("config.json").display().to_string());
                        ui.label("и перезапусти плеер.");
                    } else if self.logging_in {
                        ui.label("Жду подтверждения в браузере…");
                    } else if ui.button("Войти через SoundCloud").clicked() {
                        self.start_login();
                    }
                    if !self.status.is_empty() {
                        ui.add_space(8.0);
                        ui.colored_label(egui::Color32::LIGHT_RED, &self.status);
                    }
                });
            });
            ctx.request_repaint_after(Duration::from_millis(500));
            return;
        }

        // ---------- нижняя панель плеера ----------
        egui::TopBottomPanel::bottom("player").show(ctx, |ui| {
            ui.add_space(4.0);
            let now = self.now.clone();
            match &now {
                Some(t) => {
                    ui.horizontal(|ui| {
                        ui.strong(t.title.as_str());
                        ui.label(format!("— {}", t.artist()));
                    });
                    let el = self.clock.elapsed();
                    let total = Duration::from_millis(t.duration);
                    let frac = if t.duration > 0 { (el.as_secs_f32() / total.as_secs_f32()).min(1.0) } else { 0.0 };
                    ui.add(egui::ProgressBar::new(frac).text(format!("{} / {}", fmt_time(el), fmt_time(total))));
                }
                None => {
                    ui.label(if self.loading { "Загрузка…" } else { "Ничего не играет" });
                }
            }
            ui.horizontal(|ui| {
                if ui.button("⏮").clicked() {
                    if let Some(t) = self.now.clone() {
                        self.start_track(t);
                    }
                }
                let pp = if self.paused { "▶" } else { "⏸" };
                if ui.button(pp).clicked() {
                    self.toggle_pause();
                }
                if ui.button("⏭").clicked() {
                    self.user_skip();
                }
                if ui.button("⏹").clicked() {
                    self.stop();
                }
                if let Some(t) = &now {
                    let heart = if self.liked.contains(&t.id) { "♥ В лайках" } else { "♡ Лайк" };
                    if ui.button(heart).clicked() {
                        let t = t.clone();
                        self.toggle_like(&t);
                    }
                }
                ui.separator();
                let mut v = self.cfg.volume;
                if ui.add(egui::Slider::new(&mut v, 0.0..=1.0).show_value(false)).changed() {
                    self.cfg.volume = v;
                    self.player.send(Cmd::Volume(v));
                }
            });
            if !self.status.is_empty() {
                ui.colored_label(egui::Color32::LIGHT_YELLOW, &self.status);
            }
            ui.add_space(4.0);
        });

        // ---------- верхняя панель ----------
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Wave, "🌊 Моя волна");
                ui.selectable_value(&mut self.tab, Tab::Likes, format!("Лайки ({})", self.lib.likes.len()));
                ui.selectable_value(&mut self.tab, Tab::Playlists, "Плейлисты");
                ui.selectable_value(&mut self.tab, Tab::Search, "Поиск");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Выйти").clicked() {
                        self.stop();
                        self.api.logout();
                    }
                    if self.syncing {
                        ui.weak("синхронизация…");
                    } else if ui.small_button("⟳").on_hover_text("Синхронизировать сейчас").clicked() {
                        self.start_sync();
                    }
                });
            });
        });

        // ---------- центр ----------
        let mut play_req: Option<usize> = None;
        let mut like_req: Option<usize> = None;
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Wave => {
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.heading("Моя волна");
                    ui.label("Бесконечный поток по твоим лайкам и похожим трекам.");
                    ui.label("Часто пропускаешь исполнителя — он выпадет из волны.");
                    ui.add_space(12.0);
                    if ui.button(if self.wave_on { "▶ Перезапустить волну" } else { "▶ Запустить волну" }).clicked() {
                        self.start_wave();
                    }
                });
            }
            Tab::Playlists => {
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("pl")
                        .selected_text(
                            self.lib.playlists.get(self.selected_pl).map(|p| p.title.clone()).unwrap_or_else(|| "—".into()),
                        )
                        .show_ui(ui, |ui| {
                            for (i, p) in self.lib.playlists.iter().enumerate() {
                                ui.selectable_value(&mut self.selected_pl, i, format!("{} ({})", p.title, p.tracks.len()));
                            }
                        });
                });
                let now_id = self.now.as_ref().map(|t| t.id);
                let (p, l) = track_list(ui, self.current_list(), &self.liked, now_id);
                play_req = p;
                like_req = l;
            }
            Tab::Search => {
                ui.horizontal(|ui| {
                    let r = ui.text_edit_singleline(&mut self.search);
                    if (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) || ui.button("Найти").clicked() {
                        self.start_search();
                    }
                });
                let now_id = self.now.as_ref().map(|t| t.id);
                let (p, l) = track_list(ui, self.current_list(), &self.liked, now_id);
                play_req = p;
                like_req = l;
            }
            Tab::Likes => {
                let now_id = self.now.as_ref().map(|t| t.id);
                let (p, l) = track_list(ui, self.current_list(), &self.liked, now_id);
                play_req = p;
                like_req = l;
            }
        });
        if let Some(i) = play_req {
            let list = self.current_list().to_vec();
            self.play_from(list, i);
        }
        if let Some(i) = like_req {
            if let Some(t) = self.current_list().get(i).cloned() {
                self.toggle_like(&t);
            }
        }

        let idle = self.now.is_none() || self.paused;
        ctx.request_repaint_after(Duration::from_millis(if idle { 1000 } else { 500 }));
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.rpc.send(RpcMsg::Clear);
        config::save_config(&self.cfg);
        self.player.send(Cmd::Stop);
        let _ = std::fs::remove_dir_all(config::cache_dir());
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([880.0, 600.0])
            .with_title("SC Player"),
        ..Default::default()
    };
    eframe::run_native("SC Player", options, Box::new(|_cc| Ok(Box::new(App::new()))))
}
