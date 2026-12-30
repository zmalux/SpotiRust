//! Spotify Soloist: o player oficial, sem janela, que o Spotify oferece para uso pessoal.
//!
//! A librespot não recebe a chave de áudio em muitas contas. O Soloist é do próprio Spotify
//! e toca nessas contas. O app baixa o pacote do endereço oficial, abre o programa como
//! processo filho e conversa com ele pela API local documentada:
//! <https://developer.spotify.com/documentation/soloist>
//!
//! A chave de cada pessoa entra pela entrada padrão do `setup-api-key`, nunca pela linha de
//! comando, e quem a guarda é o Soloist, na pasta de dados dele.

use crate::{engine::Event, guard, net, tools};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    process::{Child, Command},
    sync::mpsc,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

/// Nome que aparece na lista de aparelhos do Spotify.
pub const NAME: &str = "SpotiRust";
pub const KEY_PAGE: &str = "https://developer.spotify.com/dashboard/soloist";
const CDN: &str = "soloist-builds.spotifycdn.com";
const ASSET: Option<&str> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some("soloist_release_windows_x86_64.zip")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("soloist_release_x86_64.tar.gz")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("soloist_release_osx_arm64.tar.gz")
} else {
    None
};
const EXE: &str = if cfg!(windows) { "soloist.exe" } else { "soloist" };
/// Cada versão para de abrir 90 dias depois de feita.
const RENEW: Duration = Duration::from_secs(30 * 86_400);
/// Código de saída de uma versão vencida.
const EXPIRED: i32 = 10;

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Off,
    NeedsKey,
    Preparing,
    /// Falta escolher o aparelho no app do Spotify, uma única vez.
    Pairing,
    Ready,
    Failed(String),
}

pub enum Msg {
    Load(u64, String, u32),
    Play,
    Pause,
    Seek(u32),
    Stop,
    Volume(f32),
}

fn root(home: &Path) -> PathBuf {
    home.join("soloist")
}
fn data(home: &Path) -> PathBuf {
    root(home).join("dados")
}
fn marker(home: &Path) -> PathBuf {
    root(home).join("chave-salva")
}

pub fn supported() -> bool {
    ASSET.is_some()
}
pub fn has_key(home: &Path) -> bool {
    marker(home).is_file()
}
/// Apaga a chave, o pareamento e o cache.
pub fn forget(home: &Path) {
    let _ = std::fs::remove_file(marker(home));
    let _ = std::fs::remove_dir_all(data(home));
}

