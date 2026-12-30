//! Cliente da Web API oficial, usado para navegar, buscar e editar a biblioteca.
//! Segue as rotas do nível Personal em vigor em dezembro de 2026.

use crate::{config, model::*};
use anyhow::{Context, Result, bail};
use librespot_oauth::{OAuthClientBuilder, OAuthToken};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

pub const REDIRECT_URI: &str = "http://127.0.0.1:8898/login";
const BASE: &str = "https://api.spotify.com/v1";
const SCOPES: &[&str] = &[
    "user-read-private",
    "user-library-read",
    "user-library-modify",
    "user-follow-read",
    "user-follow-modify",
    "user-top-read",
    "user-read-recently-played",
    "user-read-playback-state",
    "user-modify-playback-state",
    "user-read-currently-playing",
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-public",
    "playlist-modify-private",
];
pub const DONE_HTML: &str = "<!doctype html><meta charset=utf-8><title>SpotiRust</title>\
<body style='font:18px system-ui;background:#141416;color:#f4f1ec;padding:4em'>\
<h1>Pronto</h1><p>Pode fechar esta aba e voltar ao SpotiRust.</p>";

#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    access: String,
    refresh: String,
    /// Segundos desde 1970.
    expires: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl From<OAuthToken> for Tokens {
    fn from(t: OAuthToken) -> Self {
        let left = t.expires_at.saturating_duration_since(Instant::now());
        Tokens {
            access: t.access_token,
            refresh: t.refresh_token,
            expires: now() + left.as_secs(),
        }
    }
}

#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    base: String,
    client_id: String,
    tokens: Arc<Mutex<Tokens>>,
    file: PathBuf,
}

fn token_file(dir: &Path) -> PathBuf {
    dir.join("web-token.json")
}

pub fn forget(dir: &Path) {
    let _ = std::fs::remove_file(token_file(dir));
}

impl Api {
    fn new(client_id: &str, tokens: Tokens, file: PathBuf, base: &str) -> Api {
        Api {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .expect("cliente HTTP"),
            base: base.into(),
            client_id: client_id.into(),
            tokens: Arc::new(Mutex::new(tokens)),
            file,
        }
    }

    pub fn restore(dir: &Path, client_id: &str) -> Option<Api> {
        let file = token_file(dir);
        let tokens = serde_json::from_slice(&std::fs::read(&file).ok()?).ok()?;
        Some(Api::new(client_id, tokens, file, BASE))
    }

    /// Abre o navegador e espera a autorização (OAuth com PKCE, sem client secret).
    pub async fn login(dir: &Path, client_id: &str) -> Result<Api> {
        let id = client_id.to_string();
        let token = tokio::task::spawn_blocking(move || {
            OAuthClientBuilder::new(&id, REDIRECT_URI, SCOPES.to_vec())
                .open_in_browser()
                .with_custom_message(DONE_HTML)
                .build()?
                .get_access_token()
        })
        .await??;
        let api = Api::new(client_id, token.into(), token_file(dir), BASE);
        config::write_private(&api.file, &serde_json::to_vec(&*api.tokens.lock().await)?)?;
        Ok(api)
    }

