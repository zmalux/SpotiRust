//! Catálogo e biblioteca pela mesma API que o app oficial usa, com a sessão aberta
//! no login. Não há Client ID nem segundo login.
//!
//! As operações são consultas persistidas: o servidor só aceita o hash de cada uma.
//! Hashes e formatos vêm do projeto rustify (MIT, ver NOTICE).

use crate::{model::*, net};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{StreamExt, stream};
use librespot_core::session::Session;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc, time::Duration};

const PARTNER: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const PLAYER: &str = "https://api.spotify.com/v1/me/player";
const APP_VERSION: &str = "1.3.14.3042";
/// Faixas por pedido. Páginas maiores fariam o JSON ocupar vários MB de uma vez.
const PAGE: usize = 100;

struct Op(&'static str, &'static str);

const SEARCH: Op = Op("searchDesktop", "dd4baf2c2759133c5422531bda654eadd8363589991778e0496abb8b9d9a40bc");
const ALBUM: Op = Op("getAlbum", "0b6ce3511e1b02e4a40fa95440f992acbe85080eb308af9194322d708fc1914f");
const ARTIST: Op = Op("queryArtistOverview", "eafb1620d783ece118e72fbfede2b0064483e029d3c1aafafa1c2de0e25a89e7");
const LIBRARY: Op = Op("libraryV3", "83c39c86ce0bd2f045ba068154ef1bf7a75483951fa1c7f1bf28a77b9540f38c");
const LIKED: Op = Op("fetchLibraryTracks", "087278b20b743578a6262c2b0b4bcd20d879c503cc359a2285baf083ef944240");
const PLAYLIST: Op = Op("fetchPlaylist", "9d10e82a075b6d371a5a8161fc8b1b802ca55971d52bb79d127a0251a432c57e");
const NEWS: Op = Op("queryWhatsNewFeed", "d889c8c936ab192af8ced595427f5ba2acdf63478fdc0a181c8d477f8322630e");
const RECENTS: Op = Op("recents", "94be830be40f0f3759ef83a4ea6e4dd1bef1f6108f7502c11ee1fa7fb1bb1658");
const TOP: Op = Op("userTopContent", "61b7353d3625780022dbc63d459eb64cd609e7e5e2a820f9160d65030efe2e15");
const TRACK: Op = Op("getTrack", "e7b1bf4e95cb3d733d48b442f93006e9712fd504e8b88d7a82e6e3bac9306a6b");
const PROFILE: Op = Op("profileAttributes", "08ffb4730af3746e04a8301396f20875dbbce10c75243803091a9274eacc8ac0");
const SAVED: Op = Op("areEntitiesInLibrary", "134337999233cc6fdd6b1e6dbf94841409f04a946c5c7b744b09ba0dfe5a85ed");
const SAVE: Op = Op("addToLibrary", "896ebcb47815681340860d121cb5d494e157e2a78d3950385cd54e0393c67148");
const UNSAVE: Op = Op("removeFromLibrary", "896ebcb47815681340860d121cb5d494e157e2a78d3950385cd54e0393c67148");
const ADD: Op = Op("addToPlaylist", "b907ad6b088d5bf7680fa81198996d58398c2d55dfcdf59fcc959e0be98a418a");

#[derive(Clone)]
enum Auth {
    Session(Session),
    #[cfg(test)]
    Fixed,
}

#[derive(Clone)]
pub struct Api {
    auth: Auth,
    http: reqwest::Client,
    partner: String,
    player: String,
}

/// De onde continuar uma lista longa.
#[derive(Debug, Clone, PartialEq)]
pub enum More {
    Liked(usize),
    Playlist(String, usize),
}

