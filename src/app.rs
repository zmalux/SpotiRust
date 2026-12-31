//! Controlador: recebe comandos da interface e dos serviços e devolve mensagens para
//! desenhar. Não conhece o Slint, o que permite testá-lo sem janela.

use crate::{
    api::{Api, More, RemoteCmd},
    clip, discord, soloist,
    config::{Bookmark, Config},
    demo, engine,
    ext::{self, Source},
    market,
    lyrics::{self, Lyrics},
    model::*,
    plugins::{self, Loop, SkipReason},
    queue::{Queue, Repeat},
    stream::AudioRef,
    theme::{self, Palette},
    wnp,
};
use anyhow::{Context, Result, anyhow};
use rand::seq::SliceRandom;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, watch};

/// Teto de faixas carregadas por página, para uma playlist gigante não crescer sem limite.
const MAX_TRACKS: usize = 5000;
/// Faixas seguidas que podem falhar antes de parar em vez de percorrer a fila toda.
const MAX_FAILS: u32 = 3;
/// Depois de uma recusa, tempo até tentar o áudio do Spotify de novo.
const RETRY_KEY: u64 = 7 * 24 * 3600;

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone, PartialEq)]
pub enum Page {
    Login,
    Home,
    Search(String, Source),
    Liked,
    /// Músicas do YouTube e do SoundCloud que a pessoa curtiu.
    External,
    Playlist(String),
    Album(String),
    Artist(String),
    Lyrics,
    Queue,
    NewReleases,
    Bookmarks,
    Trash,
    Plugins,
    Themes,
    Settings,
    Video,
}