    async fn bearer(&self) -> Result<String> {
        let mut t = self.tokens.lock().await;
        if t.expires <= now() + 60 {
            let client = OAuthClientBuilder::new(&self.client_id, REDIRECT_URI, SCOPES.to_vec())
                .build()?;
            let mut fresh: Tokens = client
                .refresh_token_async(&t.refresh)
                .await
                .context("sua sessão expirou; saia e entre de novo em Configurações")?
                .into();
            // O Spotify nem sempre devolve um refresh token novo.
            if fresh.refresh.is_empty() {
                fresh.refresh = t.refresh.clone();
            }
            *t = fresh;
            config::write_private(&self.file, &serde_json::to_vec(&*t)?)?;
        }
        Ok(t.access.clone())
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value> {
        let url = if path.starts_with("https://") || path.starts_with("http://") {
            if !path.starts_with(&self.base) {
                bail!("endereço inesperado na paginação");
            }
            path.to_string()
        } else {
            format!("{}{path}", self.base)
        };
        let mut retried = false;
        loop {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(self.bearer().await?);
            if !query.is_empty() {
                req = req.query(query);
            }
            req = match &body {
                Some(b) => req.json(b),
                // O Spotify responde 411 a PUT/POST sem Content-Length.
                None if method != Method::GET => req.header("content-length", "0"),
                None => req,
            };
            let res = req.send().await.context("sem resposta do Spotify")?;
            let status = res.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let wait: u64 = res
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()?.parse().ok())
                    .unwrap_or(1);
                if wait <= 5 && !retried {
                    retried = true;
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
                bail!("limite de pedidos do Spotify atingido; tente de novo em {wait} s");
            }
            let text = res.text().await?;
            if status.is_success() {
                // Alguns comandos do player respondem 200 com um corpo que não é JSON.
                return Ok(serde_json::from_str(&text).unwrap_or(Value::Null));
            }
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(String::from))
                .unwrap_or_default();
            return Err(ApiError { status, msg }.into());
        }
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.call(Method::GET, path, query, None).await
    }

    pub async fn me(&self) -> Result<(String, String)> {
        let v = self.get("/me", &[]).await?;
        let id = str_of(&v["id"]);
        let name = str_of(&v["display_name"]);
        Ok((id.clone(), if name.is_empty() { id } else { name }))
    }

    pub async fn playlists(&self, me: &str) -> Result<Vec<PlaylistRef>> {
        let mut out = vec![];
        let mut next = Some("/me/playlists?limit=50".to_string());
        while let Some(path) = next.take() {
            let v = self.get(&path, &[]).await?;
            out.extend(arr(&v["items"]).filter(|p| p["id"].is_string()).map(|p| PlaylistRef {
                id: str_of(&p["id"]),
                name: str_of(&p["name"]),
                writable: p["owner"]["id"] == *me || p["collaborative"] == true,
                cover: image(&p["images"], 160),
            }));
            next = v["next"].as_str().map(String::from);
        }
        Ok(out)
    }

    /// Título, dono e capa.
    pub async fn playlist_info(&self, id: &str) -> Result<Card> {
        let v = self
            .get(&format!("/playlists/{id}"), &[("fields", "uri,name,images,owner(display_name)")])
            .await?;
        Ok(Card {
            uri: str_of(&v["uri"]),
            title: str_of(&v["name"]),
            subtitle: str_of(&v["owner"]["display_name"]),
            cover: image(&v["images"], 300),
        })
    }

    /// Uma página de faixas e o endereço da próxima.
    pub async fn track_page(&self, path: &str) -> Result<(Vec<TrackRef>, Option<String>)> {
        let v = self.get(path, &[]).await?;
        let tracks = arr(&v["items"])
            .filter_map(|i| {
                let inner = [&i["item"], &i["track"], i].into_iter().find(|t| t.is_object())?;
                parse_track(inner)
            })
            .map(Arc::new)
            .collect();
        Ok((tracks, v["next"].as_str().map(String::from)))
    }

    pub async fn album(&self, id: &str) -> Result<(Card, Vec<TrackRef>)> {
        let v = self.get(&format!("/albums/{id}"), &[]).await?;
        let mut card = album_card(&v);
        card.subtitle = format!("{} · {}", names(&v["artists"]), year(&v));
        card.cover = image(&v["images"], 300);
        let mut raw: Vec<Value> = arr(&v["tracks"]["items"]).cloned().collect();
        let mut next = v["tracks"]["next"].as_str().map(String::from);
        while let Some(path) = next.take() {
            let page = self.get(&path, &[]).await?;
            raw.extend(arr(&page["items"]).cloned());
            next = page["next"].as_str().map(String::from);
        }
        let tracks = raw
            .into_iter()
            .filter_map(|mut t| {
                // Faixas de álbum vêm sem o campo `album`.
                t["album"] = json!({"name": v["name"], "uri": v["uri"], "images": v["images"]});
                parse_track(&t).map(Arc::new)
            })
            .collect();
        Ok((card, tracks))
    }

    pub async fn artist(&self, id: &str) -> Result<Card> {
        let v = self.get(&format!("/artists/{id}"), &[]).await?;
        Ok(artist_card(&v))
    }

    /// Álbuns do artista com a data de lançamento, do mais novo para o mais antigo.
    pub async fn artist_albums(&self, id: &str, pages: usize) -> Result<Vec<(String, Card)>> {
        let mut out: Vec<(String, Card)> = vec![];
        let mut next = Some(format!("/artists/{id}/albums?include_groups=album,single&limit=10"));
        for _ in 0..pages {
            let Some(path) = next.take() else { break };
            let v = self.get(&path, &[]).await?;
            out.extend(arr(&v["items"]).map(|a| (str_of(&a["release_date"]), album_card(a))));
            next = v["next"].as_str().map(String::from);
        }
        out.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(out)
    }

    pub async fn tracks(&self, ids: &[String]) -> Result<Vec<TrackRef>> {
        let mut out = vec![];
        for chunk in ids.chunks(50) {
            let v = self.get("/tracks", &[("ids", &chunk.join(","))]).await?;
            out.extend(arr(&v["tracks"]).filter_map(parse_track).map(Arc::new));
        }
        Ok(out)
    }

    pub async fn search(&self, q: &str) -> Result<(Vec<TrackRef>, Vec<Card>)> {
        // O limite por página caiu para 10 em 2026; três páginas dão uma tela cheia.
        let page = |types: &'static str, offset: &'static str| async move {
            self.get("/search", &[("q", q), ("type", types), ("limit", "10"), ("offset", offset)])
                .await
        };
        let (first, second, third) = tokio::try_join!(
            page("track,artist,album,playlist", "0"),
            page("track", "10"),
            page("track", "20"),
        )?;
        let tracks = [&first, &second, &third]
            .into_iter()
            .flat_map(|v| arr(&v["tracks"]["items"]))
            .filter_map(parse_track)
            .map(Arc::new)
            .collect();
        let mut cards: Vec<Card> = arr(&first["artists"]["items"]).take(4).map(artist_card).collect();
        cards.extend(arr(&first["albums"]["items"]).take(6).map(album_card));
        cards.extend(
            arr(&first["playlists"]["items"])
                .filter(|p| p.is_object())
                .take(4)
                .map(|p| Card {
                    uri: str_of(&p["uri"]),
                    title: str_of(&p["name"]),
                    subtitle: "Playlist".into(),
                    cover: image(&p["images"], 160),
                }),
        );
        Ok((tracks, cards))
    }

    pub async fn recent(&self) -> Result<Vec<TrackRef>> {
        let (all, _) = self.track_page("/me/player/recently-played?limit=50").await?;
        let mut seen = std::collections::HashSet::new();
        Ok(all.into_iter().filter(|t| seen.insert(t.uri.clone())).collect())
    }

    pub async fn top_artists(&self) -> Result<Vec<Card>> {
        let v = self
            .get("/me/top/artists", &[("limit", "12"), ("time_range", "short_term")])
            .await?;
        Ok(arr(&v["items"]).map(artist_card).collect())
    }

    pub async fn followed_artists(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        let mut next = Some("/me/following?type=artist&limit=50".to_string());
        while let Some(path) = next.take() {
            let v = self.get(&path, &[]).await?;
            out.extend(arr(&v["artists"]["items"]).map(|a| str_of(&a["id"])));
            next = v["artists"]["next"].as_str().map(String::from);
        }
        Ok(out)
    }

    pub async fn is_saved(&self, uri: &str) -> Result<bool> {
        let v = self.get("/me/library/contains", &[("uris", uri)]).await?;
        Ok(v[0] == true)
    }

    pub async fn set_saved(&self, uri: &str, on: bool) -> Result<()> {
        let m = if on { Method::PUT } else { Method::DELETE };
        self.call(m, "/me/library", &[("uris", uri)], None).await?;
        Ok(())
    }

    pub async fn add_to_playlist(&self, playlist: &str, uri: &str) -> Result<()> {
        let path = format!("/playlists/{playlist}/items");
        self.call(Method::POST, &path, &[], Some(json!({"uris": [uri]}))).await?;
        Ok(())
    }

    // Controle de outros aparelhos (Spotify Connect).

    pub async fn devices(&self) -> Result<Vec<Device>> {
        let v = self.get("/me/player/devices", &[]).await?;
        Ok(arr(&v["devices"])
            .filter(|d| d["id"].is_string() && d["is_restricted"] != true)
            .map(|d| Device {
                id: str_of(&d["id"]),
                name: str_of(&d["name"]),
                kind: str_of(&d["type"]),
                active: d["is_active"] == true,
            })
            .collect())
    }

    pub async fn remote_state(&self) -> Result<RemoteState> {
        let v = self.get("/me/player", &[]).await?;
        Ok(RemoteState {
            playing: v["is_playing"] == true,
            position_ms: v["progress_ms"].as_u64().unwrap_or(0) as u32,
            volume: v["device"]["volume_percent"].as_u64().map(|v| v.min(100) as u8),
            track: parse_track(&v["item"]),
        })
    }

    pub async fn remote_play(&self, device: &str, uris: &[String], position_ms: u32) -> Result<()> {
        let body = json!({"uris": uris, "position_ms": position_ms});
        self.call(Method::PUT, "/me/player/play", &[("device_id", device)], Some(body)).await?;
        Ok(())
    }

    pub async fn remote(&self, device: &str, cmd: RemoteCmd) -> Result<()> {
        let (m, path, extra) = match cmd {
            RemoteCmd::Resume => (Method::PUT, "/me/player/play", None),
            RemoteCmd::Pause => (Method::PUT, "/me/player/pause", None),
            RemoteCmd::Seek(ms) => (Method::PUT, "/me/player/seek", Some(("position_ms", ms.to_string()))),
            RemoteCmd::Volume(v) => (Method::PUT, "/me/player/volume", Some(("volume_percent", v.to_string()))),
        };
        let mut q = vec![("device_id", device)];
        if let Some((k, v)) = &extra {
            q.push((k, v));
        }
        self.call(m, path, &q, None).await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum RemoteCmd {
    Resume,
    Pause,
    Seek(u32),
    Volume(u8),
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    msg: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let hint = match self.status.as_u16() {
            401 => "sessão recusada; saia e entre de novo em Configurações",
            403 => "o Spotify negou o pedido; confira se a conta é Premium e está liberada no seu app de desenvolvedor",
            404 => "não encontrado, ou indisponível pela Web API",
            500.. => "o Spotify está com problemas agora",
            _ => "pedido recusado",
        };
        write!(f, "{hint} (HTTP {}", self.status.as_u16())?;
        if !self.msg.is_empty() {
            write!(f, ": {}", self.msg)?;
        }
        write!(f, ")")
    }
}
impl std::error::Error for ApiError {}

