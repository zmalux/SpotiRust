//! Tipos compartilhados entre a API, a fila, os plugins e a interface.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistRef {
    pub name: String,
    pub uri: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub uri: String,
    pub name: String,
    pub artists: Vec<ArtistRef>,
    pub album: String,
    pub album_uri: String,
    pub cover_small: String,
    pub cover_large: String,
    pub duration_ms: u32,
    pub explicit: bool,
}

/// As faixas circulam entre a fila, o controlador e a interface sem serem copiadas.
pub type TrackRef = Arc<Track>;

impl Track {
    pub fn artist_line(&self) -> String {
        self.artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Card {
    pub uri: String,
    pub title: String,
    pub subtitle: String,
    pub cover: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaylistRef {
    pub id: String,
    pub name: String,
    /// Só playlists próprias ou colaborativas aceitam novas faixas.
    pub writable: bool,
    pub cover: String,
    pub owner: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub active: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RemoteState {
    pub playing: bool,
    pub position_ms: u32,
    pub volume: Option<u8>,
    pub track: Option<Track>,
}

pub fn format_ms(ms: u32) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Resumo de uma lista: "12 músicas, 45 min".
pub fn stats(t: &[TrackRef]) -> String {
    let min = t.iter().map(|t| t.duration_ms as u64).sum::<u64>() / 60_000;
    let n = match t.len() {
        0 => return String::new(),
        1 => "1 música".to_string(),
        n => format!("{n} músicas"),
    };
    if min >= 60 { format!("{n}, {} h {} min", min / 60, min % 60) } else { format!("{n}, {min} min") }
}

/// `spotify:album:ID` -> `("album", "ID")`
pub fn split_uri(uri: &str) -> Option<(&str, &str)> {
    let mut parts = uri.strip_prefix("spotify:")?.splitn(2, ':');
    Some((parts.next()?, parts.next().filter(|id| !id.is_empty())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time() {
        assert_eq!(format_ms(0), "0:00");
        assert_eq!(format_ms(61_999), "1:01");
        assert_eq!(format_ms(3_661_000), "1:01:01");
    }

    #[test]
    fn sums_a_list() {
        let t = |ms| Arc::new(Track { duration_ms: ms, ..Default::default() });
        assert_eq!(stats(&[]), "");
        assert_eq!(stats(&[t(120_000)]), "1 música, 2 min");
        assert_eq!(stats(&[t(3_600_000), t(300_000)]), "2 músicas, 1 h 5 min");
    }

    #[test]
    fn splits_uris() {
        assert_eq!(split_uri("spotify:album:abc"), Some(("album", "abc")));
        assert_eq!(split_uri("spotify:album:"), None);
        assert_eq!(split_uri("https://x"), None);
    }
}
