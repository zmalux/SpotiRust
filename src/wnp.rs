//! WebNowPlaying: publica a faixa atual para o Rainmeter e recebe comandos.
//! Implementa a revisão 1 do protocolo e o modo legado, como o plugin original.

use futures_util::{SinkExt, StreamExt};
use std::{collections::HashMap, time::Duration};
use tokio::sync::watch;
use tokio_tungstenite::{connect_async, tungstenite::Message};

pub const URL: &str = "ws://localhost:8974";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub playing: bool,
    pub has_track: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: String,
    pub duration_s: u32,
    pub position_s: u32,
    pub volume: u32,
    pub liked: bool,
    /// 0 desligado, 1 uma faixa, 2 todas.
    pub repeat: u8,
    pub shuffle: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    PlayPause,
    Next,
    Previous,
    /// Fração de 0 a 1.
    Seek(f32),
    /// Fração de 0 a 1.
    Volume(f32),
    Repeat,
    Shuffle,
    Like,
    SetLike(bool),
}

fn clock(s: u32) -> String {
    crate::model::format_ms(s * 1000)
}

fn fields(s: &Status, legacy: bool) -> Vec<(&'static str, String)> {
    let state = match (s.has_track, s.playing, legacy) {
        (false, _, true) => "0",
        (_, true, true) => "1",
        (_, _, true) => "2",
        (false, _, _) => "STOPPED",
        (_, true, _) => "PLAYING",
        _ => "PAUSED",
    };
    let repeat = match (s.repeat, legacy) {
        (r, true) => r.to_string(),
        (1, _) => "ONE".into(),
        (2, _) => "ALL".into(),
        _ => "NONE".into(),
    };
    let shuffle = if legacy { (s.shuffle as u8).to_string() } else { s.shuffle.to_string() };
    vec![
        ("PLAYER", "Spotify Desktop".into()),
        ("STATE", state.into()),
        ("TITLE", s.title.clone()),
        ("ARTIST", s.artist.clone()),
        ("ALBUM", s.album.clone()),
        ("COVER", s.cover.clone()),
        ("DURATION", clock(s.duration_s)),
        ("POSITION", clock(s.position_s)),
        ("VOLUME", s.volume.to_string()),
        ("RATING", if s.liked { "5" } else { "0" }.into()),
        ("REPEAT", repeat),
        ("SHUFFLE", shuffle),
    ]
}

fn parse(msg: &str) -> Option<Command> {
    let up = msg.trim().to_uppercase();
    let (cmd, data) = up.split_once(' ').unwrap_or((&up, ""));
    let num = |s: &str| s.trim().replace(',', ".").parse::<f32>().ok().filter(|n| n.is_finite());
    Some(match cmd {
        "PLAYPAUSE" | "TOGGLE_PLAYING" => Command::PlayPause,
        "NEXT" => Command::Next,
        "PREVIOUS" => Command::Previous,
        // Legado: "SetPosition 34:SetProgress 0,1008:"; revisão 1: "SET_POSITION 34:0,1008".
        "SETPOSITION" | "SET_POSITION" => {
            let p = data.split(':').nth(1)?;
            Command::Seek(num(p.trim().trim_start_matches("SETPROGRESS"))?.clamp(0.0, 1.0))
        }
        "SETVOLUME" | "SET_VOLUME" => Command::Volume((num(data)? / 100.0).clamp(0.0, 1.0)),
        "REPEAT" | "TOGGLE_REPEAT" => Command::Repeat,
        "SHUFFLE" | "TOGGLE_SHUFFLE" => Command::Shuffle,
        "TOGGLETHUMBSUP" | "TOGGLE_THUMBS_UP" => Command::Like,
        "RATING" | "SET_RATING" => Command::SetLike(num(data)? >= 3.0),
        _ => return None,
    })
}

/// Roda até a tarefa ser abortada, reconectando quando o Rainmeter some.
pub async fn run(url: String, status: watch::Receiver<Status>, on_cmd: impl Fn(Command)) {
    let mut wait = 1;
    loop {
        if let Ok((ws, _)) = connect_async(&url).await {
            wait = 1;
            serve(ws, status.clone(), &on_cmd).await;
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(60);
    }
}

async fn serve<S>(ws: S, status: watch::Receiver<Status>, on_cmd: &impl Fn(Command))
where
    S: futures_util::Sink<Message>
        + futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let (mut out, mut inp) = ws.split();
    let mut legacy: Option<bool> = None;
    let mut sent: HashMap<&str, String> = HashMap::new();
    let started = tokio::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            m = inp.next() => match m {
                Some(Ok(Message::Text(t))) => if legacy.is_none() {
                    legacy = Some(!t.starts_with("ADAPTER_VERSION "));
                } else if let Some(c) = parse(&t) {
                    on_cmd(c);
                },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            _ = tick.tick() => {
                // Sem apresentação em 1 s, é uma versão antiga do plugin do Rainmeter.
                if legacy.is_none() && started.elapsed() >= Duration::from_secs(1) {
                    legacy = Some(true);
                }
                let Some(legacy) = legacy else { continue };
                let now = status.borrow().clone();
                for (k, v) in fields(&now, legacy) {
                    if sent.get(k) != Some(&v) {
                        let sep = if legacy { ':' } else { ' ' };
                        if out.send(Message::text(format!("{k}{sep}{v}"))).await.is_err() {
                            return;
                        }
                        sent.insert(k, v);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_protocols() {
        assert_eq!(parse("TOGGLE_PLAYING"), Some(Command::PlayPause));
        assert_eq!(parse("playpause"), Some(Command::PlayPause));
        assert_eq!(parse("SET_POSITION 34:0,25"), Some(Command::Seek(0.25)));
        assert_eq!(parse("SetPosition 34:SetProgress 0,25:"), Some(Command::Seek(0.25)));
        assert_eq!(parse("SET_VOLUME 150"), Some(Command::Volume(1.0)));
        assert_eq!(parse("SET_RATING 5"), Some(Command::SetLike(true)));
        assert_eq!(parse("SET_POSITION"), None);
        assert_eq!(parse(""), None);
    }

    #[tokio::test]
    async fn talks_to_an_adapter() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", l.local_addr().unwrap());
        let (tx, rx) = watch::channel(Status { has_track: true, playing: true, title: "Maré".into(), ..Default::default() });
        let (ctx, mut crx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run(url, rx, move |c| {
            let _ = ctx.send(c);
        }));
        let (s, _) = l.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
        ws.send(Message::text("ADAPTER_VERSION 1.0.0;WNPRLIB_REVISION 1")).await.unwrap();
        let mut got = vec![];
        while got.len() < 12 {
            got.push(ws.next().await.unwrap().unwrap().into_text().unwrap().to_string());
        }
        assert!(got.contains(&"STATE PLAYING".to_string()) && got.contains(&"TITLE Maré".to_string()));
        // Só o que mudou é reenviado.
        tx.send_modify(|s| s.playing = false);
        assert_eq!(ws.next().await.unwrap().unwrap().into_text().unwrap().as_str(), "STATE PAUSED");
        ws.send(Message::text("NEXT")).await.unwrap();
        assert_eq!(crx.recv().await, Some(Command::Next));
        task.abort();
    }
}
