//! Áudio local pela librespot: login, sessão e player.

use crate::{api::DONE_HTML, model::format_ms};
use anyhow::{Context, Result, anyhow};
use librespot_core::{
    SpotifyUri, authentication::Credentials, cache::Cache, config::SessionConfig, session::Session,
};
use librespot_metadata::{Artist, Metadata, Playlist};
use librespot_oauth::OAuthClientBuilder;
use librespot_playback::{
    audio_backend,
    config::{AudioFormat, Bitrate, PlayerConfig},
    mixer::{self, Mixer, MixerConfig},
    player::{Player, PlayerEvent},
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// A librespot só informa a recusa da chave de áudio no log, então o logger marca aqui.
static KEY_REFUSED: AtomicBool = AtomicBool::new(false);

pub fn take_key_refused() -> bool {
    KEY_REFUSED.swap(false, Ordering::Relaxed)
}

struct Logger(env_logger::Logger);

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        self.0.enabled(m)
    }
    fn log(&self, r: &log::Record) {
        if r.level() == log::Level::Error
            && r.target().starts_with("librespot_core::audio_key")
            && r.args().to_string().contains("error audio key")
        {
            KEY_REFUSED.store(true, Ordering::Relaxed);
        }
        self.0.log(r);
    }
    fn flush(&self) {
        self.0.flush();
    }
}

pub fn init_logging() {
    let env = env_logger::Env::default().default_filter_or("warn");
    let inner = env_logger::Builder::from_env(env).build();
    let level = inner.filter().max(log::LevelFilter::Error);
    if log::set_boxed_logger(Box::new(Logger(inner))).is_ok() {
        log::set_max_level(level);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    RequestId(u64),
    Playing(u32),
    Paused(u32),
    Loading,
    Ended(u64),
    Unavailable(u64),
    PreloadNext,
    /// O player morreu (sem dispositivo de áudio, por exemplo).
    Died,
}

pub struct Local {
    session: Session,
    player: Arc<Player>,
    mixer: Arc<dyn Mixer>,
}

pub fn has_credentials(dir: &Path) -> bool {
    cache(dir).is_ok_and(|c| c.credentials().is_some())
}

pub fn forget(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir.join("player"));
}

fn cache(dir: &Path) -> Result<Cache> {
    // Só credenciais: o áudio não é guardado em disco.
    Ok(Cache::new(Some(dir.join("player")), None, None, None)?)
}

async fn open_session(dir: &Path) -> Result<Session> {
    let cache = cache(dir)?;
    let creds = cache.credentials().context("falta autorizar o player")?;
    let s = Session::new(SessionConfig::default(), Some(cache));
    tokio::time::timeout(Duration::from_secs(25), s.connect(creds, true))
        .await
        .map_err(|_| anyhow!("o Spotify demorou demais para responder"))??;
    Ok(s)
}

/// Desde agosto de 2026 o login5 recusa sessões abertas direto com o token OAuth.
/// O token serve só para obter credenciais reutilizáveis, e a sessão usada para
/// tocar é aberta com elas (o mesmo caminho do exemplo `get_creds` da librespot).
pub async fn authorize(dir: &Path) -> Result<()> {
    let id = SessionConfig::default().client_id;
    let token = tokio::task::spawn_blocking(move || {
        OAuthClientBuilder::new(&id, crate::api::REDIRECT_URI, vec!["streaming"])
            .open_in_browser()
            .with_custom_message(DONE_HTML)
            .build()?
            .get_access_token()
    })
    .await??;
    let s = Session::new(SessionConfig::default(), Some(cache(dir)?));
    s.connect(Credentials::with_access_token(token.access_token), true)
        .await?;
    s.shutdown();
    Ok(())
}

