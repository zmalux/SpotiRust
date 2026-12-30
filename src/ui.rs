//! Ponte com o Slint. Tudo aqui roda na thread da interface.

use crate::{
    app::{Cmd, Page, RowAction, UiFn, UiMsg},
    images,
    model::*,
    queue::Repeat,
    theme::Palette,
};
use anyhow::Result;
use slint::{Color, ComponentHandle, Image, Model, ModelNotify, ModelRc, ModelTracker, SharedString, Timer, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::mpsc::UnboundedSender};

slint::include_modules!();

const ROW_COVER: u32 = 80;
const CARD_COVER: u32 = 200;
/// Só para a tela cheia: sozinha, ocupa mais que 60 capas de linha.
const BIG_COVER: u32 = 640;

/// Quantas capas de cada tamanho ficam na memória (19 KB, 117 KB e 1,2 MB cada).
fn keep(size: u32) -> usize {
    match size {
        ROW_COVER => 120,
        CARD_COVER => 24,
        _ => 1,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Row(usize),
    Card(usize),
    Page,
    Now,
    Full,
}

#[derive(Default)]
struct Store {
    ready: HashMap<(String, u32), (Image, u64)>,
    waiting: HashMap<(String, u32), Vec<Slot>>,
    clock: u64,
}

impl Store {
    /// Devolve a capa, ou anota quem a quer e diz se é preciso baixar.
    fn get(&mut self, url: &str, size: u32, slot: Slot) -> (Image, bool) {
        if url.is_empty() {
            return (Image::default(), false);
        }
        self.clock += 1;
        let key = (url.to_string(), size);
        if let Some((img, used)) = self.ready.get_mut(&key) {
            *used = self.clock;
            return (img.clone(), false);
        }
        let first = !self.waiting.contains_key(&key);
        let w = self.waiting.entry(key).or_default();
        if !w.contains(&slot) {
            w.push(slot);
        }
        (Image::default(), first)
    }

    fn put(&mut self, key: (String, u32), img: Image) {
        let max = keep(key.1);
        let same = self.ready.keys().filter(|k| k.1 == key.1).count();
        if same >= max
            && let Some(old) = self
                .ready
                .iter()
                .filter(|(k, _)| k.1 == key.1)
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone())
        {
            self.ready.remove(&old);
        }
        self.ready.insert(key, (img, self.clock));
    }
}

/// O ListView só pede as linhas visíveis, então a capa é buscada em `row_data`.
#[derive(Default)]
struct Rows {
    tracks: RefCell<Vec<TrackRef>>,
    playing: RefCell<String>,
    notify: ModelNotify,
}

impl Rows {
    fn reset(&self, t: Vec<TrackRef>) {
        *self.tracks.borrow_mut() = t;
        self.notify.reset();
    }
    fn append(&self, t: Vec<TrackRef>) {
        let (from, n) = (self.tracks.borrow().len(), t.len());
        self.tracks.borrow_mut().extend(t);
        self.notify.row_added(from, n);
    }
    fn set_playing(&self, uri: &str) {
        let old = self.playing.replace(uri.into());
        let changed: Vec<usize> = self
            .tracks
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, t)| t.uri == old || t.uri == uri)
            .map(|(i, _)| i)
            .collect();
        for i in changed {
            self.notify.row_changed(i);
        }
    }
}

