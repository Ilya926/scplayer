use crate::{api::Api, config};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct User {
    #[serde(default)]
    pub username: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Track {
    pub id: u64,
    #[serde(default)]
    pub urn: Option<String>,
    #[serde(default)]
    pub title: String,
    /// миллисекунды
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    #[serde(default)]
    pub streamable: Option<bool>,
    #[serde(default)]
    pub user: Option<User>,
}

impl Track {
    pub fn urn(&self) -> String {
        self.urn
            .clone()
            .unwrap_or_else(|| format!("soundcloud:tracks:{}", self.id))
    }
    pub fn artist(&self) -> &str {
        self.user.as_ref().map(|u| u.username.as_str()).unwrap_or("")
    }
    pub fn art_big(&self) -> Option<String> {
        self.artwork_url
            .as_ref()
            .map(|u| u.replace("-large.", "-t500x500."))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Playlist {
    pub id: u64,
    pub title: String,
    pub tracks: Vec<Track>,
}

/// Локальный кэш библиотеки аккаунта (лайки + плейлисты)
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Library {
    pub likes: Vec<Track>,
    pub playlists: Vec<Playlist>,
    pub synced_at: u64,
}

impl Library {
    pub fn load() -> Self {
        config::read_json("library.json").unwrap_or_default()
    }
    pub fn save(&self) {
        config::write_json("library.json", self);
    }
    pub fn liked_ids(&self) -> HashSet<u64> {
        self.likes.iter().map(|t| t.id).collect()
    }
}

/// Полная подтяжка лайков и плейлистов с сервера (сервер — источник истины)
pub fn pull(api: &Api) -> Result<Library> {
    let likes = api.my_likes()?;
    let playlists = api.my_playlists()?;
    let lib = Library {
        likes,
        playlists,
        synced_at: config::now(),
    };
    lib.save();
    Ok(lib)
}
