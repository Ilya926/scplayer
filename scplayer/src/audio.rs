use crate::{api::Api, config, model::Track};
use anyhow::{anyhow, bail, Result};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};
use std::{
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        mpsc::{channel, RecvTimeoutError, Sender},
        Arc,
    },
    thread,
    time::Duration,
};

pub enum Cmd {
    Play(Track),
    Pause,
    Resume,
    Stop,
    Volume(f32),
}

pub enum Event {
    Started(Track),
    Ended,
    Error(String),
}

pub struct Player {
    tx: Sender<Cmd>,
}

impl Player {
    pub fn spawn(api: Arc<Api>, events: Sender<Event>, volume: f32) -> Self {
        let (tx, rx) = channel::<Cmd>();
        thread::spawn(move || {
            // OutputStream нельзя переносить между потоками — создаём внутри
            let (_stream, handle) = match OutputStream::try_default() {
                Ok(x) => x,
                Err(e) => {
                    let _ = events.send(Event::Error(format!("Нет устройства вывода звука: {e}")));
                    return;
                }
            };
            let cache = config::cache_dir();
            let mut sink: Option<Sink> = None;
            let mut vol = volume;
            let mut active = false;
            loop {
                match rx.recv_timeout(Duration::from_millis(400)) {
                    Ok(Cmd::Play(mut t)) => {
                        // если пока шла загрузка пришли новые команды — играем последнюю
                        while let Ok(c) = rx.try_recv() {
                            match c {
                                Cmd::Play(n) => t = n,
                                Cmd::Volume(v) => vol = v,
                                _ => {}
                            }
                        }
                        if let Some(s) = sink.take() {
                            s.stop();
                        }
                        active = false;
                        match prepare(&api, &t, &cache).and_then(|p| open_sink(&handle, &p, vol)) {
                            Ok(s) => {
                                sink = Some(s);
                                active = true;
                                let _ = events.send(Event::Started(t));
                            }
                            Err(e) => {
                                let _ = events.send(Event::Error(format!("{} — {e}", t.title)));
                            }
                        }
                    }
                    Ok(Cmd::Pause) => {
                        if let Some(s) = &sink {
                            s.pause();
                        }
                    }
                    Ok(Cmd::Resume) => {
                        if let Some(s) = &sink {
                            s.play();
                        }
                    }
                    Ok(Cmd::Stop) => {
                        if let Some(s) = sink.take() {
                            s.stop();
                        }
                        active = false;
                    }
                    Ok(Cmd::Volume(v)) => {
                        vol = v;
                        if let Some(s) = &sink {
                            s.set_volume(v);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if active && sink.as_ref().map(|s| s.empty()).unwrap_or(false) {
                            active = false;
                            sink = None;
                            let _ = events.send(Event::Ended);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self { tx }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

fn pick<'a>(v: &'a serde_json::Value, keys: &[&str]) -> Option<(&'a str, &'static str)> {
    for k in keys {
        if let Some(u) = v[*k].as_str() {
            let kind = if k.starts_with("hls") { "hls" } else { "http" };
            return Some((u, kind));
        }
    }
    None
}

/// Кладёт на диск один трек (прошлые удаляются) → оперативка не копится
fn prepare(api: &Api, t: &Track, dir: &Path) -> Result<PathBuf> {
    let out = dir.join(format!("{}.audio", t.id));
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path() != out {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    if out.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(out);
    }
    let streams = api.streams(&t.urn())?;
    let (url, kind) = pick(
        &streams,
        &["hls_aac_160_url", "hls_aac_96_url", "http_mp3_128_url", "hls_mp3_128_url"],
    )
    .ok_or_else(|| anyhow!("у трека нет доступного потока (возможно, только превью/регион)"))?;
    let tmp = dir.join(format!("{}.part", t.id));
    if kind == "hls" {
        api.hls_to_file(url, &tmp)?;
    } else {
        api.download_to(url, &tmp)?;
    }
    fs::rename(&tmp, &out)?;
    Ok(out)
}

/// rodio/symphonia на неподдерживаемых контейнерах иногда паникуют — ловим, чтобы не падал весь плеер
fn try_decode(path: &Path) -> Result<Decoder<BufReader<File>>> {
    let f = BufReader::new(File::open(path)?);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Decoder::new(f)))
        .map_err(|_| anyhow!("декодер аварийно завершился на этом формате"))?
        .map_err(|e| anyhow!("{e}"))
}

fn open_sink(handle: &OutputStreamHandle, path: &Path, vol: f32) -> Result<Sink> {
    let src = match try_decode(path) {
        Ok(d) => d,
        Err(first) => {
            // запасной путь: пересобрать HLS-сегменты в нормальный контейнер через ffmpeg
            let fixed = path.with_extension("m4a");
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-y", "-loglevel", "error", "-i"])
                .arg(path)
                .args(["-c", "copy"])
                .arg(&fixed);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
            if !ok {
                bail!("не удалось декодировать ({first}); поставь ffmpeg в PATH как запасной вариант");
            }
            try_decode(&fixed)?
        }
    };
    let sink = Sink::try_new(handle)?;
    sink.set_volume(vol);
    sink.append(src);
    Ok(sink)
}