/// O processo termina quando isto é solto.
pub struct Player {
    tx: mpsc::UnboundedSender<Msg>,
    task: tokio::task::JoinHandle<()>,
    last_id: std::cell::Cell<u64>,
    on_id: Box<dyn Fn(Event) + Send>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Player {
    pub fn start(home: PathBuf, normalise: bool, status: impl Fn(Status) + Send + Sync + 'static, event: impl Fn(Event) + Send + Sync + Clone + 'static) -> Player {
        let (tx, rx) = mpsc::unbounded_channel();
        let ev = event.clone();
        let task = tokio::spawn(async move { supervise(&home, normalise, rx, &status, &event).await });
        Player { tx, task, last_id: Default::default(), on_id: Box::new(ev) }
    }
    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
    }
    pub fn load(&self, uri: &str, pos: u32) {
        let id = self.last_id.get() + 1;
        self.last_id.set(id);
        (self.on_id)(Event::RequestId(id));
        self.send(Msg::Load(id, uri.into(), pos));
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

fn hidden(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    c
}

/// O executável instalado e há quanto tempo.
fn installed(home: &Path) -> Option<(PathBuf, Duration)> {
    let exe = root(home).join("app").join(EXE);
    let age = std::fs::metadata(root(home).join("baixado-em")).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    exe.is_file().then_some((exe, age))
}

async fn install(home: &Path) -> Result<PathBuf> {
    let asset = ASSET.context("o Spotify não publica o Soloist para este sistema")?;
    let tmp = root(home).join("baixando");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let mut res = net::client().get(format!("https://{CDN}/{asset}")).send().await?.error_for_status()?;
    ensure!(res.url().host_str() == Some(CDN), "o download saiu do endereço oficial");
    let file = tmp.join(asset);
    let mut f = tokio::fs::File::create(&file).await?;
    let mut size = 0;
    while let Some(part) = tokio::time::timeout(Duration::from_secs(60), res.chunk()).await.context("o download parou")?? {
        size += part.len();
        ensure!(size < 200 << 20, "o pacote é grande demais");
        f.write_all(&part).await?;
    }
    f.flush().await?;
    drop(f);
    tools::unzip(&file, &tmp).await?;
    std::fs::remove_file(&file)?;
    let exe = tmp.join(EXE);
    ensure!(exe.is_file(), "o pacote veio sem {EXE}");
    official(&exe)?;
    let ok = tokio::time::timeout(Duration::from_secs(20), hidden(&exe).arg("--version").status()).await.context("não respondeu")??;
    ensure!(ok.success(), "o Soloist não abre neste computador");
    let app = root(home).join("app");
    let _ = std::fs::remove_dir_all(&app);
    std::fs::rename(&tmp, &app)?;
    std::fs::write(root(home).join("baixado-em"), "")?;
    Ok(app.join(EXE))
}

/// Só abre um programa assinado pela Spotify. O endereço oficial por https não protege de
/// uma troca do arquivo depois de gravado.
fn official(exe: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let who = guard::signer(exe)?;
        ensure!(who == "Spotify AB", "o Soloist baixado não é assinado pela Spotify");
    }
    #[cfg(not(windows))]
    let _ = exe;
    Ok(())
}

async fn ensure(home: &Path) -> Result<PathBuf> {
    let exe = current(home).await?;
    official(&exe)?;
    Ok(exe)
}

async fn current(home: &Path) -> Result<PathBuf> {
    match installed(home) {
        Some((exe, age)) if age < RENEW => Ok(exe),
        // Com uma cópia que ainda abre, uma falha no download não impede de tocar.
        Some((exe, _)) => match install(home).await {
            Ok(new) => Ok(new),
            Err(e) => {
                log::warn!("renovar o Soloist: {e:#}");
                if exe.is_file() { Ok(exe) } else { Err(e) }
            }
        },
        None => install(home).await.context("não consegui baixar o player do Spotify"),
    }
}

/// Entrega a chave ao Soloist, que a guarda. Ela não passa por argumento nem por registro.
pub async fn save_key(home: &Path, key: &str) -> Result<()> {
    let key = key.trim();
    ensure!((1..=4096).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic()), "essa chave não parece completa");
    let exe = ensure(home).await?;
    std::fs::create_dir_all(data(home))?;
    let mut child = hidden(&exe).arg("setup-api-key").arg("--data-dir").arg(data(home)).stdin(Stdio::piped()).spawn()?;
    let mut input = child.stdin.take().context("sem entrada")?;
    input.write_all(format!("{key}\n").as_bytes()).await?;
    drop(input);
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait()).await.context("o Soloist não respondeu")??;
    ensure!(out.success(), "o Soloist não aceitou a chave");
    std::fs::write(marker(home), "")?;
    Ok(())
}

async fn supervise(home: &Path, normalise: bool, mut rx: mpsc::UnboundedReceiver<Msg>, status: &(dyn Fn(Status) + Send + Sync), event: &(dyn Fn(Event) + Send + Sync)) {
    let mut fails = 0;
    loop {
        status(Status::Preparing);
        let began = tokio::time::Instant::now();
        let e = match session(home, normalise, &mut rx, status, event).await {
            Ok(()) => return,
            Err(e) => e,
        };
        log::warn!("Soloist: {e:#}");
        event(Event::Died);
        if began.elapsed() > Duration::from_secs(300) {
            fails = 0;
        }
        fails += 1;
        if fails > 3 {
            return status(Status::Failed(format!("{e:#}")));
        }
        tokio::time::sleep(Duration::from_secs(2 * fails)).await;
    }
}

