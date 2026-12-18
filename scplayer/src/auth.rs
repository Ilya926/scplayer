use crate::config::{now, Config, Tokens};
use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::{distributions::Alphanumeric, Rng};
use reqwest::blocking::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpListener,
    thread::sleep,
    time::{Duration, Instant},
};
use url::Url;

const AUTH_URL: &str = "https://secure.soundcloud.com/authorize";
const TOKEN_URL: &str = "https://secure.soundcloud.com/oauth/token";

#[derive(Deserialize)]
struct TokenResp {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

fn rand_string(n: usize) -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(n)
        .map(char::from)
        .collect()
}

/// OAuth 2.1 Authorization Code + PKCE через браузер и локальный redirect на 127.0.0.1
pub fn login(cfg: &Config, http: &Client) -> Result<Tokens> {
    if cfg.client_id.is_empty() || cfg.client_secret.is_empty() {
        bail!("В config.json не заполнены client_id / client_secret");
    }
    let verifier = rand_string(64);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = rand_string(24);

    let redirect = Url::parse(&cfg.redirect_uri)?;
    let host = redirect.host_str().unwrap_or("127.0.0.1").to_string();
    let port = redirect
        .port()
        .ok_or_else(|| anyhow!("В redirect_uri нужен порт, например http://127.0.0.1:53682/callback"))?;
    let listener = TcpListener::bind((host.as_str(), port))?;
    listener.set_nonblocking(true)?;

    let auth = Url::parse_with_params(
        AUTH_URL,
        &[
            ("client_id", cfg.client_id.as_str()),
            ("redirect_uri", cfg.redirect_uri.as_str()),
            ("response_type", "code"),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
        ],
    )?;
    open::that(auth.as_str())?;

    let deadline = Instant::now() + Duration::from_secs(180);
    let code = loop {
        if Instant::now() > deadline {
            bail!("Время ожидания входа истекло");
        }
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                sleep(Duration::from_millis(200));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let path = req
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_string();
        let cb = Url::parse(&format!("http://localhost{path}"))?;
        let q: std::collections::HashMap<_, _> = cb.query_pairs().into_owned().collect();
        let reply = |body: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        };
        if let Some(err) = q.get("error") {
            let _ = stream.write_all(reply("<h3>Ошибка входа. Можно закрыть вкладку.</h3>").as_bytes());
            bail!("SoundCloud вернул ошибку: {err}");
        }
        if let Some(code) = q.get("code") {
            if q.get("state") != Some(&state) {
                let _ = stream.write_all(reply("<h3>Неверный state.</h3>").as_bytes());
                bail!("Не совпал state (возможна CSRF-атака)");
            }
            let _ = stream.write_all(reply("<h3>Готово! Можно вернуться в плеер.</h3>").as_bytes());
            break code.clone();
        }
        // favicon и прочие посторонние запросы
        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };

    let resp: TokenResp = http
        .post(TOKEN_URL)
        .header("accept", "application/json; charset=utf-8")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", cfg.client_secret.as_str()),
            ("redirect_uri", cfg.redirect_uri.as_str()),
            ("code_verifier", verifier.as_str()),
            ("code", code.as_str()),
        ])
        .send()?
        .error_for_status()?
        .json()?;
    Ok(Tokens {
        access_token: resp.access_token,
        refresh_token: resp.refresh_token.unwrap_or_default(),
        expires_at: now() + resp.expires_in.unwrap_or(3600),
    })
}

/// Refresh-токены одноразовые: новый нужно сразу сохранить
pub fn refresh(cfg: &Config, http: &Client, old: &Tokens) -> Result<Tokens> {
    let resp: TokenResp = http
        .post(TOKEN_URL)
        .header("accept", "application/json; charset=utf-8")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", cfg.client_secret.as_str()),
            ("refresh_token", old.refresh_token.as_str()),
        ])
        .send()?
        .error_for_status()?
        .json()?;
    Ok(Tokens {
        access_token: resp.access_token,
        refresh_token: resp
            .refresh_token
            .unwrap_or_else(|| old.refresh_token.clone()),
        expires_at: now() + resp.expires_in.unwrap_or(3600),
    })
}