impl Page {
    pub fn view(&self) -> &'static str {
        match self {
            Page::Login => "login",
            Page::Lyrics => "lyrics",
            Page::Video => "video",
            Page::Plugins => "plugins",
            Page::Themes => "themes",
            Page::Settings => "settings",
            _ => "browse",
        }
    }

    /// Identificador usado pela barra lateral.
    pub fn nav_id(&self) -> String {
        match self {
            Page::Login => "login".into(),
            Page::Home => "home".into(),
            Page::Search(..) => "search".into(),
            Page::External => "external".into(),
            Page::Liked => "liked".into(),
            Page::Playlist(id) => format!("playlist:{id}"),
            Page::Album(_) | Page::Artist(_) => String::new(),
            Page::Lyrics => "lyrics".into(),
            Page::Video => "video".into(),
            Page::Queue => "queue".into(),
            Page::NewReleases => "releases".into(),
            Page::Bookmarks => "bookmarks".into(),
            Page::Trash => "trash".into(),
            Page::Plugins => "plugins".into(),
            Page::Themes => "themes".into(),
            Page::Settings => "settings".into(),
        }
    }

    pub fn from_nav(id: &str) -> Option<Page> {
        Some(match id {
            "home" => Page::Home,
            "search" => Page::Search(String::new(), Source::Spotify),
            "external" => Page::External,
            "liked" => Page::Liked,
            "lyrics" => Page::Lyrics,
            "video" => Page::Video,
            "queue" => Page::Queue,
            "releases" => Page::NewReleases,
            "bookmarks" => Page::Bookmarks,
            "trash" => Page::Trash,
            "plugins" => Page::Plugins,
            "themes" => Page::Themes,
            "settings" => Page::Settings,
            _ => Page::Playlist(id.strip_prefix("playlist:")?.to_string()),
        })
    }

    fn from_uri(uri: &str) -> Option<Page> {
        let (kind, id) = split_uri(uri)?;
        match kind {
            "album" => Some(Page::Album(id.into())),
            "artist" => Some(Page::Artist(id.into())),
            "playlist" => Some(Page::Playlist(id.into())),
            _ => None,
        }
    }

    fn plugin(&self) -> Option<&'static str> {
        match self {
            Page::Lyrics => Some("lyrics"),
            Page::NewReleases => Some("new-releases"),
            Page::Bookmarks => Some("bookmark"),
            Page::Trash => Some("trashbin"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PageData {
    pub title: String,
    pub subtitle: String,
    pub cover: String,
    pub cards: Vec<Card>,
    pub tracks: Vec<TrackRef>,
    /// Cartões em grade no lugar da faixa horizontal.
    pub grid: bool,
    /// "Playlist", "Álbum"… acima do título.
    pub kind: &'static str,
    /// Texto para a página vazia.
    pub empty: String,
    more: Option<More>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    PlayNext,
    Enqueue,
    Like,
    Album,
    Artist,
    Radio,
    TrashSong,
    TrashArtist,
    OpenSite,
    Remove,
}

pub enum Cmd {
    Start,
    Login,
    CancelLogin,
    Logout,
    Nav(Page),
    Back,
    Forward,
    Search(String),
    SetSource(Source),
    PlayRow(usize),
    PlayAll { shuffle: bool },
    OpenCard(String),
    Row(usize, RowAction),
    AddToPlaylist(usize, String),
    Toggle,
    Next,
    Prev,
    /// Fração da faixa, de 0 a 1.
    Seek(f32),
    Skip(i32),
    Volume(f32),
    VolumeStep(f32),
    Shuffle,
    Repeat,
    Like(Option<bool>),
    LoopA,
    LoopB,
    LoopClear,
    AddBookmark,
    OpenCurrentAlbum,
    OpenCurrentArtist,
    SetPlugin(String, bool),
    SetTheme(String),
    SetBitrate(u16),
    SetNormalisation(bool),
    SetSubstitute(bool),
    SetAutoplay(bool),
    SetClips(bool),
    /// O painel da música apareceu ou sumiu.
    Panel(bool),
    /// Liga ou desliga o player oficial.
    SetSoloist(bool),
    SoloistKey(String),
    SoloistForget,
    SetDiscord(bool),
    SetStartup(bool),
    /// Rádio da faixa atual.
    Radio,
    /// Coluna: 1 título, 2 álbum, 3 duração.
    Sort(i32),
    Sleep,
    FetchThemes,
    ThemesFetched(Result<usize>),
    RefreshDevices,
    SetDevice(String),
    Quit(oneshot::Sender<()>),
    // Respostas de tarefas em segundo plano.
    Authorized(Result<()>),
    Account(Result<(String, Vec<PlaylistRef>)>),
    Connected(u64, Result<engine::Local>),
    Engine(u64, engine::Event),
    Ext(engine::Event),
    Solo(u64, engine::Event),
    SoloStatus(u64, soloist::Status),
    SoloKeySaved(Result<()>),
    Discord(discord::Status),
    ExtReady(String, Result<AudioRef>),
    Loaded(u64, Result<PageData>),
    More(u64, Vec<TrackRef>),
    LikedState(String, bool),
    GotLyrics(String, Option<Lyrics>),
    /// Faixas parecidas com a que tem este endereço.
    Related(String, Result<Vec<TrackRef>>),
    /// O vídeo do YouTube que serve de clipe para a faixa.
    ClipFound(String, Result<String>),
    ClipFailed(u64, String),
    Remote(u64, Result<RemoteState>),
    Devices(Result<Vec<Device>>),
    Wnp(wnp::Command),
    Toast(String),
}

pub enum UiMsg {
    Page { view: &'static str, nav: String, data: Option<PageData>, removable: bool, source: Source, can_back: bool, can_forward: bool },
    Append(Vec<TrackRef>),
    Loading(bool),
    Playlists(Vec<PlaylistRef>),
    Account(String),
    Login { busy: bool, error: String },
    Now(Option<TrackRef>),
    Liked(bool),
    Progress { playing: bool, position_ms: u32, duration_ms: u32 },
    Modes { shuffle: bool, repeat: Repeat, volume: f32 },
    Loop(Loop, u32),
    Lyrics { lines: Vec<String>, synced: bool, status: String },
    LyricLine(i32),
    Popup(bool),
    Plugins(Vec<(&'static plugins::Info, bool)>),
    Themes(Vec<(String, Palette)>, String),
    Theme(Palette),
    Settings { bitrate: u16, normalisation: bool, substitute: bool, autoplay: bool, clips: bool },
    /// Player oficial: ligado, com chave guardada e a situação em texto.
    Soloist { on: bool, key: bool, text: String },
    /// Abre junto com o Windows; `None` em outros sistemas.
    Startup(Option<bool>),
    /// Atividade no Discord: ligada ou não, e a situação em texto.
    Discord { on: bool, text: String },
    Rows(Vec<TrackRef>, i32),
    Stats(String),
    UpNext(Option<TrackRef>),
    /// A faixa atual do Spotify está saindo pelo YouTube.
    Outside(bool),
    Sleep(String),
    /// Texto no lugar do vídeo; vazio quando a imagem está vindo.
    VideoStatus(String),
    Frame(clip::Frame),
    ThemesBusy(bool),
    Devices(Vec<Device>, String),
    Toast(String),
}

pub type UiFn = Arc<dyn Fn(UiMsg) + Send + Sync>;

/// Onde o áudio sai.
enum Output {
    Demo,
    Local,
    Remote(String),
}

fn refused_recently(at: u64, now: u64) -> bool {
    at > 0 && now.saturating_sub(at) < RETRY_KEY
}

/// Quando parar sozinho.
#[derive(Clone, Copy, PartialEq)]
enum Sleep {
    Off,
    At(Instant, u64),
    TrackEnd,
}

pub struct App {
    dir: PathBuf,
    cfg: Config,
    tx: mpsc::UnboundedSender<Cmd>,
    ui: UiFn,
    api: Option<Api>,
    local: Option<engine::Local>,
    /// Muda a cada conexão, para descartar eventos de um player antigo.
    local_gen: u64,
    /// Player oficial do Spotify, quando a pessoa o liga.
    solo: Option<soloist::Player>,
    solo_gen: u64,
    solo_status: soloist::Status,
    solo_busy: bool,
    ext: Option<ext::Player>,
    ext_job: u64,
    /// Áudio externo da faixa atual e da próxima.
    ext_cache: Vec<(String, AudioRef)>,
    ext_fetching: Option<String>,
    /// A faixa atual, do Spotify, está saindo pelo YouTube.
    via_ext: bool,
    /// O Spotify já recusou o áudio desta conta desde que o app abriu.
    key_refused: bool,
    /// Faixa que falhou no Spotify e merece uma tentativa pelo YouTube.
    failed_uri: String,
    source: Source,
    connecting: bool,
    /// A página atual espera a conexão para carregar.
    waiting_api: bool,
    output: Output,
    /// Muda a cada troca de saída ou comando, para ignorar leituras velhas do aparelho.
    remote_gen: u64,
    remote_ticks: u32,
    playlists: Vec<PlaylistRef>,
    page: Page,
    back: Vec<Page>,
    forward: Vec<Page>,
    page_gen: u64,
    tracks: Vec<TrackRef>,
    queue: Queue,
    queue_gen: u64,
    playing: bool,
    pos_ms: u32,
    pos_at: Instant,
    /// Faixa carregada no player atual. Falso depois de restaurar ou reconectar.
    loaded: bool,
    request_id: u64,
    awaiting_id: bool,
    fails: u32,
    liked: bool,
    looped: Loop,
    lyrics: Lyrics,
    lyric_line: i32,
    themes: Vec<(String, Palette)>,
    themes_busy: bool,
    sort: i32,
    /// Ordem original da lista enquanto ela está ordenada.
    unsorted: Vec<TrackRef>,
    sleep: Sleep,
    sleep_text: String,
    /// A fila atual é uma rádio e se completa sozinha.
    radio: bool,
    /// A fila acabou antes de as parecidas chegarem.
    ran_out: bool,
    /// Faixa que está servindo de base para buscar parecidas.
    related_for: String,
    clock: Arc<clip::Clock>,
    clip: Option<clip::Clip>,
    clip_gen: u64,
    /// Faixa de outro serviço tocando com o áudio do clipe, e o vídeo dela.
    clip_id: Option<(String, String)>,
    /// Vídeo achado para a faixa, ainda sem trocar o som.
    clip_found: Option<(String, String)>,
    /// O que está sendo mostrado ou procurado: faixa e se é a página inteira.
    clip_for: Option<(String, bool)>,
    panel: bool,
    song_tx: watch::Sender<Option<discord::Song>>,
    discord_task: Option<tokio::task::JoinHandle<()>>,
    wnp_tx: watch::Sender<wnp::Status>,
    wnp_task: Option<tokio::task::JoinHandle<()>>,
}

impl App {
    pub fn new(dir: PathBuf, demo: bool, tx: mpsc::UnboundedSender<Cmd>, ui: UiFn) -> App {
        let mut cfg = Config::load(&dir);
        let themes = theme::load_all(&dir.join("themes"));
        if !themes.iter().any(|(n, _)| *n == cfg.theme) {
            cfg.theme = theme::DEFAULT_THEME.into();
        }
        let key_refused = refused_recently(cfg.refused_at, unix_now());
        let mut queue = Queue::default();
        queue.repeat = Repeat::Off;
        App {
            themes,
            themes_busy: false,
            sort: 0,
            unsorted: vec![],
            sleep: Sleep::Off,
            sleep_text: String::new(),
            radio: false,
            ran_out: false,
            related_for: String::new(),
            clock: Default::default(),
            clip: None,
            clip_gen: 0,
            clip_id: None,
            clip_found: None,
            clip_for: None,
            panel: false,
            song_tx: watch::channel(None).0,
            discord_task: None,
            api: None,
            dir,
            cfg,
            tx,
            ui,
            local: None,
            local_gen: 0,
            solo: None,
            solo_gen: 0,
            solo_status: soloist::Status::Off,
            solo_busy: false,
            ext: None,
            ext_job: 0,
            ext_cache: vec![],
            ext_fetching: None,
            via_ext: false,
            key_refused,
            failed_uri: String::new(),
            source: Source::Spotify,
            connecting: false,
            waiting_api: false,
            output: if demo { Output::Demo } else { Output::Local },
            remote_gen: 0,
            remote_ticks: 0,
            playlists: vec![],
            page: Page::Login,
            back: vec![],
            forward: vec![],
            page_gen: 0,
            tracks: vec![],
            queue,
            queue_gen: 0,
            playing: false,
            pos_ms: 0,
            pos_at: Instant::now(),
            loaded: false,
            request_id: 0,
            awaiting_id: false,
            fails: 0,
            liked: false,
            looped: Loop::default(),
            lyrics: Lyrics::default(),
            lyric_line: -1,
            wnp_tx: watch::channel(wnp::Status::default()).0,
            wnp_task: None,
        }
    }

    pub async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                c = rx.recv() => match c {
                    Some(Cmd::Quit(done)) => {
                        self.save();
                        if let Some(l) = &self.local {
                            l.stop();
                        }
                        let _ = done.send(());
                        return;
                    }
                    Some(c) => self.handle(c),
                    None => return,
                },
                _ = tick.tick(), if self.playing || matches!(self.output, Output::Remote(_)) => self.tick(),
            }
        }
    }

    fn send(&self, m: UiMsg) {
        (self.ui)(m);
    }

    fn toast(&self, m: impl Into<String>) {
        self.send(UiMsg::Toast(m.into()));
    }

    fn save(&self) {
        if let Err(e) = self.cfg.save(&self.dir) {
            self.toast(format!("Não consegui salvar as preferências: {e:#}"));
        }
    }

    fn is_demo(&self) -> bool {
        matches!(self.output, Output::Demo)
    }

    /// Roda um pedido à API e só avisa se falhar.
    fn spawn_api<F, Fut>(&self, f: F)
    where
        F: FnOnce(Api) -> Fut,
        Fut: Future<Output = Result<Option<Cmd>>> + Send + 'static,
    {
        let Some(api) = self.api.clone() else { return };
        let (fut, tx) = (f(api), self.tx.clone());
        tokio::spawn(async move {
            match fut.await {
                Ok(Some(c)) => drop(tx.send(c)),
                Ok(None) => {}
                Err(e) => drop(tx.send(Cmd::Toast(format!("{e:#}")))),
            }
        });
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Start => self.start(),
            Cmd::Login => self.login(),
            Cmd::CancelLogin => {
                // Quem espera o navegador bloqueia numa porta local; um pedido vazio a libera.
                tokio::spawn(async {
                    use tokio::io::AsyncWriteExt;
                    if let Ok(mut s) = tokio::net::TcpStream::connect("127.0.0.1:8898").await {
                        let _ = s.write_all(b"GET /cancel HTTP/1.1\r\n\r\n").await;
                    }
                });
            }
            Cmd::Logout => self.logout(),
            Cmd::Authorized(r) => {
                let error = match &r {
                    Ok(()) => String::new(),
                    Err(e) => format!("Não deu para entrar: {e:#}"),
                };
                self.send(UiMsg::Login { busy: false, error });
                if r.is_ok() {
                    self.enter();
                }
            }
            Cmd::Account(r) => match r {
                Ok((name, lists)) => {
                    self.playlists = lists;
                    self.send(UiMsg::Account(name));
                    self.send(UiMsg::Playlists(self.playlists.clone()));
                }
                Err(e) => self.toast(format!("Não carreguei sua conta: {e:#}")),
            },
            Cmd::Connected(g, r) => self.connected(g, r),
            // Quando toca uma fonte externa, o que ainda chegar da librespot é velho, e vice-versa.
            Cmd::Engine(g, e) if g == self.local_gen && !self.on_ext() && !self.on_solo() => self.engine_event(e),
            Cmd::Ext(e) if self.on_ext() => self.engine_event(e),
            Cmd::Ext(_) => {}
            Cmd::Solo(g, e) if g == self.solo_gen && !self.on_ext() && matches!(self.output, Output::Local) => self.solo_event(e),
            Cmd::Solo(..) => {}
            Cmd::SoloStatus(g, st) if g == self.solo_gen => self.solo_changed(st),
            Cmd::SoloStatus(..) => {}
            Cmd::SetSoloist(on) => {
                self.cfg.soloist = on;
                self.save();
                self.toggle_solo();
            }
            Cmd::SoloistKey(key) => self.solo_key(key),
            Cmd::SoloKeySaved(r) => {
                self.solo_busy = false;
                match r {
                    Ok(()) => return self.handle(Cmd::SetSoloist(true)),
                    Err(e) => self.solo_status = soloist::Status::Failed(format!("{e:#}")),
                }
                self.send_solo();
            }
            Cmd::SoloistForget => {
                self.cfg.soloist = false;
                self.save();
                self.toggle_solo();
                soloist::forget(&self.dir);
                self.send_solo();
            }
            Cmd::SetDiscord(on) => {
                self.cfg.discord = on;
                self.save();
                self.toggle_discord();
            }
            Cmd::SetStartup(on) => {
                #[cfg(windows)]
                if !self.is_demo()
                    && let Err(e) = crate::win::start_with_windows(crate::win::NAME, on)
                {
                    self.toast(format!("Não mudei a inicialização: {e}"));
                }
                #[cfg(not(windows))]
                let _ = on;
                self.send_startup();
            }
            Cmd::Discord(st) => self.send_discord(st),
            Cmd::ExtReady(uri, r) => self.ext_ready(uri, r),
            Cmd::Engine(..) => {}

            Cmd::Nav(Page::Search(q, _)) => self.go(Page::Search(q, self.source)),
            Cmd::Nav(p) => self.go(p),
            Cmd::Search(q) => {
                let q = ext::clean(&q);
                if let Some(src) = ext::source_of_link(&q) {
                    self.source = src;
                }
                self.search(q);
            }
            Cmd::SetSource(src) => {
                self.source = src;
                let q = match &self.page {
                    Page::Search(q, _) => q.clone(),
                    _ => String::new(),
                };
                self.search(q);
            }
            Cmd::Back => {
                if let Some(p) = self.back.pop() {
                    self.forward.push(std::mem::replace(&mut self.page, p));
                    self.show();
                }
            }
            Cmd::Forward => {
                if let Some(p) = self.forward.pop() {
                    self.back.push(std::mem::replace(&mut self.page, p));
                    self.show();
                }
            }
            Cmd::OpenCard(uri) => {
                if let Some(p) = Page::from_uri(&uri) {
                    self.go(p);
                }
            }
            Cmd::Loaded(g, r) if g == self.page_gen => self.page_loaded(r),
            Cmd::Loaded(..) => {}
            Cmd::More(g, t) => {
                if g == self.queue_gen {
                    self.queue.extend(t.clone());
                }
                if g == self.page_gen {
                    if self.sort == 0 {
                        self.tracks.extend(t.iter().cloned());
                        self.send(UiMsg::Append(t));
                    } else {
                        self.unsorted.extend(t);
                        self.resort();
                    }
                    self.send(UiMsg::Stats(stats(&self.tracks)));
                }
            }

            Cmd::PlayRow(i) => self.play_row(i),
            Cmd::PlayAll { shuffle } => {
                if self.tracks.is_empty() || self.page == Page::Trash {
                    return;
                }
                self.queue.set_shuffle(shuffle);
                self.send_modes();
                self.queue_gen = self.page_gen;
                self.radio = false;
                let t = self.queue.load(self.tracks.clone(), None);
                self.play_from(t, false);
            }
            Cmd::Row(i, a) => self.row_action(i, a),
            Cmd::AddToPlaylist(i, id) => {
                let Some(t) = self.tracks.get(i).cloned() else { return };
                if Source::of(&t.uri) != Source::Spotify {
                    return self.toast("Playlists do Spotify só aceitam músicas do Spotify.");
                }
                let name = self.playlists.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_default();
                if self.is_demo() {
                    self.toast(format!("Adicionada a {name}"));
                }
                self.spawn_api(|api| async move {
                    api.add_to_playlist(&id, &t.uri).await?;
                    Ok(Some(Cmd::Toast(format!("Adicionada a {name}"))))
                });
            }

            Cmd::Toggle => self.toggle(),
            Cmd::Next => {
                let t = self.queue.next(false);
                self.play_from(t, false);
            }
            Cmd::Prev => {
                // Como no Spotify: depois de 3 s, volta ao início da mesma faixa.
                if self.position() > 3000 {
                    self.seek(0);
                } else {
                    let t = self.queue.prev();
                    self.play_from(t, true);
                }
            }
            Cmd::Seek(f) => {
                if let Some(t) = self.queue.current() {
                    self.seek((t.duration_ms as f32 * f.clamp(0.0, 1.0)) as u32);
                }
            }
            Cmd::Skip(ms) => self.seek(self.position().saturating_add_signed(ms)),
            Cmd::Volume(v) => self.volume(v),
            Cmd::VolumeStep(d) => self.volume(self.cfg.volume + d),
            Cmd::Shuffle => {
                self.queue.set_shuffle(!self.queue.shuffle());
                self.send_modes();
                self.refresh_queue_page();
            }
            Cmd::Repeat => {
                self.queue.repeat = self.queue.repeat.cycle();
                self.send_modes();
            }
            Cmd::Like(want) => {
                let Some(t) = self.queue.current().cloned() else { return };
                let on = want.unwrap_or(!self.liked);
                self.set_liked(&t, on);
            }
            Cmd::LikedState(uri, on) => {
                if self.queue.current().is_some_and(|t| t.uri == uri) {
                    self.liked = on;
                    self.send(UiMsg::Liked(on));
                    self.publish();
                }
            }

            Cmd::LoopA if self.plugin("loopy") => {
                let p = self.position();
                self.looped.set_a(p);
                self.send_loop();
            }
            Cmd::LoopB if self.plugin("loopy") => {
                let p = self.position();
                self.looped.set_b(p);
                self.send_loop();
            }
            Cmd::LoopA | Cmd::LoopB => {}
            Cmd::LoopClear => {
                self.looped = Loop::default();
                self.send_loop();
            }
            Cmd::AddBookmark => {
                if !self.plugin("bookmark") {
                    return;
                }
                let Some(t) = self.queue.current().cloned() else { return };
                let position_ms = self.position();
                self.cfg.bookmarks.insert(0, Bookmark { track: (*t).clone(), position_ms });
                self.save();
                self.toast(format!("{} salva em {}", t.name, format_ms(position_ms)));
                if self.page == Page::Bookmarks {
                    self.show();
                }
            }
            Cmd::OpenCurrentAlbum => {
                if let Some(p) = self.queue.current().and_then(|t| Page::from_uri(&t.album_uri)) {
                    self.go(p);
                }
            }
            Cmd::OpenCurrentArtist => {
                let uri = self.queue.current().and_then(|t| t.artists.first()).map(|a| a.uri.clone());
                if let Some(p) = uri.and_then(|u| Page::from_uri(&u)) {
                    self.go(p);
                }
            }

            Cmd::SetPlugin(id, on) => self.set_plugin(&id, on),
            Cmd::SetTheme(name) => {
                self.cfg.theme = name;
                self.save();
                self.apply_theme();
                self.send(UiMsg::Themes(self.themes.clone(), self.cfg.theme.clone()));
            }
            Cmd::SetBitrate(b) => {
                self.cfg.bitrate = b;
                self.audio_changed();
            }
            Cmd::SetNormalisation(on) => {
                self.cfg.normalisation = on;
                self.audio_changed();
            }
            Cmd::SetSubstitute(on) => {
                self.cfg.substitute = on;
                if !on {
                    // Desligar também serve para tentar o áudio do Spotify de novo.
                    self.key_refused = false;
                    self.cfg.refused_at = 0;
                }
                self.save();
                self.send_settings();
            }
            Cmd::SetAutoplay(on) => {
                self.cfg.autoplay = on;
                self.save();
                self.send_settings();
                self.top_up();
            }
            Cmd::SetClips(on) => {
                self.cfg.clips = on;
                self.save();
                self.send_settings();
                self.sync_clip();
            }
            Cmd::Panel(on) => {
                self.panel = on;
                self.sync_clip();
            }
            Cmd::Radio => self.start_radio(),
            Cmd::Related(uri, r) => self.related(uri, r),
            Cmd::ClipFound(uri, r) => self.clip_found(uri, r),
            Cmd::ClipFailed(g, e) if g == self.clip_gen => {
                self.clip = None;
                // No painel a capa já serve de aviso.
                let text = if self.page == Page::Video { format!("O vídeo não abriu: {e}") } else { String::new() };
                self.send(UiMsg::VideoStatus(text));
            }
            Cmd::ClipFailed(..) => {}
            Cmd::Sort(col) => self.sort_by(col),
            Cmd::Sleep => self.cycle_sleep(),
            Cmd::FetchThemes => {
                if self.themes_busy {
                    return;
                }
                if self.is_demo() {
                    return self.toast("Na demonstração o app não usa a internet.");
                }
                self.themes_busy = true;
                self.send(UiMsg::ThemesBusy(true));
                let (dir, tx) = (self.dir.join("themes"), self.tx.clone());
                tokio::spawn(async move {
                    let _ = tx.send(Cmd::ThemesFetched(market::fetch(&dir).await));
                });
            }
            Cmd::ThemesFetched(r) => {
                self.themes_busy = false;
                self.send(UiMsg::ThemesBusy(false));
                match r {
                    Ok(n) => {
                        self.themes = theme::load_all(&self.dir.join("themes"));
                        self.send(UiMsg::Themes(self.themes.clone(), self.cfg.theme.clone()));
                        self.toast(format!("{n} esquemas de cores do Marketplace prontos para usar"));
                    }
                    Err(e) => self.toast(format!("Os temas não vieram: {e:#}")),
                }
            }
            Cmd::RefreshDevices => {
                if self.is_demo() {
                    self.send(UiMsg::Devices(demo::devices(), String::new()));
                }
                self.spawn_api(|api| async move { Ok(Some(Cmd::Devices(api.devices().await))) });
            }
            Cmd::Devices(r) => match r {
                Ok(mut d) => {
                    // O player oficial é este computador, não outro aparelho.
                    d.retain(|d| self.solo.is_none() || d.name != soloist::NAME);
                    let current = match &self.output {
                        Output::Remote(id) => id.clone(),
                        _ => String::new(),
                    };
                    self.send(UiMsg::Devices(d, current));
                }
                Err(e) => self.toast(format!("Não listei os aparelhos: {e:#}")),
            },
            Cmd::SetDevice(id) => self.set_device(id),
            Cmd::Remote(g, r) if g == self.remote_gen => self.remote_state(r),
            Cmd::Remote(..) => {}

            Cmd::GotLyrics(uri, l) => {
                if self.queue.current().is_some_and(|t| t.uri == uri) {
                    self.show_lyrics(l);
                }
            }
            Cmd::Wnp(c) => match c {
                wnp::Command::PlayPause => self.handle(Cmd::Toggle),
                wnp::Command::Next => self.handle(Cmd::Next),
                wnp::Command::Previous => self.handle(Cmd::Prev),
                wnp::Command::Seek(f) => self.handle(Cmd::Seek(f)),
                wnp::Command::Volume(v) => self.volume(v),
                wnp::Command::Repeat => self.handle(Cmd::Repeat),
                wnp::Command::Shuffle => self.handle(Cmd::Shuffle),
                wnp::Command::Like => self.handle(Cmd::Like(None)),
                wnp::Command::SetLike(on) => self.handle(Cmd::Like(Some(on))),
            },
            Cmd::Toast(m) => self.toast(m),
            Cmd::Quit(_) => unreachable!("tratado em run"),
        }
    }

    // Entrada e conta

    fn start(&mut self) {
        self.apply_theme();
        self.send_modes();
        self.send_plugins();
        self.send_settings();
        self.toggle_wnp();
        if !self.is_demo() {
            self.toggle_solo();
            discord::clean(&self.dir);
            self.toggle_discord();
        } else {
            self.send_solo();
            self.send_discord(discord::Status::Off);
        }
        if self.is_demo() {
            self.playlists = demo::playlists();
            self.send(UiMsg::Account("Demonstração".into()));
            self.send(UiMsg::Playlists(self.playlists.clone()));
            self.page = Page::Home;
            self.show();
        } else if engine::has_credentials(&self.dir) {
            self.enter();
        } else {
            self.show();
        }
    }

    fn enter(&mut self) {
        self.page = Page::Home;
        self.back.clear();
        self.forward.clear();
        // Sem API ainda, `show` abre a conexão e a página carrega quando ela chegar.
        self.show();
    }

    fn load_account(&self) {
        self.spawn_api(|api| async move {
            let r = async {
                let (uri, name) = api.me().await?;
                let lists = api.playlists(&uri).await?;
                Ok((name, lists))
            };
            Ok(Some(Cmd::Account(r.await)))
        });
    }

    fn login(&mut self) {
        if self.is_demo() || self.api.is_some() {
            return;
        }
        self.send(UiMsg::Login { busy: true, error: String::new() });
        let (dir, tx) = (self.dir.clone(), self.tx.clone());
        tokio::spawn(async move {
            let _ = tx.send(Cmd::Authorized(engine::authorize(&dir).await));
        });
    }

    fn logout(&mut self) {
        if self.is_demo() {
            return;
        }
        self.local = None;
        self.solo = None;
        self.solo_gen += 1;
        self.solo_status = soloist::Status::Off;
        self.cfg.soloist = false;
        self.save();
        soloist::forget(&self.dir);
        self.send_solo();
        self.ext = None;
        self.ext_cache.clear();
        self.local_gen += 1;
        self.connecting = false;
        self.remote_gen += 1;
        self.output = Output::Local;
        self.api = None;
        engine::forget(&self.dir);
        self.playing = false;
        self.loaded = false;
        self.queue = Queue::default();
        self.playlists.clear();
        self.back.clear();
        self.forward.clear();
        self.send(UiMsg::Now(None));
        self.send(UiMsg::Playlists(vec![]));
        self.send(UiMsg::Account(String::new()));
        self.send_modes();
        self.send_progress();
        self.page = Page::Login;
        self.show();
    }

    fn connect(&mut self) {
        if self.connecting || self.is_demo() || self.page == Page::Login {
            return;
        }
        self.connecting = true;
        self.local = None;
        self.local_gen += 1;
        let (g, dir, tx) = (self.local_gen, self.dir.clone(), self.tx.clone());
        let (bitrate, norm) = (self.cfg.bitrate, self.cfg.normalisation);
        tokio::spawn(async move {
            let ev = tx.clone();
            let r = engine::Local::connect(&dir, bitrate, norm, move |e| drop(ev.send(Cmd::Engine(g, e)))).await;
            let _ = tx.send(Cmd::Connected(g, r));
        });
    }

    fn connected(&mut self, g: u64, r: Result<engine::Local>) {
        if g != self.local_gen {
            return;
        }
        self.connecting = false;
        match r {
            Ok(l) => {
                l.volume(self.cfg.volume);
                let first = self.api.replace(Api::new(l.session())).is_none();
                self.local = Some(l);
                if first {
                    self.load_account();
                    if self.waiting_api {
                        self.show();
                    }
                }
                // A pessoa pediu para tocar enquanto a conexão abria.
                if self.playing && matches!(self.output, Output::Local) {
                    // O player oficial não depende desta conexão e pode já estar tocando.
                    if !self.on_solo() || !self.loaded {
                        self.load_current(self.pos_ms);
                    }
                }
            }
            Err(e) => {
                if matches!(self.output, Output::Local) {
                    self.playing = false;
                    self.send_progress();
                }
                if self.waiting_api {
                    self.waiting_api = false;
                    self.send_page(Some(PageData {
                        title: "Sem conexão com o Spotify".into(),
                        empty: "Confira a internet e abra qualquer página para tentar de novo.".into(),
                        ..Default::default()
                    }));
                    self.send(UiMsg::Loading(false));
                }
                self.toast(format!("O Spotify não conectou: {e:#}"));
            }
        }
    }

    /// Bitrate e normalização só valem num player novo.
    fn audio_changed(&mut self) {
        self.save();
        self.send_settings();
        if self.solo.is_some() {
            self.toggle_solo();
        }
        if self.local.is_some() {
            self.pos_ms = self.position();
            self.pos_at = Instant::now();
            self.loaded = false;
            self.connect();
        }
    }

    // Navegação

    fn go(&mut self, p: Page) {
        if self.page == Page::Login {
            return;
        }
        if p.plugin().is_some_and(|id| !self.plugin(id)) {
            return;
        }
        if p != self.page {
            self.back.push(std::mem::replace(&mut self.page, p));
            if self.back.len() > 50 {
                self.back.remove(0);
            }
            self.forward.clear();
        }
        self.show();
    }

    fn search(&mut self, q: String) {
        let p = Page::Search(q, self.source);
        if matches!(self.page, Page::Search(..)) {
            self.page = p;
            self.show();
        } else {
            self.go(p);
        }
    }

    fn show(&mut self) {
        self.page_gen += 1;
        self.waiting_api = false;
        self.tracks.clear();
        self.unsorted.clear();
        self.sort = 0;
        let data = self.local_page();
        let wait = data.is_none() && self.page.view() == "browse";
        self.tracks = data.as_ref().map(|d| d.tracks.clone()).unwrap_or_default();
        self.send_page(data);
        self.sync_clip();
        self.send(UiMsg::Loading(wait));
        match self.page {
            Page::Themes => self.send(UiMsg::Themes(self.themes.clone(), self.cfg.theme.clone())),
            Page::Settings => {
                self.send_startup();
                self.handle(Cmd::RefreshDevices);
            }
            _ => {}
        }
        if !wait {
            return;
        }
        let (g, page, tx) = (self.page_gen, self.page.clone(), self.tx.clone());
        if let Page::Search(q, src @ (Source::YouTube | Source::SoundCloud)) = page {
            let home = self.dir.clone();
            tokio::spawn(async move {
                let r = ext::search(&home, &notifier(&tx), src, &q).await.map(|(title, tracks)| PageData {
                    title: "Buscar".into(),
                    subtitle: if title.is_empty() { format!("“{q}” no {}", src.name()) } else { title },
                    tracks,
                    empty: "Nada encontrado.".into(),
                    ..Default::default()
                });
                let _ = tx.send(Cmd::Loaded(g, r));
            });
            return;
        }
        let Some(api) = self.api.clone() else {
            self.waiting_api = true;
            return self.connect();
        };
        tokio::spawn(async move {
            let r = load_page(&api, &page).await;
            let mut next = r.as_ref().ok().and_then(|d| d.more.clone());
            let mut n = r.as_ref().map(|d| d.tracks.len()).unwrap_or(0);
            if tx.send(Cmd::Loaded(g, r)).is_err() {
                return;
            }
            while let Some(at) = next.take().filter(|_| n < MAX_TRACKS) {
                match api.more(&at).await {
                    Ok((t, more)) => {
                        n += t.len();
                        next = more;
                        let _ = tx.send(Cmd::More(g, t));
                    }
                    Err(e) => {
                        let _ = tx.send(Cmd::Toast(format!("A lista ficou incompleta: {e:#}")));
                        return;
                    }
                }
            }
        });
    }

    fn send_page(&self, data: Option<PageData>) {
        let total = data.as_ref().map(|d| stats(&d.tracks)).unwrap_or_default();
        self.send(UiMsg::Page {
            view: self.page.view(),
            nav: self.page.nav_id(),
            data,
            removable: matches!(self.page, Page::Bookmarks | Page::Trash),
            source: self.source,
            can_back: !self.back.is_empty(),
            can_forward: !self.forward.is_empty(),
        });
        self.send(UiMsg::Stats(total));
    }

    fn sort_by(&mut self, col: i32) {
        // Nestas páginas a posição da linha tem significado próprio.
        if !self.plugin("sort-play") || matches!(self.page, Page::Queue | Page::Bookmarks | Page::Trash) {
            return;
        }
        if self.sort == 0 {
            self.unsorted = self.tracks.clone();
        }
        // Crescente, decrescente e de volta à ordem original.
        self.sort = if self.sort == col { -col } else if self.sort == -col { 0 } else { col };
        self.resort();
    }

    fn resort(&mut self) {
        self.tracks = self.unsorted.clone();
        match self.sort.abs() {
            1 => self.tracks.sort_by_cached_key(|t| t.name.to_lowercase()),
            2 => self.tracks.sort_by_cached_key(|t| t.album.to_lowercase()),
            3 => self.tracks.sort_by_key(|t| t.duration_ms),
            _ => self.unsorted.clear(),
        }
        if self.sort < 0 {
            self.tracks.reverse();
        }
        self.send(UiMsg::Rows(self.tracks.clone(), self.sort));
    }

    fn cycle_sleep(&mut self) {
        let at = |m: u64| Sleep::At(Instant::now() + Duration::from_secs(m * 60), m);
        let (next, text) = match self.sleep {
            Sleep::Off => (at(15), "A música para em 15 minutos"),
            Sleep::At(_, 15) => (at(30), "A música para em 30 minutos"),
            Sleep::At(_, 30) => (at(60), "A música para em 1 hora"),
            Sleep::At(..) => (Sleep::TrackEnd, "A música para no fim desta faixa"),
            Sleep::TrackEnd => (Sleep::Off, "A música não vai parar sozinha"),
        };
        self.sleep = next;
        self.toast(text);
        self.send_sleep();
    }

    fn send_sleep(&mut self) {
        let text = match self.sleep {
            Sleep::Off => String::new(),
            Sleep::At(t, _) => format!("{} min", t.saturating_duration_since(Instant::now()).as_secs().div_ceil(60)),
            Sleep::TrackEnd => "fim".into(),
        };
        if text != self.sleep_text {
            self.sleep_text = text.clone();
            self.send(UiMsg::Sleep(text));
        }
    }

    /// A faixa acabou sozinha.
    fn finished(&mut self) {
        if self.sleep == Sleep::TrackEnd {
            self.sleep = Sleep::Off;
            self.send_sleep();
            return self.stop();
        }
        self.ran_out = false;
        let t = self.queue.next(true);
        // Com as parecidas a caminho, `related` continua daqui.
        self.ran_out = t.is_none() && !self.related_for.is_empty();
        self.play_from(t, false);
    }

    fn page_loaded(&mut self, r: Result<PageData>) {
        self.send(UiMsg::Loading(false));
        let d = r.unwrap_or_else(|e| PageData {
            title: "Não carregou".into(),
            empty: format!("{e:#}"),
            ..Default::default()
        });
        self.tracks = d.tracks.clone();
        self.send_page(Some(d));
    }

    /// Páginas que não dependem da rede.
    fn local_page(&self) -> Option<PageData> {
        Some(match &self.page {
            Page::Search(q, src) if q.is_empty() => PageData {
                title: "Buscar".into(),
                empty: match src {
                    Source::Spotify => "Digite uma música, artista, álbum ou playlist.".into(),
                    s => format!("Digite uma música ou cole um link do {}.", s.name()),
                },
                ..Default::default()
            },
            Page::Queue => PageData {
                title: "Fila".into(),
                subtitle: "A seguir".into(),
                tracks: self.queue.upcoming(200),
                empty: "Nada na fila. Use o botão direito numa música para adicionar.".into(),
                ..Default::default()
            },
            Page::External => PageData {
                title: "YouTube e SoundCloud".into(),
                kind: "Coleção",
                subtitle: "Curtidas salvas neste computador".into(),
                tracks: self.cfg.external.iter().cloned().map(Arc::new).collect(),
                empty: "Busque no YouTube ou no SoundCloud e curta uma música para ela aparecer aqui.".into(),
                ..Default::default()
            },
            Page::Bookmarks => PageData {
                title: "Favoritos com posição".into(),
                subtitle: "Clique duas vezes para voltar ao ponto salvo".into(),
                tracks: self
                    .cfg
                    .bookmarks
                    .iter()
                    .map(|b| {
                        let mut t = b.track.clone();
                        t.name = format!("{}  ·  {}", t.name, format_ms(b.position_ms));
                        Arc::new(t)
                    })
                    .collect(),
                empty: "Aperte B enquanto uma música toca para salvar o ponto.".into(),
                ..Default::default()
            },
            Page::Trash => PageData {
                title: "Lixeira".into(),
                subtitle: "Clique duas vezes para restaurar".into(),
                tracks: self
                    .cfg
                    .trash
                    .iter()
                    .map(|(uri, name)| {
                        let kind = if uri.starts_with("spotify:artist:") { "Artista" } else { "Música" };
                        Arc::new(Track {
                            uri: uri.clone(),
                            name: name.clone(),
                            artists: vec![ArtistRef { name: kind.into(), uri: String::new() }],
                            ..Default::default()
                        })
                    })
                    .collect(),
                empty: "A lixeira está vazia.".into(),
                ..Default::default()
            },
            _ if self.is_demo() && self.page.view() == "browse" => demo_page(&self.page, &self.playlists),
            _ => return None,
        })
    }

    fn refresh_queue_page(&mut self) {
        self.send(UiMsg::UpNext(self.queue.upcoming(1).first().cloned()));
        if self.page == Page::Queue {
            self.show();
        }
    }

    // Reprodução

    fn is_ext(&self) -> bool {
        self.queue.current().is_some_and(|t| Source::of(&t.uri) != Source::Spotify)
    }

    /// O player externo está com a faixa atual.
    fn on_ext(&self) -> bool {
        self.is_ext() || self.via_ext
    }

    /// A faixa vem de fora do Spotify, por origem ou por recusa.
    fn opens_outside(&self, t: &Track) -> bool {
        Source::of(&t.uri) != Source::Spotify || self.clip_of(&t.uri).is_some() || (self.cfg.substitute && ((self.key_refused && !self.on_solo()) || t.uri == self.failed_uri))
    }

    fn clip_of(&self, uri: &str) -> Option<&str> {
        self.clip_id.as_ref().filter(|(u, _)| u == uri).map(|(_, id)| id.as_str())
    }

    /// O Spotify sai pelo player oficial. Enquanto falta parear, vale o caminho antigo.
    fn on_solo(&self) -> bool {
        self.solo.is_some() && matches!(self.solo_status, soloist::Status::Preparing | soloist::Status::Ready)
    }

    /// Player que está com a faixa atual: `play`, `pause`, `seek`.
    fn on_player(&self, spotify: impl Fn(&engine::Local), official: impl Fn(&soloist::Player), external: impl Fn(&ext::Player)) {
        if self.on_ext() {
            if let Some(e) = &self.ext {
                external(e);
            }
        } else if self.on_solo() {
            if let Some(s) = &self.solo {
                official(s);
            }
        } else if let Some(l) = &self.local {
            spotify(l);
        }
    }

    fn load_ext(&mut self, t: &TrackRef, pos: u32) {
        if let Some(l) = &self.local {
            l.stop();
        }
        if let Some(s) = &self.solo {
            s.stop();
        }
        self.ext_job += 1;
        self.awaiting_id = true;
        if let Some((_, data)) = self.ext_cache.iter().find(|(u, _)| *u == t.uri) {
            let data = data.clone();
            let (tx, volume) = (self.tx.clone(), self.cfg.volume);
            self.ext
                .get_or_insert_with(|| ext::Player::new(volume, move |e| drop(tx.send(Cmd::Ext(e)))))
                .load(self.ext_job, data, pos);
            return;
        }
        if let Some(e) = &self.ext {
            e.stop();
        }
        if self.ext_fetching.as_deref() != Some(&t.uri) {
            self.fetch_ext(t.clone());
        }
    }

    fn fetch_ext(&mut self, t: TrackRef) {
        self.ext_fetching = Some(t.uri.clone());
        let clip = self.clip_of(&t.uri).map(|id| format!("youtube:{id}"));
        let (home, tx) = (self.dir.clone(), self.tx.clone());
        tokio::spawn(async move {
            let notify: Arc<ext::Notify> = Arc::new(notifier(&tx));
            let work = ext::open(&home, notify.clone(), &t, clip);
            tokio::pin!(work);
            let r = match tokio::time::timeout(Duration::from_secs(3), &mut work).await {
                Ok(r) => r,
                Err(_) => {
                    notify("Procurando esta música…");
                    work.await
                }
            };
            let _ = tx.send(Cmd::ExtReady(t.uri.clone(), r));
        });
    }

    fn ext_ready(&mut self, uri: String, r: Result<AudioRef>) {
        if self.ext_fetching.as_ref() == Some(&uri) {
            self.ext_fetching = None;
        }
        let wanted = self.queue.current().filter(|t| t.uri == uri).cloned();
        match r {
            Ok(data) => {
                let next = self.queue.upcoming(1).first().is_some_and(|t| t.uri == uri);
                if wanted.is_none() && !next {
                    return;
                }
                let now = self.queue.current().map(|t| t.uri.clone());
                self.ext_cache.retain(|(u, _)| *u != uri && Some(u) == now.as_ref());
                self.ext_cache.push((uri, data));
                if let Some(t) = wanted.filter(|_| self.playing && !self.loaded && matches!(self.output, Output::Local)) {
                    self.load_ext(&t, self.pos_ms);
                }
            }
            Err(e) if wanted.is_some() => self.give_up(format!("{e:#}")),
            Err(e) => log::info!("pré-carga: {e:#}"),
        }
    }

    fn plugin(&self, id: &str) -> bool {
        self.cfg.plugin_on(id)
    }

    fn position(&self) -> u32 {
        let p = if self.playing && self.loaded {
            self.pos_ms.saturating_add(self.pos_at.elapsed().as_millis() as u32)
        } else {
            self.pos_ms
        };
        self.queue.current().map_or(0, |t| p.min(t.duration_ms))
    }

    fn set_position(&mut self, ms: u32) {
        self.pos_ms = ms;
        self.pos_at = Instant::now();
    }

    fn play_row(&mut self, i: usize) {
        match self.page {
            Page::Trash => self.row_action(i, RowAction::Remove),
            Page::Bookmarks => {
                if let Some(b) = self.cfg.bookmarks.get(i).cloned() {
                    self.queue_gen = 0;
                    self.radio = false;
                    self.queue.load(vec![Arc::new(b.track)], Some(0));
                    self.begin(b.position_ms);
                }
            }
            Page::Queue => {
                // Avança na fila atual em vez de trocar o contexto por ela mesma.
                for _ in 0..=i {
                    self.queue.next(false);
                }
                self.begin(0);
            }
            _ => {
                if i < self.tracks.len() {
                    self.queue_gen = self.page_gen;
                    self.radio = false;
                    self.queue.load(self.tracks.clone(), Some(i));
                    self.begin(0);
                }
            }
        }
    }

    fn skip_reason(&self, t: &Track) -> Option<SkipReason> {
        let trash = self.plugin("trashbin").then_some(&self.cfg.trash);
        plugins::skip_reason(t, self.plugin("skip-explicit"), trash)
    }

    /// Toca `t` ou a próxima que os plugins permitirem. Uma escolha direta da pessoa
    /// (duplo clique) não passa por aqui e toca mesmo assim.
    fn play_from(&mut self, mut t: Option<TrackRef>, backwards: bool) {
        let mut skipped = 0;
        while let Some(cur) = &t {
            if self.skip_reason(cur).is_none() {
                break;
            }
            skipped += 1;
            let uri = cur.uri.clone();
            t = if skipped > MAX_TRACKS {
                None
            } else if backwards {
                self.queue.prev().filter(|n| n.uri != uri)
            } else {
                self.queue.next(false)
            };
        }
        if t.is_some() {
            self.begin(0);
        } else {
            self.stop();
        }
        if skipped > 0 {
            self.toast(match skipped {
                1 => "1 música pulada pelos plugins".to_string(),
                n => format!("{n} músicas puladas pelos plugins"),
            });
        }
    }

    fn stop(&mut self) {
        self.playing = false;
        self.loaded = false;
        self.set_position(0);
        match &self.output {
            Output::Local => {
                self.on_player(|l| l.stop(), |s| s.stop(), |e| e.stop());
            }
            Output::Remote(_) => self.remote(RemoteCmd::Pause),
            Output::Demo => {}
        }
        self.track_changed();
    }

    /// Começa a faixa atual da fila.
    fn begin(&mut self, pos: u32) {
        self.looped = Loop::default();
        self.ran_out = false;
        self.playing = true;
        self.track_changed();
        self.load_current(pos);
        self.refresh_queue_page();
        self.top_up();
        self.sync_clip();
    }

    /// Entrega a faixa atual à saída escolhida.
    fn load_current(&mut self, pos: u32) {
        let Some(t) = self.queue.current().cloned() else { return };
        self.set_position(pos);
        self.loaded = false;
        self.via_ext = matches!(self.output, Output::Local) && !self.is_ext() && self.opens_outside(&t);
        self.send(UiMsg::Outside(self.via_ext));
        match &self.output {
            Output::Demo => self.loaded = true,
            Output::Remote(_) if self.is_ext() => {
                self.playing = false;
                self.toast("Músicas de fora do Spotify só tocam neste computador. Troque em Configurações.");
            }
            Output::Local if self.on_ext() => self.load_ext(&t, pos),
            Output::Local if self.on_solo() => {
                if let Some(e) = &self.ext {
                    e.stop();
                }
                if let Some(l) = &self.local {
                    l.stop();
                }
                self.awaiting_id = true;
                if let Some(s) = &self.solo {
                    s.load(&t.uri, pos);
                }
            }
            Output::Local => match &self.local {
                Some(l) if !l.is_dead() => {
                    if let Some(e) = &self.ext {
                        e.stop();
                    }
                    self.awaiting_id = true;
                    if let Err(e) = l.load(&t.uri, pos) {
                        self.playing = false;
                        self.toast(format!("{e:#}"));
                    }
                }
                // `connected` retoma daqui quando a sessão abrir.
                _ => self.connect(),
            },
            Output::Remote(id) => {
                let id = id.clone();
                self.remote_gen += 1;
                self.remote_ticks = 0;
                self.loaded = true;
                let uris: Vec<String> = std::iter::once(t.uri.clone())
                    .chain(self.queue.upcoming(49).iter().map(|t| t.uri.clone()))
                    .filter(|u| Source::of(u) == Source::Spotify)
                    .collect();
                self.spawn_api(|api| async move { api.remote_play(&id, &uris, pos).await.map(|_| None) });
            }
        }
        self.send_progress();
    }

    fn send_settings(&self) {
        let c = &self.cfg;
        self.send(UiMsg::Settings { bitrate: c.bitrate, normalisation: c.normalisation, substitute: c.substitute, autoplay: c.autoplay, clips: c.clips });
    }

    // Rádio

    fn start_radio(&mut self) {
        if self.is_demo() {
            return self.toast("A rádio não funciona na demonstração.");
        }
        if self.queue.current().is_none() {
            return self.toast("Toque uma música para criar a rádio dela.");
        }
        self.radio = true;
        self.queue_gen = 0;
        self.queue.keep_current();
        if self.queue.repeat == Repeat::All {
            self.queue.repeat = Repeat::Off;
        }
        self.send_modes();
        self.toast("Rádio ligada: a seguir, músicas parecidas com esta");
        self.top_up();
    }

    /// Quando a fila está no fim, busca músicas parecidas com a atual.
    fn top_up(&mut self) {
        let wanted = self.radio || (self.cfg.autoplay && self.queue.repeat == Repeat::Off);
        if !wanted || self.is_demo() || !self.queue.upcoming(1).is_empty() {
            return;
        }
        let Some(t) = self.queue.current().cloned() else { return };
        if self.related_for == t.uri {
            return;
        }
        self.related_for = t.uri.clone();
        let (tx, api, session) = (self.tx.clone(), self.api.clone(), self.local.as_ref().map(|l| l.session()));
        tokio::spawn(async move {
            let r = related(api, session, &t).await;
            let _ = tx.send(Cmd::Related(t.uri.clone(), r));
        });
    }

    fn related(&mut self, uri: String, r: Result<Vec<TrackRef>>) {
        if self.related_for == uri {
            self.related_for.clear();
        }
        // Outra lista pode ter começado durante a busca.
        if self.queue.current().is_none_or(|t| t.uri != uri) || !self.queue.upcoming(1).is_empty() {
            return self.top_up();
        }
        let mut list = match r {
            Ok(l) => l,
            Err(e) => {
                log::warn!("músicas parecidas: {e:#}");
                vec![]
            }
        };
        list.retain(|t| !self.queue.contains(&t.uri) && self.skip_reason(t).is_none());
        if list.is_empty() {
            if self.radio {
                self.radio = false;
                self.toast("Não achei músicas parecidas com esta.");
            }
            return;
        }
        list.shuffle(&mut rand::rng());
        self.queue.extend(list);
        self.send(UiMsg::UpNext(self.queue.upcoming(1).first().cloned()));
        self.refresh_queue_page();
        // A música acabou enquanto as parecidas ainda vinham.
        if self.ran_out {
            self.finished();
        }
    }

    // Videoclipe

    /// Liga ou desliga a imagem conforme a página aberta, o painel e a faixa atual. No painel
    /// o vídeo é pequeno e mudo; na página ele é grande e o som passa a ser o dele.
    fn sync_clip(&mut self) {
        let full = self.page == Page::Video;
        #[cfg(debug_assertions)]
        let file = std::env::var("SPOTIRUST_CLIP").ok().filter(|_| self.is_demo()).map(|f| format!("file:{f}"));
        #[cfg(not(debug_assertions))]
        let file: Option<String> = None;
        let here = file.is_some() || matches!(self.output, Output::Local);
        let shown = full || (here && self.cfg.clips && self.panel);
        let t = self.queue.current().cloned().filter(|_| shown);
        let wanted = t.as_ref().map(|t| (t.uri.clone(), full));
        // Trocar de página não recomeça o vídeo do painel.
        if wanted.is_some() && wanted == self.clip_for {
            return;
        }
        self.clip = None;
        self.clip_gen += 1;
        self.clip_for = wanted;
        let status = |s: &str| UiMsg::VideoStatus(if full { s.into() } else { String::new() });
        let Some(t) = t else { return self.send(status("Toque uma música para ver o clipe.")) };
        if !here {
            return self.send(status("O clipe só abre com a música tocando neste computador."));
        }
        self.send(status("Procurando o clipe…"));
        let own = file.or_else(|| t.uri.strip_prefix("youtube:").or(self.clip_of(&t.uri)).map(String::from));
        let found = self.clip_found.as_ref().filter(|(u, _)| *u == t.uri).map(|(_, id)| id.clone());
        match (own, found) {
            (Some(id), _) => self.show_clip(id, full),
            (None, Some(id)) => self.clip_found(t.uri.clone(), Ok(id)),
            _ => {
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let r = crate::web::yt_clip(&t, !full).await;
                    let _ = tx.send(Cmd::ClipFound(t.uri.clone(), r));
                });
            }
        }
    }

    fn show_clip(&mut self, id: String, full: bool) {
        self.clip_gen += 1;
        let (g, tx, ui) = (self.clip_gen, self.tx.clone(), self.ui.clone());
        let show = move |f| ui(UiMsg::Frame(f));
        let side = if full { 720 } else { 360 };
        self.clip = Some(clip::play(id, side, self.clock.clone(), show, move |e| drop(tx.send(Cmd::ClipFailed(g, e)))));
    }

    fn clip_found(&mut self, uri: String, r: Result<String>) {
        let Some((_, full)) = self.clip_for.clone().filter(|(u, _)| *u == uri) else { return };
        match r {
            Ok(id) => {
                self.clip_found = Some((uri.clone(), id.clone()));
                if full {
                    // O clipe pode ter outra edição, então o som passa a ser o dele.
                    let pos = self.position();
                    self.clip_id = Some((uri.clone(), id.clone()));
                    self.ext_cache.retain(|(u, _)| *u != uri);
                    self.ext_fetching = None;
                    if self.playing {
                        self.load_current(pos);
                    } else {
                        self.loaded = false;
                        self.set_position(pos);
                    }
                }
                self.show_clip(id, full);
            }
            Err(e) if full => self.send(UiMsg::VideoStatus(format!("{e:#}"))),
            Err(e) => log::info!("clipe: {e:#}"),
        }
    }

    // Player oficial e Discord

    fn toggle_solo(&mut self) {
        let was = self.on_solo() && !self.on_ext() && self.playing;
        let pos = self.position();
        self.solo = None;
        self.solo_gen += 1;
        self.solo_status = soloist::Status::Off;
        if was {
            self.set_position(pos);
            self.loaded = false;
        }
        if self.cfg.soloist && soloist::supported() {
            if soloist::has_key(&self.dir) {
                let g = self.solo_gen;
                let (a, b) = (self.tx.clone(), self.tx.clone());
                let p = soloist::Player::start(
                    self.dir.clone(),
                    self.cfg.normalisation,
                    move |s| drop(a.send(Cmd::SoloStatus(g, s))),
                    move |e| drop(b.send(Cmd::Solo(g, e))),
                );
                self.solo = Some(p);
                self.solo_status = soloist::Status::Preparing;
            } else {
                self.solo_status = soloist::Status::NeedsKey;
            }
        }
        if was {
            self.load_current(pos);
        }
        self.send_solo();
    }

    fn solo_changed(&mut self, st: soloist::Status) {
        let before = self.on_solo();
        let first = st == soloist::Status::Ready && self.solo_status != st;
        self.solo_status = st;
        if first {
            // Uma falha antiga não deve mandar para o YouTube o que agora toca pelo Spotify.
            self.failed_uri.clear();
            if let Some(s) = &self.solo {
                s.volume(self.cfg.volume);
            }
        }
        // Perdeu o player oficial antes de a música começar: segue pelo caminho antigo.
        if before && !self.on_solo() && self.playing && !self.loaded && matches!(self.output, Output::Local) {
            self.load_current(self.pos_ms);
        }
        self.send_solo();
    }

    fn solo_event(&mut self, e: engine::Event) {
        if e == engine::Event::Died {
            // Ele reabre sozinho; a música volta de onde parou no próximo play.
            self.pos_ms = self.position();
            self.pos_at = Instant::now();
            self.loaded = false;
            if self.playing {
                self.load_current(self.pos_ms);
            }
            return;
        }
        if self.on_solo() {
            self.engine_event(e);
        }
    }

    fn solo_key(&mut self, key: String) {
        if self.solo_busy || self.is_demo() {
            return;
        }
        self.solo_busy = true;
        // O arquivo de dados não pode estar em uso durante a troca da chave.
        self.solo = None;
        self.solo_gen += 1;
        self.solo_status = soloist::Status::Preparing;
        self.send_solo();
        let (home, tx) = (self.dir.clone(), self.tx.clone());
        tokio::spawn(async move {
            let r = soloist::save_key(&home, &key).await;
            let _ = tx.send(Cmd::SoloKeySaved(r));
        });
    }

    fn send_solo(&self) {
        use soloist::Status::*;
        let text = match &self.solo_status {
            _ if !soloist::supported() => "O Spotify não oferece este player para o seu sistema.".into(),
            Off => "Desligado.".into(),
            NeedsKey => "Falta a sua chave. Crie no site do Spotify e cole abaixo.".into(),
            Preparing => "Preparando o player do Spotify…".into(),
            Pairing => format!("Falta parear, só desta vez: abra o app oficial do Spotify na mesma rede, toque algo e escolha o aparelho “{}”.", soloist::NAME),
            Ready => "Ligado. As músicas do Spotify tocam pelo player oficial.".into(),
            Failed(e) => format!("Não funcionou: {e}."),
        };
        self.send(UiMsg::Soloist { on: self.cfg.soloist, key: soloist::has_key(&self.dir), text });
    }

    fn send_startup(&self) {
        #[cfg(windows)]
        let on = Some(crate::win::starts_with_windows(crate::win::NAME));
        #[cfg(not(windows))]
        let on = None;
        self.send(UiMsg::Startup(on));
    }

    fn toggle_discord(&mut self) {
        if let Some(t) = self.discord_task.take() {
            t.abort();
        }
        match self.cfg.discord {
            true => {
                let (rx, tx) = (self.song_tx.subscribe(), self.tx.clone());
                self.discord_task = Some(tokio::spawn(discord::run(discord::APP_ID.into(), rx, move |s| drop(tx.send(Cmd::Discord(s))))));
                self.publish();
            }
            false => self.send_discord(discord::Status::Off),
        }
    }

    fn send_discord(&self, st: discord::Status) {
        let text = match st {
            discord::Status::Off => "Desligado.",
            discord::Status::Waiting => "Esperando o Discord abrir neste computador.",
            discord::Status::On => "Ligado. O Discord mostra a música que está tocando.",
            discord::Status::BadId => "O Discord recusou o SpotiRust. Atualize o app.",
        };
        self.send(UiMsg::Discord { on: st != discord::Status::Off, text: text.into() });
    }

    fn track_changed(&mut self) {
        let t = self.queue.current().cloned();
        if self.clip_id.as_ref().is_some_and(|(u, _)| t.as_ref().is_none_or(|t| t.uri != *u)) {
            self.clip_id = None;
        }
        self.send(UiMsg::Now(t.clone()));
        self.send(UiMsg::UpNext(self.queue.upcoming(1).first().cloned()));
        self.send_loop();
        self.send_progress();
        self.liked = false;
        self.send(UiMsg::Liked(false));
        self.show_lyrics(Some(Lyrics::default()));
        let Some(t) = t else { return };
        if self.is_ext() {
            self.liked = self.cfg.external.iter().any(|e| e.uri == t.uri);
            self.send(UiMsg::Liked(self.liked));
            return self.fetch_lyrics();
        }
        let uri = t.uri.clone();
        self.spawn_api(|api| async move {
            // O coração é acessório: uma falha aqui não merece aviso.
            Ok(api.is_saved(&uri).await.ok().map(|on| Cmd::LikedState(uri, on)))
        });
        self.fetch_lyrics();
    }

    fn fetch_lyrics(&mut self) {
        let Some(t) = self.queue.current().cloned() else { return };
        if !self.plugin("lyrics") && !self.plugin("popup-lyrics") {
            return;
        }
        if self.is_demo() {
            return self.show_lyrics(Some(demo::lyrics()));
        }
        let (tx, session) = (
            self.tx.clone(),
            self.local.as_ref().filter(|_| !self.is_ext()).map(|l| l.session()),
        );
        tokio::spawn(async move {
            let l = lyrics::fetch(session, &t).await;
            let _ = tx.send(Cmd::GotLyrics(t.uri.clone(), l));
        });
    }

    fn show_lyrics(&mut self, l: Option<Lyrics>) {
        let found = l.is_some();
        self.lyrics = l.unwrap_or_default();
        self.lyric_line = -1;
        let status = if !found {
            "Não achei a letra desta música.".to_string()
        } else if self.lyrics.lines.is_empty() {
            if self.queue.current().is_some() { "Procurando a letra…" } else { "Toque uma música para ver a letra." }.into()
        } else {
            format!("Letra: {}", self.lyrics.source)
        };
        self.send(UiMsg::Lyrics {
            lines: self.lyrics.lines.iter().map(|(_, l)| l.clone()).collect(),
            synced: self.lyrics.synced,
            status,
        });
        self.send_lyric_line();
    }

    fn send_lyric_line(&mut self) {
        let line = self.lyrics.line_at(self.position()).map_or(-1, |l| l as i32);
        if line != self.lyric_line {
            self.lyric_line = line;
            self.send(UiMsg::LyricLine(line));
        }
    }

    fn toggle(&mut self) {
        if self.queue.current().is_none() {
            return self.handle(Cmd::PlayAll { shuffle: self.queue.shuffle() });
        }
        let pos = self.position();
        self.set_position(pos);
        self.playing = !self.playing;
        let dead = matches!(self.output, Output::Local) && !self.on_ext() && !self.on_solo() && self.local.as_ref().is_none_or(|l| l.is_dead());
        if self.playing && (!self.loaded || dead) {
            self.load_current(pos);
        } else {
            match &self.output {
                Output::Local => {
                    if self.playing {
                        self.on_player(|l| l.play(), |s| s.play(), |e| e.play());
                    } else {
                        self.on_player(|l| l.pause(), |s| s.pause(), |e| e.pause());
                    }
                }
                Output::Remote(_) => self.remote(if self.playing { RemoteCmd::Resume } else { RemoteCmd::Pause }),
                Output::Demo => {}
            }
        }
        self.send_progress();
    }

    fn seek(&mut self, ms: u32) {
        let Some(d) = self.queue.current().map(|t| t.duration_ms) else { return };
        let ms = ms.min(d);
        self.set_position(ms);
        match &self.output {
            Output::Local => {
                if self.loaded {
                    self.on_player(|l| l.seek(ms), |s| s.seek(ms), |e| e.seek(ms));
                }
            }
            Output::Remote(_) => self.remote(RemoteCmd::Seek(ms)),
            Output::Demo => {}
        }
        self.send_progress();
        self.send_lyric_line();
    }

    fn volume(&mut self, v: f32) {
        self.cfg.volume = v.clamp(0.0, 1.0);
        if let Some(l) = &self.local {
            l.volume(self.cfg.volume);
        }
        if let Some(s) = &self.solo {
            s.volume(self.cfg.volume);
        }
        if let Some(e) = &self.ext {
            e.volume(self.cfg.volume);
        }
        if matches!(self.output, Output::Remote(_)) {
            self.remote(RemoteCmd::Volume((self.cfg.volume * 100.0).round() as u8));
        }
        self.send_modes();
    }

    fn remote(&mut self, c: RemoteCmd) {
        let Output::Remote(id) = &self.output else { return };
        let id = id.clone();
        self.remote_gen += 1;
        self.remote_ticks = 0;
        self.spawn_api(|api| async move { api.remote(&id, c).await.map(|_| None) });
    }

    fn engine_event(&mut self, e: engine::Event) {
        use engine::Event::*;
        match e {
            RequestId(id) => {
                self.request_id = id;
                self.awaiting_id = false;
            }
            Loading => {}
            Playing(ms) => {
                self.fails = 0;
                self.loaded = true;
                self.playing = true;
                self.set_position(ms);
                self.send_progress();
            }
            Paused(ms) => {
                self.loaded = true;
                self.playing = false;
                self.set_position(ms);
                self.send_progress();
            }
            // Um fim de faixa que já estava a caminho quando outra foi pedida não conta.
            Ended(id) if !self.awaiting_id && id == self.request_id => self.finished(),
            Unavailable(id) if !self.awaiting_id && id == self.request_id => self.unavailable(),
            Ended(_) | Unavailable(_) => {}
            PreloadNext => {
                let next = self.queue.upcoming(1);
                if let (Some(l), Some(t)) = (&self.local, next.first())
                    && !self.on_solo()
                    && self.queue.repeat != Repeat::One
                    && self.skip_reason(t).is_none()
                    && Source::of(&t.uri) == Source::Spotify
                {
                    l.preload(&t.uri);
                }
            }
            Died => {
                self.local = None;
                self.loaded = false;
                if self.playing && matches!(self.output, Output::Local) {
                    self.playing = false;
                    self.send_progress();
                    self.toast("O player parou. Confira se há uma saída de áudio e aperte play.");
                }
            }
        }
    }

    fn unavailable(&mut self) {
        let refused = engine::take_key_refused();
        let local = matches!(self.output, Output::Local) && !self.on_ext();
        if local && self.cfg.substitute && let Some(t) = self.queue.current().cloned() {
            if refused {
                self.key_refused = true;
                self.cfg.refused_at = unix_now();
                self.save();
                self.toast("O Spotify não libera o áudio desta conta para este app. A partir de agora as músicas abrem direto pelo YouTube.");
            }
            self.failed_uri = t.uri.clone();
            self.load_current(self.pos_ms);
        } else if refused {
            self.fails = 0;
            self.stop();
            self.toast("O Spotify recusou o áudio desta conta. Em Configurações, ligue “Usar o YouTube quando o Spotify recusar”.");
        } else {
            self.give_up("Esta música não está disponível.".into());
        }
    }

    /// A faixa atual não abriu: segue para a próxima, até um limite.
    fn give_up(&mut self, why: String) {
        self.fails += 1;
        if self.fails >= MAX_FAILS {
            self.fails = 0;
            self.stop();
            self.toast(format!("Três músicas seguidas falharam, então parei. {why}"));
        } else {
            self.toast(why);
            let t = self.queue.next(false);
            self.play_from(t, false);
        }
    }

    fn tick(&mut self) {
        if matches!(self.output, Output::Remote(_)) {
            self.remote_ticks += 1;
            if self.remote_ticks.is_multiple_of(12) {
                let g = self.remote_gen;
                self.spawn_api(|api| async move { Ok(Some(Cmd::Remote(g, api.remote_state().await))) });
            }
        }
        if !self.playing || !self.loaded {
            return;
        }
        let pos = self.position();
        if self.plugin("loopy")
            && let Some(a) = self.looped.seek_back(pos)
        {
            self.seek(a);
            return;
        }
        if self.is_demo() && self.queue.current().is_some_and(|t| pos >= t.duration_ms) {
            return self.finished();
        }
        if let Sleep::At(t, _) = self.sleep {
            if Instant::now() >= t {
                self.sleep = Sleep::Off;
                self.toggle();
            }
            self.send_sleep();
        }
        self.prefetch(pos);
        self.send_progress();
        self.send_lyric_line();
    }

    /// Baixa a próxima faixa externa pouco antes de ela começar.
    fn prefetch(&mut self, pos: u32) {
        let near = self.queue.current().is_some_and(|t| pos + 25_000 >= t.duration_ms);
        if !near || self.ext_fetching.is_some() || !matches!(self.output, Output::Local) || self.queue.repeat == Repeat::One {
            return;
        }
        if let Some(t) = self.queue.upcoming(1).first()
            && self.opens_outside(t)
            && self.skip_reason(t).is_none()
            && !self.ext_cache.iter().any(|(u, _)| *u == t.uri)
        {
            self.fetch_ext(t.clone());
        }
    }

    fn set_device(&mut self, id: String) {
        if self.is_demo() {
            return self.toast("Trocar de aparelho não funciona na demonstração.");
        }
        let (pos, was) = (self.position(), self.playing);
        match &self.output {
            Output::Local => self.on_player(|l| l.stop(), |s| s.stop(), |e| e.stop()),
            Output::Remote(old) if *old != id && was => self.remote(RemoteCmd::Pause),
            _ => {}
        }
        self.remote_gen += 1;
        self.remote_ticks = 0;
        self.output = if id.is_empty() { Output::Local } else { Output::Remote(id) };
        self.set_position(pos);
        self.loaded = false;
        if was {
            self.load_current(pos);
        }
        self.clip_for = None;
        self.sync_clip();
        self.handle(Cmd::RefreshDevices);
    }

    fn remote_state(&mut self, r: Result<RemoteState>) {
        let s = match r {
            Ok(s) => s,
            Err(e) => {
                log::warn!("estado remoto: {e:#}");
                return;
            }
        };
        let Some(t) = s.track.map(Arc::new) else { return };
        let changed = self.queue.current().is_none_or(|c| c.uri != t.uri);
        self.playing = s.playing;
        self.loaded = true;
        self.set_position(s.position_ms);
        if let Some(v) = s.volume {
            self.cfg.volume = v as f32 / 100.0;
            self.send_modes();
        }
        if changed {
            self.queue.sync_to(t.clone());
            self.looped = Loop::default();
            self.track_changed();
            self.refresh_queue_page();
            if self.skip_reason(&t).is_some() {
                self.handle(Cmd::Next);
            }
        }
        self.send_progress();
    }

    // Ações nas faixas e plugins

    fn set_liked(&mut self, t: &TrackRef, on: bool) {
        if self.queue.current().is_some_and(|c| c.uri == t.uri) {
            self.liked = on;
            self.send(UiMsg::Liked(on));
            self.publish();
        }
        if Source::of(&t.uri) != Source::Spotify {
            self.cfg.external.retain(|e| e.uri != t.uri);
            if on {
                self.cfg.external.insert(0, (**t).clone());
            }
            return self.save();
        }
        let uri = t.uri.clone();
        let tx = self.tx.clone();
        self.spawn_api(|api| async move {
            if let Err(e) = api.set_saved(&uri, on).await {
                let _ = tx.send(Cmd::LikedState(uri, !on));
                return Err(e);
            }
            Ok(None)
        });
    }

    fn row_action(&mut self, i: usize, a: RowAction) {
        let Some(t) = self.tracks.get(i).cloned() else { return };
        match a {
            RowAction::PlayNext => {
                self.queue.play_next(t);
                self.toast("Vai tocar a seguir");
                self.refresh_queue_page();
            }
            RowAction::Enqueue => {
                self.queue.enqueue(t);
                self.toast("Adicionada à fila");
                self.refresh_queue_page();
            }
            RowAction::Like => {
                self.set_liked(&t, true);
                self.toast("Salva nas suas músicas");
            }
            RowAction::Album => {
                if let Some(p) = Page::from_uri(&t.album_uri) {
                    self.go(p);
                }
            }
            RowAction::Artist => {
                if let Some(p) = t.artists.first().and_then(|a| Page::from_uri(&a.uri)) {
                    self.go(p);
                }
            }
            RowAction::OpenSite => {
                if let Some(u) = ext::web_link(&t.uri).filter(|_| !self.is_demo())
                    && let Err(e) = crate::guard::open_url(&u)
                {
                    self.toast(format!("O navegador não abriu: {e}"));
                }
            }
            RowAction::Radio => {
                if self.is_demo() {
                    return self.start_radio();
                }
                self.queue_gen = 0;
                self.queue.load(vec![t], Some(0));
                self.begin(0);
                self.start_radio();
            }
            RowAction::TrashSong if self.plugin("trashbin") => self.trash(t.uri.clone(), t.name.clone()),
            RowAction::TrashArtist if self.plugin("trashbin") => {
                if let Some(a) = t.artists.first().filter(|a| !a.uri.is_empty()) {
                    self.trash(a.uri.clone(), a.name.clone());
                }
            }
            RowAction::TrashSong | RowAction::TrashArtist => self.toast("Ligue o plugin Trashbin primeiro."),
            RowAction::Remove => {
                match self.page {
                    Page::Trash => {
                        self.cfg.trash.remove(&t.uri);
                    }
                    Page::Bookmarks if i < self.cfg.bookmarks.len() => {
                        self.cfg.bookmarks.remove(i);
                    }
                    _ => return,
                }
                self.save();
                self.show();
            }
        }
    }

    fn trash(&mut self, uri: String, name: String) {
        self.toast(format!("{name} foi para a lixeira"));
        self.cfg.trash.insert(uri, name);
        self.save();
        if self.playing && self.queue.current().is_some_and(|t| self.skip_reason(t) == Some(SkipReason::Trashed)) {
            self.handle(Cmd::Next);
        }
    }

    fn set_plugin(&mut self, id: &str, on: bool) {
        self.cfg.plugins.insert(id.into(), on);
        self.save();
        self.send_plugins();
        match id {
            "webnowplaying" => self.toggle_wnp(),
            "loopy" if !on => self.handle(Cmd::LoopClear),
            "sleep-timer" if !on => {
                self.sleep = Sleep::Off;
                self.send_sleep();
            }
            "lyrics" | "popup-lyrics" if on && self.lyrics.lines.is_empty() => self.fetch_lyrics(),
            _ => {}
        }
    }

    fn send_plugins(&self) {
        self.send(UiMsg::Plugins(plugins::CATALOG.iter().map(|p| (p, self.plugin(p.id))).collect()));
        self.send(UiMsg::Popup(self.plugin("popup-lyrics")));
    }

    fn toggle_wnp(&mut self) {
        if let Some(t) = self.wnp_task.take() {
            t.abort();
        }
        if self.plugin("webnowplaying") {
            let (rx, tx) = (self.wnp_tx.subscribe(), self.tx.clone());
            self.wnp_task = Some(tokio::spawn(wnp::run(wnp::URL.into(), rx, move |c| {
                let _ = tx.send(Cmd::Wnp(c));
            })));
            self.publish();
        }
    }

    // Avisos para a interface

    fn apply_theme(&self) {
        let p = self.themes.iter().find(|(n, _)| *n == self.cfg.theme).map(|(_, p)| *p).unwrap_or_default();
        self.send(UiMsg::Theme(p));
    }

    fn send_loop(&self) {
        self.send(UiMsg::Loop(self.looped, self.queue.current().map_or(0, |t| t.duration_ms)));
    }

    fn send_modes(&self) {
        self.send(UiMsg::Modes {
            shuffle: self.queue.shuffle(),
            repeat: self.queue.repeat,
            volume: self.cfg.volume,
        });
        self.publish();
    }

    fn send_progress(&self) {
        self.clock.set(self.position(), self.playing && self.loaded);
        self.send(UiMsg::Progress {
            playing: self.playing,
            position_ms: self.position(),
            duration_ms: self.queue.current().map_or(0, |t| t.duration_ms),
        });
        self.publish();
    }

    fn publish(&self) {
        if self.discord_task.is_some() {
            let now = self.queue.current().filter(|_| self.playing && self.loaded).map(|t| {
                let start = unix_ms().saturating_sub(self.position() as u64);
                discord::Song {
                    title: t.name.clone(),
                    artist: t.artist_line(),
                    album: t.album.clone(),
                    cover: t.cover_large.clone(),
                    start,
                    end: start + t.duration_ms as u64,
                }
            });
            self.song_tx.send_if_modified(|old| {
                let same = match (&*old, &now) {
                    (Some(a), Some(b)) => a.same(b),
                    (a, b) => a.is_none() && b.is_none(),
                };
                if !same {
                    *old = now;
                }
                !same
            });
        }
        if self.wnp_task.is_none() {
            return;
        }
        let mut s = wnp::Status {
            playing: self.playing,
            volume: (self.cfg.volume * 100.0).round() as u32,
            liked: self.liked,
            repeat: match self.queue.repeat {
                Repeat::Off => 0,
                Repeat::One => 1,
                Repeat::All => 2,
            },
            shuffle: self.queue.shuffle(),
            position_s: self.position() / 1000,
            ..Default::default()
        };
        if let Some(t) = self.queue.current() {
            s.has_track = true;
            s.title = t.name.clone();
            s.artist = t.artist_line();
            s.album = t.album.clone();
            s.cover = t.cover_large.clone();
            s.duration_s = t.duration_ms / 1000;
        }
        self.wnp_tx.send_if_modified(|old| {
            let changed = *old != s;
            *old = s;
            changed
        });
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Pela hora local do computador.
fn greeting() -> &'static str {
    match local_hour() {
        5..12 => "Bom dia",
        12..18 => "Boa tarde",
        _ => "Boa noite",
    }
}

