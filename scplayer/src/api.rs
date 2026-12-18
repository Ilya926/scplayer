use crate::{
    auth, fmp4,
    config::{self, now, Config, Tokens},
    model::{Playlist, Track},
};
use anyhow::{anyhow, bail, Result};
use m3u8_rs::Playlist as M3u8;
use reqwest::{blocking::Client, blocking::RequestBuilder, Method};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    sync::Mutex,
    time::Duration,
};
use url::Url;

const BASE: &str = "https://api.soundcloud.com";

pub struct Api {
    http: Client,
    cfg: Config,
    tokens: Mutex<Option<Tokens>>,
}

impl Api {
    pub fn new(cfg: Config) -> Self {
        let http = Client::builder()
            .user_agent("scplayer/0.1")
            .timeout(Duration::from_secs(30))
            .build()
            .expect("http client");
        Self {
            http,
            cfg,
            tokens: Mutex::new(config::load_tokens()),
        }
    }

    pub fn is_logged_in(&self) -> bool {
        self.tokens.lock().unwrap().is_some()
    }

    pub fn login(&self) -> Result<()> {
        let t = auth::login(&self.cfg, &self.http)?;
        config::save_tokens(&t);
        *self.tokens.lock().unwrap() = Some(t);
        Ok(())
    }

    pub fn logout(&self) {
        if let Ok(rb) = self.req(Method::POST, "/disconnect") {
            let _ = rb.send();
        }
        config::clear_tokens();
        *self.tokens.lock().unwrap() = None;
    }

    fn token(&self) -> Result<String> {
        let mut g = self.tokens.lock().unwrap();
        let t = g.as_mut().ok_or_else(|| anyhow!("Нужен вход в аккаунт"))?;
        if t.expires_at <= now() + 60 {
            let nt = auth::refresh(&self.cfg, &self.http, t)?;
            config::save_tokens(&nt);
            *t = nt;
        }
        Ok(t.access_token.clone())
    }

    fn req(&self, m: Method, url: &str) -> Result<RequestBuilder> {
        let url = if url.starts_with("http") {
            url.to_string()
        } else {
            format!("{BASE}{url}")
        };
        Ok(self
            .http
            .request(m, url)
            .header("Authorization", format!("OAuth {}", self.token()?))
            .header("accept", "application/json; charset=utf-8"))
    }

    fn get_json(&self, url: &str) -> Result<Value> {
        let r = self.req(Method::GET, url)?.send()?;
        if !r.status().is_success() {
            bail!("SoundCloud API: {}", r.status());
        }
        Ok(r.json()?)
    }