impl Model for Rows {
    type Data = RowData;
    fn row_count(&self) -> usize {
        self.tracks.borrow().len()
    }
    fn row_data(&self, i: usize) -> Option<RowData> {
        let t = self.tracks.borrow().get(i)?.clone();
        Some(RowData {
            title: t.name.as_str().into(),
            artist: t.artist_line().into(),
            album: t.album.as_str().into(),
            time: if t.duration_ms > 0 { format_ms(t.duration_ms).into() } else { SharedString::new() },
            cover: cover(&t.cover_small, ROW_COVER, Slot::Row(i)),
            explicit: t.explicit,
            playing: *self.playing.borrow() == t.uri,
        })
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Ui {
    win: AppWindow,
    popup: RefCell<Option<LyricsPopup>>,
    rows: Rc<Rows>,
    cards: Rc<VecModel<CardData>>,
    card_urls: RefCell<Vec<String>>,
    page_url: RefCell<String>,
    now_url: RefCell<String>,
    store: RefCell<Store>,
    rt: Handle,
    tx: UnboundedSender<Cmd>,
    toast: Timer,
    keyboard: Cell<bool>,
    last_g: Cell<Option<Instant>>,
    palette: Cell<Palette>,
}

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&Rc<Ui>) -> R) -> Option<R> {
    // O Rc é clonado para `f` poder disparar outras chamadas a `with`.
    let ui = UI.with(|u| u.borrow().clone())?;
    Some(f(&ui))
}

fn cover(url: &str, size: u32, slot: Slot) -> Image {
    with(|ui| {
        let (img, fetch) = ui.store.borrow_mut().get(url, size, slot);
        if fetch {
            let url = url.to_string();
            ui.rt.spawn(async move {
                let buf = images::load(&url, size).await;
                let _ = slint::invoke_from_event_loop(move || arrived((url, size), buf));
            });
        }
        img
    })
    .unwrap_or_default()
}

fn arrived(key: (String, u32), buf: Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>>) {
    with(|ui| {
        let slots = ui.store.borrow_mut().waiting.remove(&key).unwrap_or_default();
        let Some(buf) = buf else { return };
        let img = Image::from_rgb8(buf);
        ui.store.borrow_mut().put(key.clone(), img.clone());
        for s in slots {
            // A página pode ter mudado enquanto a imagem baixava.
            match s {
                Slot::Row(i) => {
                    let same = ui.rows.tracks.borrow().get(i).is_some_and(|t| t.cover_small == key.0);
                    if same {
                        ui.rows.notify.row_changed(i);
                    }
                }
                Slot::Card(i) => {
                    let same = ui.card_urls.borrow().get(i) == Some(&key.0);
                    if let (true, Some(mut c)) = (same, ui.cards.row_data(i)) {
                        c.cover = img.clone();
                        ui.cards.set_row_data(i, c);
                    }
                }
                Slot::Page if *ui.page_url.borrow() == key.0 => ui.win.set_page_cover(img.clone()),
                Slot::Full if ui.win.get_full() && *ui.now_url.borrow() == key.0 => ui.win.set_full_cover(img.clone()),
                Slot::Now if *ui.now_url.borrow() == key.0 => ui.win.set_now_cover(img.clone()),
                _ => {}
            }
        }
    });
}

fn rgb(c: u32) -> Color {
    Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

macro_rules! paint {
    ($win:expr, $p:expr) => {{
        let t = $win.global::<Theme>();
        t.set_text(rgb($p.text));
        t.set_subtext(rgb($p.subtext));
        t.set_sidebar_text(rgb($p.sidebar_text));
        t.set_main(rgb($p.main));
        t.set_sidebar(rgb($p.sidebar));
        t.set_player(rgb($p.player));
        t.set_card(rgb($p.card));
        t.set_hover(rgb($p.hover));
        t.set_button(rgb($p.button));
        t.set_on_button(rgb($p.on_button));
        t.set_disabled(rgb($p.disabled));
    }};
}

fn strings(v: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from_iter(v.into_iter().map(SharedString::from)))
}