#[cfg(windows)]
fn local_hour() -> u16 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(t: *mut [u16; 8]);
    }
    let mut t = [0u16; 8];
    // SAFETY: SYSTEMTIME são oito WORDs; a hora é a quinta.
    unsafe { GetLocalTime(&mut t) };
    t[4]
}

#[cfg(not(windows))]
fn local_hour() -> u16 {
    12
}

fn notifier(tx: &mpsc::UnboundedSender<Cmd>) -> impl Fn(&str) + Send + Sync + 'static {
    let tx = tx.clone();
    move |m| drop(tx.send(Cmd::Toast(m.into())))
}

/// Músicas parecidas: a rádio do Spotify para as de lá, senão a do próprio serviço.
async fn related(api: Option<Api>, session: Option<librespot_core::Session>, t: &Track) -> Result<Vec<TrackRef>> {
    let id = match Source::of(&t.uri) {
        Source::YouTube => t.uri.trim_start_matches("youtube:").to_string(),
        Source::SoundCloud => return crate::web::sc_related(t.uri.trim_start_matches("soundcloud:")).await,
        Source::Spotify => {
            if let (Some(api), Some(s)) = (api, session) {
                let r = async {
                    let uri = engine::radio(&s, &t.uri).await?;
                    let id = split_uri(&uri).context("rádio sem lista")?.1.to_string();
                    anyhow::Ok(api.playlist(&id).await?.1)
                };
                match r.await {
                    Ok(l) if l.len() > 1 => return Ok(l),
                    Ok(_) => {}
                    Err(e) => log::info!("rádio do Spotify: {e:#}"),
                }
            }
            crate::web::yt_match(t).await?
        }
    };
    let mut list = crate::web::yt_related(&id).await?;
    // Sem Mix vêm vídeos quaisquer: os bem mais longos que a música raramente são música.
    let limit = (t.duration_ms / 2 * 3).max(12 * 60_000);
    list.retain(|t| t.duration_ms <= limit);
    Ok(list)
}

