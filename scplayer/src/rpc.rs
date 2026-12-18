use discord_rich_presence::{activity, DiscordIpc, DiscordIpcClient};
use std::{
    sync::mpsc::{channel, Sender},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

pub enum RpcMsg {
    Playing {
        title: String,
        artist: String,
        art: Option<String>,
        url: Option<String>,
        pos_ms: u64,
        dur_ms: u64,
    },
    Paused {
        title: String,
        artist: String,
        art: Option<String>,
    },
    Clear,
}

pub struct Rpc {
    tx: Option<Sender<RpcMsg>>,
}

impl Rpc {
    pub fn spawn(app_id: &str) -> Self {
        if app_id.trim().is_empty() {
            return Self { tx: None };
        }
        let app_id = app_id.trim().to_string();
        let (tx, rx) = channel::<RpcMsg>();
        thread::spawn(move || {
            let mut client: Option<DiscordIpcClient> = None;
            for msg in rx {
                // Discord мог быть закрыт — переподключаемся при следующем событии
                if client.is_none() {
                    if let Ok(mut c) = DiscordIpcClient::new(&app_id) {
                        if c.connect().is_ok() {
                            client = Some(c);
                        }
                    }
                }
                let Some(c) = client.as_mut() else { continue };
                let res = match &msg {
                    RpcMsg::Clear => c.clear_activity(),
                    RpcMsg::Paused { title, artist, art } => {
                        let mut assets = activity::Assets::new().small_text("Пауза");
                        if let Some(a) = art {
                            assets = assets.large_image(a);
                        }
                        c.set_activity(
                            activity::Activity::new()
                                .activity_type(activity::ActivityType::Listening)
                                .details(title)
                                .state(artist)
                                .assets(assets),
                        )
                    }
                    RpcMsg::Playing { title, artist, art, url, pos_ms, dur_ms } => {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        let start = now - *pos_ms as i64;
                        let mut ts = activity::Timestamps::new().start(start / 1000);
                        if *dur_ms > 0 {
                            ts = ts.end((start + *dur_ms as i64) / 1000);
                        }
                        let mut assets = activity::Assets::new().large_text("SoundCloud");
                        if let Some(a) = art {
                            assets = assets.large_image(a);
                        }
                        let mut act = activity::Activity::new()
                            .activity_type(activity::ActivityType::Listening)
                            .details(title)
                            .state(artist)
                            .timestamps(ts)
                            .assets(assets);
                        if let Some(u) = url {
                            act = act.buttons(vec![activity::Button::new("Слушать на SoundCloud", u)]);
                        }
                        c.set_activity(act)
                    }
                };
                if res.is_err() {
                    client = None;
                }
            }
        });
        Self { tx: Some(tx) }
    }

    pub fn send(&self, m: RpcMsg) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(m);
        }
    }
}