fn apply(ui: &Rc<Ui>, m: UiMsg) {
    let w = &ui.win;
    match m {
        UiMsg::Page { view, nav, data, removable, source, can_back, can_forward } => {
            w.set_search_source(source as i32);
            let d = data.unwrap_or_default();
            w.set_view(view.into());
            w.set_nav(nav.into());
            w.set_page_title(d.title.into());
            w.set_page_subtitle(d.subtitle.into());
            w.set_empty_text(d.empty.into());
            w.set_page_grid(d.grid);
            w.set_page_removable(removable);
            w.set_can_back(can_back);
            w.set_can_forward(can_forward);
            w.set_has_page_cover(!d.cover.is_empty());
            *ui.page_url.borrow_mut() = d.cover.clone();
            w.set_page_cover(cover(&d.cover, CARD_COVER, Slot::Page));
            *ui.card_urls.borrow_mut() = d.cards.iter().map(|c| c.cover.clone()).collect();
            let cards: Vec<CardData> = d
                .cards
                .into_iter()
                .enumerate()
                .map(|(i, c)| CardData {
                    cover: cover(&c.cover, CARD_COVER, Slot::Card(i)),
                    uri: c.uri.into(),
                    title: c.title.into(),
                    subtitle: c.subtitle.into(),
                })
                .collect();
            ui.cards.set_vec(cards);
            ui.rows.reset(d.tracks);
            w.invoke_reset_view();
        }
        UiMsg::Append(t) => ui.rows.append(t),
        UiMsg::Loading(on) => w.set_loading(on),
        UiMsg::Playlists(p) => w.set_playlists(ModelRc::new(VecModel::from_iter(
            p.into_iter().map(|p| NavData { id: p.id.into(), title: p.name.into(), writable: p.writable }),
        ))),
        UiMsg::Account(n) => w.set_account(n.into()),
        UiMsg::Login { busy, error } => {
            w.set_login_busy(busy);
            w.set_login_error(error.into());
        }
        UiMsg::Now(t) => {
            w.set_has_track(t.is_some());
            let t = t.unwrap_or_default();
            ui.rows.set_playing(&t.uri);
            w.set_now_title(t.name.as_str().into());
            w.set_now_artist(t.artist_line().into());
            w.set_now_album(t.album.as_str().into());
            *ui.now_url.borrow_mut() = t.cover_large.clone();
            w.set_now_cover(cover(&t.cover_large, CARD_COVER, Slot::Now));
            full_cover(w);
        }
        UiMsg::Liked(on) => w.set_liked(on),
        UiMsg::Progress { playing, position_ms, duration_ms } => {
            w.set_playing(playing);
            w.set_progress(position_ms as f32 / duration_ms.max(1) as f32);
            w.set_time_now(format_ms(position_ms).into());
            w.set_time_total(format_ms(duration_ms).into());
        }
        UiMsg::Modes { shuffle, repeat, volume } => {
            w.set_shuffle(shuffle);
            w.set_repeat(match repeat {
                Repeat::Off => 0,
                Repeat::One => 1,
                Repeat::All => 2,
            });
            w.set_volume(volume);
        }
        UiMsg::Loop(l, d) => {
            let f = |p: Option<u32>| p.map_or(-1.0, |p| p as f32 / d.max(1) as f32);
            w.set_loop_a(f(l.a));
            w.set_loop_b(f(l.b));
        }
        UiMsg::Lyrics { lines, synced, status } => {
            let m = strings(lines);
            w.set_lyric_current(-1);
            w.set_lyric_lines(m.clone());
            w.set_lyric_synced(synced);
            w.set_lyric_status(status.as_str().into());
            sync_popup(ui);
        }
        UiMsg::LyricLine(i) => {
            w.set_lyric_current(i);
            if let Some(p) = &*ui.popup.borrow() {
                p.set_current(i);
            }
        }
        UiMsg::Popup(on) => {
            if on && ui.popup.borrow().is_none() {
                match LyricsPopup::new() {
                    Ok(p) => {
                        let tx = ui.tx.clone();
                        p.window().on_close_requested(move || {
                            let _ = tx.send(Cmd::SetPlugin("popup-lyrics".into(), false));
                            slint::CloseRequestResponse::HideWindow
                        });
                        paint!(p, ui.palette.get());
                        let _ = p.show();
                        *ui.popup.borrow_mut() = Some(p);
                        sync_popup(ui);
                    }
                    Err(e) => log::error!("janela da letra: {e}"),
                }
            } else if !on && let Some(p) = ui.popup.borrow_mut().take() {
                let _ = p.hide();
            }
        }
        UiMsg::Plugins(list) => {
            let on = |id: &str| list.iter().any(|(p, on)| p.id == id && *on);
            w.set_on_loopy(on("loopy"));
            w.set_on_bookmark(on("bookmark"));
            w.set_on_lyrics(on("lyrics"));
            w.set_on_releases(on("new-releases"));
            w.set_on_trash(on("trashbin"));
            ui.keyboard.set(on("keyboard"));
            w.set_plugins(ModelRc::new(VecModel::from_iter(list.into_iter().map(|(p, on)| PluginData {
                id: p.id.into(),
                name: p.name.into(),
                desc: p.desc.into(),
                on,
            }))));
        }
        UiMsg::Themes(all, current) => {
            w.set_theme_name(current.into());
            if w.get_themes().row_count() != all.len() {
                w.set_themes(ModelRc::new(VecModel::from_iter(all.into_iter().map(|(n, p)| ThemeData {
                    name: n.into(),
                    main: rgb(p.main),
                    sidebar: rgb(p.sidebar),
                    text: rgb(p.text),
                    button: rgb(p.button),
                }))));
            }
        }
        UiMsg::Theme(p) => {
            ui.palette.set(p);
            paint!(w, p);
            if let Some(l) = &*ui.popup.borrow() {
                paint!(l, p);
            }
        }
        UiMsg::Settings { bitrate, normalisation } => {
            w.set_bitrate(bitrate as i32);
            w.set_normalisation(normalisation);
        }
        UiMsg::Devices(d, current) => {
            w.set_device(current.into());
            w.set_devices(ModelRc::new(VecModel::from_iter(d.into_iter().map(|d| DeviceData {
                id: d.id.into(),
                name: d.name.into(),
                kind: match d.kind.as_str() {
                    "Computer" => "computador",
                    "Smartphone" => "celular",
                    "Speaker" => "caixa de som",
                    "TV" => "TV",
                    _ => "aparelho",
                }
                .into(),
            }))));
        }
        UiMsg::Toast(m) => {
            let shown = Duration::from_millis(2500 + 45 * m.chars().count() as u64);
            w.set_toast(m.into());
            let weak = w.as_weak();
            ui.toast.start(slint::TimerMode::SingleShot, shown, move || {
                if let Some(w) = weak.upgrade() {
                    w.set_toast(SharedString::new());
                }
            });
        }
    }
}