async fn load_page(api: &Api, page: &Page) -> Result<PageData> {
    Ok(match page {
        Page::Home => {
            let (recent, artists) = tokio::join!(api.recent(), api.top_artists());
            let (tracks, mut cards) = recent?;
            cards.extend(artists.unwrap_or_default());
            PageData {
                title: greeting().into(),
                subtitle: "Tocadas recentemente".into(),
                tracks,
                cards,
                empty: "Seu histórico aparece aqui.".into(),
                ..Default::default()
            }
        }
        Page::Search(q, _) => {
            let (tracks, cards) = api.search(q).await?;
            PageData {
                title: "Buscar".into(),
                subtitle: format!("Resultados para “{q}”"),
                tracks,
                cards,
                empty: "Nada encontrado.".into(),
                ..Default::default()
            }
        }
        Page::Liked => {
            let (tracks, more) = api.liked(0).await?;
            PageData {
                title: "Músicas curtidas".into(),
                kind: "Playlist",
                tracks,
                more,
                empty: "Você ainda não curtiu nenhuma música.".into(),
                ..Default::default()
            }
        }
        Page::Playlist(id) => {
            let (c, tracks, more) = api.playlist(id).await?;
            PageData {
                kind: "Playlist",
                title: c.title,
                subtitle: c.subtitle,
                cover: c.cover,
                tracks,
                more,
                empty: "Playlist vazia.".into(),
                ..Default::default()
            }
        }
        Page::Album(id) => {
            let (c, tracks) = api.album(id).await?;
            PageData { kind: "Álbum", title: c.title, subtitle: c.subtitle, cover: c.cover, tracks, ..Default::default() }
        }
        Page::Artist(id) => {
            let (artist, tracks, cards) = api.artist(id).await?;
            PageData {
                title: artist.title,
                kind: "Artista",
                cover: artist.cover,
                grid: tracks.is_empty(),
                tracks,
                cards,
                ..Default::default()
            }
        }
        Page::NewReleases => PageData {
            title: "Lançamentos".into(),
            subtitle: "Dos artistas que você segue".into(),
            cards: api.new_releases().await?,
            grid: true,
            empty: "Siga alguns artistas para ver os lançamentos.".into(),
            ..Default::default()
        },
        other => return Err(anyhow!("página sem carregador: {other:?}")),
    })
}

