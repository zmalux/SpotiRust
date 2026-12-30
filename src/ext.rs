//! YouTube e SoundCloud pelo yt-dlp, sem conta em nenhum dos dois.
//!
//! O yt-dlp busca e entrega o áudio; aqui ele é só decodificado e tocado. O áudio fica
//! na memória enquanto toca e nunca vai para o disco.

use crate::{engine::Event, model::*, tools::{self, Tools}};
use anyhow::{Context, Result, anyhow, bail};
use rodio::{Decoder, OutputStream, OutputStreamBuilder, Sink};
use serde_json::Value;
use std::{
    io::Cursor,
    path::Path,
    process::Stdio,
    sync::{Arc, mpsc},
    time::Duration,
};
use tokio::io::AsyncReadExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Source {
    #[default]
    Spotify,
    YouTube,
    SoundCloud,
}

impl Source {
    pub fn from_index(i: i32) -> Source {
        match i {
            1 => Source::YouTube,
            2 => Source::SoundCloud,
            _ => Source::Spotify,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Source::Spotify => "Spotify",
            Source::YouTube => "YouTube",
            Source::SoundCloud => "SoundCloud",
        }
    }
    pub fn of(uri: &str) -> Source {
        match uri.split_once(':') {
            Some(("youtube", _)) => Source::YouTube,
            Some(("soundcloud", _)) => Source::SoundCloud,
            _ => Source::Spotify,
        }
    }
}