pub fn is_unavailable(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ApiError>()
        .is_some_and(|e| matches!(e.status.as_u16(), 403 | 404))
}

fn arr(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn names(v: &Value) -> String {
    arr(v).filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(", ")
}

fn year(v: &Value) -> String {
    v["release_date"].as_str().unwrap_or_default().chars().take(4).collect()
}

/// A menor imagem com pelo menos `min` pixels, ou a maior que existir.
fn image(v: &Value, min: u64) -> String {
    let width = |i: &Value| i["width"].as_u64().unwrap_or(300);
    let best = arr(v)
        .filter(|i| width(i) >= min)
        .min_by_key(|i| width(i))
        .or_else(|| arr(v).max_by_key(|i| width(i)));
    best.map(|i| str_of(&i["url"])).unwrap_or_default()
}

fn album_card(v: &Value) -> Card {
    Card {
        uri: str_of(&v["uri"]),
        title: str_of(&v["name"]),
        subtitle: format!("{} · {}", year(v), names(&v["artists"])),
        cover: image(&v["images"], 160),
    }
}

fn artist_card(v: &Value) -> Card {
    Card {
        uri: str_of(&v["uri"]),
        title: str_of(&v["name"]),
        subtitle: "Artista".into(),
        cover: image(&v["images"], 160),
    }
}

/// Aceita faixas e episódios. Arquivos locais e itens indisponíveis viram `None`.
pub fn parse_track(v: &Value) -> Option<Track> {
    let uri = v["uri"].as_str()?;
    let episode = uri.starts_with("spotify:episode:");
    if (!episode && !uri.starts_with("spotify:track:")) || v["is_playable"] == false {
        return None;
    }
    let holder = if episode { &v["show"] } else { &v["album"] };
    let images = if episode && v["images"].is_array() { &v["images"] } else { &holder["images"] };
    Some(Track {
        uri: uri.into(),
        name: str_of(&v["name"]),
        artists: if episode {
            vec![ArtistRef { name: str_of(&holder["name"]), uri: String::new() }]
        } else {
            arr(&v["artists"])
                .map(|a| ArtistRef { name: str_of(&a["name"]), uri: str_of(&a["uri"]) })
                .collect()
        },
        album: str_of(&holder["name"]),
        album_uri: if episode { String::new() } else { str_of(&holder["uri"]) },
        cover_small: image(images, 64),
        cover_large: image(images, 500),
        duration_ms: v["duration_ms"].as_u64().unwrap_or(0) as u32,
        explicit: v["explicit"] == true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    /// Servidor HTTP mínimo: responde na ordem e devolve os pedidos recebidos.
    async fn mock(replies: Vec<(u16, &'static str, String)>) -> (Api, tokio::task::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let b = base.clone();
        let h = tokio::spawn(async move {
            let mut seen = vec![];
            for (code, headers, body) in replies {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0; 8192];
                let n = s.read(&mut buf).await.unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = body.replace("BASE", &b);
                let r = format!(
                    "HTTP/1.1 {code} X\r\nconnection: close\r\ncontent-length: {}\r\n{headers}\r\n{body}",
                    body.len()
                );
                s.write_all(r.as_bytes()).await.unwrap();
            }
            seen
        });
        let t = Tokens { access: "tok".into(), refresh: "r".into(), expires: now() + 9999 };
        let mut api = Api::new("cid", t, "/nonexistent".into(), &base);
        api.http = reqwest::Client::builder().no_proxy().build().unwrap();
        (api, h)
    }

    fn track(id: &str) -> Value {
        json!({"uri": format!("spotify:track:{id}"), "name": id, "duration_ms": 1000, "explicit": true,
            "artists": [{"name": "Ana", "uri": "spotify:artist:a"}, {"name": "Bia", "uri": "spotify:artist:b"}],
            "album": {"name": "Disco", "uri": "spotify:album:d", "images": [
                {"url": "big", "width": 640}, {"url": "mid", "width": 300}, {"url": "tiny", "width": 64}]}})
    }

    #[test]
    fn parses_track_and_rejects_the_unplayable() {
        let t = parse_track(&track("x")).unwrap();
        assert_eq!(t.artist_line(), "Ana, Bia");
        assert_eq!((t.cover_small.as_str(), t.cover_large.as_str()), ("tiny", "big"));
        assert!(t.explicit);
        assert!(parse_track(&json!({"uri": "spotify:local:a:b:c:1"})).is_none());
        assert!(parse_track(&Value::Null).is_none());
        let mut off = track("y");
        off["is_playable"] = json!(false);
        assert!(parse_track(&off).is_none());
    }

    #[test]
    fn parses_episode() {
        let t = parse_track(&json!({"uri": "spotify:episode:e", "name": "Ep", "show": {"name": "Pod", "images": []}})).unwrap();
        assert_eq!((t.artist_line().as_str(), t.album_uri.as_str()), ("Pod", ""));
    }

    #[tokio::test]
    async fn reads_new_and_old_playlist_shapes_and_paginates() {
        let p1 = json!({"items": [{"item": track("a")}, {"item": null}, {"track": track("b")}], "next": "BASE/p2"});
        let (api, h) = mock(vec![(200, "", p1.to_string()), (200, "", json!({"items": [track("c")]}).to_string())]).await;
        let (t, next) = api.track_page("/playlists/P/items").await.unwrap();
        assert_eq!(t.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        let (t, next) = api.track_page(&next.unwrap()).await.unwrap();
        assert_eq!((t.len(), next), (1, None));
        let seen = h.await.unwrap();
        assert!(seen[0].starts_with("GET /playlists/P/items "));
        assert!(seen[0].to_lowercase().contains("authorization: bearer tok"));
        assert!(seen[1].starts_with("GET /p2 "));
    }

    #[tokio::test]
    async fn never_sends_the_token_to_another_host() {
        let (api, h) = mock(vec![]).await;
        assert!(api.track_page("https://evil.example/x").await.is_err());
        h.abort();
    }

    #[tokio::test]
    async fn library_uses_2026_routes() {
        let (api, h) = mock(vec![(200, "", "[true]".into()), (200, "", String::new()), (200, "", String::new())]).await;
        assert!(api.is_saved("spotify:track:a").await.unwrap());
        api.set_saved("spotify:track:a", true).await.unwrap();
        api.set_saved("spotify:track:a", false).await.unwrap();
        let seen = h.await.unwrap();
        assert!(seen[0].starts_with("GET /me/library/contains?uris=spotify%3Atrack%3Aa "));
        assert!(seen[1].starts_with("PUT /me/library?uris=spotify%3Atrack%3Aa "));
        assert!(seen[1].to_lowercase().contains("content-length: 0"));
        assert!(seen[2].starts_with("DELETE /me/library?"));
    }

    #[tokio::test]
    async fn waits_on_rate_limit_once() {
        let (api, h) = mock(vec![(429, "retry-after: 0\r\n", String::new()), (200, "", r#"{"id":"u","display_name":null}"#.into())]).await;
        assert_eq!(api.me().await.unwrap(), ("u".into(), "u".into()));
        assert_eq!(h.await.unwrap().len(), 2);
        let (api, _h) = mock(vec![(429, "retry-after: 900\r\n", String::new())]).await;
        assert!(api.me().await.unwrap_err().to_string().contains("900 s"));
    }

    #[tokio::test]
    async fn explains_errors() {
        let (api, _h) = mock(vec![(404, "", r#"{"error":{"message":"Resource not found"}}"#.into())]).await;
        let e = api.playlist_info("x").await.unwrap_err();
        assert!(is_unavailable(&e));
        assert!(e.to_string().contains("Resource not found"));
    }

    #[tokio::test]
    async fn plays_on_another_device() {
        let (api, h) = mock(vec![(204, "", String::new())]).await;
        api.remote_play("dev", &["spotify:track:a".into()], 5).await.unwrap();
        let seen = h.await.unwrap();
        assert!(seen[0].starts_with("PUT /me/player/play?device_id=dev "));
        // O corpo pode chegar num segundo segmento TCP, então basta o cabeçalho.
        assert!(seen[0].to_lowercase().contains("content-type: application/json"));
    }
}
