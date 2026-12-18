use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    /// client_id приложения из developers.soundcloud.com
    pub client_id: String,
    pub client_secret: String,
    /// Должен ТОЧНО совпадать с Redirect URI, указанным в настройках приложения SoundCloud
    pub redirect_uri: String,
    /// Application ID из discord.com/developers (имя приложения увидят в статусе)
    pub discord_app_id: String,
    pub volume: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: "http://127.0.0.1:53682/callback".into(),
            discord_app_id: String::new(),
            volume: 0.8,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

pub fn config_dir() -> PathBuf {
    let d = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("scplayer");
    let _ = fs::create_dir_all(&d);
    d
}

pub fn cache_dir() -> PathBuf {
    let d = dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("scplayer");
    let _ = fs::create_dir_all(&d);
    d
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn read_json<T: DeserializeOwned>(name: &str) -> Option<T> {
    let s = fs::read_to_string(config_dir().join(name)).ok()?;
    serde_json::from_str(&s).ok()
}

pub fn write_json<T: Serialize>(name: &str, v: &T) {
    if let Ok(s) = serde_json::to_string(v) {
        let _ = fs::write(config_dir().join(name), s);
    }
}

pub fn load_config() -> Config {
    read_json("config.json").unwrap_or_else(|| {
        let c = Config::default();
        write_json("config.json", &c);
        c
    })
}

pub fn save_config(c: &Config) {
    write_json("config.json", c);
}

pub fn load_tokens() -> Option<Tokens> {
    read_json("tokens.json")
}

pub fn save_tokens(t: &Tokens) {
    write_json("tokens.json", t);
}

pub fn clear_tokens() {
    let _ = fs::remove_file(config_dir().join("tokens.json"));
}