fn sync_popup(ui: &Ui) {
    if let Some(p) = &*ui.popup.borrow() {
        p.set_current(-1);
        p.set_lines(ui.win.get_lyric_lines());
        p.set_synced(ui.win.get_lyric_synced());
        p.set_status(ui.win.get_lyric_status());
        p.set_current(ui.win.get_lyric_current());
    }
}

/// Envia mensagens do controlador para a thread da interface.
pub fn sender() -> UiFn {
    Arc::new(|m| {
        let _ = slint::invoke_from_event_loop(move || {
            with(|ui| apply(ui, m));
        });
    })
}

const NAV: &[&str] = &["home", "search", "liked", "external", "queue", "lyrics", "releases", "bookmarks", "trash", "plugins", "themes", "settings"];

fn toggle_full(w: &AppWindow) {
    let on = !w.get_full();
    w.set_full(on);
    w.window().set_fullscreen(on);
    full_cover(w);
}

/// A capa grande só existe enquanto a tela cheia está aberta.
fn full_cover(w: &AppWindow) {
    let url = with(|ui| ui.now_url.borrow().clone()).unwrap_or_default();
    if w.get_full() {
        w.set_full_cover(cover(&url, BIG_COVER, Slot::Full));
    } else {
        w.set_full_cover(Image::default());
        with(|ui| ui.store.borrow_mut().ready.retain(|k, _| k.1 != BIG_COVER));
    }
}

