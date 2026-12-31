//! Preferências, favoritos e lixeira, salvos em JSON na pasta de configuração.

use crate::model::Track;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bookmark {
    pub track: Track,
    pub position_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: String,
    pub volume: f32,
    pub bitrate: u16,
    pub normalisation: bool,
    /// Toca pelo YouTube o que o Spotify recusar.
    pub substitute: bool,
    /// No fim da fila, continua com músicas parecidas.
    pub autoplay: bool,
    /// Toca o Spotify pelo Soloist, o player oficial sem janela.
    pub soloist: bool,
    /// Mostra no Discord a música que está tocando.
    pub discord: bool,
    /// Mostra o clipe no painel da música quando houver.
    pub clips: bool,
    /// Quando o Spotify recusou o áudio pela última vez, em segundos desde 1970.
    pub refused_at: u64,
    pub plugins: BTreeMap<String, bool>,
    pub bookmarks: Vec<Bookmark>,
    /// uri -> nome, para a tela da lixeira não precisar consultar a API.
    pub trash: BTreeMap<String, String>,
    /// Curtidas do YouTube e do SoundCloud, que não cabem na conta do Spotify.
    pub external: Vec<Track>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            theme: crate::theme::DEFAULT_THEME.into(),
            volume: 0.6,
            bitrate: 320,
            normalisation: true,
            substitute: true,
            autoplay: true,
            soloist: false,
            discord: true,
            clips: true,
            refused_at: 0,
            plugins: BTreeMap::new(),
            bookmarks: vec![],
            trash: BTreeMap::new(),
            external: vec![],
        }
    }
}

/// `SPOTIRUST_HOME` permite uma instalação portátil ou um perfil de teste.
pub fn home() -> PathBuf {
    if let Some(p) = std::env::var_os("SPOTIRUST_HOME") {
        return p.into();
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
    };
    base.unwrap_or_else(|| ".".into()).join("SpotiRust")
}

/// Grava num arquivo temporário e renomeia, para uma queda não corromper o original.
/// No Unix o arquivo só pode ser lido pelo dono, porque guarda dados da conta.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(&tmp)?.write_all(data)?;
    std::fs::rename(&tmp, path).with_context(|| format!("gravar {}", path.display()))
}

impl Config {
    pub fn load(dir: &Path) -> Config {
        let path = dir.join("config.json");
        let Ok(raw) = std::fs::read(&path) else {
            return Config::default();
        };
        serde_json::from_slice(&raw).unwrap_or_else(|e| {
            log::error!("config.json inválido ({e}); cópia guardada em config.broken.json");
            let _ = std::fs::rename(&path, dir.join("config.broken.json"));
            Config::default()
        })
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        write_private(&dir.join("config.json"), &serde_json::to_vec_pretty(self)?)
    }

    pub fn plugin_on(&self, id: &str) -> bool {
        self.plugins
            .get(id)
            .copied()
            .unwrap_or_else(|| crate::plugins::default_on(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_broken_file() {
        let dir = std::env::temp_dir().join(format!("spotirust-cfg-{}", std::process::id()));
        let mut c = Config::default();
        c.trash.insert("spotify:track:x".into(), "X".into());
        c.save(&dir).unwrap();
        assert_eq!(Config::load(&dir), c);
        std::fs::write(dir.join("config.json"), "{oops").unwrap();
        assert_eq!(Config::load(&dir), Config::default());
        assert!(dir.join("config.broken.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
