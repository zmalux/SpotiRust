//! Mostra no Discord a música que está tocando, pelo canal local do próprio Discord.
//!
//! O ID do aplicativo é de cada pessoa. Ele fica cifrado em `discord.dat`, nunca no
//! código, no config.json nem nos registros. Nenhum token ou segredo é usado.

use crate::{config, guard};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
};

const FILE: &str = "discord.dat";
/// O Discord aceita cinco trocas a cada vinte segundos.
const PACE: Duration = Duration::from_secs(4);
const RETRY: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Song {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: String,
    /// Início e fim, em milissegundos desde 1970: o Discord anima a barra sozinho.
    pub start: u64,
    pub end: u64,
}

impl Song {
    /// A posição oscila um pouco a cada leitura; só um pulo de verdade vale um novo envio.
    pub fn same(&self, o: &Song) -> bool {
        self.start.abs_diff(o.start) < 1500 && Song { start: 0, end: 0, ..self.clone() } == Song { start: 0, end: 0, ..o.clone() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status {
    /// Sem ID guardado.
    Off,
    Waiting,
    On,
    /// O Discord não reconhece o ID.
    BadId,
}

pub fn load_id(home: &Path) -> Option<String> {
    // Um ID posto à mão num arquivo de texto é cifrado, e o texto some.
    let plain = home.join("discord-id.txt");
    if let Ok(t) = std::fs::read_to_string(&plain) {
        match save_id(home, &t) {
            Ok(()) => drop(std::fs::remove_file(&plain)),
            Err(e) => log::warn!("discord-id.txt: {e:#}"),
        }
    }
    let raw = std::fs::read(home.join(FILE)).ok()?;
    let id = guard::unseal(&raw).ok().and_then(|v| String::from_utf8(v).ok())?;
    valid(&id).then_some(id)
}

pub fn save_id(home: &Path, id: &str) -> Result<()> {
    let id = id.trim();
    ensure!(valid(id), "o Application ID tem só números, de 17 a 20 dígitos");
    config::write_private(&home.join(FILE), &guard::seal(id.as_bytes())?)
}

pub fn forget(home: &Path) {
    let _ = std::fs::remove_file(home.join(FILE));
}

fn valid(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// Os textos do Discord vão de 2 a 128 caracteres.
fn text(s: &str) -> Option<String> {
    let s: String = s.trim().chars().take(128).collect();
    match s.chars().count() {
        0 => None,
        1 => Some(format!("{s}\u{2800}")),
        _ => Some(s),
    }
}

fn activity(s: &Song) -> Value {
    let mut a = json!({"type": 2, "details": text(&s.title), "state": text(&s.artist), "instance": false});
    if s.end > s.start {
        a["timestamps"] = json!({"start": s.start, "end": s.end});
    }
    if s.cover.starts_with("https://") && s.cover.len() <= 256 {
        a["assets"] = json!({"large_image": s.cover});
        if let Some(t) = text(&s.album) {
            a["assets"]["large_text"] = t.into();
        }
    }
    a
}

fn command(song: Option<&Song>, n: u64) -> Value {
    json!({"cmd": "SET_ACTIVITY", "nonce": n.to_string(), "args": {"pid": std::process::id(), "activity": song.map(activity)}})
}

async fn write(s: &mut (impl AsyncWrite + Unpin), op: u32, v: &Value) -> Result<()> {
    let body = v.to_string();
    let mut b = Vec::with_capacity(8 + body.len());
    b.extend_from_slice(&op.to_le_bytes());
    b.extend_from_slice(&(body.len() as u32).to_le_bytes());
    b.extend_from_slice(body.as_bytes());
    s.write_all(&b).await?;
    Ok(s.flush().await?)
}

async fn read(s: &mut (impl AsyncRead + Unpin)) -> Result<(u32, Value)> {
    let (op, len) = (s.read_u32_le().await?, s.read_u32_le().await?);
    ensure!(len <= 1 << 20, "resposta grande demais");
    let mut b = vec![0; len as usize];
    s.read_exact(&mut b).await?;
    Ok((op, serde_json::from_slice(&b)?))
}

#[cfg(windows)]
async fn connect() -> Option<impl AsyncRead + AsyncWrite + Unpin + Send> {
    (0..10).find_map(|n| tokio::net::windows::named_pipe::ClientOptions::new().open(format!(r"\\.\pipe\discord-ipc-{n}")).ok())
}

#[cfg(unix)]
async fn connect() -> Option<impl AsyncRead + AsyncWrite + Unpin + Send> {
    let dir = ["XDG_RUNTIME_DIR", "TMPDIR"].iter().find_map(std::env::var_os).unwrap_or_else(|| "/tmp".into());
    for n in 0..10 {
        if let Ok(s) = tokio::net::UnixStream::connect(Path::new(&dir).join(format!("discord-ipc-{n}"))).await {
            return Some(s);
        }
    }
    None
}

/// Roda até a tarefa ser abortada. Fechar o canal faz o Discord apagar a atividade.
pub async fn run(id: String, mut song: watch::Receiver<Option<Song>>, on: impl Fn(Status)) {
    loop {
        on(Status::Waiting);
        if let Some(s) = connect().await {
            match serve(s, &id, &mut song, &on).await {
                Ok(()) => return,
                Err(e) if e.is::<Refused>() => return on(Status::BadId),
                Err(e) => log::info!("Discord: {e:#}"),
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

#[derive(Debug)]
struct Refused;
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("ID recusado")
    }
}
impl std::error::Error for Refused {}

async fn serve<S>(s: S, id: &str, song: &mut watch::Receiver<Option<Song>>, on: &impl Fn(Status)) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (mut r, mut w) = tokio::io::split(s);
    write(&mut w, 0, &json!({"v": 1, "client_id": id})).await?;
    let (op, v) = tokio::time::timeout(Duration::from_secs(10), read(&mut r)).await.context("o Discord não respondeu")??;
    if op == 2 {
        // 4000 é ID desconhecido; os outros códigos podem passar com o tempo.
        if v["code"] == 4000 {
            bail!(Refused);
        }
        bail!("fechou com o código {}", v["code"]);
    }
    on(Status::On);
    let reads = async {
        loop {
            let (op, v) = read(&mut r).await?;
            match op {
                2 => return Err::<(), _>(anyhow::anyhow!("o Discord fechou o canal")),
                1 if v["evt"] == "ERROR" => log::warn!("Discord: atividade recusada, código {}", v["data"]["code"]),
                _ => {}
            }
        }
    };
    let writes = async {
        let mut n = 0;
        let mut shown: Option<Song> = None;
        loop {
            let now = song.borrow_and_update().clone();
            let same = match (&shown, &now) {
                (Some(a), Some(b)) => a.same(b),
                (a, b) => a.is_none() && b.is_none(),
            };
            if !same {
                n += 1;
                write(&mut w, 1, &command(now.as_ref(), n)).await?;
                shown = now;
                tokio::time::sleep(PACE).await;
            }
            if song.changed().await.is_err() {
                return Ok(());
            }
            // Várias trocas seguidas viram uma só.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    tokio::select! { e = reads => e, e = writes => e }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song() -> Song {
        Song { title: "Show Me Love".into(), artist: "Robin S".into(), album: "Show Me Love".into(), cover: "https://i.scdn.co/image/a".into(), start: 1_000, end: 253_000 }
    }

    #[test]
    fn looks_like_the_spotify_card() {
        let a = activity(&song());
        assert_eq!(a["type"], 2);
        assert_eq!((&a["details"], &a["state"]), (&json!("Show Me Love"), &json!("Robin S")));
        assert_eq!(a["timestamps"], json!({"start": 1000, "end": 253000}));
        assert_eq!(a["assets"]["large_image"], "https://i.scdn.co/image/a");
        let odd = activity(&Song { title: "x".repeat(300), artist: "U".into(), cover: "demo:1".into(), ..Default::default() });
        assert_eq!(odd["details"].as_str().unwrap().chars().count(), 128);
        assert_eq!(odd["state"].as_str().unwrap().chars().count(), 2);
        assert!(odd.get("assets").is_none() && odd.get("timestamps").is_none());
        assert_eq!(command(None, 1)["args"]["activity"], Value::Null);
    }

    #[test]
    fn small_drift_is_not_a_seek() {
        let s = song();
        assert!(s.same(&Song { start: 1_900, ..song() }));
        assert!(!s.same(&Song { start: 60_000, ..song() }));
        assert!(!s.same(&Song { title: "Outra".into(), ..song() }));
    }

    #[test]
    fn the_id_stays_out_of_the_config() {
        let dir = std::env::temp_dir().join(format!("spotirust-discord-{}", std::process::id()));
        for bad in ["", "123", "12345678901234567a", "https://discord.com/1", "123456789012345678901"] {
            assert!(save_id(&dir, bad).is_err(), "{bad}");
        }
        save_id(&dir, " 123456789012345678 ").unwrap();
        config::Config::default().save(&dir).unwrap();
        assert_eq!(load_id(&dir).unwrap(), "123456789012345678");
        assert!(!std::fs::read_to_string(dir.join("config.json")).unwrap().contains("123456789012345678"));
        #[cfg(windows)]
        assert!(!std::fs::read(dir.join(FILE)).unwrap().windows(18).any(|w| w == b"123456789012345678"));
        std::fs::write(dir.join("discord-id.txt"), "223456789012345678\r\n").unwrap();
        assert_eq!(load_id(&dir).unwrap(), "223456789012345678");
        assert!(!dir.join("discord-id.txt").exists());
        forget(&dir);
        assert!(load_id(&dir).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn talks_to_discord_and_clears_on_pause() {
        let (a, mut b) = tokio::io::duplex(1 << 16);
        let (tx, mut rx) = watch::channel(Some(song()));
        let task = tokio::spawn(async move { serve(a, "123456789012345678", &mut rx, &|_| {}).await });
        assert_eq!(read(&mut b).await.unwrap(), (0, json!({"v": 1, "client_id": "123456789012345678"})));
        write(&mut b, 1, &json!({"cmd": "DISPATCH", "evt": "READY"})).await.unwrap();
        assert_eq!(read(&mut b).await.unwrap().1["args"]["activity"]["details"], "Show Me Love");
        tx.send(None).unwrap();
        assert_eq!(read(&mut b).await.unwrap().1["args"]["activity"], Value::Null);
        drop(tx);
        task.await.unwrap().unwrap();
    }

    /// Com o Discord aberto e o ID em `DISCORD_ID`. Não mostra nada no perfil.
    #[tokio::test]
    #[ignore = "precisa do Discord aberto"]
    async fn live_accepts_the_id() {
        let id = std::env::var("DISCORD_ID").expect("defina DISCORD_ID");
        let (_song, rx) = watch::channel(None);
        let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run(id, rx, move |s| { let _ = tx.send(s); }));
        assert_eq!(seen.recv().await, Some(Status::Waiting));
        let next = tokio::time::timeout(Duration::from_secs(8), seen.recv()).await.expect("o Discord está aberto?");
        assert_eq!(next, Some(Status::On));
        task.abort();
    }

    #[tokio::test]
    async fn tells_a_wrong_id_apart() {
        for (code, refused) in [(4000, true), (1003, false)] {
            let (a, mut b) = tokio::io::duplex(1 << 16);
            write(&mut b, 2, &json!({"code": code, "message": "x"})).await.unwrap();
            let (_tx, mut rx) = watch::channel(None);
            let e = serve(a, "1", &mut rx, &|_| {}).await.unwrap_err();
            assert_eq!(e.is::<Refused>(), refused);
        }
    }
}
