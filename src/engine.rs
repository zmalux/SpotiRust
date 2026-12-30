//! Áudio local pela librespot: login, sessão e player.

use crate::{guard, model::format_ms};
use anyhow::{Context, Result, anyhow};
use librespot_core::{
    SpotifyUri, authentication::Credentials, config::SessionConfig,
    session::Session,
};
use librespot_protocol::authentication::AuthenticationType;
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

const REDIRECT_URI: &str = "http://127.0.0.1:8898/login";
const DONE_HTML: &str = "<!doctype html><meta charset=utf-8><title>SpotiRust</title>\
<body style='font:18px system-ui;background:#141416;color:#f4f1ec;padding:4em'>\
<h1>Pronto</h1><p>Pode fechar esta aba e voltar ao SpotiRust.</p>";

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
    credentials(dir).is_some()
}

pub fn forget(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir.join("player"));
}

fn credentials(dir: &Path) -> Option<Credentials> {
    let old = dir.join("player").join("credentials.json");
    if let Ok(raw) = std::fs::read(&old) {
        // As primeiras versões guardavam a credencial sem cifra.
        let c: Credentials = serde_json::from_slice(&raw).ok()?;
        match save_credentials(dir, &c) {
            Ok(()) => drop(std::fs::remove_file(&old)),
            Err(e) => log::warn!("credencial: {e:#}"),
        }
        return Some(c);
    }
    let raw = std::fs::read(dir.join("player").join("credentials.dat")).ok()?;
    match guard::unseal(&raw) {
        Ok(v) => serde_json::from_slice(&v).ok(),
        Err(e) => {
            log::warn!("credencial: {e:#}");
            None
        }
    }
}

fn save_credentials(dir: &Path, c: &Credentials) -> Result<()> {
    let data = guard::seal(&serde_json::to_vec(c)?)?;
    crate::config::write_private(&dir.join("player").join("credentials.dat"), &data)
}

/// Guarda a credencial reutilizável que o Spotify devolveu ao abrir a sessão.
fn keep_credentials(dir: &Path, s: &Session) -> Result<()> {
    let c = Credentials {
        username: Some(s.username()),
        auth_type: AuthenticationType::AUTHENTICATION_STORED_SPOTIFY_CREDENTIALS,
        auth_data: s.auth_data(),
    };
    if credentials(dir).as_ref() != Some(&c) {
        save_credentials(dir, &c)?;
    }
    Ok(())
}

async fn open_session(dir: &Path) -> Result<Session> {
    let creds = credentials(dir).context("falta autorizar o player")?;
    // Sem o cache da librespot: a credencial dela iria para o disco sem cifra.
    let s = Session::new(SessionConfig::default(), None);
    tokio::time::timeout(Duration::from_secs(25), s.connect(creds, false))
        .await
        .map_err(|_| anyhow!("o Spotify demorou demais para responder"))??;
    keep_credentials(dir, &s)?;
    Ok(s)
}

/// Desde agosto de 2026 o login5 recusa sessões abertas direto com o token OAuth.
/// O token serve só para obter credenciais reutilizáveis, e a sessão usada para
/// tocar é aberta com elas (o mesmo caminho do exemplo `get_creds` da librespot).
pub async fn authorize(dir: &Path) -> Result<()> {
    let id = SessionConfig::default().client_id;
    let token = tokio::task::spawn_blocking(move || {
        OAuthClientBuilder::new(&id, REDIRECT_URI, vec!["streaming"])
            .open_in_browser()
            .with_custom_message(DONE_HTML)
            .build()?
            .get_access_token()
    })
    .await??;
    let s = Session::new(SessionConfig::default(), None);
    s.connect(Credentials::with_access_token(token.access_token), false)
        .await?;
    keep_credentials(dir, &s)?;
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

/// Playlist de rádio baseada numa faixa.
pub async fn radio(session: &Session, uri: &str) -> Result<String> {
    let raw = session.spclient().get_radio_for_track(&SpotifyUri::from_uri(uri)?).await?;
    let v: serde_json::Value = serde_json::from_slice(&raw)?;
    v["mediaItems"][0]["uri"]
        .as_str()
        .map(String::from)
        .context("o Spotify não montou uma rádio para esta faixa")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_credentials_are_sealed_and_removed() {
        let dir = std::env::temp_dir().join(format!("spotirust-cred-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("player")).unwrap();
        let c = Credentials {
            username: Some("ana".into()),
            auth_type: AuthenticationType::AUTHENTICATION_STORED_SPOTIFY_CREDENTIALS,
            auth_data: vec![1, 2, 3],
        };
        let old = dir.join("player/credentials.json");
        std::fs::write(&old, serde_json::to_vec(&c).unwrap()).unwrap();
        assert_eq!(credentials(&dir), Some(c.clone()));
        assert!(!old.exists() && dir.join("player/credentials.dat").exists());
        assert_eq!(credentials(&dir), Some(c));
        forget(&dir);
        assert!(!has_credentials(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }
}