fn key(ui: &Ui, k: &str, ctrl: bool, shift: bool) -> bool {
    let w = &ui.win;
    let send = |c| {
        let _ = ui.tx.send(c);
        true
    };
    if w.get_view() == "login" {
        return false;
    }
    match (k, ctrl) {
        (" ", _) => return send(Cmd::Toggle),
        ("f11", _) => {
            toggle_full(w);
            return true;
        }
        ("esc", _) if w.get_full() => {
            toggle_full(w);
            return true;
        }
        ("left", false) => return send(Cmd::Skip(-5000)),
        ("right", false) => return send(Cmd::Skip(5000)),
        ("down", false) => {
            w.invoke_scroll(1);
            return true;
        }
        ("up", false) => {
            w.invoke_scroll(-1);
            return true;
        }
        // O Slint entrega Ctrl+letra como a própria letra.
        ("k" | "l", true) => {
            w.invoke_focus_search();
            return true;
        }
        ("left", true) => return send(Cmd::Prev),
        ("right", true) => return send(Cmd::Next),
        ("up", true) => return send(Cmd::VolumeStep(0.05)),
        ("down", true) => return send(Cmd::VolumeStep(-0.05)),
        _ => {}
    }
    if !ui.keyboard.get() {
        return false;
    }
    if ctrl {
        return match k {
            "q" => {
                let _ = slint::quit_event_loop();
                true
            }
            "tab" => {
                let step = if shift { NAV.len() - 1 } else { 1 };
                let at = NAV.iter().position(|n| w.get_nav() == *n).unwrap_or(0);
                Page::from_nav(NAV[(at + step) % NAV.len()]).is_some_and(|p| send(Cmd::Nav(p)))
            }
            _ => false,
        };
    }
    let double_g = k == "g" && ui.last_g.take().is_some_and(|t| t.elapsed() < Duration::from_millis(800));
    match k {
        "j" => w.invoke_scroll(3),
        "k" => w.invoke_scroll(-3),
        "g" if double_g => w.invoke_scroll_end(true),
        "g" => ui.last_g.set(Some(Instant::now())),
        "G" => w.invoke_scroll_end(false),
        "/" => w.invoke_focus_search(),
        "H" => return send(Cmd::Back),
        "L" => return send(Cmd::Forward),
        "m" => return send(Cmd::Like(None)),
        "b" => return send(Cmd::AddBookmark),
        "a" => return send(Cmd::LoopA),
        "s" => return send(Cmd::LoopB),
        "d" => return send(Cmd::LoopClear),
        _ => return false,
    }
    true
}

