//! Plugins portados do Spicetify.
//!
//! Os originais são JavaScript que manipula o DOM do cliente oficial, então não rodam
//! aqui. Cada um foi reescrito em Rust sobre os eventos do player.

use crate::model::Track;
use std::collections::BTreeMap;

pub struct Info {
    pub id: &'static str,
    pub name: &'static str,
    pub desc: &'static str,
    pub default_on: bool,
}

pub const CATALOG: &[Info] = &[
    Info { id: "trashbin", name: "Trashbin", desc: "Manda músicas e artistas para a lixeira e pula sempre que aparecerem.", default_on: true },
    Info { id: "loopy", name: "Loopy Loop", desc: "Repete um trecho entre os pontos A e B da música.", default_on: true },
    Info { id: "bookmark", name: "Bookmark", desc: "Salva a música com o ponto exato em que ela estava.", default_on: true },
    Info { id: "keyboard", name: "Keyboard Shortcut", desc: "Atalhos no estilo Vim: j/k, gg, G, /, m, H/L e Ctrl+setas.", default_on: true },
    Info { id: "lyrics", name: "Lyrics Plus", desc: "Letra sincronizada do Spotify e, se faltar, do LRCLIB (envia título e artista ao lrclib.net).", default_on: true },
    Info { id: "popup-lyrics", name: "Pop-up Lyrics", desc: "Janela pequena com a letra, sempre por cima das outras.", default_on: false },
    Info { id: "new-releases", name: "New Releases", desc: "Lançamentos recentes dos artistas que você segue.", default_on: true },
    Info { id: "sleep-timer", name: "Sleep Timer", desc: "A lua no player para a música em 15, 30 ou 60 minutos, ou no fim da faixa.", default_on: true },
    Info { id: "dynamic-theme", name: "Dynamic Theme", desc: "A cor de destaque acompanha a capa da música que está tocando.", default_on: false },
    Info { id: "sort-play", name: "Sort Play", desc: "Clique em Título, Álbum ou Duração para ordenar a lista e tocar nessa ordem.", default_on: true },
    Info { id: "playlist-stats", name: "Playlist Stats", desc: "Mostra quantas músicas a lista tem e quanto tempo dura.", default_on: true },
    Info { id: "volume-percentage", name: "Volume Percentage", desc: "Mostra o volume em porcentagem. A roda do mouse sobre a barra muda de 5 em 5.", default_on: true },
    Info { id: "skip-explicit", name: "Auto Skip Explicit", desc: "Pula músicas marcadas como explícitas.", default_on: false },
    Info { id: "webnowplaying", name: "WebNowPlaying", desc: "Envia a música atual ao Rainmeter (ws://localhost:8974) e aceita comandos dele.", default_on: false },
];

pub fn default_on(id: &str) -> bool {
    CATALOG.iter().any(|p| p.id == id && p.default_on)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Explicit,
    Trashed,
}

/// Decide se a faixa que vai começar deve ser pulada.
pub fn skip_reason(
    t: &Track,
    skip_explicit: bool,
    trash: Option<&BTreeMap<String, String>>,
) -> Option<SkipReason> {
    if let Some(trash) = trash
        && (trash.contains_key(&t.uri) || t.artists.iter().any(|a| trash.contains_key(&a.uri)))
    {
        return Some(SkipReason::Trashed);
    }
    (skip_explicit && t.explicit).then_some(SkipReason::Explicit)
}

/// Loopy Loop: repetição entre dois pontos.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Loop {
    pub a: Option<u32>,
    pub b: Option<u32>,
}

impl Loop {
    pub fn set_a(&mut self, ms: u32) {
        self.a = Some(ms);
        if self.b.is_some_and(|b| b <= ms) {
            self.b = None;
        }
    }

    pub fn set_b(&mut self, ms: u32) {
        self.b = Some(ms);
        if self.a.is_some_and(|a| a >= ms) {
            self.a = None;
        }
    }

    /// Posição para onde voltar, se o ponto B já passou.
    pub fn seek_back(&self, pos: u32) -> Option<u32> {
        self.b.filter(|b| pos >= *b).map(|_| self.a.unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ArtistRef;

    #[test]
    fn skips_trashed_and_explicit() {
        let t = Track {
            uri: "spotify:track:1".into(),
            explicit: true,
            artists: vec![ArtistRef { name: "A".into(), uri: "spotify:artist:9".into() }],
            ..Default::default()
        };
        let mut bin = BTreeMap::new();
        assert_eq!(skip_reason(&t, false, Some(&bin)), None);
        assert_eq!(skip_reason(&t, true, Some(&bin)), Some(SkipReason::Explicit));
        bin.insert("spotify:artist:9".into(), "A".into());
        assert_eq!(skip_reason(&t, false, Some(&bin)), Some(SkipReason::Trashed));
        assert_eq!(skip_reason(&t, false, None), None);
    }

    #[test]
    fn loop_points() {
        let mut l = Loop::default();
        assert_eq!(l.seek_back(5), None);
        l.set_a(1000);
        l.set_b(3000);
        assert_eq!(l.seek_back(2999), None);
        assert_eq!(l.seek_back(3000), Some(1000));
        l.set_a(4000);
        assert_eq!(l.b, None);
        l.set_b(2000);
        assert_eq!((l.a, l.seek_back(2000)), (None, Some(0)));
    }
}