struct Running {
    child: Child,
    port: u16,
    _job: guard::Job,
}

async fn launch(home: &Path, normalise: bool) -> Result<Running> {
    let mut exe = ensure(home).await?;
    for again in [true, false] {
        let port_file = data(home).join("ws.port");
        let _ = std::fs::remove_file(&port_file);
        let mut child = hidden(&exe)
            .args(["--device-name", NAME, "--integrator-name", NAME, "--ws", "127.0.0.1:0", "--cache-size", "256", "--volume-normalization"])
            // "auto" repetiria a escolha anterior, mesmo que fosse desligada.
            .arg(if normalise { "normal" } else { "off" })
            .arg("--data-dir")
            .arg(data(home))
            .arg("--cache-dir")
            .arg(root(home).join("cache"))
            .spawn()?;
        let job = guard::Job::holding(&child);
        for _ in 0..200 {
            if let Some(code) = child.try_wait()? {
                if code.code() == Some(EXPIRED) && again {
                    exe = install(home).await?;
                    break;
                }
                bail!("o player do Spotify fechou ao abrir. Confira a chave");
            }
            if let Some(port) = std::fs::read_to_string(&port_file).ok().and_then(|t| t.trim().parse().ok()).filter(|p| *p != 0) {
                return Ok(Running { child, port, _job: job });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    bail!("o player do Spotify demorou para abrir")
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn session(home: &Path, normalise: bool, rx: &mut mpsc::UnboundedReceiver<Msg>, status: &(dyn Fn(Status) + Send + Sync), event: &(dyn Fn(Event) + Send + Sync)) -> Result<()> {
    let mut run = launch(home, normalise).await?;
    let (ws, _) = connect_async(format!("ws://127.0.0.1:{}", run.port)).await?;
    tokio::select! {
        r = talk(ws, rx, status, event) => r,
        code = run.child.wait() => bail!("o player do Spotify fechou ({})", code?),
    }
}

/// Conversa com o Soloist até ele cair ou o app soltar o player.
async fn talk(mut ws: Socket, rx: &mut mpsc::UnboundedReceiver<Msg>, status: &(dyn Fn(Status) + Send + Sync), event: &(dyn Fn(Event) + Send + Sync)) -> Result<()> {
    let mut s = State::default();
    loop {
        let out = tokio::select! {
            m = rx.recv() => match m {
                Some(m) => s.ask(m),
                None => return Ok(()),
            },
            m = ws.next() => match m.context("a conexão local caiu")?? {
                Message::Text(t) => s.hear(&serde_json::from_str(&t)?),
                Message::Close(_) => bail!("a conexão local fechou"),
                _ => continue,
            },
        };
        for o in out {
            match o {
                Out::Say(mut v) => {
                    v["type"] = "command".into();
                    ws.send(Message::Text(v.to_string().into())).await?;
                }
                Out::Tell(e) => event(e),
                Out::Status(v) => status(v),
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Out {
    Say(Value),
    Tell(Event),
    Status(Status),
}

/// Traduz as mensagens do Soloist para os mesmos eventos do player da librespot. A fila é do
/// app: o Soloist recebe uma música por vez.
#[derive(Default)]
struct State {
    logged: Option<bool>,
    id: u64,
    /// O que foi pedido, ainda sem confirmação, e de onde começar.
    want: Option<(String, u32)>,
    /// Pedidos antigos, cujas notícias podem chegar atrasadas.
    old: Vec<String>,
    /// O que está carregado, com o endereço que o Soloist usa (ele pode trocar por outra
    /// edição da mesma gravação).
    now: Option<String>,
    /// Último item visto, tocando ou não.
    seen: String,
    playing: bool,
    position: u32,
    duration: u32,
}

impl State {
    fn ask(&mut self, m: Msg) -> Vec<Out> {
        let say = |v| vec![Out::Say(v)];
        match m {
            Msg::Load(id, uri, pos) => {
                self.id = id;
                if let Some((old, _)) = self.want.take() {
                    self.old.push(old);
                }
                self.old.extend(self.now.take());
                self.old.retain(|u| *u != uri);
                let extra = self.old.len().saturating_sub(8);
                self.old.drain(..extra);
                self.want = Some((uri.clone(), pos));
                self.playing = false;
                if self.logged == Some(true) { self.begin() } else { vec![] }
            }
            Msg::Play => say(json!({"command": "play"})),
            Msg::Pause => say(json!({"command": "pause"})),
            Msg::Stop => {
                let busy = self.now.is_some() || self.want.is_some();
                self.old.extend(self.now.take());
                self.old.extend(self.want.take().map(|w| w.0));
                if busy && self.logged == Some(true) { say(json!({"command": "pause"})) } else { vec![] }
            }
            Msg::Seek(ms) => {
                if let Some(w) = &mut self.want {
                    w.1 = ms;
                    return vec![];
                }
                say(json!({"command": "seek", "position_ms": ms}))
            }
            Msg::Volume(v) => say(json!({"command": "set_volume", "volume": (v.clamp(0.0, 1.0) * 100.0).round() as u8})),
        }
    }

    fn begin(&self) -> Vec<Out> {
        let Some((uri, _)) = &self.want else { return vec![] };
        vec![Out::Say(json!({"command": "play", "uri": uri}))]
    }

    fn hear(&mut self, v: &Value) -> Vec<Out> {
        match v["type"].as_str().unwrap_or_default() {
            "auth_state" => {
                let on = v["logged_in"].as_bool().unwrap_or(false);
                if self.logged.replace(on) == Some(on) {
                    return vec![];
                }
                let mut out = vec![Out::Status(if on { Status::Ready } else { Status::Pairing })];
                if on {
                    out.extend(self.begin());
                }
                out
            }
            "playback_state" => {
                self.place(v);
                let mut out = self.item(&v["item"]);
                out.extend(self.status(v));
                out
            }
            "track_changed" => self.item(&v["item"]),
            "playback_changed" => self.status(v),
            "position_sync" => {
                self.place(v);
                if self.playing && self.now.is_some() {
                    return vec![Out::Tell(Event::Playing(self.position))];
                }
                vec![]
            }
            "error" => {
                log::warn!("Soloist recusou um comando: {}", v["code"].as_str().or(v["message"].as_str()).unwrap_or("sem detalhe"));
                // Sem confirmação ainda, o erro é do pedido de tocar.
                match self.want.take() {
                    Some(_) => vec![Out::Tell(Event::Unavailable(self.id))],
                    None => vec![],
                }
            }
            _ => vec![],
        }
    }

    fn place(&mut self, v: &Value) {
        let p = &v["position"];
        let Some(ms) = p["position_ms"].as_f64() else { return };
        let speed = p["speed"].as_f64().unwrap_or(0.0).clamp(0.0, 4.0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as f64;
        // Uma diferença grande seria relógio errado, não atraso.
        let late = p["timestamp_ms"].as_f64().map_or(0.0, |t| now - t).clamp(0.0, 5_000.0);
        self.position = (ms + late * speed) as u32;
    }

    fn item(&mut self, i: &Value) -> Vec<Out> {
        let Some(uri) = i["uri"].as_str().filter(|u| !u.is_empty()) else { return vec![] };
        let before = std::mem::replace(&mut self.seen, uri.into());
        if let Some((want, pos)) = &self.want {
            let ours = uri == want || (uri != before && !self.old.iter().any(|o| o == uri));
            if !ours {
                return vec![];
            }
            let pos = *pos;
            self.want = None;
            self.now = Some(uri.into());
            self.duration = i["decorations"]["playback"]["duration_ms"].as_f64().unwrap_or(0.0) as u32;
            self.position = pos;
            let mut out = vec![];
            if pos > 0 {
                out.push(Out::Say(json!({"command": "seek", "position_ms": pos})));
            }
            out.push(Out::Say(json!({"command": "get_state"})));
            return out;
        }
        match &self.now {
            // A música acabou e o Soloist seguiu sozinho; quem escolhe a próxima é o app.
            Some(now) if now != uri => self.ended(),
            _ => vec![],
        }
    }

    fn ended(&mut self) -> Vec<Out> {
        self.old.extend(self.now.take());
        self.playing = false;
        vec![Out::Say(json!({"command": "pause"})), Out::Tell(Event::Ended(self.id))]
    }

    fn status(&mut self, v: &Value) -> Vec<Out> {
        if self.now.is_none() {
            return vec![];
        }
        let status = v["status"].as_str().unwrap_or_default();
        if status == "idle" {
            return if self.playing { self.ended() } else { vec![] };
        }
        // O aviso curto vem sem a posição, e a última conhecida já envelheceu.
        if !v["position"].is_object() {
            return vec![Out::Say(json!({"command": "get_state"}))];
        }
        match status {
            "playing" => {
                self.playing = true;
                vec![Out::Tell(Event::Playing(self.position))]
            }
            "paused" if self.playing && self.duration > 0 && self.position + 1000 >= self.duration => self.ended(),
            "paused" => {
                self.playing = false;
                vec![Out::Tell(Event::Paused(self.position))]
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(uri: &str, status: &str, ms: u32) -> Value {
        json!({"type": "playback_state", "status": status, "position": {"position_ms": ms, "timestamp_ms": 0, "speed": 0},
            "item": {"uri": uri, "decorations": {"playback": {"duration_ms": 200_000}}}})
    }
    fn ready() -> State {
        let mut s = State::default();
        assert_eq!(s.hear(&json!({"type": "auth_state", "logged_in": true})), [Out::Status(Status::Ready)]);
        s
    }
    fn said(out: &[Out]) -> Vec<String> {
        out.iter().filter_map(|o| if let Out::Say(v) = o { Some(v["command"].as_str().unwrap().into()) } else { None }).collect()
    }
    fn told(out: Vec<Out>) -> Vec<Event> {
        out.into_iter().filter_map(|o| if let Out::Tell(e) = o { Some(e) } else { None }).collect()
    }

    #[test]
    fn a_song_asked_before_the_login_plays_after_it() {
        let mut s = State::default();
        assert_eq!(s.hear(&json!({"type": "auth_state", "logged_in": false})), [Out::Status(Status::Pairing)]);
        assert!(s.ask(Msg::Load(1, "spotify:track:a".into(), 0)).is_empty());
        let out = s.hear(&json!({"type": "auth_state", "logged_in": true}));
        assert_eq!(said(&out), ["play"]);
        assert!(s.hear(&json!({"type": "auth_state", "logged_in": true})).is_empty());
    }

    #[test]
    fn plays_from_a_point_and_ends_once() {
        let mut s = ready();
        s.ask(Msg::Load(7, "spotify:track:a".into(), 60_000));
        let out = s.hear(&state("spotify:track:a", "playing", 0));
        assert_eq!(said(&out), ["seek", "get_state"]);
        assert_eq!(told(out), [Event::Playing(60_000)]);
        assert_eq!(told(s.hear(&state("spotify:track:a", "playing", 61_000))), [Event::Playing(61_000)]);
        // O Soloist seguiria com uma música escolhida por ele.
        let out = s.hear(&json!({"type": "track_changed", "item": {"uri": "spotify:track:auto"}}));
        assert_eq!(said(&out), ["pause"]);
        assert_eq!(told(out), [Event::Ended(7)]);
        assert!(told(s.hear(&state("spotify:track:auto", "playing", 10))).is_empty());
    }

    #[test]
    fn late_news_of_an_old_song_does_not_end_the_new_one() {
        let mut s = ready();
        s.ask(Msg::Load(1, "spotify:track:a".into(), 0));
        s.ask(Msg::Load(2, "spotify:track:b".into(), 0));
        assert!(s.hear(&state("spotify:track:a", "playing", 0)).is_empty());
        assert_eq!(told(s.hear(&state("spotify:track:b", "playing", 0))), [Event::Playing(0)]);
        // A mesma música outra vez, como na repetição.
        s.ask(Msg::Load(3, "spotify:track:b".into(), 0));
        assert_eq!(told(s.hear(&state("spotify:track:b", "playing", 5))), [Event::Playing(0)]);
    }

    #[test]
    fn accepts_another_edition_of_the_song() {
        let mut s = ready();
        s.ask(Msg::Load(1, "spotify:track:a".into(), 0));
        assert_eq!(told(s.hear(&state("spotify:track:a2", "playing", 0))), [Event::Playing(0)]);
        assert_eq!(told(s.hear(&state("spotify:track:a2", "playing", 900))), [Event::Playing(900)]);
    }

    #[test]
    fn tells_a_pause_from_the_end() {
        let mut s = ready();
        s.ask(Msg::Load(4, "spotify:track:a".into(), 0));
        s.hear(&state("spotify:track:a", "playing", 0));
        assert_eq!(said(&s.hear(&json!({"type": "playback_changed", "status": "paused"}))), ["get_state"]);
        assert_eq!(told(s.hear(&state("spotify:track:a", "paused", 50_000))), [Event::Paused(50_000)]);
        s.hear(&state("spotify:track:a", "playing", 199_000));
        assert_eq!(told(s.hear(&state("spotify:track:a", "paused", 200_000))), [Event::Ended(4)]);
    }

    #[test]
    fn a_refused_song_is_reported_and_a_refused_volume_is_not() {
        let mut s = ready();
        assert!(s.hear(&json!({"type": "error", "message": "x"})).is_empty());
        s.ask(Msg::Load(9, "spotify:track:a".into(), 0));
        assert_eq!(told(s.hear(&json!({"type": "error", "message": "x"}))), [Event::Unavailable(9)]);
    }

    /// Baixa o pacote oficial, abre sem janela e guarda uma chave inventada numa pasta
    /// temporária; nada disso usa conta.
    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_official_package() {
        let home = std::env::temp_dir().join(format!("spotirust-soloist-{}", std::process::id()));
        let exe = ensure(&home).await.unwrap();
        println!("{} bytes", std::fs::metadata(&exe).unwrap().len());
        for arg in ["--version", "--help"] {
            let mut c = Command::new(&exe);
            #[cfg(windows)]
            c.creation_flags(0x0800_0000);
            let out = c.arg(arg).output().await.unwrap();
            println!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success());
        }
        save_key(&home, "chave-de-teste").await.unwrap();
        assert!(has_key(&home));
        match launch(&home, true).await {
            Ok(r) => println!("abriu na porta {}", r.port),
            Err(e) => println!("com chave inventada: {e:#}"),
        }
        forget(&home);
        assert!(!has_key(&home));
        let _ = std::fs::remove_dir_all(home);
    }

    /// O protocolo inteiro contra um Soloist de mentira.
    #[tokio::test]
    async fn talks_over_the_local_socket() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let fake = tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(l.accept().await.unwrap().0).await.unwrap();
            ws.send(Message::Text(json!({"type": "auth_state", "logged_in": true}).to_string().into())).await.unwrap();
            let ask: Value = serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(ask, json!({"type": "command", "command": "play", "uri": "spotify:track:a"}));
            ws.send(Message::Text(state("spotify:track:a", "playing", 0).to_string().into())).await.unwrap();
            ws.next().await.unwrap().unwrap();
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (etx, mut erx) = mpsc::unbounded_channel();
        tx.send(Msg::Load(1, "spotify:track:a".into(), 0)).unwrap();
        let ws = connect_async(format!("ws://{addr}")).await.unwrap().0;
        let event = move |e| drop(etx.send(e));
        assert!(talk(ws, &mut rx, &|_| {}, &event).await.is_err(), "o outro lado fechou");
        assert_eq!(erx.recv().await, Some(Event::Playing(0)));
        fake.await.unwrap();
    }
}