/// Teto por faixa: cerca de uma hora em 160 kbps.
const MAX_AUDIO: u64 = 80 << 20;
/// Só formatos que o Symphonia decodifica (AAC e MP3).
const FORMAT: &str = "ba[acodec^=mp4a]/ba[ext=m4a]/ba[acodec=mp3]/ba[ext=mp3]";
/// Reconhece um link dos dois serviços. Qualquer outro endereço é recusado.
pub fn source_of_link(link: &str) -> Option<Source> {
    let rest = link.strip_prefix("https://").or_else(|| link.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    let is = |d: &str| host == d || host.strip_suffix(d).is_some_and(|h| h.ends_with('.'));
    if is("youtube.com") || is("youtu.be") {
        Some(Source::YouTube)
    } else if is("soundcloud.com") {
        Some(Source::SoundCloud)
    } else {
        None
    }
}

/// Endereço da página de uma faixa externa.
pub fn link(uri: &str) -> Option<String> {
    let (kind, id) = uri.split_once(':')?;
    let url = match kind {
        "youtube" => format!("https://www.youtube.com/watch?v={id}"),
        "soundcloud" => id.to_string(),
        _ => return None,
    };
    source_of_link(&url).map(|_| url)
}

/// Aviso de espera para a pessoa.
pub type Notify = dyn Fn(&str) + Send + Sync;

async fn run(home: &Path, notify: &Notify, args: &[&str], target: &str, max: u64, secs: u64) -> Result<Vec<u8>> {
    let t = tools::ensure(home, notify).await?;
    let first = run_once(home, &t, args, target, max, secs).await;
    // Quando um dos serviços muda, a saída costuma ser um yt-dlp mais novo.
    if first.is_err() && tools::update(home, Duration::from_secs(6 * 3600)).await.unwrap_or(false) {
        let t = tools::ensure(home, notify).await?;
        return run_once(home, &t, args, target, max, secs).await;
    }
    first
}

async fn run_once(home: &Path, t: &Tools, args: &[&str], target: &str, max: u64, secs: u64) -> Result<Vec<u8>> {
    let mut cmd = tokio::process::Command::new(&t.ytdlp);
    if let Some(q) = &t.qjs {
        cmd.arg("--js-runtimes").arg(format!("quickjs:{}", q.display()));
    }
    cmd.arg("--cache-dir").arg(home.join("tools").join("cache"));
    cmd.args(["--ignore-config", "--no-warnings", "--no-progress", "--quiet"])
        .args(args)
        // Depois de `--` nada que a pessoa digite vira opção.
        .args(["--", target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().context("o yt-dlp não abriu")?;
    let out = child.stdout.take().context("stdout")?;
    let mut err = child.stderr.take().context("stderr")?;
    let work = async {
        let (mut data, mut msg) = (vec![], String::new());
        let mut out = out.take(max + 1);
        let (a, b) = tokio::join!(out.read_to_end(&mut data), err.read_to_string(&mut msg));
        a?;
        b?;
        if data.len() as u64 > max {
            bail!("a faixa é longa demais para tocar aqui");
        }
        let ok = child.wait().await?.success();
        if !ok || data.is_empty() {
            let line = msg.lines().rev().find(|l| l.contains("ERROR")).unwrap_or("sem resposta");
            bail!("{}", explain(line.trim_start_matches("ERROR: ")));
        }
        Ok(data)
    };
    tokio::time::timeout(Duration::from_secs(secs), work)
        .await
        .map_err(|_| anyhow!("o yt-dlp demorou demais"))?
}

/// Traduz as recusas mais comuns; o resto passa como veio.
fn explain(line: &str) -> String {
    let has = |s: &str| line.contains(s);
    if has("not a bot") {
        "O YouTube recusou este endereço de internet agora. Tente de novo mais tarde.".into()
    } else if has("DRM") {
        "Esta faixa é protegida e só toca no app do SoundCloud.".into()
    } else if has("Private video") || has("Video unavailable") || has("HTTP Error 404") {
        "Esta música não está mais disponível.".into()
    } else {
        format!("yt-dlp: {line}")
    }
}

fn entry(v: &Value, source: Source) -> Option<Track> {
    let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty());
    let uri = match source {
        Source::YouTube => {
            let id = text("id")?;
            // Canais e playlists também aparecem nas buscas; vídeos têm sempre 11 caracteres.
            if id.len() != 11 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
                return None;
            }
            format!("youtube:{id}")
        }
        Source::SoundCloud => {
            let url = text("webpage_url").or(text("url"))?;
            source_of_link(url).filter(|s| *s == Source::SoundCloud)?;
            format!("soundcloud:{url}")
        }
        Source::Spotify => return None,
    };
    let who = text("artist").or(text("channel")).or(text("uploader")).unwrap_or(source.name());
    let thumb = |min: u64| {
        let list = v["thumbnails"].as_array()?;
        let w = |t: &&Value| t["width"].as_u64().unwrap_or(0);
        list.iter()
            .filter(|t| t["url"].as_str().is_some_and(|u| u.starts_with("https://")))
            .filter(|t| w(t) >= min)
            .min_by_key(w)
            .or_else(|| list.iter().max_by_key(w))
            .and_then(|t| t["url"].as_str())
            .map(String::from)
    };
    Some(Track {
        uri,
        name: text("title")?.into(),
        artists: vec![ArtistRef { name: who.trim_end_matches(" - Topic").into(), uri: String::new() }],
        album: source.name().into(),
        album_uri: String::new(),
        cover_small: thumb(80).unwrap_or_default(),
        cover_large: thumb(480).unwrap_or_default(),
        duration_ms: (v["duration"].as_f64().unwrap_or(0.0) * 1000.0) as u32,
        explicit: false,
    })
}

fn parse(v: &Value, source: Source, official_first: bool) -> Vec<TrackRef> {
    let one = std::slice::from_ref(v);
    let list = v["entries"].as_array().map_or(one, |e| e.as_slice());
    let mut out: Vec<(bool, Track)> = list
        .iter()
        .filter_map(|e| {
            // Os canais "- Topic" são os do catálogo do YouTube Music.
            let topic = e["channel"].as_str().is_some_and(|c| c.ends_with(" - Topic"));
            entry(e, source).map(|t| (!topic, t))
        })
        .collect();
    if official_first {
        out.sort_by_key(|(k, _)| *k);
    }
    out.into_iter().map(|(_, t)| Arc::new(t)).collect()
}

/// Busca por texto, ou abre um link de música, álbum ou playlist.
pub async fn search(home: &Path, notify: &Notify, source: Source, q: &str) -> Result<(String, Vec<TrackRef>)> {
    let is_link = q.contains("://");
    let target = if is_link {
        source_of_link(q).context("Cole um link do YouTube, YouTube Music ou SoundCloud.")?;
        q.to_string()
    } else {
        match source {
            Source::YouTube => format!("ytsearch30:{q}"),
            Source::SoundCloud => format!("scsearch30:{q}"),
            Source::Spotify => bail!("fonte errada"),
        }
    };
    let raw = run(home, notify, &["--flat-playlist", "--playlist-end", "500", "-J"], &target, 40 << 20, 60).await?;
    let v: Value = serde_json::from_slice(&raw).context("resposta do yt-dlp")?;
    let title = if is_link { v["title"].as_str().unwrap_or("Link").to_string() } else { String::new() };
    Ok((title, parse(&v, source, !is_link)))
}

pub async fn fetch(home: &Path, notify: &Notify, uri: &str) -> Result<Arc<[u8]>> {
    let url = link(uri).context("endereço inválido")?;
    let data = run(home, notify, &["--no-playlist", "-f", FORMAT, "-o", "-"], &url, MAX_AUDIO, 180).await?;
    Ok(data.into())
}

fn decode(data: Arc<[u8]>) -> Result<Decoder<Cursor<Arc<[u8]>>>> {
    let len = data.len() as u64;
    Decoder::builder()
        .with_data(Cursor::new(data))
        .with_byte_len(len)
        .with_seekable(true)
        .build()
        .context("formato de áudio não reconhecido")
}

enum Msg {
    Load(u64, Arc<[u8]>, u32),
    Play,
    Pause,
    Stop,
    Seek(u32),
    Volume(f32),
}

/// Player das fontes externas. A saída de áudio vive numa thread própria e só fica
/// aberta enquanto há algo carregado.
pub struct Player(mpsc::Sender<Msg>);

impl Player {
    pub fn new(volume: f32, on_event: impl Fn(Event) + Send + 'static) -> Player {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("fontes-externas".into())
            .spawn(move || output_loop(rx, volume, on_event))
            .expect("thread de áudio");
        Player(tx)
    }
    fn send(&self, m: Msg) {
        let _ = self.0.send(m);
    }
    pub fn load(&self, id: u64, data: Arc<[u8]>, pos: u32) {
        self.send(Msg::Load(id, data, pos));
    }
    pub fn play(&self) {
        self.send(Msg::Play);
    }
    pub fn pause(&self) {
        self.send(Msg::Pause);
    }
    pub fn stop(&self) {
        self.send(Msg::Stop);
    }
    pub fn seek(&self, ms: u32) {
        self.send(Msg::Seek(ms));
    }
    pub fn volume(&self, v: f32) {
        self.send(Msg::Volume(v));
    }
}

/// Aproxima a curva logarítmica do player do Spotify, para o volume não saltar ao trocar.
fn gain(v: f32) -> f32 {
    v.clamp(0.0, 1.0).powi(3)
}

fn output_loop(rx: mpsc::Receiver<Msg>, mut volume: f32, on_event: impl Fn(Event)) {
    let mut now: Option<(u64, Sink, OutputStream)> = None;
    loop {
        // Parado, a thread dorme até a próxima ordem.
        let msg = if now.is_some() {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(_) => return,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            }
        };
        match msg {
            Some(Msg::Load(id, data, pos)) => {
                now = None;
                on_event(Event::RequestId(id));
                let opened = decode(data).and_then(|d| {
                    let mut stream = OutputStreamBuilder::open_default_stream()?;
                    stream.log_on_drop(false);
                    let sink = Sink::connect_new(stream.mixer());
                    sink.set_volume(gain(volume));
                    sink.append(d);
                    if pos > 0 {
                        sink.try_seek(Duration::from_millis(pos as u64)).map_err(|e| anyhow!("{e}"))?;
                    }
                    Ok((id, sink, stream))
                });
                match opened {
                    Ok(o) => {
                        now = Some(o);
                        on_event(Event::Playing(pos));
                    }
                    Err(e) => {
                        log::error!("fonte externa: {e:#}");
                        on_event(Event::Unavailable(id));
                    }
                }
            }
            Some(Msg::Stop) => now = None,
            Some(Msg::Volume(v)) => {
                volume = v;
                if let Some((_, s, _)) = &now {
                    s.set_volume(gain(v));
                }
            }
            Some(m) => {
                if let Some((_, s, _)) = &now {
                    match m {
                        Msg::Play => s.play(),
                        Msg::Pause => s.pause(),
                        Msg::Seek(ms) => {
                            if let Err(e) = s.try_seek(Duration::from_millis(ms as u64)) {
                                log::warn!("busca na faixa: {e}");
                            }
                        }
                        _ => {}
                    }
                    let pos = s.get_pos().as_millis() as u32;
                    on_event(if s.is_paused() { Event::Paused(pos) } else { Event::Playing(pos) });
                }
            }
            None => {
                if now.as_ref().is_some_and(|(_, s, _)| s.empty())
                    && let Some((id, ..)) = now.take()
                {
                    on_event(Event::Ended(id));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::Source as _;
    use serde_json::json;

    #[test]
    fn only_accepts_the_two_services() {
        for (l, s) in [
            ("https://music.youtube.com/watch?v=abc", Some(Source::YouTube)),
            ("https://youtu.be/abc", Some(Source::YouTube)),
            ("https://soundcloud.com/a/b", Some(Source::SoundCloud)),
            ("https://api.soundcloud.com/tracks/1", Some(Source::SoundCloud)),
            ("https://evilyoutube.com/x", None),
            ("https://youtube.com.evil.net/x", None),
            ("https://evil.net/youtube.com", None),
            ("file:///etc/passwd", None),
            ("--exec=calc", None),
        ] {
            assert_eq!(source_of_link(l), s, "{l}");
        }
        assert_eq!(link("soundcloud:file:///etc/passwd"), None);
        assert_eq!(link("youtube:abc").unwrap(), "https://www.youtube.com/watch?v=abc");
        assert_eq!(Source::of("spotify:track:x"), Source::Spotify);
    }

    #[test]
    fn reads_flat_results_with_catalog_first() {
        let v = json!({"entries": [
            {"id": "AAAAAAAAAAA", "title": "Ao vivo", "channel": "Canal", "duration": 61.5,
             "thumbnails": [{"url": "https://i/s", "width": 120}, {"url": "https://i/b", "width": 720}]},
            {"id": "UCxxxxxxxxxxxxxxxxxxxxxx", "title": "Um canal"},
            {"id": "BBBBBBBBBBB", "title": "Estúdio", "channel": "Banda - Topic", "duration": null}]});
        let t = parse(&v, Source::YouTube, true);
        assert_eq!(t.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Estúdio", "Ao vivo"]);
        assert_eq!(t[0].artist_line(), "Banda");
        assert_eq!((t[1].duration_ms, t[1].cover_small.as_str(), t[1].cover_large.as_str()), (61_500, "https://i/s", "https://i/b"));
    }

    #[test]
    fn reads_soundcloud_and_single_links() {
        let v = json!({"id": "1", "title": "Som", "uploader": "Fulana", "webpage_url": "https://soundcloud.com/f/som", "duration": 10});
        let t = parse(&v, Source::SoundCloud, false);
        assert_eq!((t.len(), t[0].uri.as_str()), (1, "soundcloud:https://soundcloud.com/f/som"));
        assert!(parse(&json!({"title": "x", "url": "https://evil.net/a"}), Source::SoundCloud, false).is_empty());
    }

    /// Os mesmos contêineres que YouTube (MP4 fragmentado) e SoundCloud (MP3) entregam.
    #[test]
    fn decodes_and_seeks_the_real_containers() {
        for f in [&include_bytes!("../tests/fixtures/tone-frag.m4a")[..], &include_bytes!("../tests/fixtures/tone.mp3")[..]] {
            let mut d = decode(f.into()).unwrap();
            assert!(d.by_ref().take(20_000).any(|s| s.abs() > 0.05));
            d.try_seek(Duration::from_millis(1500)).unwrap();
            let left = d.count() as f32;
            assert!(left > 10_000.0, "{left}");
        }
        assert!(decode((&b"nada"[..]).into()).is_err());
    }

    /// Busca e baixa uma música de verdade em cada serviço.
    async fn live(source: Source, q: &str) {
        let home = std::env::temp_dir().join(format!("spotirust-live-{}-{}", source.name(), std::process::id()));
        let t0 = std::time::Instant::now();
        let (_, t) = search(&home, &|m| println!("{m}"), source, q).await.unwrap();
        println!("{}: {} resultados em {:?}", source.name(), t.len(), t0.elapsed());
        let t0 = std::time::Instant::now();
        let song = t.iter().find(|t| (60_000..400_000).contains(&t.duration_ms)).unwrap();
        let data = fetch(&home, &|_| {}, &song.uri).await.unwrap();
        println!("{}: {} KB em {:?}", source.name(), data.len() / 1024, t0.elapsed());
        assert!(decode(data).unwrap().take(200_000).any(|s| s.abs() > 0.01));
        let _ = std::fs::remove_dir_all(home);
    }

    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_soundcloud() {
        live(Source::SoundCloud, "lofi").await;
    }

    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_youtube() {
        live(Source::YouTube, "jazz piano").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_the_helper_safely() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("spotirust-ext-{}", std::process::id()));
        std::fs::create_dir_all(home.join("bin")).unwrap();
        let bin = home.join("bin/yt-dlp");
        // Devolve o último argumento como título e confere que ele vem depois de `--`.
        std::fs::write(&bin, "#!/bin/sh\nfor a; do p=$l; l=$a; done\n[ \"$p\" = -- ] || exit 9\ncase $l in *falha*) echo 'ERROR: bloqueado' >&2; exit 1;; esac\nprintf '{\"id\":\"AAAAAAAAAAA\",\"title\":\"%s\"}' \"$l\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_, t) = search(&home, &|_| {}, Source::YouTube, "--exec x").await.unwrap();
        assert_eq!(t[0].name, "ytsearch30:--exec x");
        let e = search(&home, &|_| {}, Source::YouTube, "falha").await.unwrap_err();
        assert!(e.to_string().contains("bloqueado"));
        assert!(search(&home, &|_| {}, Source::YouTube, "https://evil.net/x").await.is_err());
        std::fs::remove_dir_all(home).unwrap();
    }
}