pub fn build(tx: UnboundedSender<Cmd>, rt: Handle) -> Result<AppWindow> {
    let win = AppWindow::new()?;
    win.set_version(env!("CARGO_PKG_VERSION").into());
    let rows = Rc::new(Rows::default());
    let cards = Rc::new(VecModel::default());
    win.set_rows(ModelRc::from(rows.clone()));
    win.set_cards(ModelRc::from(cards.clone()));

    macro_rules! on {
        ($set:ident, |$($a:ident),*| $cmd:expr) => {{
            let tx = tx.clone();
            win.$set(move |$($a),*| { let _ = tx.send($cmd); });
        }};
    }
    on!(on_search, |q| Cmd::Search(q.into()));
    on!(on_set_source, |i| Cmd::SetSource(crate::ext::Source::from_index(i)));
    on!(on_play_row, |i| Cmd::PlayRow(i as usize));
    on!(on_add_to_playlist, |i, id| Cmd::AddToPlaylist(i as usize, id.into()));
    on!(on_open_card, |u| Cmd::OpenCard(u.into()));
    on!(on_seek, |v| Cmd::Seek(v));
    on!(on_set_volume, |v| Cmd::Volume(v));
    on!(on_set_plugin, |id, v| Cmd::SetPlugin(id.into(), v));
    on!(on_set_theme, |n| Cmd::SetTheme(n.into()));
    on!(on_set_bitrate, |b| Cmd::SetBitrate(b as u16));
    on!(on_set_normalisation, |v| Cmd::SetNormalisation(v));
    on!(on_set_device, |id| Cmd::SetDevice(id.into()));
    on!(on_login, | | Cmd::Login);
    on!(on_cancel_login, | | Cmd::CancelLogin);

    let t = tx.clone();
    win.on_go(move |id| {
        if let Some(p) = Page::from_nav(&id) {
            let _ = t.send(Cmd::Nav(p));
        }
    });
    let t = tx.clone();
    win.on_row_action(move |i, a| {
        let a = match a.as_str() {
            "next" => RowAction::PlayNext,
            "queue" => RowAction::Enqueue,
            "like" => RowAction::Like,
            "album" => RowAction::Album,
            "artist" => RowAction::Artist,
            "radio" => RowAction::Radio,
            "trash-song" => RowAction::TrashSong,
            "trash-artist" => RowAction::TrashArtist,
            "site" => RowAction::OpenSite,
            "remove" => RowAction::Remove,
            _ => return,
        };
        let _ = t.send(Cmd::Row(i as usize, a));
    });
    let (t, weak) = (tx.clone(), win.as_weak());
    win.on_action(move |a| {
        let c = match a.as_str() {
            "toggle" => Cmd::Toggle,
            "next" => Cmd::Next,
            "prev" => Cmd::Prev,
            "shuffle" => Cmd::Shuffle,
            "repeat" => Cmd::Repeat,
            "like" => Cmd::Like(None),
            "back" => Cmd::Back,
            "forward" => Cmd::Forward,
            "play-all" => Cmd::PlayAll { shuffle: false },
            "shuffle-all" => Cmd::PlayAll { shuffle: true },
            "loop-a" => Cmd::LoopA,
            "loop-b" => Cmd::LoopB,
            "loop-clear" => Cmd::LoopClear,
            "bookmark" => Cmd::AddBookmark,
            "now-album" => Cmd::OpenCurrentAlbum,
            "now-artist" => Cmd::OpenCurrentArtist,
            "devices" => Cmd::RefreshDevices,
            "logout" => Cmd::Logout,
            "full" => {
                if let Some(w) = weak.upgrade() {
                    toggle_full(&w);
                }
                return;
            }
            "focus-search" => {
                // Depois que a página trocar, porque a troca devolve o foco aos atalhos.
                let weak = weak.clone();
                Timer::single_shot(Duration::from_millis(60), move || {
                    if let Some(w) = weak.upgrade() {
                        w.invoke_focus_search();
                    }
                });
                return;
            }
            _ => return,
        };
        let _ = t.send(c);
    });
    win.on_key(|k, ctrl, shift| with(|ui| key(ui, &k, ctrl, shift)).unwrap_or(false));
    win.window().on_close_requested(|| {
        // A janela da letra sozinha não deve manter o app aberto.
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });

    UI.with(|u| {
        *u.borrow_mut() = Some(Rc::new(Ui {
            win: win.clone_strong(),
            popup: RefCell::new(None),
            rows,
            cards,
            card_urls: RefCell::default(),
            page_url: RefCell::default(),
            now_url: RefCell::default(),
            store: RefCell::default(),
            rt,
            tx,
            toast: Timer::default(),
            keyboard: Cell::new(true),
            last_g: Cell::new(None),
            palette: Cell::default(),
        }))
    });
    Ok(win)
}

/// Libera janelas e imagens antes de a thread terminar.
pub fn teardown() {
    UI.with(|u| u.borrow_mut().take());
}
