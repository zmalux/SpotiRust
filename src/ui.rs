//! Ponte com o Slint. Tudo aqui roda na thread da interface.

use crate::{
    app::{Cmd, Page, RowAction, UiFn, UiMsg},
    images,
    model::*,
    queue::Repeat,
    theme::{self, Palette},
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

// Lado das capas na tela. A imagem é reduzida para esse tamanho vezes a escala do monitor.
const ROW_COVER: u32 = 56;
const CARD_COVER: u32 = 168;
const NOW_COVER: u32 = 308;
/// Só para a tela cheia: sozinha, ocupa mais que cem capas de linha.
const BIG_COVER: u32 = 640;

/// Quantas capas de cada tamanho ficam na memória (9 KB, 85 KB, 285 KB e 1,2 MB cada).
fn keep(size: u32) -> usize {
    match size {
        ROW_COVER => 120,
        CARD_COVER => 24,
        NOW_COVER => 2,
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
    Nav(usize),
    Short(usize),
    Next,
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

/// "Sua Biblioteca": as coleções do app e as playlists, com capas sob demanda.
#[derive(Default)]
struct Library {
    items: RefCell<Vec<Entry>>,
    notify: ModelNotify,
}

#[derive(Clone)]
struct Entry {
    id: String,
    title: String,
    subtitle: String,
    cover: String,
}

impl Entry {
    fn data(&self, slot: Slot) -> NavData {
        NavData {
            id: self.id.as_str().into(),
            title: self.title.as_str().into(),
            subtitle: self.subtitle.as_str().into(),
            cover: cover(&self.cover, ROW_COVER, slot),
        }
    }
}

impl Model for Library {
    type Data = NavData;
    fn row_count(&self) -> usize {
        self.items.borrow().len()
    }
    fn row_data(&self, i: usize) -> Option<NavData> {
        let e = self.items.borrow().get(i)?.clone();
        Some(e.data(Slot::Nav(i)))
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Atalhos mostrados no Início.
const SHORTCUTS: usize = 8;

struct Ui {
    win: AppWindow,
    popup: RefCell<Option<LyricsPopup>>,
    rows: Rc<Rows>,
    library: Rc<Library>,
    shortcuts: Rc<VecModel<NavData>>,
    playlists: RefCell<Vec<PlaylistRef>>,
    plugins: RefCell<Vec<&'static str>>,
    themes: RefCell<Vec<(String, Palette)>>,
    filter: RefCell<String>,
    next_url: RefCell<String>,
    /// Cor da capa que está tocando.
    now_color: Cell<Option<u32>>,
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
            let px = (size as f32 * ui.win.window().scale_factor()).round() as u32;
            ui.rt.spawn(async move {
                let buf = images::load(&url, px).await;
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
                Slot::Page if *ui.page_url.borrow() == key.0 => {
                    ui.win.set_page_cover(img.clone());
                    page_tint(ui);
                }
                Slot::Next if *ui.next_url.borrow() == key.0 => ui.win.set_next_cover(img.clone()),
                Slot::Nav(i) => {
                    let same = ui.library.items.borrow().get(i).is_some_and(|e| e.cover == key.0);
                    if same {
                        ui.library.notify.row_changed(i);
                    }
                }
                Slot::Short(i) => {
                    let same = ui.library.items.borrow().get(i).is_some_and(|e| e.cover == key.0);
                    if let (true, Some(mut c)) = (same, ui.shortcuts.row_data(i)) {
                        c.cover = img.clone();
                        ui.shortcuts.set_row_data(i, c);
                    }
                }
                Slot::Full if ui.win.get_full() && *ui.now_url.borrow() == key.0 => ui.win.set_full_cover(img.clone()),
                Slot::Now if *ui.now_url.borrow() == key.0 => {
                    ui.win.set_now_cover(img.clone());
                    now_color(ui);
                }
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

fn color_of(img: &Image) -> Option<u32> {
    img.to_rgb8().map(|b| images::dominant(&b))
}

/// Cor do topo da página: a da capa, ou uma fixa para o que não tem capa.
fn page_tint(ui: &Ui) {
    let (w, p) = (&ui.win, ui.palette.get());
    let c = match w.get_nav().as_str() {
        "liked" => theme::tint(0x5038a0, p.main),
        "external" => theme::tint(0x14694f, p.main),
        "home" => theme::mix(p.main, p.button, 28),
        _ => match color_of(&w.get_page_cover()) {
            Some(c) => theme::tint(c, p.main),
            None => theme::mix(p.main, p.text, 14),
        },
    };
    w.set_page_tint(rgb(c));
}

fn now_color(ui: &Ui) {
    ui.now_color.set(color_of(&ui.win.get_now_cover()));
    repaint(ui);
}

/// Aplica o tema, com o destaque vindo da capa se o Dynamic Theme estiver ligado.
fn repaint(ui: &Ui) {
    let mut p = ui.palette.get();
    let now = ui.now_color.get();
    if let Some(c) = now.filter(|_| ui.plugins.borrow().contains(&"dynamic-theme")) {
        theme::accent(c, &mut p);
    }
    paint!(ui.win, p);
    if let Some(l) = &*ui.popup.borrow() {
        paint!(l, p);
    }
    ui.win.set_now_tint(rgb(now.map_or(theme::mix(p.main, p.text, 14), |c| theme::tint(c, p.main))));
}

fn fill_library(ui: &Ui) {
    let on = |id: &str| ui.plugins.borrow().contains(&id);
    let fixed = |id: &str, title: &str, subtitle: &str| Entry { id: id.into(), title: title.into(), subtitle: subtitle.into(), cover: String::new() };
    let mut v = vec![
        fixed("liked", "Músicas curtidas", "Playlist"),
        fixed("external", "YouTube e SoundCloud", "Curtidas neste computador"),
    ];
    v.extend(ui.playlists.borrow().iter().map(|p| Entry {
        id: format!("playlist:{}", p.id),
        title: p.name.clone(),
        subtitle: if p.owner.is_empty() { "Playlist".into() } else { format!("Playlist • {}", p.owner) },
        cover: p.cover.clone(),
    }));
    if on("bookmark") {
        v.push(fixed("bookmarks", "Pontos salvos", "Bookmark"));
    }
    if on("trashbin") {
        v.push(fixed("trash", "Lixeira", "Trashbin"));
    }
    *ui.library.items.borrow_mut() = v.clone();
    ui.library.notify.reset();
    ui.shortcuts.set_vec(v.iter().take(SHORTCUTS).enumerate().map(|(i, e)| e.data(Slot::Short(i))).collect::<Vec<_>>());
}

fn fill_themes(ui: &Ui) {
    let f = ui.filter.borrow().to_lowercase();
    let list = ui.themes.borrow();
    ui.win.set_themes(ModelRc::new(VecModel::from_iter(list.iter().filter(|(n, _)| n.to_lowercase().contains(&f)).map(|(n, p)| ThemeData {
        name: n.into(),
        main: rgb(p.main),
        sidebar: rgb(p.sidebar),
        text: rgb(p.text),
        button: rgb(p.button),
    }))));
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
            w.set_page_title_size(match d.title.chars().count() {
                0..=12 => 56.0,
                13..=22 => 40.0,
                _ => 28.0,
            });
            w.set_page_title(d.title.into());
            w.set_page_kind(d.kind.into());
            w.set_sort(0);
            w.set_page_subtitle(d.subtitle.into());
            w.set_empty_text(d.empty.into());
            w.set_page_grid(d.grid);
            w.set_page_removable(removable);
            w.set_can_back(can_back);
            w.set_can_forward(can_forward);
            w.set_has_page_cover(!d.cover.is_empty());
            *ui.page_url.borrow_mut() = d.cover.clone();
            w.set_page_cover(cover(&d.cover, CARD_COVER, Slot::Page));
            page_tint(ui);
            *ui.card_urls.borrow_mut() = d.cards.iter().map(|c| c.cover.clone()).collect();
            let cards: Vec<CardData> = d
                .cards
                .into_iter()
                .enumerate()
                .map(|(i, c)| CardData {
                    cover: cover(&c.cover, CARD_COVER, Slot::Card(i)),
                    round: c.uri.starts_with("spotify:artist:"),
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
        UiMsg::Rows(t, sort) => {
            w.set_sort(sort);
            ui.rows.reset(t);
        }
        UiMsg::Stats(t) => w.set_page_stats(t.into()),
        UiMsg::Playlists(p) => {
            w.set_lists(ModelRc::new(VecModel::from_iter(
                p.iter().filter(|p| p.writable).map(|p| ListData { id: p.id.as_str().into(), title: p.name.as_str().into() }),
            )));
            *ui.playlists.borrow_mut() = p;
            fill_library(ui);
        }
        UiMsg::Account(n) => {
            w.set_account_initial(n.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into());
            w.set_account(n.into());
        }
        UiMsg::UpNext(t) => {
            let t = t.unwrap_or_default();
            w.set_next_title(t.name.as_str().into());
            w.set_next_artist(t.artist_line().into());
            *ui.next_url.borrow_mut() = t.cover_small.clone();
            w.set_next_cover(cover(&t.cover_small, ROW_COVER, Slot::Next));
        }
        UiMsg::Outside(on) => w.set_now_outside(on),
        UiMsg::Sleep(t) => w.set_sleep(t.into()),
        UiMsg::ThemesBusy(on) => w.set_themes_busy(on),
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
            w.set_now_cover(cover(&t.cover_large, NOW_COVER, Slot::Now));
            // Enquanto a capa nova não chega, a cor antiga fica: evita um piscar cinza.
            if t.cover_large.is_empty() || w.get_now_cover().size().width > 0 {
                now_color(ui);
            }
            full_cover(w);
        }
        UiMsg::Liked(on) => w.set_liked(on),
        UiMsg::Progress { playing, position_ms, duration_ms } => {
            w.set_playing(playing);
            w.set_progress(position_ms as f32 / duration_ms.max(1) as f32);
            w.set_time_now(format_ms(position_ms).into());
            w.set_time_total(format_ms(duration_ms).into());
            w.set_time_left(format!("-{}", format_ms(duration_ms.saturating_sub(position_ms))).into());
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
                        let _ = p.show();
                        icons();
                        *ui.popup.borrow_mut() = Some(p);
                        repaint(ui);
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
            w.set_on_percent(on("volume-percentage"));
            w.set_on_sleep(on("sleep-timer"));
            w.set_on_stats(on("playlist-stats"));
            ui.keyboard.set(on("keyboard"));
            *ui.plugins.borrow_mut() = list.iter().filter(|(_, on)| *on).map(|(p, _)| p.id).collect();
            fill_library(ui);
            repaint(ui);
            w.set_plugins(ModelRc::new(VecModel::from_iter(list.into_iter().map(|(p, on)| PluginData {
                id: p.id.into(),
                name: p.name.into(),
                desc: p.desc.into(),
                on,
            }))));
        }
        UiMsg::Themes(all, current) => {
            w.set_theme_name(current.into());
            if ui.themes.borrow().len() != all.len() {
                *ui.themes.borrow_mut() = all;
                fill_themes(ui);
            }
        }
        UiMsg::Theme(p) => {
            ui.palette.set(p);
            repaint(ui);
            page_tint(ui);
        }
        UiMsg::Soloist { on, key, text } => {
            w.set_solo_on(on);
            w.set_solo_key(key);
            w.set_solo_text(text.into());
        }
        UiMsg::Startup(on) => {
            w.set_can_start(on.is_some());
            w.set_startup(on.unwrap_or(false));
        }
        UiMsg::Discord { on, text } => {
            w.set_discord_on(on);
            w.set_discord_text(text.into());
        }
        UiMsg::Settings { bitrate, normalisation, substitute, autoplay, clips } => {
            w.set_clips(clips);
            w.set_substitute(substitute);
            w.set_autoplay(autoplay);
            w.set_bitrate(bitrate as i32);
            w.set_normalisation(normalisation);
        }
        UiMsg::VideoStatus(text) => {
            w.set_video_status(text.into());
            w.set_video_frame(Image::default());
        }
        UiMsg::Frame(f) => {
            // Um quadro pode chegar logo depois de a página ou o painel fechar.
            if w.get_view() == "video" || (w.get_clips() && w.get_panel_open()) {
                w.set_video_status(Default::default());
                w.set_video_frame(Image::from_rgb8(f.picture.clone()));
            }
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
    let library = Rc::new(Library::default());
    let shortcuts = Rc::new(VecModel::default());
    win.set_library(ModelRc::from(library.clone()));
    win.set_shortcuts(ModelRc::from(shortcuts.clone()));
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
    on!(on_set_autoplay, |v| Cmd::SetAutoplay(v));
    on!(on_set_clips, |v| Cmd::SetClips(v));
    on!(on_panel_changed, |v| Cmd::Panel(v));
    on!(on_set_soloist, |v| Cmd::SetSoloist(v));
    on!(on_soloist_key, |k| Cmd::SoloistKey(k.into()));
    on!(on_set_startup, |v| Cmd::SetStartup(v));
    on!(on_set_discord, |v| Cmd::SetDiscord(v));
    on!(on_set_normalisation, |v| Cmd::SetNormalisation(v));
    on!(on_set_substitute, |v| Cmd::SetSubstitute(v));
    on!(on_sort_by, |c| Cmd::Sort(c));
    on!(on_wheel, |d| Cmd::VolumeStep(d));
    on!(on_set_device, |id| Cmd::SetDevice(id.into()));
    on!(on_login, | | Cmd::Login);
    on!(on_cancel_login, | | Cmd::CancelLogin);

    let t = tx.clone();
    win.on_go(move |id| {
        if let Some(p) = Page::from_nav(&id) {
            let _ = t.send(Cmd::Nav(p));
        }
    });
    win.on_filter_themes(|f| {
        with(|ui| {
            *ui.filter.borrow_mut() = f.trim().into();
            fill_themes(ui);
        });
    });
    let t = tx.clone();
    win.on_row_action(move |i, a| {
        if let Some(what) = a.strip_prefix("copy-") {
            with(|ui| {
                let Some(track) = ui.rows.tracks.borrow().get(i as usize).cloned() else { return };
                let text = match what {
                    "link" => crate::ext::web_link(&track.uri).unwrap_or_default(),
                    _ => format!("{} - {}", track.name, track.artist_line()),
                };
                ui.win.invoke_copy(text.into());
                let _ = ui.tx.send(Cmd::Toast("Copiado".into()));
            });
            return;
        }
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
            "sleep" => Cmd::Sleep,
            "lyrics" => Cmd::Nav(Page::Lyrics),
            "queue" => Cmd::Nav(Page::Queue),
            "video" => Cmd::Nav(Page::Video),
            "radio" => Cmd::Radio,
            "solo-forget" => Cmd::SoloistForget,
            "solo-page" => match crate::guard::open_url(crate::soloist::KEY_PAGE) {
                Ok(()) => return,
                Err(e) => Cmd::Toast(format!("Não abri o navegador: {e}")),
            },
            "fetch-themes" => Cmd::FetchThemes,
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
            library,
            shortcuts,
            playlists: RefCell::default(),
            plugins: RefCell::default(),
            themes: RefCell::default(),
            filter: RefCell::default(),
            next_url: RefCell::default(),
            now_color: Cell::new(None),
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

/// A janela só existe depois que o laço de eventos começa, então espera um instante.
pub fn icons() {
    #[cfg(windows)]
    for ms in [0, 300, 1500] {
        Timer::single_shot(Duration::from_millis(ms), crate::win::set_icons);
    }
}

/// Junto com o Windows, o app espera na barra de tarefas, sem cobrir a tela.
pub fn minimize() {
    with(|ui| ui.win.window().set_minimized(true));
}

/// Libera janelas e imagens antes de a thread terminar.
pub fn teardown() {
    UI.with(|u| u.borrow_mut().take());
}
