//! YouTube e SoundCloud, sem conta em nenhum dos dois.
//!
//! O caminho rápido é o módulo `web`; o yt-dlp fica de reserva e abre links de playlists.
//! O áudio fica na memória enquanto toca e nunca vai para o disco.

use crate::{
    decode::{Resampled, Song},
    engine::Event,
    model::*,
    stream::{self, AudioRef, Writer},
    tools::{self, Tools},
    web,
};
use anyhow::{Context, Result, anyhow, bail};
use rodio::{OutputStream, OutputStreamBuilder, Sink};
use serde_json::Value;
use std::{
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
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

/// Endereço público de qualquer faixa, para abrir no navegador ou copiar.
pub fn web_link(uri: &str) -> Option<String> {
    link(uri).or_else(|| split_uri(uri).map(|(kind, id)| format!("https://open.spotify.com/{kind}/{id}")))
}

/// Aviso de espera para a pessoa.
pub type Notify = dyn Fn(&str) + Send + Sync;

/// Recebe a saída do yt-dlp aos pedaços.
type Out<'a> = &'a mut (dyn FnMut(&[u8]) -> Result<()> + Send);

async fn run(home: &Path, notify: &Notify, args: &[&str], target: &str, secs: u64, sink: Out<'_>) -> Result<()> {
    let t = tools::ensure(home, notify).await?;
    let mut any = false;
    let mut count = |b: &[u8]| {
        any = true;
        sink(b)
    };
    let first = run_once(home, &t, args, target, secs, &mut count).await;
    // Quando um dos serviços muda, a saída costuma ser um yt-dlp mais novo.
    if first.is_err() && !any && tools::update(home, Duration::from_secs(6 * 3600)).await.unwrap_or(false) {
        let t = tools::ensure(home, notify).await?;
        return run_once(home, &t, args, target, secs, sink).await;
    }
    first
}

async fn run_once(home: &Path, t: &Tools, args: &[&str], target: &str, secs: u64, sink: Out<'_>) -> Result<()> {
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
    let mut out = child.stdout.take().context("stdout")?;
    let mut err = child.stderr.take().context("stderr")?;
    let work = async {
        // O yt-dlp escreve os erros na página de código do Windows, que não é UTF-8.
        let (mut msg, mut total) = (Vec::new(), 0);
        let read = async {
            let mut b = vec![0; 32 << 10];
            loop {
                let n = out.read(&mut b).await?;
                if n == 0 {
                    return anyhow::Ok(());
                }
                total += n;
                sink(&b[..n])?;
            }
        };
        let errors = async { Ok(err.read_to_end(&mut msg).await?) };
        tokio::try_join!(read, errors)?;
        if !child.wait().await?.success() || total == 0 {
            let msg = String::from_utf8_lossy(&msg);
            let line = msg.lines().rev().find(|l| l.contains("ERROR")).unwrap_or("sem resposta");
            bail!("{}", explain(line.trim_start_matches("ERROR: ")));
        }
        Ok(())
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

/// Limpa o que veio da área de transferência: linhas e espaços viram um espaço só, e um
/// hífen no começo da palavra sai, porque nas buscas ele significa "excluir".
pub fn clean(q: &str) -> String {
    q.split_whitespace().map(|w| w.trim_start_matches(['-', '–', '•'])).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Busca por texto, ou abre um link de música, álbum ou playlist.
pub async fn search(home: &Path, notify: &Notify, source: Source, q: &str) -> Result<(String, Vec<TrackRef>)> {
    let is_link = q.contains("://");
    let target = if is_link {
        source_of_link(q).context("Cole um link do YouTube, YouTube Music ou SoundCloud.")?;
        q.to_string()
    } else {
        let fast = match source {
            Source::YouTube => web::yt_search(q).await,
            Source::SoundCloud => web::sc_search(q).await,
            Source::Spotify => bail!("fonte errada"),
        };
        match fast {
            Ok(t) => return Ok((String::new(), t)),
            Err(e) => log::warn!("busca rápida no {}: {e:#}", source.name()),
        }
        format!("{}:{q}", if source == Source::YouTube { "ytsearch30" } else { "scsearch30" })
    };
    list(home, notify, source, &target, is_link).await
}

async fn list(home: &Path, notify: &Notify, source: Source, target: &str, is_link: bool) -> Result<(String, Vec<TrackRef>)> {
    let mut raw = vec![];
    let mut keep = |b: &[u8]| {
        raw.extend_from_slice(b);
        if raw.len() > 40 << 20 {
            bail!("a lista é grande demais");
        }
        Ok(())
    };
    run(home, notify, &["--flat-playlist", "--playlist-end", "500", "-J"], target, 60, &mut keep).await?;
    let v: Value = serde_json::from_slice(&raw).context("resposta do yt-dlp")?;
    let title = if is_link { v["title"].as_str().unwrap_or("Link").to_string() } else { String::new() };
    Ok((title, parse(&v, source, !is_link)))
}

/// Abre o áudio de uma faixa e devolve assim que houver o bastante para tocar. Uma faixa
/// do Spotify abre pela gravação correspondente no YouTube.
/// `clip` é o vídeo escolhido no lugar da faixa, como `youtube:ID`.
pub async fn open(home: &Path, notify: Arc<Notify>, t: &TrackRef, clip: Option<String>) -> Result<AudioRef> {
    let uri = match Source::of(&t.uri) {
        _ if clip.is_some() => clip.unwrap_or_default(),
        Source::Spotify => format!("youtube:{}", web::yt_match(t).await?),
        _ => t.uri.clone(),
    };
    let url = link(&uri).context("endereço inválido")?;
    let (audio, w) = stream::channel();
    let home = home.to_path_buf();
    tokio::spawn(async move {
        let fast = match uri.split_once(':') {
            Some(("youtube", id)) => web::yt_pour(id, &w).await,
            _ => web::sc_pour(&url, &w).await,
        };
        let r = match fast {
            Err(e) if !w.abandoned() => {
                log::warn!("caminho rápido: {e:#}; usando o yt-dlp");
                resume(&home, &*notify, &url, &w).await
            }
            r => r,
        };
        w.finish(r);
    });
    audio.wait_head().await?;
    Ok(audio)
}

/// Continua com o yt-dlp a partir do que já chegou, se for o mesmo arquivo.
async fn resume(home: &Path, notify: &Notify, url: &str, w: &Writer) -> Result<()> {
    let mut at = 0;
    let mut sink = |b: &[u8]| {
        let old = w.matches(at, b)?;
        at += b.len();
        if old < b.len() { w.push(&b[old..]) } else { Ok(()) }
    };
    run(home, notify, &["--no-playlist", "-f", FORMAT, "-o", "-"], url, 180, &mut sink).await
}

/// Só depois de baixar tudo dá para pular dentro da faixa: antes disso o decodificador
/// procuraria o fim do arquivo e travaria esperando o download.
fn decode(audio: &AudioRef, stop: &Arc<AtomicBool>) -> Result<(Song, bool)> {
    let whole = audio.is_done();
    let song = Song::open(audio.reader(stop.clone(), whole)).context("formato de áudio não reconhecido")?;
    Ok((song, whole))
}

enum Msg {
    Load(u64, AudioRef, u32),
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
    pub fn load(&self, id: u64, audio: AudioRef, pos: u32) {
        self.send(Msg::Load(id, audio, pos));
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

/// Abre a saída com folga de 100 ms, para o som não falhar com o computador ocupado.
fn speakers() -> Result<OutputStream> {
    let roomy = OutputStreamBuilder::from_default_device().and_then(|b| {
        use rodio::{cpal::BufferSize, cpal::traits::{DeviceTrait, HostTrait}};
        let rate = rodio::cpal::default_host()
            .default_output_device()
            .and_then(|d| d.default_output_config().ok())
            .map_or(48_000, |c| c.sample_rate().0);
        b.with_buffer_size(BufferSize::Fixed(rate / 10)).open_stream()
    });
    Ok(match roomy {
        Ok(o) => o,
        Err(_) => OutputStreamBuilder::open_default_stream()?,
    })
}

struct Playing {
    id: u64,
    audio: AudioRef,
    sink: Sink,
    /// O arquivo já estava completo quando o decodificador abriu.
    whole: bool,
    /// Posição pedida que ainda depende do fim do download, e se é para tocar ao chegar.
    /// Até lá fica em silêncio: o som antigo com a barra no lugar novo confunde.
    wanted: Option<(u32, bool)>,
    stop: Arc<AtomicBool>,
    _out: OutputStream,
}

impl Drop for Playing {
    fn drop(&mut self) {
        // Solta a leitura que estiver esperando bytes, senão a saída não fecha.
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Playing {
    fn open(id: u64, audio: AudioRef, pos: u32, volume: f32) -> Result<Playing> {
        let stop = Arc::new(AtomicBool::new(false));
        let (source, whole) = decode(&audio, &stop)?;
        let mut out = speakers()?;
        out.log_on_drop(false);
        let source = Resampled::new(source, out.config().sample_rate());
        let sink = Sink::connect_new(out.mixer());
        sink.set_volume(gain(volume));
        let mut p = Playing { id, audio, sink, whole, wanted: None, stop, _out: out };
        p.sink.append(source);
        if pos > 0 {
            p.seek(pos);
        }
        Ok(p)
    }

    fn seek(&mut self, ms: u32) {
        if !self.whole {
            let play = self.wanted.map_or(!self.sink.is_paused(), |w| w.1);
            self.sink.pause();
            self.wanted = Some((ms, play));
        } else if let Err(e) = self.sink.try_seek(Duration::from_millis(ms as u64)) {
            log::warn!("busca na faixa: {e}");
        }
    }
}

fn output_loop(rx: mpsc::Receiver<Msg>, mut volume: f32, on_event: impl Fn(Event)) {
    let mut now: Option<Playing> = None;
    let mut ticks = 0u32;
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
        let open = |now: &mut Option<Playing>, id, audio, pos, volume| {
            *now = None;
            match Playing::open(id, audio, pos, volume) {
                Ok(p) => {
                    *now = Some(p);
                    on_event(Event::Playing(pos));
                }
                Err(e) => {
                    log::error!("fonte externa: {e:#}");
                    on_event(Event::Unavailable(id));
                }
            }
        };
        match msg {
            Some(Msg::Load(id, audio, pos)) => {
                on_event(Event::RequestId(id));
                open(&mut now, id, audio, pos, volume);
            }
            Some(Msg::Stop) => now = None,
            Some(Msg::Volume(v)) => {
                volume = v;
                if let Some(p) = &now {
                    p.sink.set_volume(gain(v));
                }
            }
            Some(m) => {
                if let Some(p) = &mut now {
                    match (m, &mut p.wanted) {
                        (Msg::Play, Some(w)) => w.1 = true,
                        (Msg::Pause, Some(w)) => w.1 = false,
                        (Msg::Play, None) => p.sink.play(),
                        (Msg::Pause, None) => p.sink.pause(),
                        (Msg::Seek(ms), _) => p.seek(ms),
                        _ => {}
                    }
                    let (pos, play) = p.wanted.unwrap_or((p.sink.get_pos().as_millis() as u32, !p.sink.is_paused()));
                    on_event(if play { Event::Playing(pos) } else { Event::Paused(pos) });
                }
            }
            None => {
                ticks += 1;
                let Some(p) = &now else { continue };
                if let Some((ms, play)) = p.wanted {
                    if p.audio.is_done() {
                        let (id, audio) = (p.id, p.audio.clone());
                        open(&mut now, id, audio, ms, volume);
                        if let Some(p) = now.as_ref().filter(|_| !play) {
                            p.sink.pause();
                            on_event(Event::Paused(ms));
                        }
                    } else if play && ticks.is_multiple_of(5) {
                        // Segura a barra no ponto pedido até o som chegar lá.
                        on_event(Event::Playing(ms));
                    }
                } else if p.sink.empty() {
                    let e = if p.audio.failed() { Event::Unavailable(p.id) } else { Event::Ended(p.id) };
                    now = None;
                    on_event(e);
                } else if !p.whole && !p.sink.is_paused() && ticks.is_multiple_of(10) {
                    // O som pode ter esperado pela rede; a barra acompanha.
                    on_event(Event::Playing(p.sink.get_pos().as_millis() as u32));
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
            let (mut d, _) = decode(&stream::Audio::whole(f), &Default::default()).unwrap();
            assert!(d.by_ref().take(20_000).any(|s| s.abs() > 0.05));
            d.try_seek(Duration::from_millis(1500)).unwrap();
            let left = d.count() as f32;
            assert!(left > 10_000.0, "{left}");
        }
        assert!(decode(&stream::Audio::whole(b"nada"), &Default::default()).is_err());
    }

    /// O tom muda a cada 2 s, então a frequência diz onde o som está de verdade. O cabeçalho
    /// deste arquivo não informa a duração, como nos do YouTube.
    #[test]
    fn seeking_moves_the_sound() {
        let (d, _) = decode(&stream::Audio::whole(include_bytes!("../tests/fixtures/steps.m4a")), &Default::default()).unwrap();
        let mut d = Resampled::new(d, 48_000);
        for s in [7u64, 1, 11, 5] {
            d.try_seek(Duration::from_millis(s * 1000 + 100)).unwrap();
            let v: Vec<f32> = d.by_ref().take(8000).collect();
            let hz = v.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f32 * 48_000.0 / 8000.0;
            let want = (400 + 400 * (s / 2)) as f32;
            assert!((hz - want).abs() < 25.0, "{s} s: {hz} Hz no lugar de {want}");
        }
    }

    /// O som que chega à placa, passando pelo mesmo caminho do app: um tom puro diferente
    /// em cada lado, que não pode ganhar estalos nem trocar de lado.
    #[test]
    fn the_card_gets_clean_sound() {
        for rate in [44_100, 48_000, 96_000] {
            let (mixer, out) = rodio::mixer::mixer(2, rate);
            let sink = Sink::connect_new(&mixer);
            let audio = stream::Audio::whole(include_bytes!("../tests/fixtures/pure.mp3"));
            sink.append(Resampled::new(decode(&audio, &Default::default()).unwrap().0, rate));
            let v: Vec<f32> = out.skip(rate as usize).take(rate as usize * 4).collect();
            for (side, hz) in [(0, 500.0), (1, 900.0)] {
                let x: Vec<f64> = v.iter().skip(side).step_by(2).map(|s| *s as f64).collect();
                // Tira o tom esperado; o que sobra é defeito.
                let w = std::f64::consts::TAU * hz / rate as f64;
                let k = 2.0 / x.len() as f64;
                let a = k * x.iter().enumerate().map(|(i, s)| s * (w * i as f64).sin()).sum::<f64>();
                let b = k * x.iter().enumerate().map(|(i, s)| s * (w * i as f64).cos()).sum::<f64>();
                let rest = x.iter().enumerate().map(|(i, s)| s - a * (w * i as f64).sin() - b * (w * i as f64).cos());
                let noise = (rest.map(|r| r * r).sum::<f64>() / x.len() as f64).sqrt();
                let db = 20.0 * (noise / ((a * a + b * b) / 2.0).sqrt()).log10();
                println!("{rate} Hz, lado {side}: defeito em {db:.1} dB");
                assert!(db < -50.0, "{rate} Hz, lado {side}: {db:.1} dB");
            }
        }
    }

    /// Começa a decodificar com metade do arquivo e termina quando o resto chega.
    #[test]
    fn plays_while_downloading() {
        for f in [&include_bytes!("../tests/fixtures/tone-frag.m4a")[..], &include_bytes!("../tests/fixtures/tone.mp3")[..]] {
            let total = decode(&stream::Audio::whole(f), &Default::default()).unwrap().0.count();
            let (a, w) = stream::channel();
            w.push(&f[..f.len() / 2]).unwrap();
            let (mut d, whole) = decode(&a, &Default::default()).unwrap();
            assert!(!whole);
            assert!(d.by_ref().take(5000).count() == 5000);
            w.push(&f[f.len() / 2..]).unwrap();
            w.finish(Ok(()));
            assert_eq!(d.count() + 5000, total);
        }
    }

    /// O SoundCloud põe um átomo `styp` antes de cada trecho.
    #[test]
    fn reads_joined_segments() {
        let f = &include_bytes!("../tests/fixtures/tone-frag.m4a")[..];
        let (mut joined, mut i) = (vec![], 0);
        while i + 8 <= f.len() {
            let n = u32::from_be_bytes(f[i..i + 4].try_into().unwrap()) as usize;
            if &f[i + 4..i + 8] == b"moof" {
                joined.extend_from_slice(b"\0\0\0\x14stypmsdh\0\0\0\0msdh");
            }
            joined.extend_from_slice(&f[i..i + n]);
            i += n;
        }
        assert!(joined.len() > f.len());
        let count = |b: &[u8]| decode(&stream::Audio::whole(b), &Default::default()).unwrap().0.count();
        assert_eq!(count(&joined), count(f));
    }

    #[test]
    fn cleans_pasted_text() {
        assert_eq!(clean("  Grammys (feat. Future)\r\n\tDrake -Views \n- 2016 "), "Grammys (feat. Future) Drake Views 2016");
        assert_eq!(clean("jay-z"), "jay-z");
    }

    /// Busca e baixa uma música de verdade em cada serviço.
    async fn live(source: Source, q: &str) {
        crate::engine::init_logging();
        let home = std::env::temp_dir().join(format!("spotirust-live-{}-{}", source.name(), std::process::id()));
        let t0 = std::time::Instant::now();
        let (_, t) = search(&home, &|m| println!("{m}"), source, q).await.unwrap();
        println!("{}: {} resultados em {:?}", source.name(), t.len(), t0.elapsed());
        let t0 = std::time::Instant::now();
        let song = t.iter().find(|t| (60_000..400_000).contains(&t.duration_ms)).unwrap();
        let audio = open(&home, Arc::new(|m: &str| println!("{m}")), song, None).await.unwrap();
        println!("{}: pronta para tocar em {:?} ({} KB)", source.name(), t0.elapsed(), audio.len() / 1024);
        assert!(decode(&audio, &Default::default()).unwrap().0.take(200_000).any(|s| s.abs() > 0.01));
        while !audio.is_done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        println!("{}: completa em {:?} ({} KB)", source.name(), t0.elapsed(), audio.len() / 1024);
        assert!(!audio.failed());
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

    /// O caminho inteiro de uma faixa recusada pelo Spotify, sem som: acha no YouTube, abre
    /// a saída de áudio com volume zero, pula para 1 minuto e confere o relógio.
    #[tokio::test]
    #[ignore = "usa a internet e a saída de áudio"]
    async fn live_silent_playback() {
        // Com as mesmas proteções do app, que poderiam atrapalhar o áudio.
        crate::guard::harden();
        #[cfg(windows)]
        assert!(crate::guard::blocks_new_code());
        let home = std::env::temp_dir().join(format!("spotirust-play-{}", std::process::id()));
        let t = Arc::new(Track {
            uri: "spotify:track:x".into(),
            name: "Envolver".into(),
            artists: vec![ArtistRef { name: "Anitta".into(), uri: String::new() }],
            duration_ms: 194_000,
            ..Default::default()
        });
        let t0 = std::time::Instant::now();
        let audio = open(&home, Arc::new(|m: &str| println!("{m}")), &t, None).await.unwrap();
        let (tx, rx) = mpsc::channel();
        let p = Player::new(0.0, move |e| drop(tx.send(e)));
        p.load(1, audio, 0);
        let next = |what: &str| loop {
            match rx.recv_timeout(Duration::from_secs(20)).expect(what) {
                Event::Playing(ms) => return ms,
                Event::Unavailable(_) => panic!("{what}: não abriu"),
                _ => {}
            }
        };
        next("início");
        println!("do clique ao som: {:?}", t0.elapsed());
        tokio::time::sleep(Duration::from_secs(2)).await;
        while rx.try_recv().is_ok() {}
        p.seek(60_000);
        assert!((59_000..62_000).contains(&next("busca")));
        tokio::time::sleep(Duration::from_secs(2)).await;
        while rx.try_recv().is_ok() {}
        p.play();
        let at = next("relógio");
        println!("dois segundos depois de pular para 1:00: {at} ms");
        assert!((61_000..64_500).contains(&at));
        let _ = std::fs::remove_dir_all(home);
    }

    /// Uma faixa longa precisa chegar inteira logo, senão pular nela fica esperando.
    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_long_song() {
        for id in ["frdBb9Slu1A", "inmtIsvuLQ0"] {
            let (audio, w) = stream::channel();
            let t0 = std::time::Instant::now();
            web::yt_pour(id, &w).await.unwrap();
            w.finish(Ok(()));
            let down = t0.elapsed();
            let (mut song, _) = decode(&audio, &Default::default()).unwrap();
            let start: Vec<f32> = song.by_ref().take(20_000).collect();
            let t0 = std::time::Instant::now();
            song.try_seek(Duration::from_secs(600)).unwrap();
            let there: Vec<f32> = song.take(20_000).collect();
            println!("{id}: {} KB em {down:?}; pulo para 10:00 em {:?}", audio.len() / 1024, t0.elapsed());
            assert!(there.len() == 20_000 && there != start);
        }
    }

    /// Quantos resultados comuns tocam pelo caminho rápido, e o motivo dos que não tocam.
    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_fast_path() {
        let (mut ok, mut all) = (0, 0);
        for q in ["jazz piano", "anitta envolver", "queen bohemian rhapsody", "lofi"] {
            let found = web::yt_search(q).await.unwrap();
            for t in found.iter().filter(|t| (60_000..400_000).contains(&t.duration_ms)).take(4) {
                let (audio, w) = stream::channel();
                let t0 = std::time::Instant::now();
                let r = web::yt_pour(t.uri.split_once(':').unwrap().1, &w).await;
                all += 1;
                ok += r.is_ok() as u32;
                println!("{:?} {} KB {} {}", t0.elapsed(), audio.len() / 1024, t.uri, r.err().map_or("ok".into(), |e| format!("{e:#}")));
            }
        }
        println!("{ok} de {all}");
        assert!(ok * 10 >= all * 9);
    }

    /// Uma faixa do Spotify encontrada no YouTube.
    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_match() {
        for (name, who, secs) in [("Grammys (feat. Future)", "Drake", 220), ("Envolver", "Anitta", 194), ("Garota de Ipanema", "Tom Jobim", 165)] {
            let t = Track { name: name.into(), artists: vec![ArtistRef { name: who.into(), uri: String::new() }], duration_ms: secs * 1000, ..Default::default() };
            println!("{name}: {:?}", web::yt_match(&t).await);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_the_helper_safely() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("spotirust-ext-{}", std::process::id()));
        std::fs::create_dir_all(home.join("bin")).unwrap();
        let bin = home.join("bin/yt-dlp");
        // Devolve o último argumento como título e confere que ele vem depois de `--`.
        std::fs::write(&bin, "#!/bin/sh\nfor a; do p=$l; l=$a; done\n[ \"$p\" = -- ] || exit 9\ncase $l in *falha*) printf 'ERROR: bloqueado \\222\\n' >&2; exit 1;; esac\nprintf '{\"id\":\"AAAAAAAAAAA\",\"title\":\"%s\"}' \"$l\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_, t) = list(&home, &|_| {}, Source::YouTube, "ytsearch30:--exec x", false).await.unwrap();
        assert_eq!(t[0].name, "ytsearch30:--exec x");
        let e = list(&home, &|_| {}, Source::YouTube, "falha", false).await.unwrap_err();
        assert!(e.to_string().contains("bloqueado"));
        assert!(search(&home, &|_| {}, Source::YouTube, "https://evil.net/x").await.is_err());
        std::fs::remove_dir_all(home).unwrap();
    }
}