impl Local {
    pub async fn connect(
        dir: &Path,
        bitrate: u16,
        normalisation: bool,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> Result<Local> {
        let session = open_session(dir).await?;
        let mixer = mixer::find(None).context("mixer")?(MixerConfig::default())?;
        let backend = audio_backend::find(None).context("saída de áudio")?;
        let config = PlayerConfig {
            bitrate: match bitrate {
                96 => Bitrate::Bitrate96,
                160 => Bitrate::Bitrate160,
                _ => Bitrate::Bitrate320,
            },
            normalisation,
            ..Default::default()
        };
        let player = Player::new(config, session.clone(), mixer.get_soft_volume(), move || {
            backend(None, AudioFormat::default())
        });
        let mut events = player.get_player_event_channel();
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                let e = match e {
                    PlayerEvent::PlayRequestIdChanged { play_request_id } => Event::RequestId(play_request_id),
                    PlayerEvent::Playing { position_ms, .. }
                    | PlayerEvent::PositionCorrection { position_ms, .. } => Event::Playing(position_ms),
                    PlayerEvent::Paused { position_ms, .. } => Event::Paused(position_ms),
                    PlayerEvent::Loading { position_ms, .. } => {
                        log::debug!("carregando em {}", format_ms(position_ms));
                        Event::Loading
                    }
                    PlayerEvent::EndOfTrack { play_request_id, .. } => Event::Ended(play_request_id),
                    PlayerEvent::Unavailable { play_request_id, .. } => Event::Unavailable(play_request_id),
                    PlayerEvent::TimeToPreloadNextTrack { .. } => Event::PreloadNext,
                    _ => continue,
                };
                on_event(e);
            }
            on_event(Event::Died);
        });
        Ok(Local { session, player, mixer })
    }

    pub fn session(&self) -> Session {
        self.session.clone()
    }

    pub fn is_dead(&self) -> bool {
        self.session.is_invalid() || self.player.is_invalid()
    }

    pub fn load(&self, uri: &str, position_ms: u32) -> Result<()> {
        self.player.load(SpotifyUri::from_uri(uri)?, true, position_ms);
        Ok(())
    }

    pub fn preload(&self, uri: &str) {
        if let Ok(u) = SpotifyUri::from_uri(uri) {
            self.player.preload(u);
        }
    }

    pub fn play(&self) {
        self.player.play();
    }
    pub fn pause(&self) {
        self.player.pause();
    }
    pub fn stop(&self) {
        self.player.stop();
    }
    pub fn seek(&self, ms: u32) {
        self.player.seek(ms);
    }
    pub fn volume(&self, v: f32) {
        self.mixer.set_volume((v.clamp(0.0, 1.0) * u16::MAX as f32) as u16);
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        self.session.shutdown();
    }
}

// Dados que a Web API não entrega mais e o protocolo do cliente ainda entrega.

fn track_ids<'a>(uris: impl Iterator<Item = &'a SpotifyUri>, max: usize) -> Vec<String> {
    uris.filter(|u| matches!(u, SpotifyUri::Track { .. }))
        .take(max)
        .map(|u| u.to_id())
        .collect()
}

/// Playlists feitas pelo próprio Spotify respondem 404 na Web API.
pub async fn playlist(session: &Session, id: &str) -> Result<(String, Vec<String>)> {
    let p = Playlist::get(session, &SpotifyUri::from_uri(&format!("spotify:playlist:{id}"))?).await?;
    Ok((p.name().to_string(), track_ids(p.tracks(), 500)))
}

pub async fn artist_top(session: &Session, id: &str) -> Result<Vec<String>> {
    let a = Artist::get(session, &SpotifyUri::from_uri(&format!("spotify:artist:{id}"))?).await?;
    let top = a.top_tracks.for_country(&session.country());
    Ok(track_ids(top.iter(), 20))
}

/// Playlist de rádio baseada numa faixa.
pub async fn radio(session: &Session, uri: &str) -> Result<String> {
    let raw = session.spclient().get_radio_for_track(&SpotifyUri::from_uri(uri)?).await?;
    let v: serde_json::Value = serde_json::from_slice(&raw)?;
    v["mediaItems"][0]["uri"]
        .as_str()
        .map(String::from)
        .context("o Spotify não montou uma rádio para esta faixa")
}