    fn tracks_from(v: &Value) -> Vec<Track> {
        let arr = if v.is_array() { v } else { &v["collection"] };
        arr.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| serde_json::from_value::<Track>(x.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Обходит постраничную выдачу (linked_partitioning → next_href)
    fn collect_tracks(&self, first: &str) -> Result<Vec<Track>> {
        let mut url = first.to_string();
        let mut out = Vec::new();
        for _ in 0..100 {
            let v = self.get_json(&url)?;
            out.extend(Self::tracks_from(&v));
            match v["next_href"].as_str() {
                Some(n) if !n.is_empty() => url = n.to_string(),
                _ => break,
            }
        }
        Ok(out)
    }

    pub fn my_likes(&self) -> Result<Vec<Track>> {
        self.collect_tracks("/me/likes/tracks?limit=200&linked_partitioning=true")
    }

    pub fn my_playlists(&self) -> Result<Vec<Playlist>> {
        let mut url = "/me/playlists?limit=50&linked_partitioning=true&show_tracks=true".to_string();
        let mut out = Vec::new();
        for _ in 0..40 {
            let v = self.get_json(&url)?;
            let arr = if v.is_array() { &v } else { &v["collection"] };
            for p in arr.as_array().into_iter().flatten() {
                if let (Some(id), Some(title)) = (p["id"].as_u64(), p["title"].as_str()) {
                    out.push(Playlist {
                        id,
                        title: title.to_string(),
                        tracks: Self::tracks_from(&p["tracks"]),
                    });
                }
            }
            match v["next_href"].as_str() {
                Some(n) if !n.is_empty() => url = n.to_string(),
                _ => break,
            }
        }
        Ok(out)
    }

    pub fn search(&self, q: &str) -> Result<Vec<Track>> {
        let u = Url::parse_with_params(
            &format!("{BASE}/tracks"),
            &[("q", q), ("limit", "50"), ("access", "playable")],
        )?;
        Ok(Self::tracks_from(&self.get_json(u.as_str())?))
    }

    pub fn related(&self, urn: &str) -> Result<Vec<Track>> {
        let v = self.get_json(&format!("/tracks/{urn}/related?limit=25"))?;
        Ok(Self::tracks_from(&v))
    }

    pub fn streams(&self, urn: &str) -> Result<Value> {
        self.get_json(&format!("/tracks/{urn}/streams"))
    }

    pub fn like(&self, urn: &str) -> Result<()> {
        self.req(Method::POST, &format!("/likes/tracks/{urn}"))?
            .send()?
            .error_for_status()?;
        Ok(())
    }

    pub fn unlike(&self, urn: &str) -> Result<()> {
        self.req(Method::DELETE, &format!("/likes/tracks/{urn}"))?
            .send()?
            .error_for_status()?;
        Ok(())
    }

    /// Скачивает URL; токен прикладывается только к api.soundcloud.com
    pub fn fetch(&self, url: &str) -> Result<Vec<u8>> {
        let rb = if url.starts_with(BASE) {
            self.req(Method::GET, url)?
        } else {
            self.http.get(url)
        };
        let r = rb.send()?;
        if !r.status().is_success() {
            bail!("HTTP {} при загрузке аудио", r.status());
        }
        Ok(r.bytes()?.to_vec())
    }

    pub fn download_to(&self, url: &str, out: &Path) -> Result<()> {
        let bytes = self.fetch(url)?;
        std::fs::write(out, bytes)?;
        Ok(())
    }

    /// HLS → один файл на диске (в ОЗУ одновременно только пачка сегментов)
    pub fn hls_to_file(&self, url: &str, out: &Path) -> Result<()> {
        let mut pl_url = Url::parse(url)?;
        let mut text = self.fetch(pl_url.as_str())?;
        for _ in 0..3 {
            match m3u8_rs::parse_playlist_res(&text) {
                Ok(M3u8::MasterPlaylist(m)) => {
                    let v = m
                        .variants
                        .first()
                        .ok_or_else(|| anyhow!("пустой master-плейлист"))?;
                    pl_url = pl_url.join(&v.uri)?;
                    text = self.fetch(pl_url.as_str())?;
                }
                Ok(M3u8::MediaPlaylist(mp)) => {
                    // (url, это init-сегмент?)
                    let mut urls: Vec<(String, bool)> = Vec::new();
                    let mut last_map: Option<String> = None;
                    for seg in &mp.segments {
                        if let Some(map) = &seg.map {
                            if last_map.as_deref() != Some(map.uri.as_str()) {
                                urls.push((pl_url.join(&map.uri)?.to_string(), true));
                                last_map = Some(map.uri.clone());
                            }
                        }
                        urls.push((pl_url.join(&seg.uri)?.to_string(), false));
                    }
                    let mut f = BufWriter::new(File::create(out)?);
                    let mut adts: Option<fmp4::Adts> = None;
                    for chunk in urls.chunks(8) {
                        let parts: Vec<Result<Vec<u8>>> = std::thread::scope(|s| {
                            let hs: Vec<_> = chunk
                                .iter()
                                .map(|(u, _)| s.spawn(move || self.fetch(u)))
                                .collect();
                            hs.into_iter()
                                .map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("поток упал"))))
                                .collect()
                        });
                        for ((_, is_init), p) in chunk.iter().zip(parts) {
                            let bytes = p?;
                            if *is_init {
                                // fMP4: запоминаем параметры AAC, init в файл не пишем
                                adts = Some(fmp4::Adts::from_init(&bytes)?);
                            } else if let Some(a) = &adts {
                                let mut buf = Vec::with_capacity(bytes.len() + bytes.len() / 50);
                                a.convert(&bytes, &mut buf)?;
                                f.write_all(&buf)?;
                            } else {
                                f.write_all(&bytes)?; // MP3/ADTS-сегменты как есть
                            }
                        }
                    }
                    f.flush()?;
                    return Ok(());
                }
                Err(e) => bail!("не удалось разобрать m3u8: {e:?}"),
            }
        }
        bail!("слишком глубокая вложенность плейлистов")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Запуск: TEST_HLS_URL=http://127.0.0.1:8000/index.m3u8 cargo test -- --nocapture
    #[test]
    fn hls_to_file_then_decode() {
        let Ok(url) = std::env::var("TEST_HLS_URL") else { return };
        let api = Api::new(Config::default());
        let out = std::env::temp_dir().join("scplayer_test.audio");
        api.hls_to_file(&url, &out).unwrap();
        let dec = rodio::Decoder::new(std::io::BufReader::new(File::open(&out).unwrap()));
        match dec {
            Ok(d) => {
                use rodio::Source;
                let (sr, ch) = (d.sample_rate() as f32, d.channels() as f32);
                let secs = d.count() as f32 / (sr * ch);
                println!("decoded OK: {secs:.1} s of audio");
                assert!(secs > 19.0, "аудио обрезано");
            }
            Err(e) => panic!("decode failed: {e}"),
        }
    }
}
