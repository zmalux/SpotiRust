//! Letras: primeiro as do Spotify, depois o LRCLIB, como no lyrics-plus.

use crate::model::{Track, split_uri};
use anyhow::{Context, Result};
use librespot_core::{SpotifyId, session::Session};
use librespot_metadata::lyrics::{Lyrics as SpLyrics, SyncType};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lyrics {
    /// Início em ms e texto. Sem sincronia, todos os inícios são zero.
    pub lines: Vec<(u32, String)>,
    pub synced: bool,
    pub source: &'static str,
}

impl Lyrics {
    /// Índice da linha cantada em `pos`.
    pub fn line_at(&self, pos: u32) -> Option<usize> {
        if !self.synced {
            return None;
        }
        self.lines.partition_point(|(t, _)| *t <= pos).checked_sub(1)
    }
}

/// Aceita várias marcas na mesma linha: `[00:10.00][01:10.00]Refrão`.
pub fn parse_lrc(src: &str) -> Vec<(u32, String)> {
    let mut out = vec![];
    for line in src.lines() {
        let mut rest = line.trim();
        let mut stamps = vec![];
        while let Some((tag, tail)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            let Some(ms) = parse_stamp(tag) else { break };
            stamps.push(ms);
            rest = tail.trim_start();
        }
        out.extend(stamps.into_iter().map(|s| (s, rest.to_string())));
    }
    out.sort_by_key(|(t, _)| *t);
    out
}

fn parse_stamp(tag: &str) -> Option<u32> {
    let (m, s) = tag.split_once(':')?;
    let secs: f64 = s.parse().ok()?;
    (0.0..60.0)
        .contains(&secs)
        .then_some(())
        .and(m.parse::<u32>().ok()?.checked_mul(60_000)?.checked_add((secs * 1000.0).round() as u32))
}

async fn from_spotify(session: &Session, t: &Track) -> Result<Lyrics> {
    let (_, id) = split_uri(&t.uri).context("uri")?;
    let l = SpLyrics::get(session, &SpotifyId::from_base62(id)?).await?.lyrics;
    Ok(Lyrics {
        synced: l.sync_type == SyncType::LineSynced,
        lines: l
            .lines
            .into_iter()
            .map(|l| (l.start_time_ms.parse().unwrap_or(0), l.words))
            .collect(),
        source: "Spotify",
    })
}

async fn from_lrclib(t: &Track) -> Result<Lyrics> {
    let secs = (t.duration_ms / 1000).to_string();
    let artist = t.artists.first().map(|a| a.name.as_str()).unwrap_or_default();
    let v: Value = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent(concat!("SpotiRust/", env!("CARGO_PKG_VERSION")))
        .build()?
        .get("https://lrclib.net/api/get")
        .query(&[
            ("track_name", t.name.as_str()),
            ("artist_name", artist),
            ("album_name", &t.album),
            ("duration", &secs),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    from_lrclib_json(&v).context("sem letra")
}

fn from_lrclib_json(v: &Value) -> Option<Lyrics> {
    if let Some(lines) = v["syncedLyrics"].as_str().map(parse_lrc).filter(|l| !l.is_empty()) {
        return Some(Lyrics { lines, synced: true, source: "LRCLIB" });
    }
    let plain = v["plainLyrics"].as_str().filter(|p| !p.trim().is_empty())?;
    Some(Lyrics {
        lines: plain.lines().map(|l| (0, l.to_string())).collect(),
        synced: false,
        source: "LRCLIB",
    })
}

pub async fn fetch(session: Option<Session>, t: &Track) -> Option<Lyrics> {
    if let Some(s) = session {
        match from_spotify(&s, t).await {
            Ok(l) if !l.lines.is_empty() => return Some(l),
            Ok(_) => {}
            Err(e) => log::info!("sem letra no Spotify: {e}"),
        }
    }
    from_lrclib(t).await.inspect_err(|e| log::info!("sem letra no LRCLIB: {e}")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lrc() {
        let l = parse_lrc("[ar:Alguém]\n[00:12.50]um\n[01:00.00][00:05.1] dois\nsem marca\n[00:99.0]ruim");
        assert_eq!(l, [(5100, "dois".into()), (12500, "um".into()), (60000, "dois".into())]);
    }

    #[test]
    fn finds_current_line() {
        let l = Lyrics { lines: vec![(1000, "a".into()), (2000, "b".into())], synced: true, source: "" };
        assert_eq!((l.line_at(0), l.line_at(1000), l.line_at(9999)), (None, Some(0), Some(1)));
        assert_eq!(Lyrics { synced: false, ..l }.line_at(1500), None);
    }

    #[test]
    fn prefers_synced_from_lrclib() {
        let v = serde_json::json!({"syncedLyrics": "[00:01.00]oi", "plainLyrics": "oi"});
        assert!(from_lrclib_json(&v).unwrap().synced);
        let v = serde_json::json!({"syncedLyrics": null, "plainLyrics": "oi\ntchau"});
        assert_eq!(from_lrclib_json(&v).unwrap().lines.len(), 2);
        assert!(from_lrclib_json(&serde_json::json!({"instrumental": true, "plainLyrics": null})).is_none());
    }
}