fn demo_page(page: &Page, lists: &[PlaylistRef]) -> PageData {
    let base = PageData::default();
    match page {
        Page::Home => PageData {
            title: greeting().into(),
            subtitle: "Tocadas recentemente".into(),
            cards: demo::albums(),
            tracks: demo::tracks(0, 50),
            ..base
        },
        Page::Search(q, _) => PageData {
            title: "Buscar".into(),
            subtitle: format!("Resultados para “{q}”"),
            cards: demo::albums(),
            tracks: demo::tracks(5, 30),
            ..base
        },
        Page::Playlist(id) => {
            let i: usize = id.parse().unwrap_or(0);
            let p = lists.get(i).cloned().unwrap_or_default();
            PageData { kind: "Playlist", title: p.name, subtitle: "Demonstração".into(), cover: p.cover, tracks: demo::tracks(i * 40, 1000), ..base }
        }
        Page::Album(id) => {
            let i: usize = id.parse().unwrap_or(0);
            let c = demo::albums().swap_remove(i % 8);
            PageData { kind: "Álbum", title: c.title, subtitle: c.subtitle, cover: c.cover, tracks: demo::tracks(i * 3, 3), ..base }
        }
        Page::Artist(id) => PageData {
            title: demo::artist(id),
            kind: "Artista",
            cover: format!("demo:{id}"),
            cards: demo::albums(),
            tracks: demo::tracks(0, 80).into_iter().step_by(8).collect(),
            ..base
        },
        Page::NewReleases => PageData {
            title: "Lançamentos".into(),
            subtitle: "Dos artistas que você segue".into(),
            cards: demo::albums(),
            grid: true,
            ..base
        },
        _ => PageData { kind: "Playlist", title: "Músicas curtidas".into(), tracks: demo::tracks(0, 2000), ..base },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Rig {
        app: App,
        toasts: Arc<Mutex<Vec<String>>>,
        dir: PathBuf,
        _rx: mpsc::UnboundedReceiver<Cmd>,
    }

    impl Rig {
        fn new(name: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("spotirust-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let toasts = Arc::new(Mutex::new(vec![]));
            let t = toasts.clone();
            let (tx, _rx) = mpsc::unbounded_channel();
            let ui: UiFn = Arc::new(move |m| {
                if let UiMsg::Toast(s) = m {
                    t.lock().unwrap().push(s);
                }
            });
            let mut app = App::new(dir.clone(), true, tx, ui);
            app.handle(Cmd::Start);
            Rig { app, toasts, dir, _rx }
        }
        fn current(&self) -> String {
            self.app.queue.current().map(|t| t.uri.clone()).unwrap_or_default()
        }
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn plays_row_and_advances_at_the_end() {
        let mut r = Rig::new("row");
        r.app.handle(Cmd::PlayRow(4));
        assert_eq!(r.current(), "spotify:track:demo4");
        r.app.handle(Cmd::Seek(1.0));
        r.app.tick();
        assert_eq!(r.current(), "spotify:track:demo5");
        assert!(r.app.position() < 1000);
    }

    #[tokio::test]
    async fn explicit_songs_are_skipped_but_can_be_chosen() {
        let mut r = Rig::new("explicit");
        r.app.handle(Cmd::SetPlugin("skip-explicit".into(), true));
        r.app.handle(Cmd::PlayRow(2));
        r.app.handle(Cmd::Next); // demo3 é explícita
        assert_eq!(r.current(), "spotify:track:demo4");
        r.app.handle(Cmd::Prev);
        assert_eq!(r.current(), "spotify:track:demo2");
        r.app.handle(Cmd::PlayRow(3));
        assert_eq!(r.current(), "spotify:track:demo3");
    }

    #[tokio::test]
    async fn trashing_the_current_artist_moves_on_and_persists() {
        let mut r = Rig::new("trash");
        r.app.handle(Cmd::PlayRow(0));
        r.app.handle(Cmd::Row(0, RowAction::TrashArtist));
        assert_eq!(r.current(), "spotify:track:demo1");
        assert!(Config::load(&r.dir).trash.contains_key("spotify:artist:0"));
        r.app.handle(Cmd::Nav(Page::Trash));
        assert_eq!(r.app.tracks.len(), 1);
        r.app.handle(Cmd::PlayRow(0));
        assert!(r.app.cfg.trash.is_empty() && r.app.tracks.is_empty());
    }

    #[tokio::test]
    async fn stops_when_everything_is_trashed() {
        let mut r = Rig::new("alltrash");
        for i in 0..8 {
            r.app.cfg.trash.insert(format!("spotify:artist:{i}"), "x".into());
        }
        r.app.queue.repeat = Repeat::All;
        r.app.handle(Cmd::PlayAll { shuffle: false });
        assert!(!r.app.playing);
    }

    #[tokio::test]
    async fn loop_and_bookmark_use_the_position() {
        let mut r = Rig::new("loop");
        r.app.handle(Cmd::PlayRow(0));
        r.app.seek(10_000);
        r.app.handle(Cmd::LoopA);
        r.app.seek(20_000);
        r.app.handle(Cmd::LoopB);
        r.app.handle(Cmd::AddBookmark);
        r.app.tick();
        assert!((10_000..10_500).contains(&r.app.position()));
        r.app.handle(Cmd::Nav(Page::Bookmarks));
        r.app.handle(Cmd::PlayRow(0));
        assert!((20_000..20_500).contains(&r.app.position()));
    }

    #[tokio::test]
    async fn history_goes_back_and_forward() {
        let mut r = Rig::new("nav");
        r.app.handle(Cmd::Nav(Page::Liked));
        r.app.handle(Cmd::OpenCard("spotify:album:2".into()));
        r.app.handle(Cmd::Back);
        assert_eq!(r.app.page, Page::Liked);
        r.app.handle(Cmd::Forward);
        assert_eq!(r.app.page, Page::Album("2".into()));
        for id in ["home", "queue", "playlist:7"] {
            assert_eq!(Page::from_nav(id).unwrap().nav_id(), id);
        }
    }

    #[tokio::test]
    async fn late_pages_reach_the_queue_but_not_another_page() {
        let mut r = Rig::new("late");
        r.app.handle(Cmd::Nav(Page::Album("0".into())));
        let g = r.app.page_gen;
        r.app.handle(Cmd::PlayRow(2));
        r.app.handle(Cmd::Nav(Page::Queue));
        r.app.handle(Cmd::More(g, vec![demo::track(77)]));
        assert!(r.app.tracks.is_empty());
        r.app.handle(Cmd::Next);
        assert_eq!(r.current(), "spotify:track:demo77");
    }

    #[tokio::test]
    async fn gives_up_after_three_failures() {
        let mut r = Rig::new("fail");
        r.app.handle(Cmd::PlayRow(0));
        r.app.request_id = 9;
        r.app.engine_event(engine::Event::Unavailable(8)); // evento velho
        assert_eq!(r.current(), "spotify:track:demo0");
        for _ in 0..3 {
            r.app.engine_event(engine::Event::Unavailable(9));
        }
        assert!(!r.app.playing);
        assert!(r.toasts.lock().unwrap().last().unwrap().contains("Três"));
    }

    fn outside(id: &str) -> TrackRef {
        Arc::new(Track { uri: format!("youtube:{id}"), name: id.into(), duration_ms: 60_000, ..Default::default() })
    }

    #[tokio::test]
    async fn outside_songs_are_liked_locally() {
        let mut r = Rig::new("extlike");
        r.app.queue.load(vec![outside("a")], Some(0));
        r.app.begin(0);
        r.app.handle(Cmd::Like(None));
        assert_eq!(Config::load(&r.dir).external[0].uri, "youtube:a");
        r.app.handle(Cmd::Nav(Page::External));
        r.app.handle(Cmd::PlayRow(0));
        assert!(r.app.liked);
        r.app.handle(Cmd::Like(None));
        assert!(r.app.cfg.external.is_empty());
    }

    #[tokio::test]
    async fn outside_audio_is_cached_for_current_and_next_only() {
        let mut r = Rig::new("extcache");
        r.app.queue.load(vec![outside("a"), outside("b"), outside("c")], Some(0));
        r.app.begin(0);
        let bytes = crate::stream::Audio::whole(b"x");
        for id in ["a", "b", "c"] {
            r.app.handle(Cmd::ExtReady(format!("youtube:{id}"), Ok(bytes.clone())));
        }
        let kept: Vec<_> = r.app.ext_cache.iter().map(|(u, _)| u.as_str()).collect();
        assert_eq!(kept, ["youtube:a", "youtube:b"]);
        // Um evento atrasado do player do Spotify não mexe na faixa externa.
        r.app.handle(Cmd::Engine(r.app.local_gen, engine::Event::Paused(5)));
        assert!(r.app.playing);
    }

    #[tokio::test]
    async fn sorts_and_restores_the_list() {
        let mut r = Rig::new("sort");
        r.app.handle(Cmd::Nav(Page::Playlist("1".into())));
        let before: Vec<_> = r.app.tracks.iter().map(|t| t.uri.clone()).collect();
        r.app.handle(Cmd::Sort(3));
        assert!(r.app.tracks.is_sorted_by_key(|t| t.duration_ms));
        let g = r.app.page_gen;
        r.app.handle(Cmd::More(g, vec![demo::track(0)]));
        assert!(r.app.tracks.is_sorted_by_key(|t| t.duration_ms));
        r.app.handle(Cmd::Sort(3));
        assert!(r.app.tracks[0].duration_ms >= r.app.tracks[1].duration_ms);
        r.app.handle(Cmd::Sort(3));
        assert!(r.app.tracks.iter().map(|t| &t.uri).take(before.len()).eq(before.iter()));
        assert_eq!(r.app.tracks.len(), before.len() + 1);
    }

    #[tokio::test]
    async fn sleep_timer_stops_the_music() {
        let mut r = Rig::new("sleep");
        r.app.handle(Cmd::PlayRow(0));
        r.app.handle(Cmd::Sleep);
        assert_eq!(r.app.sleep_text, "15 min");
        r.app.sleep = Sleep::At(Instant::now(), 15);
        r.app.tick();
        assert!(!r.app.playing && r.app.sleep_text.is_empty());
        r.app.handle(Cmd::Toggle);
        r.app.sleep = Sleep::TrackEnd;
        r.app.handle(Cmd::Seek(1.0));
        r.app.tick();
        assert!(!r.app.playing);
        assert_eq!(r.current(), "spotify:track:demo0");
    }

    #[tokio::test]
    async fn radio_continues_with_similar_songs() {
        let mut r = Rig::new("radio");
        r.app.queue.load(vec![outside("a"), outside("b")], Some(0));
        r.app.radio = true;
        r.app.queue.keep_current();
        // Resposta de uma faixa que já passou não entra.
        r.app.handle(Cmd::Related("youtube:z".into(), Ok(vec![outside("q")])));
        assert!(r.app.queue.upcoming(1).is_empty());
        // Repetidas e na lixeira ficam de fora.
        r.app.cfg.trash.insert(outside("d").uri.clone(), "d".into());
        let uri = outside("a").uri.clone();
        r.app.handle(Cmd::Related(uri, Ok(vec![outside("a"), outside("c"), outside("d")])));
        assert_eq!(r.app.queue.upcoming(5).iter().map(|t| t.uri.clone()).collect::<Vec<_>>(), [outside("c").uri.clone()]);
        // Se a música acabou esperando, a primeira que chega começa.
        r.app.handle(Cmd::Next);
        r.app.related_for = outside("c").uri.clone();
        r.app.finished();
        assert!(!r.app.playing);
        r.app.handle(Cmd::Related(outside("c").uri.clone(), Ok(vec![outside("e")])));
        assert_eq!((r.current(), r.app.playing), (outside("e").uri.clone(), true));
    }

    #[tokio::test]
    async fn clip_audio_replaces_the_song_only_while_it_plays() {
        let mut r = Rig::new("clip");
        r.app.queue.load(vec![demo::track(0), demo::track(1)], Some(0));
        r.app.begin(0);
        let uri = r.current();
        r.app.handle(Cmd::ClipFound(uri.clone(), Ok("AAAAAAAAAAA".into())));
        assert_eq!(r.app.clip_of(&uri), None, "fora da página o clipe não entra");
        r.app.handle(Cmd::Nav(Page::Video));
        r.app.handle(Cmd::ClipFound(uri.clone(), Ok("AAAAAAAAAAA".into())));
        assert_eq!(r.app.clip_of(&uri), Some("AAAAAAAAAAA"));
        r.app.handle(Cmd::Next);
        assert!(r.app.clip_id.is_none());
    }

    /// `SPOTIRUST_SONGS="artista|título|ms;…"` diz quais músicas procurar.
    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_clips_of_songs() {
        let list = std::env::var("SPOTIRUST_SONGS").unwrap_or("Anitta|Envolver|194000".into());
        for s in list.split(';') {
            let p: Vec<&str> = s.split('|').collect();
            let t = Track { name: p[1].into(), artists: vec![ArtistRef { name: p[0].into(), uri: String::new() }], duration_ms: p[2].parse().unwrap(), ..Default::default() };
            match crate::web::yt_clip(&t, true).await {
                Ok(id) => println!("{s}: {id}, imagem: {}", crate::web::yt_video(&id, 360).await.map_or_else(|e| format!("{e:#}"), |_| "ok".into())),
                Err(e) => println!("{s}: {e:#}"),
            }
        }
    }

    #[tokio::test]
    async fn the_panel_clip_keeps_the_sound() {
        let mut r = Rig::new("panel");
        r.app.queue.load(vec![demo::track(0), demo::track(1)], Some(0));
        r.app.begin(0);
        let uri = r.current();
        r.app.clip_for = Some((uri.clone(), false));
        r.app.handle(Cmd::ClipFound("spotify:track:velha".into(), Ok("BBBBBBBBBBB".into())));
        assert!(r.app.clip.is_none(), "achado de outra música");
        r.app.handle(Cmd::ClipFound(uri.clone(), Ok("AAAAAAAAAAA".into())));
        assert!(r.app.clip.is_some() && r.app.clip_of(&uri).is_none());
        // Abrir a página aproveita o achado e só então troca o som.
        r.app.output = Output::Local;
        r.app.playing = false;
        r.app.page = Page::Video;
        r.app.sync_clip();
        assert_eq!(r.app.clip_of(&uri), Some("AAAAAAAAAAA"));
    }

    #[tokio::test]
    async fn discord_gets_the_song_from_any_source() {
        let mut r = Rig::new("presence");
        r.app.discord_task = Some(tokio::spawn(async {}));
        for uri in ["spotify:track:a", "youtube:AAAAAAAAAAA", "soundcloud:1"] {
            let t = Track { uri: uri.into(), name: uri.into(), artists: vec![ArtistRef { name: "Ana".into(), uri: String::new() }], cover_large: "https://i/c.jpg".into(), duration_ms: 60_000, ..Default::default() };
            r.app.queue.load(vec![Arc::new(t)], Some(0));
            r.app.begin(0);
            let s = r.app.song_tx.borrow().clone().unwrap();
            assert_eq!((s.title.as_str(), s.artist.as_str(), s.cover.as_str(), s.end - s.start), (uri, "Ana", "https://i/c.jpg", 60_000));
        }
        r.app.handle(Cmd::Toggle);
        assert!(r.app.song_tx.borrow().is_none(), "pausada, some do perfil");
    }

    #[tokio::test]
    async fn the_official_player_comes_before_youtube() {
        let mut r = Rig::new("solo");
        r.app.key_refused = true;
        r.app.solo = Some(soloist::Player::start(r.dir.clone(), true, |_| {}, |_| {}));
        for (st, outside) in [
            (soloist::Status::Ready, false),
            (soloist::Status::Preparing, false),
            (soloist::Status::Pairing, true),
            (soloist::Status::Failed("x".into()), true),
        ] {
            r.app.solo_status = st;
            assert_eq!(r.app.opens_outside(&demo::track(0)), outside);
        }
        r.app.solo_status = soloist::Status::Ready;
        r.app.failed_uri = demo::track(0).uri.clone();
        assert!(r.app.opens_outside(&demo::track(0)), "a que falhou ainda tenta o YouTube");
        assert!(r.app.opens_outside(&outside("a")));
    }

    #[tokio::test]
    async fn refused_songs_open_outside() {
        let mut r = Rig::new("refused");
        r.app.queue.load(vec![demo::track(0), demo::track(1)], Some(0));
        assert!(!r.app.opens_outside(&demo::track(0)));
        r.app.failed_uri = demo::track(0).uri.clone();
        assert!(r.app.opens_outside(&demo::track(0)) && !r.app.opens_outside(&demo::track(1)));
        r.app.key_refused = true;
        assert!(r.app.opens_outside(&demo::track(1)));
        r.app.handle(Cmd::SetSubstitute(false));
        assert!(refused_recently(100, 200) && !refused_recently(0, 5) && !refused_recently(1, RETRY_KEY + 2));
        assert!(!r.app.opens_outside(&demo::track(0)));
        assert!(r.app.opens_outside(&outside("a")));
    }

    #[tokio::test]
    async fn pasted_links_pick_the_source() {
        let mut r = Rig::new("link");
        r.app.handle(Cmd::Search("https://soundcloud.com/a/b".into()));
        assert_eq!(r.app.page, Page::Search("https://soundcloud.com/a/b".into(), Source::SoundCloud));
        r.app.handle(Cmd::SetSource(Source::Spotify));
        assert!(matches!(r.app.page, Page::Search(_, Source::Spotify)));
    }

    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_related() {
        let song = |uri: &str| Track { uri: uri.into(), name: "Envolver".into(), artists: vec![ArtistRef { name: "Anitta".into(), uri: String::new() }], duration_ms: 194_000, ..Default::default() };
        let mut found = vec![song("spotify:track:x"), song("youtube:hFCjGiawJi4"), song("youtube:C0-t8qNHsNI")];
        found.push((*crate::web::sc_search("lofi").await.unwrap()[0]).clone());
        for t in found {
            let l = related(None, None, &t).await.unwrap();
            println!("{}: {} parecidas, como {:?}", t.uri, l.len(), l.iter().take(3).map(|t| format!("{} ({})", t.name, format_ms(t.duration_ms))).collect::<Vec<_>>());
            assert!(l.len() > 3);
        }
        println!("clipe: {}", crate::web::yt_clip(&song("spotify:track:x"), true).await.unwrap());
    }
}
