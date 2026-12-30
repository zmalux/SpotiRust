//! Controlador: recebe comandos da interface e dos serviços e devolve mensagens para
//! desenhar. Não conhece o Slint, o que permite testá-lo sem janela.

use crate::{
    api::{self, Api, RemoteCmd},
    config::{Bookmark, Config},
    demo, engine,
    lyrics::{self, Lyrics},
    model::*,
    plugins::{self, Loop, SkipReason},
    queue::{Queue, Repeat},
    theme::{self, Palette},
    wnp,
};
use anyhow::{Result, anyhow};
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

#[derive(Debug, Clone, PartialEq)]
pub enum Page {
    Login,
    Home,
    Search(String),
    Liked,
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
}

impl Page {
    pub fn view(&self) -> &'static str {
        match self {
            Page::Login => "login",
            Page::Lyrics => "lyrics",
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
            Page::Search(_) => "search".into(),
            Page::Liked => "liked".into(),
            Page::Playlist(id) => format!("playlist:{id}"),
            Page::Album(_) | Page::Artist(_) => String::new(),
            Page::Lyrics => "lyrics".into(),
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
            "search" => Page::Search(String::new()),
            "liked" => Page::Liked,
            "lyrics" => Page::Lyrics,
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
    /// Texto para a página vazia.
    pub empty: String,
    more: Option<String>,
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
    Remove,
}

pub enum Cmd {
    Start,
    Login(String),
    CancelLogin,
    Logout,
    Nav(Page),
    Back,
    Forward,
    Search(String),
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
    RefreshDevices,
    SetDevice(String),
    Quit(oneshot::Sender<()>),
    // Respostas de tarefas em segundo plano.
    Authorized(Result<Api>),
    Account(Result<(String, Vec<PlaylistRef>)>),
    Connected(u64, Result<engine::Local>),
    Engine(u64, engine::Event),
    Loaded(u64, Result<PageData>),
    More(u64, Vec<TrackRef>),
    LikedState(String, bool),
    GotLyrics(String, Option<Lyrics>),
    Remote(u64, Result<RemoteState>),
    Devices(Result<Vec<Device>>),
    OpenPage(Page),
    Wnp(wnp::Command),
    Toast(String),
}

pub enum UiMsg {
    Page { view: &'static str, nav: String, data: Option<PageData>, removable: bool, can_back: bool, can_forward: bool },
    Append(Vec<TrackRef>),
    Loading(bool),
    Playlists(Vec<PlaylistRef>),
    Account(String),
    Login { busy: bool, error: String, client_id: String },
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
    Settings { bitrate: u16, normalisation: bool },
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

pub struct App {
    dir: PathBuf,
    cfg: Config,
    tx: mpsc::UnboundedSender<Cmd>,
    ui: UiFn,
    api: Option<Api>,
    local: Option<engine::Local>,
    /// Muda a cada conexão, para descartar eventos de um player antigo.
    local_gen: u64,
    connecting: bool,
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
    wnp_tx: watch::Sender<wnp::Status>,
    wnp_task: Option<tokio::task::JoinHandle<()>>,
}

impl App {
    pub fn new(dir: PathBuf, demo: bool, tx: mpsc::UnboundedSender<Cmd>, ui: UiFn) -> App {
        let cfg = Config::load(&dir);
        let mut queue = Queue::default();
        queue.repeat = Repeat::Off;
        App {
            themes: theme::load_all(&dir.join("themes")),
            api: (!demo).then(|| Api::restore(&dir, &cfg.client_id)).flatten(),
            dir,
            cfg,
            tx,
            ui,
            local: None,
            local_gen: 0,
            connecting: false,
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
            Cmd::Login(id) => self.login(id),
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
            Cmd::Authorized(r) => match r {
                Ok(api) => {
                    self.api = Some(api);
                    self.send(UiMsg::Login { busy: false, error: String::new(), client_id: self.cfg.client_id.clone() });
                    self.enter();
                }
                Err(e) => self.send(UiMsg::Login {
                    busy: false,
                    error: format!("Não deu para entrar: {e:#}"),
                    client_id: self.cfg.client_id.clone(),
                }),
            },
            Cmd::Account(r) => match r {
                Ok((name, lists)) => {
                    self.playlists = lists;
                    self.send(UiMsg::Account(name));
                    self.send(UiMsg::Playlists(self.playlists.clone()));
                }
                Err(e) => self.toast(format!("Não carreguei sua conta: {e:#}")),
            },
            Cmd::Connected(g, r) => self.connected(g, r),
            Cmd::Engine(g, e) if g == self.local_gen => self.engine_event(e),
            Cmd::Engine(..) => {}

            Cmd::Nav(p) | Cmd::OpenPage(p) => self.go(p),
            Cmd::Search(q) => {
                let q = q.trim().to_string();
                if matches!(self.page, Page::Search(_)) {
                    self.page = Page::Search(q);
                    self.show();
                } else {
                    self.go(Page::Search(q));
                }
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
                    self.tracks.extend(t.iter().cloned());
                    self.send(UiMsg::Append(t));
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
                let t = self.queue.load(self.tracks.clone(), None);
                self.play_from(t, false);
            }
            Cmd::Row(i, a) => self.row_action(i, a),
            Cmd::AddToPlaylist(i, id) => {
                let Some(t) = self.tracks.get(i).cloned() else { return };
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
            Cmd::RefreshDevices => {
                if self.is_demo() {
                    self.send(UiMsg::Devices(demo::devices(), String::new()));
                }
                self.spawn_api(|api| async move { Ok(Some(Cmd::Devices(api.devices().await))) });
            }
            Cmd::Devices(r) => match r {
                Ok(d) => {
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
        self.send(UiMsg::Settings { bitrate: self.cfg.bitrate, normalisation: self.cfg.normalisation });
        self.send(UiMsg::Login { busy: false, error: String::new(), client_id: self.cfg.client_id.clone() });
        self.toggle_wnp();
        if self.is_demo() {
            self.playlists = demo::playlists();
            self.send(UiMsg::Account("Demonstração".into()));
            self.send(UiMsg::Playlists(self.playlists.clone()));
            self.page = Page::Home;
            self.show();
        } else if self.api.is_some() {
            self.enter();
        } else {
            self.show();
        }
    }

    fn enter(&mut self) {
        self.page = Page::Home;
        self.back.clear();
        self.forward.clear();
        self.show();
        self.spawn_api(|api| async move {
            let r = async {
                let (id, name) = api.me().await?;
                let lists = api.playlists(&id).await?;
                Ok((name, lists))
            };
            Ok(Some(Cmd::Account(r.await)))
        });
        self.connect();
    }

    fn login(&mut self, id: String) {
        let id = id.trim().to_string();
        let valid = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
        self.send(UiMsg::Login {
            busy: valid,
            error: if valid { String::new() } else { "O Client ID tem 32 letras e números. Copie do painel do Spotify.".into() },
            client_id: id.clone(),
        });
        if !valid {
            return;
        }
        self.cfg.client_id = id.clone();
        self.save();
        let (dir, tx) = (self.dir.clone(), self.tx.clone());
        tokio::spawn(async move {
            let r = async {
                let api = Api::login(&dir, &id).await?;
                if !engine::has_credentials(&dir)
                    && let Err(e) = engine::authorize(&dir).await
                {
                    // Sem o player ainda dá para navegar e controlar outros aparelhos.
                    let _ = tx.send(Cmd::Toast(format!("O player não foi autorizado: {e:#}")));
                }
                Ok(api)
            };
            let r = r.await;
            let _ = tx.send(Cmd::Authorized(r));
        });
    }

    fn logout(&mut self) {
        if self.is_demo() {
            return;
        }
        self.local = None;
        self.local_gen += 1;
        self.connecting = false;
        self.remote_gen += 1;
        self.output = Output::Local;
        self.api = None;
        api::forget(&self.dir);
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
        if self.connecting || self.is_demo() || self.api.is_none() {
            return;
        }
        self.connecting = true;
        self.local = None;
        self.local_gen += 1;
        let (g, dir, tx) = (self.local_gen, self.dir.clone(), self.tx.clone());
        let (bitrate, norm) = (self.cfg.bitrate, self.cfg.normalisation);
        tokio::spawn(async move {
            let ev = tx.clone();
            let r = async {
                if !engine::has_credentials(&dir) {
                    engine::authorize(&dir).await?;
                }
                engine::Local::connect(&dir, bitrate, norm, move |e| drop(ev.send(Cmd::Engine(g, e)))).await
            };
            let r = r.await;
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
                self.local = Some(l);
                // A pessoa pediu para tocar enquanto a conexão abria.
                if self.playing && matches!(self.output, Output::Local) {
                    self.load_current(self.pos_ms);
                }
            }
            Err(e) => {
                if matches!(self.output, Output::Local) {
                    self.playing = false;
                    self.send_progress();
                }
                self.toast(format!("O player não conectou: {e:#}"));
            }
        }
    }

    /// Bitrate e normalização só valem num player novo.
    fn audio_changed(&mut self) {
        self.save();
        self.send(UiMsg::Settings { bitrate: self.cfg.bitrate, normalisation: self.cfg.normalisation });
        if self.local.is_some() {
            self.pos_ms = self.position();
            self.pos_at = Instant::now();
            self.loaded = false;
            self.connect();
        }
    }

    // Navegação

    fn go(&mut self, p: Page) {
        if self.page == Page::Login && !self.is_demo() && self.api.is_none() {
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

    fn show(&mut self) {
        self.page_gen += 1;
        self.tracks.clear();
        let data = self.local_page();
        let wait = data.is_none() && self.page.view() == "browse";
        self.tracks = data.as_ref().map(|d| d.tracks.clone()).unwrap_or_default();
        self.send_page(data);
        self.send(UiMsg::Loading(wait));
        match self.page {
            Page::Themes => self.send(UiMsg::Themes(self.themes.clone(), self.cfg.theme.clone())),
            Page::Settings => self.handle(Cmd::RefreshDevices),
            _ => {}
        }
        if !wait {
            return;
        }
        let (g, page, tx) = (self.page_gen, self.page.clone(), self.tx.clone());
        let session = self.local.as_ref().map(|l| l.session());
        let Some(api) = self.api.clone() else { return };
        tokio::spawn(async move {
            let r = load_page(&api, session, &page).await;
            let mut next = r.as_ref().ok().and_then(|d| d.more.clone());
            let mut n = r.as_ref().map(|d| d.tracks.len()).unwrap_or(0);
            if tx.send(Cmd::Loaded(g, r)).is_err() {
                return;
            }
            while let Some(path) = next.take().filter(|_| n < MAX_TRACKS) {
                match api.track_page(&path).await {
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
        self.send(UiMsg::Page {
            view: self.page.view(),
            nav: self.page.nav_id(),
            data,
            removable: matches!(self.page, Page::Bookmarks | Page::Trash),
            can_back: !self.back.is_empty(),
            can_forward: !self.forward.is_empty(),
        });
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
            Page::Search(q) if q.is_empty() => PageData {
                title: "Buscar".into(),
                empty: "Digite uma música, artista, álbum ou playlist.".into(),
                ..Default::default()
            },
            Page::Queue => PageData {
                title: "Fila".into(),
                subtitle: "A seguir".into(),
                tracks: self.queue.upcoming(200),
                empty: "Nada na fila. Use o botão direito numa música para adicionar.".into(),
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
        if self.page == Page::Queue {
            self.show();
        }
    }

    // Reprodução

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
                if let Some(l) = &self.local {
                    l.stop();
                }
            }
            Output::Remote(_) => self.remote(RemoteCmd::Pause),
            Output::Demo => {}
        }
        self.track_changed();
    }

    /// Começa a faixa atual da fila.
    fn begin(&mut self, pos: u32) {
        self.looped = Loop::default();
        self.playing = true;
        self.track_changed();
        self.load_current(pos);
        self.refresh_queue_page();
    }

    /// Entrega a faixa atual à saída escolhida.
    fn load_current(&mut self, pos: u32) {
        let Some(t) = self.queue.current().cloned() else { return };
        self.set_position(pos);
        self.loaded = false;
        match &self.output {
            Output::Demo => self.loaded = true,
            Output::Local => match &self.local {
                Some(l) if !l.is_dead() => {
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
                    .collect();
                self.spawn_api(|api| async move { api.remote_play(&id, &uris, pos).await.map(|_| None) });
            }
        }
        self.send_progress();
    }

    fn track_changed(&mut self) {
        let t = self.queue.current().cloned();
        self.send(UiMsg::Now(t.clone()));
        self.send_loop();
        self.send_progress();
        self.liked = false;
        self.send(UiMsg::Liked(false));
        self.show_lyrics(Some(Lyrics::default()));
        let Some(t) = t else { return };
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
        let (tx, session) = (self.tx.clone(), self.local.as_ref().map(|l| l.session()));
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
        let dead = matches!(self.output, Output::Local) && self.local.as_ref().is_none_or(|l| l.is_dead());
        if self.playing && (!self.loaded || dead) {
            self.load_current(pos);
        } else {
            match &self.output {
                Output::Local => {
                    if let Some(l) = &self.local {
                        if self.playing { l.play() } else { l.pause() }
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
                if let (Some(l), true) = (&self.local, self.loaded) {
                    l.seek(ms);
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
            Ended(id) if !self.awaiting_id && id == self.request_id => {
                let t = self.queue.next(true);
                self.play_from(t, false);
            }
            Unavailable(id) if !self.awaiting_id && id == self.request_id => self.unavailable(),
            Ended(_) | Unavailable(_) => {}
            PreloadNext => {
                let next = self.queue.upcoming(1);
                if let (Some(l), Some(t)) = (&self.local, next.first())
                    && self.queue.repeat != Repeat::One
                    && self.skip_reason(t).is_none()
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
        self.fails += 1;
        if engine::take_key_refused() {
            self.fails = 0;
            self.stop();
            self.toast(
                "O Spotify recusou a chave de áudio desta conta (acontece com contas novas). \
                 Em Configurações, escolha outro aparelho para tocar.",
            );
        } else if self.fails >= MAX_FAILS {
            self.fails = 0;
            self.stop();
            self.toast("Três músicas seguidas falharam, então parei. Confira a conexão e se a conta é Premium.");
        } else {
            self.toast("Esta música não está disponível; indo para a próxima.");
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
            let t = self.queue.next(true);
            self.play_from(t, false);
            return;
        }
        self.send_progress();
        self.send_lyric_line();
    }

    fn set_device(&mut self, id: String) {
        if self.is_demo() {
            return self.toast("Trocar de aparelho não funciona na demonstração.");
        }
        let (pos, was) = (self.position(), self.playing);
        match &self.output {
            Output::Local => {
                if let Some(l) = &self.local {
                    l.stop();
                }
            }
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
            RowAction::Radio => {
                let Some(s) = self.local.as_ref().map(|l| l.session()) else {
                    return self.toast("A rádio precisa do player local conectado.");
                };
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let _ = tx.send(match engine::radio(&s, &t.uri).await {
                        Ok(uri) => match Page::from_uri(&uri) {
                            Some(p) => Cmd::OpenPage(p),
                            None => Cmd::Toast("Rádio indisponível para esta faixa.".into()),
                        },
                        Err(e) => Cmd::Toast(format!("Rádio: {e:#}")),
                    });
                });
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
        self.send(UiMsg::Progress {
            playing: self.playing,
            position_ms: self.position(),
            duration_ms: self.queue.current().map_or(0, |t| t.duration_ms),
        });
        self.publish();
    }

    fn publish(&self) {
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

async fn load_page(
    api: &Api,
    session: Option<librespot_core::session::Session>,
    page: &Page,
) -> Result<PageData> {
    Ok(match page {
        Page::Home => {
            let (recent, artists) = tokio::join!(api.recent(), api.top_artists());
            PageData {
                title: "Início".into(),
                subtitle: "Tocadas recentemente".into(),
                tracks: recent?,
                cards: artists.unwrap_or_default(),
                empty: "Seu histórico aparece aqui.".into(),
                ..Default::default()
            }
        }
        Page::Search(q) => {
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
            let (tracks, more) = api.track_page("/me/tracks?limit=50").await?;
            PageData {
                title: "Músicas curtidas".into(),
                tracks,
                more,
                empty: "Você ainda não curtiu nenhuma música.".into(),
                ..Default::default()
            }
        }
        Page::Playlist(id) => match playlist_page(api, id).await {
            Err(e) if api::is_unavailable(&e) => {
                let s = session.ok_or(e)?;
                let (title, ids) = engine::playlist(&s, id).await?;
                PageData {
                    title,
                    subtitle: "Playlist do Spotify".into(),
                    tracks: api.tracks(&ids).await?,
                    empty: "Playlist vazia.".into(),
                    ..Default::default()
                }
            }
            r => r?,
        },
        Page::Album(id) => {
            let (c, tracks) = api.album(id).await?;
            PageData { title: c.title, subtitle: c.subtitle, cover: c.cover, tracks, ..Default::default() }
        }
        Page::Artist(id) => {
            let (artist, albums) = tokio::try_join!(api.artist(id), api.artist_albums(id, 3))?;
            // As mais tocadas saíram da Web API em 2026; vêm do protocolo do cliente.
            let mut tracks = vec![];
            if let Some(s) = session {
                match engine::artist_top(&s, id).await {
                    Ok(ids) => tracks = api.tracks(&ids).await?,
                    Err(e) => log::warn!("mais tocadas: {e:#}"),
                }
            }
            PageData {
                title: artist.title,
                subtitle: "Artista".into(),
                cover: artist.cover,
                grid: tracks.is_empty(),
                tracks,
                cards: albums.into_iter().map(|(_, c)| c).collect(),
                ..Default::default()
            }
        }
        Page::NewReleases => {
            let mut all = vec![];
            let ids = api.followed_artists().await?;
            // Quatro por vez para não estourar o limite de pedidos.
            for chunk in ids.chunks(4) {
                let got = futures_util::future::try_join_all(chunk.iter().map(|id| api.artist_albums(id, 1))).await?;
                all.extend(got.into_iter().flatten());
            }
            all.sort_by(|a, b| b.0.cmp(&a.0));
            let mut seen = std::collections::HashSet::new();
            let cards: Vec<Card> = all
                .into_iter()
                .filter(|(_, c)| seen.insert(c.uri.clone()))
                .take(60)
                .map(|(date, mut c)| {
                    c.subtitle = format!("{date} · {}", c.subtitle.split(" · ").nth(1).unwrap_or_default());
                    c
                })
                .collect();
            PageData {
                title: "Lançamentos".into(),
                subtitle: "Dos artistas que você segue".into(),
                cards,
                grid: true,
                empty: "Siga alguns artistas para ver os lançamentos.".into(),
                ..Default::default()
            }
        }
        other => return Err(anyhow!("página sem carregador: {other:?}")),
    })
}

async fn playlist_page(api: &Api, id: &str) -> Result<PageData> {
    let first = format!("/playlists/{id}/items?limit=100");
    let (info, (tracks, more)) = tokio::try_join!(api.playlist_info(id), api.track_page(&first))?;
    Ok(PageData {
        title: info.title,
        subtitle: info.subtitle,
        cover: info.cover,
        tracks,
        more,
        empty: "Playlist vazia.".into(),
        ..Default::default()
    })
}

fn demo_page(page: &Page, lists: &[PlaylistRef]) -> PageData {
    let base = PageData::default();
    match page {
        Page::Home => PageData {
            title: "Início".into(),
            subtitle: "Tocadas recentemente".into(),
            cards: demo::albums(),
            tracks: demo::tracks(0, 50),
            ..base
        },
        Page::Search(q) => PageData {
            title: "Buscar".into(),
            subtitle: format!("Resultados para “{q}”"),
            cards: demo::albums(),
            tracks: demo::tracks(5, 30),
            ..base
        },
        Page::Playlist(id) => {
            let i: usize = id.parse().unwrap_or(0);
            let p = lists.get(i).cloned().unwrap_or_default();
            PageData { title: p.name, subtitle: "Demonstração".into(), cover: p.cover, tracks: demo::tracks(i * 40, 1000), ..base }
        }
        Page::Album(id) => {
            let i: usize = id.parse().unwrap_or(0);
            let c = demo::albums().swap_remove(i % 8);
            PageData { title: c.title, subtitle: c.subtitle, cover: c.cover, tracks: demo::tracks(i * 3, 3), ..base }
        }
        Page::Artist(id) => PageData {
            title: demo::artist(id),
            subtitle: "Artista".into(),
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
        _ => PageData { title: "Músicas curtidas".into(), tracks: demo::tracks(0, 2000), ..base },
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

    #[tokio::test]
    async fn bad_client_id_never_opens_the_browser() {
        let mut r = Rig::new("login");
        r.app.handle(Cmd::Login("não é um id".into()));
        assert!(r.app.cfg.client_id.is_empty());
    }
}