impl Api {
    pub fn new(session: Session) -> Api {
        Api {
            auth: Auth::Session(session),
            http: net::client().clone(),
            partner: PARTNER.into(),
            player: PLAYER.into(),
        }
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let mut req = req.timeout(Duration::from_secs(20)).header("accept", "application/json");
        match &self.auth {
            Auth::Session(s) => {
                let token = s.login5().auth_token().await.context("o Spotify não renovou a sessão")?;
                req = req.bearer_auth(token.access_token);
                if let Ok(t) = s.spclient().client_token().await {
                    req = req.header("client-token", t);
                }
            }
            #[cfg(test)]
            Auth::Fixed => req = req.bearer_auth("tok"),
        }
        let mut retried = false;
        loop {
            let attempt = req.try_clone().context("pedido não repetível")?;
            let res = attempt.send().await.map_err(|e| anyhow!("sem resposta do Spotify: {}", e.without_url()))?;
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
            let body = res.bytes().await?;
            if status.is_success() {
                // Comandos do player respondem sem corpo ou com um corpo que não é JSON.
                return Ok(serde_json::from_slice(&body).unwrap_or(Value::Null));
            }
            let msg = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(String::from))
                .unwrap_or_default();
            return Err(ApiError { status, msg }.into());
        }
    }

    async fn query(&self, op: Op, variables: Value) -> Result<Value> {
        let body = json!({
            "variables": variables,
            "operationName": op.0,
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": op.1}},
        });
        let req = self
            .http
            .post(&self.partner)
            .header("app-platform", "Win32")
            .header("spotify-app-version", APP_VERSION)
            .header("user-agent", format!("Spotify/{APP_VERSION}"))
            .json(&body);
        let mut v = self.send(req).await?;
        if let Some(e) = v["errors"].get(0) {
            let msg = e["message"].as_str().unwrap_or("erro sem descrição");
            if msg.contains("PersistedQueryNotFound") {
                bail!("o Spotify mudou esta parte do serviço ({}); procure uma versão nova do SpotiRust", op.0);
            }
            bail!("o Spotify recusou {}: {msg}", op.0);
        }
        match v["data"].take() {
            Value::Null => bail!("resposta vazia do Spotify ({})", op.0),
            d => Ok(d),
        }
    }

    /// URI e nome da conta.
    pub async fn me(&self) -> Result<(String, String)> {
        let v = self.query(PROFILE, json!({})).await?;
        let p = &v["me"]["profile"];
        let user = str_of(&p["username"]);
        let name = str_of(&p["name"]);
        Ok((str_of(&p["uri"]), if name.is_empty() { user } else { name }))
    }

    pub async fn playlists(&self, me: &str) -> Result<Vec<PlaylistRef>> {
        let (mut out, mut offset) = (vec![], 0);
        loop {
            let v = self
                .query(LIBRARY, json!({
                    "filters": null, "order": null, "textFilter": null,
                    "features": ["LIKED_SONGS", "YOUR_EPISODES_V2", "PRERELEASES", "PRERELEASES_V2", "EVENTS"],
                    "limit": 100, "offset": offset, "flatten": true, "expandedFolders": null,
                    "folderUri": null, "includeFoldersWhenFlattening": false,
                }))
                .await?;
            let lib = &v["me"]["libraryV3"];
            let n = arr(&lib["items"]).count();
            out.extend(arr(&lib["items"]).filter_map(|i| {
                let d = &i["item"]["data"];
                if d["__typename"] != "Playlist" {
                    return None;
                }
                let uri = i["item"]["_uri"].as_str().or(d["uri"].as_str())?;
                let owner = &d["ownerV2"]["data"];
                Some(PlaylistRef {
                    id: uri.strip_prefix("spotify:playlist:")?.into(),
                    name: str_of(&d["name"]),
                    writable: d["currentUserCapabilities"]["canEditItems"]
                        .as_bool()
                        .unwrap_or(!me.is_empty() && owner["uri"] == *me),
                    cover: image(&d["images"]["items"][0]["sources"], 160),
                    owner: owner["name"].as_str().or(owner["username"].as_str()).unwrap_or_default().into(),
                })
            }));
            offset += n;
            if n == 0 || offset as u64 >= lib["totalCount"].as_u64().unwrap_or(0) {
                return Ok(out);
            }
        }
    }

    /// Dados da playlist e a primeira página de faixas.
    pub async fn playlist(&self, id: &str) -> Result<(Card, Vec<TrackRef>, Option<More>)> {
        let p = self.playlist_raw(id, 0).await?;
        let owner = &p["ownerV2"]["data"];
        let card = Card {
            uri: format!("spotify:playlist:{id}"),
            title: str_of(&p["name"]),
            subtitle: owner["name"].as_str().or(owner["username"].as_str()).unwrap_or("Playlist").into(),
            cover: image(&p["images"]["items"][0]["sources"], 300),
        };
        let (tracks, more) = playlist_tracks(&p, id, 0);
        Ok((card, tracks, more))
    }

    async fn playlist_raw(&self, id: &str, offset: usize) -> Result<Value> {
        let mut v = self
            .query(PLAYLIST, json!({
                "uri": format!("spotify:playlist:{id}"), "offset": offset, "limit": PAGE,
                "enableWatchFeedEntrypoint": true, "includeEpisodeContentRatingsV2": false,
            }))
            .await?;
        let p = v["playlistV2"].take();
        if p["__typename"] != "Playlist" {
            bail!("esta playlist não existe mais ou é privada");
        }
        Ok(p)
    }

    pub async fn liked(&self, offset: usize) -> Result<(Vec<TrackRef>, Option<More>)> {
        let v = self.query(LIKED, json!({"offset": offset, "limit": PAGE})).await?;
        let l = &v["me"]["library"]["tracks"];
        let n = arr(&l["items"]).count();
        let tracks = arr(&l["items"])
            .filter_map(|i| parse_track(&i["track"]["data"], i["track"]["_uri"].as_str()))
            .map(Arc::new)
            .collect();
        Ok((tracks, following(l, offset + n, n).map(More::Liked)))
    }

    pub async fn more(&self, m: &More) -> Result<(Vec<TrackRef>, Option<More>)> {
        match m {
            More::Liked(offset) => self.liked(*offset).await,
            More::Playlist(id, offset) => Ok(playlist_tracks(&self.playlist_raw(id, *offset).await?, id, *offset)),
        }
    }

    pub async fn album(&self, id: &str) -> Result<(Card, Vec<TrackRef>)> {
        let uri = format!("spotify:album:{id}");
        let (mut card, mut tracks, mut offset) = (Card::default(), vec![], 0);
        loop {
            let v = self
                .query(ALBUM, json!({"uri": uri, "locale": "", "offset": offset, "limit": 50}))
                .await?;
            let a = &v["albumUnion"];
            if a["name"].is_null() {
                bail!("álbum indisponível");
            }
            if offset == 0 {
                card = album_card(a);
                card.uri = uri.clone();
                card.cover = image(&a["coverArt"]["sources"], 300);
            }
            let n = arr(&a["tracksV2"]["items"]).count();
            tracks.extend(arr(&a["tracksV2"]["items"]).filter_map(|i| {
                // As faixas vêm sem o álbum, que já é conhecido.
                let mut t = parse_track(&i["track"], None)?;
                t.album = card.title.clone();
                t.album_uri = uri.clone();
                t.cover_small = image(&a["coverArt"]["sources"], 64);
                t.cover_large = image(&a["coverArt"]["sources"], 500);
                Some(Arc::new(t))
            }));
            offset += n;
            if following(&a["tracksV2"], offset, n).is_none() {
                return Ok((card, tracks));
            }
        }
    }

    /// Dados do artista, mais tocadas e discografia da mais nova para a mais antiga.
    pub async fn artist(&self, id: &str) -> Result<(Card, Vec<TrackRef>, Vec<Card>)> {
        let vars = json!({
            "uri": format!("spotify:artist:{id}"), "locale": "",
            "preReleaseV2": false, "includeMusicVideoPreviews": false,
        });
        let v = self.query(ARTIST, vars).await?;
        let a = &v["artistUnion"];
        let mut card = artist_card(a);
        if card.title.is_empty() {
            bail!("artista indisponível");
        }
        card.cover = image(&a["visuals"]["avatarImage"]["sources"], 300);
        let d = &a["discography"];
        let top = arr(&d["topTracks"]["items"])
            .filter_map(|i| parse_track(&i["track"], None))
            .map(Arc::new)
            .collect();
        let mut seen = HashSet::new();
        let mut albums: Vec<(String, Card)> = ["popularReleasesAlbums", "albums", "singles", "compilations"]
            .iter()
            .flat_map(|k| arr(&d[*k]["items"]))
            // Cada item é um lançamento, ou um grupo com as versões dele.
            .map(|i| if i["releases"].is_object() { &i["releases"]["items"][0] } else { i })
            .filter(|r| r["uri"].as_str().is_some_and(|u| seen.insert(u.to_string())))
            .map(|r| {
                let mut c = album_card(r);
                c.subtitle = year(r);
                (date(r), c)
            })
            .collect();
        albums.sort_by(|a, b| b.0.cmp(&a.0));
        Ok((card, top, albums.into_iter().map(|(_, c)| c).collect()))
    }

    /// As faixas na mesma ordem; as que falharem ficam de fora.
    async fn tracks(&self, uris: Vec<String>) -> Vec<TrackRef> {
        stream::iter(uris)
            .map(|uri| async move {
                let v = self.query(TRACK, json!({"uri": uri})).await.ok()?;
                parse_track(&v["trackUnion"], Some(&uri)).map(Arc::new)
            })
            .buffered(6)
            .filter_map(|t| async { t })
            .collect()
            .await
    }

    pub async fn search(&self, q: &str) -> Result<(Vec<TrackRef>, Vec<Card>)> {
        let v = self
            .query(SEARCH, json!({
                "searchTerm": q, "offset": 0, "limit": 30, "numberOfTopResults": 5,
                "includeAudiobooks": true, "includeArtistHasConcertsField": false,
                "includePreReleases": true, "includeAlbumPreReleases": false,
                "includeAuthors": true, "includeEpisodeContentRatingsV2": false,
                "isPrefix": null, "sectionFilters": ["GENERIC"], "clientFeatures": [],
            }))
            .await?;
        let s = &v["searchV2"];
        let tracks = arr(&s["tracksV2"]["items"])
            .filter_map(|i| parse_track(&i["item"]["data"], i["item"]["uri"].as_str()))
            .map(Arc::new)
            .collect();
        let of = |a: &str, b: &str, n: usize| -> Vec<Card> {
            let list = if s[a]["items"].is_array() { &s[a]["items"] } else { &s[b]["items"] };
            arr(list).filter_map(card).take(n).collect()
        };
        let mut cards = of("artists", "artistsV2", 4);
        cards.extend(of("albumsV2", "albums", 6));
        cards.extend(of("playlists", "playlistsV2", 4));
        Ok((tracks, cards))
    }

    /// Músicas e coleções tocadas há pouco, sem repetição.
    pub async fn recent(&self) -> Result<(Vec<TrackRef>, Vec<Card>)> {
        let vars = json!({"uris": ["spotify:list:recents:page"], "offset": 0, "limit": 50});
        let v = self.query(RECENTS, vars).await?;
        let (mut songs, mut cards, mut seen) = (vec![], vec![], HashSet::new());
        for i in arr(&v["lists"][0]["items"]["items"]) {
            let d = &i["entity"]["data"];
            let Some(uri) = d["uri"].as_str().or(i["entity"]["_uri"].as_str()) else { continue };
            if !seen.insert(uri.to_string()) {
                continue;
            }
            let kind = split_uri(uri).map(|p| p.0);
            if kind == Some("track") {
                songs.push(uri.to_string());
            } else if let Some(what @ ("album" | "playlist" | "artist")) = kind {
                let id = &d["identityTrait"];
                let who = names(&id["contributors"]["items"]);
                cards.push(Card {
                    uri: uri.into(),
                    title: str_of(&id["name"]),
                    subtitle: match what {
                        "artist" => "Artista".into(),
                        _ if !who.is_empty() => who,
                        "album" => "Álbum".into(),
                        _ => "Playlist".into(),
                    },
                    cover: image(&d["visualIdentityTrait"]["squareCoverImage"]["image"]["data"]["sources"], 160),
                });
            }
        }
        songs.truncate(30);
        cards.truncate(12);
        Ok((self.tracks(songs).await, cards))
    }

    pub async fn top_artists(&self) -> Result<Vec<Card>> {
        let input = |limit: u32| json!({"offset": 0, "limit": limit, "sortBy": "AFFINITY", "timeRange": "SHORT_TERM"});
        let v = self
            .query(TOP, json!({
                "includeTopArtists": true, "topArtistsInput": input(12),
                "includeTopTracks": false, "topTracksInput": input(0),
            }))
            .await?;
        Ok(arr(&v["me"]["profile"]["topArtists"]["items"]).filter_map(card).collect())
    }

    /// Lançamentos dos artistas que a pessoa segue, do mais novo para o mais antigo.
    pub async fn new_releases(&self) -> Result<Vec<Card>> {
        let v = self
            .query(NEWS, json!({
                "offset": 0, "limit": 50, "onlyUnPlayedItems": false,
                "includedContentTypes": ["ALBUM"], "includeEpisodeContentRatingsV2": false,
            }))
            .await?;
        Ok(arr(&v["whatsNewFeedItems"]["items"])
            .map(|i| &i["content"]["data"])
            .filter(|a| a["uri"].is_string())
            .map(|a| {
                let mut c = album_card(a);
                let day = date(a);
                c.subtitle = [day.get(..10).unwrap_or(&day), &people(a)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                c
            })
            .collect())
    }

    pub async fn is_saved(&self, uri: &str) -> Result<bool> {
        let v = self.query(SAVED, json!({"uris": [uri]})).await?;
        v["lookup"][0]["data"]["saved"].as_bool().context("resposta sem o estado da curtida")
    }

    pub async fn set_saved(&self, uri: &str, on: bool) -> Result<()> {
        if on {
            self.query(SAVE, json!({"libraryItemUris": [uri], "interactionId": null})).await?;
        } else {
            self.query(UNSAVE, json!({"libraryItemUris": [uri]})).await?;
        }
        Ok(())
    }

    pub async fn add_to_playlist(&self, playlist: &str, uri: &str) -> Result<()> {
        self.query(ADD, json!({
            "playlistUri": format!("spotify:playlist:{playlist}"),
            "playlistItemUris": [uri],
            "newPosition": {"moveType": "BOTTOM_OF_PLAYLIST", "fromUid": null},
            "interactionId": null,
        }))
        .await?;
        Ok(())
    }

    // Controle de outros aparelhos (Spotify Connect), pela Web API.

    async fn web(&self, m: Method, path: &str, query: &[(&str, &str)], body: Option<Value>) -> Result<Value> {
        let mut req = self.http.request(m.clone(), format!("{}{path}", self.player)).query(query);
        req = match body {
            Some(b) => req.json(&b),
            // O Spotify responde 411 a PUT/POST sem Content-Length.
            None if m != Method::GET => req.header("content-length", "0"),
            None => req,
        };
        self.send(req).await
    }

    pub async fn devices(&self) -> Result<Vec<Device>> {
        let v = self.web(Method::GET, "/devices", &[], None).await?;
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
        let v = self.web(Method::GET, "", &[], None).await?;
        Ok(RemoteState {
            playing: v["is_playing"] == true,
            position_ms: v["progress_ms"].as_u64().unwrap_or(0) as u32,
            volume: v["device"]["volume_percent"].as_u64().map(|v| v.min(100) as u8),
            track: parse_web_track(&v["item"]),
        })
    }

    pub async fn remote_play(&self, device: &str, uris: &[String], position_ms: u32) -> Result<()> {
        let body = json!({"uris": uris, "position_ms": position_ms});
        self.web(Method::PUT, "/play", &[("device_id", device)], Some(body)).await?;
        Ok(())
    }

    pub async fn remote(&self, device: &str, cmd: RemoteCmd) -> Result<()> {
        let (path, extra) = match cmd {
            RemoteCmd::Resume => ("/play", None),
            RemoteCmd::Pause => ("/pause", None),
            RemoteCmd::Seek(ms) => ("/seek", Some(("position_ms", ms.to_string()))),
            RemoteCmd::Volume(v) => ("/volume", Some(("volume_percent", v.to_string()))),
        };
        let mut q = vec![("device_id", device)];
        if let Some((k, v)) = &extra {
            q.push((k, v));
        }
        self.web(Method::PUT, path, &q, None).await?;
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
    status: StatusCode,
    msg: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let hint = match self.status.as_u16() {
            401 => "sessão recusada; saia e entre de novo em Configurações",
            403 => "o Spotify negou o pedido",
            404 => "não encontrado",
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

fn arr(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn names(v: &Value) -> String {
    arr(v).filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(", ")
}

/// Artistas de um álbum ou faixa.
fn artists(v: &Value) -> Vec<ArtistRef> {
    [&v["firstArtist"]["items"], &v["artists"]["items"], &v["otherArtists"]["items"]]
        .into_iter()
        .flat_map(arr)
        .filter_map(|a| Some(ArtistRef { name: a["profile"]["name"].as_str()?.into(), uri: str_of(&a["uri"]) }))
        .collect()
}

fn people(v: &Value) -> String {
    artists(v).into_iter().map(|a| a.name).collect::<Vec<_>>().join(", ")
}

fn date(v: &Value) -> String {
    match v["date"]["isoString"].as_str() {
        Some(d) => d.into(),
        None => v["date"]["year"].as_u64().map(|y| y.to_string()).unwrap_or_default(),
    }
}

fn year(v: &Value) -> String {
    date(v).chars().take(4).collect()
}

/// Próxima posição da lista, se ainda houver itens.
fn following(list: &Value, at: usize, got: usize) -> Option<usize> {
    (got > 0 && (at as u64) < list["totalCount"].as_u64().unwrap_or(0)).then_some(at)
}

fn playlist_tracks(p: &Value, id: &str, offset: usize) -> (Vec<TrackRef>, Option<More>) {
    let c = &p["content"];
    let n = arr(&c["items"]).count();
    let tracks = arr(&c["items"])
        .filter_map(|i| parse_track(&i["itemV2"]["data"], i["itemV2"]["_uri"].as_str()))
        .map(Arc::new)
        .collect();
    (tracks, following(c, offset + n, n).map(|o| More::Playlist(id.into(), o)))
}

/// A menor imagem com pelo menos `min` pixels, ou a maior que existir.
fn image(v: &Value, min: u64) -> String {
    let width = |i: &Value| i["width"].as_u64().or(i["maxWidth"].as_u64()).unwrap_or(300);
    let best = arr(v)
        .filter(|i| width(i) >= min)
        .min_by_key(|i| width(i))
        .or_else(|| arr(v).max_by_key(|i| width(i)));
    let url = best.and_then(|i| i["url"].as_str()).unwrap_or_default();
    if let Some(id) = url.strip_prefix("spotify:image:") {
        format!("https://i.scdn.co/image/{id}")
    } else if let Some(ids) = url.strip_prefix("spotify:mosaic:") {
        format!("https://mosaic.scdn.co/300/{}", ids.replace(':', ""))
    } else {
        url.into()
    }
}

fn album_card(v: &Value) -> Card {
    let parts = [year(v), people(v)];
    Card {
        uri: str_of(&v["uri"]),
        title: str_of(&v["name"]),
        subtitle: parts.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "),
        cover: image(&v["coverArt"]["sources"], 160),
    }
}

fn artist_card(v: &Value) -> Card {
    Card {
        uri: str_of(&v["uri"]),
        title: str_of(&v["profile"]["name"]),
        subtitle: "Artista".into(),
        cover: image(&v["visuals"]["avatarImage"]["sources"], 160),
    }
}

/// Cartão de um resultado embrulhado em `item` e `data`.
fn card(v: &Value) -> Option<Card> {
    let v = if v["item"].is_object() { &v["item"] } else { v };
    let v = if v["data"].is_object() { &v["data"] } else { v };
    let c = match v["__typename"].as_str()? {
        "Album" => album_card(v),
        "Artist" => artist_card(v),
        "Playlist" => Card {
            uri: str_of(&v["uri"]),
            title: str_of(&v["name"]),
            subtitle: "Playlist".into(),
            cover: image(&v["images"]["items"][0]["sources"], 160),
        },
        _ => return None,
    };
    (!c.uri.is_empty()).then_some(c)
}

/// Só músicas: episódios, arquivos locais e itens indisponíveis viram `None`.
fn parse_track(v: &Value, fallback: Option<&str>) -> Option<Track> {
    let uri = v["uri"].as_str().or(v["_uri"].as_str()).or(fallback)?;
    if !uri.starts_with("spotify:track:") || v["playability"]["playable"] == false {
        return None;
    }
    let ms = v["duration"]["totalMilliseconds"].as_u64().or(v["trackDuration"]["totalMilliseconds"].as_u64());
    let album = &v["albumOfTrack"];
    let covers = &album["coverArt"]["sources"];
    Some(Track {
        uri: uri.into(),
        name: v["name"].as_str()?.into(),
        artists: artists(v),
        album: str_of(&album["name"]),
        album_uri: str_of(&album["uri"]),
        cover_small: image(covers, 64),
        cover_large: image(covers, 500),
        duration_ms: ms.unwrap_or(0) as u32,
        explicit: v["contentRating"]["label"] == "EXPLICIT",
    })
}

/// O que outro aparelho está tocando, no formato da Web API.
fn parse_web_track(v: &Value) -> Option<Track> {
    let uri = v["uri"].as_str()?;
    let holder = if v["show"].is_object() { &v["show"] } else { &v["album"] };
    let mut artists: Vec<ArtistRef> = arr(&v["artists"])
        .map(|a| ArtistRef { name: str_of(&a["name"]), uri: str_of(&a["uri"]) })
        .collect();
    if artists.is_empty() {
        artists.push(ArtistRef { name: str_of(&holder["name"]), uri: String::new() });
    }
    Some(Track {
        uri: uri.into(),
        name: str_of(&v["name"]),
        artists,
        album: str_of(&holder["name"]),
        album_uri: str_of(&holder["uri"]),
        cover_small: image(&holder["images"], 64),
        cover_large: image(&holder["images"], 500),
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
        let h = tokio::spawn(async move {
            let mut seen = vec![];
            for (code, headers, body) in replies {
                let (mut s, _) = l.accept().await.unwrap();
                let (mut buf, mut got) = (vec![0; 8192], String::new());
                loop {
                    let n = s.read(&mut buf).await.unwrap();
                    got.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let Some((head, body)) = got.split_once("\r\n\r\n") else { continue };
                    let want = head.to_lowercase().split("content-length: ").nth(1)
                        .and_then(|r| r.lines().next()?.trim().parse::<usize>().ok()).unwrap_or(0);
                    if body.len() >= want {
                        break;
                    }
                }
                seen.push(got);
                let r = format!(
                    "HTTP/1.1 {code} X\r\nconnection: close\r\ncontent-length: {}\r\n{headers}\r\n{body}",
                    body.len()
                );
                s.write_all(r.as_bytes()).await.unwrap();
            }
            seen
        });
        let api = Api {
            auth: Auth::Fixed,
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            partner: format!("{base}/q"),
            player: format!("{base}/player"),
        };
        (api, h)
    }

    fn ok(v: Value) -> (u16, &'static str, String) {
        (200, "", json!({"data": v}).to_string())
    }

    fn cover() -> Value {
        json!({"sources": [{"url": "https://i/big", "width": 640}, {"url": "https://i/mid", "width": 300}, {"url": "https://i/tiny", "width": 64}]})
    }

    fn track(id: &str) -> Value {
        json!({"__typename": "Track", "uri": format!("spotify:track:{id}"), "name": id,
            "duration": {"totalMilliseconds": 1000}, "contentRating": {"label": "EXPLICIT"}, "playability": {"playable": true},
            "artists": {"items": [{"uri": "spotify:artist:a", "profile": {"name": "Ana"}}, {"uri": "spotify:artist:b", "profile": {"name": "Bia"}}]},
            "albumOfTrack": {"name": "Disco", "uri": "spotify:album:d", "coverArt": cover()}})
    }

    fn names_of(t: &[TrackRef]) -> Vec<&str> {
        t.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn parses_track_and_rejects_the_unplayable() {
        let t = parse_track(&track("x"), None).unwrap();
        assert_eq!(t.artist_line(), "Ana, Bia");
        assert_eq!((t.cover_small.as_str(), t.cover_large.as_str()), ("https://i/tiny", "https://i/big"));
        assert!(t.explicit);
        assert!(parse_track(&json!({"uri": "spotify:local:a:b:c:1", "name": "x"}), None).is_none());
        assert!(parse_track(&json!({"uri": "spotify:episode:a", "name": "x"}), None).is_none());
        assert!(parse_track(&Value::Null, Some("spotify:track:a")).is_none());
        let mut off = track("y");
        off["playability"]["playable"] = json!(false);
        assert!(parse_track(&off, None).is_none());
    }

    #[test]
    fn resolves_image_addresses() {
        let one = |u: &str| image(&json!([{"url": u}]), 64);
        assert_eq!(one("spotify:image:ab"), "https://i.scdn.co/image/ab");
        assert_eq!(one("spotify:mosaic:a:b:c:d"), "https://mosaic.scdn.co/300/abcd");
        assert_eq!(image(&json!([]), 64), "");
    }

    #[tokio::test]
    async fn playlist_paginates_by_what_came_not_by_what_plays() {
        let page = |items: Value| ok(json!({"playlistV2": {"__typename": "Playlist", "name": "P",
            "ownerV2": {"data": {"name": "Malu"}}, "content": {"totalCount": 3, "items": items}}}));
        let (api, h) = mock(vec![
            page(json!([{"itemV2": {"data": track("a")}}, {"itemV2": {"data": {"__typename": "NotFound"}}}])),
            page(json!([{"itemV2": {"_uri": "spotify:track:c", "data": {"name": "c"}}}])),
        ]).await;
        let (card, t, more) = api.playlist("P").await.unwrap();
        assert_eq!((card.title.as_str(), card.subtitle.as_str(), names_of(&t)), ("P", "Malu", vec!["a"]));
        assert_eq!(more, Some(More::Playlist("P".into(), 2)));
        let (t, more) = api.more(&more.unwrap()).await.unwrap();
        assert_eq!((names_of(&t), more), (vec!["c"], None));
        let seen = h.await.unwrap();
        assert!(seen[0].starts_with("POST /q "));
        assert!(seen[0].to_lowercase().contains("authorization: bearer tok"));
        assert!(seen[0].contains(PLAYLIST.1));
        assert!(seen[1].contains("\"offset\":2"));
    }

    #[tokio::test]
    async fn library_keeps_playlists_and_marks_own_ones() {
        let item = |id: &str, owner: &str| json!({"item": {"_uri": format!("spotify:playlist:{id}"),
            "data": {"__typename": "Playlist", "name": id, "ownerV2": {"data": {"uri": owner}}}}});
        let (api, _h) = mock(vec![ok(json!({"me": {"libraryV3": {"totalCount": 3, "items": [
            item("x", "spotify:user:me"), item("y", "spotify:user:other"),
            {"item": {"_uri": "spotify:album:z", "data": {"__typename": "Album", "name": "z"}}}]}}}))]).await;
        let l = api.playlists("spotify:user:me").await.unwrap();
        assert_eq!(l.iter().map(|p| (p.id.as_str(), p.writable)).collect::<Vec<_>>(), [("x", true), ("y", false)]);
    }

    #[tokio::test]
    async fn album_fills_its_tracks() {
        let mut t = track("a");
        t["albumOfTrack"] = Value::Null;
        let (api, _h) = mock(vec![ok(json!({"albumUnion": {"name": "Disco", "date": {"isoString": "2020-02-01T00:00:00Z"},
            "artists": track("a")["artists"], "coverArt": cover(), "tracksV2": {"totalCount": 1, "items": [{"track": t}]}}}))]).await;
        let (c, t) = api.album("d").await.unwrap();
        assert_eq!(c.subtitle, "2020 · Ana, Bia");
        assert_eq!((t[0].album.as_str(), t[0].album_uri.as_str(), t[0].cover_small.as_str()), ("Disco", "spotify:album:d", "https://i/tiny"));
    }

    #[tokio::test]
    async fn artist_merges_the_discography() {
        let rel = |u: &str, y: u32| json!({"uri": u, "name": u, "date": {"year": y}});
        let (api, _h) = mock(vec![ok(json!({"artistUnion": {"profile": {"name": "Ana"}, "discography": {
            "topTracks": {"items": [{"track": track("t")}]},
            "popularReleasesAlbums": {"items": [rel("spotify:album:1", 2001)]},
            "albums": {"items": [{"releases": {"items": [rel("spotify:album:1", 2001)]}}, {"releases": {"items": [rel("spotify:album:2", 2020)]}}]}}}}))]).await;
        let (c, top, albums) = api.artist("a").await.unwrap();
        assert_eq!((c.title.as_str(), top.len()), ("Ana", 1));
        assert_eq!(albums.iter().map(|c| c.subtitle.as_str()).collect::<Vec<_>>(), ["2020", "2001"]);
    }

    #[tokio::test]
    async fn search_mixes_cards() {
        let (api, _h) = mock(vec![ok(json!({"searchV2": {
            "tracksV2": {"items": [{"item": {"data": track("a")}}]},
            "artists": {"items": [{"data": {"__typename": "Artist", "uri": "spotify:artist:a", "profile": {"name": "Ana"}}}]},
            "albumsV2": {"items": [{"data": {"__typename": "PreRelease", "uri": "x"}}, {"data": {"__typename": "Album", "uri": "spotify:album:d", "name": "Disco"}}]}}}))]).await;
        let (t, c) = api.search("ana").await.unwrap();
        assert_eq!(names_of(&t), ["a"]);
        assert_eq!(c.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["Ana", "Disco"]);
    }

    #[tokio::test]
    async fn recents_split_songs_from_collections() {
        let e = |uri: &str| json!({"entity": {"_uri": uri, "data": {"identityTrait": {"name": "N", "contributors": {"items": [{"name": "Ana"}]}}}}});
        let (api, _h) = mock(vec![
            ok(json!({"lists": [{"items": {"items": [e("spotify:album:d"), e("spotify:track:a"), e("spotify:track:a"), e("spotify:user:@:collection")]}}]})),
            ok(json!({"trackUnion": track("a")})),
        ]).await;
        let (t, c) = api.recent().await.unwrap();
        assert_eq!((names_of(&t), c.len(), c[0].subtitle.as_str()), (vec!["a"], 1, "Ana"));
    }

    #[tokio::test]
    async fn likes_and_unlikes() {
        let (api, h) = mock(vec![ok(json!({"lookup": [{"data": {"saved": true}}]})), ok(json!({"x": 1})), ok(json!({"x": 1}))]).await;
        assert!(api.is_saved("spotify:track:a").await.unwrap());
        api.set_saved("spotify:track:a", true).await.unwrap();
        api.set_saved("spotify:track:a", false).await.unwrap();
        let seen = h.await.unwrap();
        assert!(seen[1].contains("\"addToLibrary\"") && seen[2].contains("\"removeFromLibrary\""));
    }

    #[tokio::test]
    async fn waits_on_rate_limit_once() {
        let me = ok(json!({"me": {"profile": {"username": "u", "uri": "spotify:user:u", "name": null}}}));
        let (api, h) = mock(vec![(429, "retry-after: 0\r\n", String::new()), me]).await;
        assert_eq!(api.me().await.unwrap(), ("spotify:user:u".into(), "u".into()));
        assert_eq!(h.await.unwrap().len(), 2);
        let (api, _h) = mock(vec![(429, "retry-after: 900\r\n", String::new())]).await;
        assert!(api.me().await.unwrap_err().to_string().contains("900 s"));
    }

    #[tokio::test]
    async fn explains_errors() {
        let (api, _h) = mock(vec![
            (200, "", json!({"errors": [{"message": "PersistedQueryNotFound"}]}).to_string()),
            (401, "", r#"{"error":{"message":"expired"}}"#.into()),
        ]).await;
        assert!(api.me().await.unwrap_err().to_string().contains("versão nova"));
        assert!(api.me().await.unwrap_err().to_string().contains("expired"));
    }

    #[tokio::test]
    async fn controls_another_device() {
        let (api, h) = mock(vec![(204, "", String::new()), (204, "", String::new())]).await;
        api.remote_play("dev", &["spotify:track:a".into()], 5).await.unwrap();
        api.remote("dev", RemoteCmd::Pause).await.unwrap();
        let seen = h.await.unwrap();
        assert!(seen[0].starts_with("PUT /player/play?device_id=dev ") && seen[0].contains("\"position_ms\":5"));
        assert!(seen[1].starts_with("PUT /player/pause?device_id=dev ") && seen[1].to_lowercase().contains("content-length: 0"));
    }
}
