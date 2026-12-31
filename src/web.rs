//! Caminho rápido do YouTube e do SoundCloud: as mesmas consultas que os players deles
//! fazem para visitantes, sem abrir um processo. Quando algo falha, `ext` usa o yt-dlp.

use crate::{
    model::*,
    net,
    stream::Writer,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream::iter};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const WAIT: Duration = Duration::from_secs(12);
/// Quanto de áudio pedir por vez.
const PIECE: u64 = 2 << 20;
/// Um trecho de poucos segundos em 720p fica bem abaixo disto.
const MAX_PART: u64 = 16 << 20;

/// O áudio só vem dos servidores conhecidos, mesmo que uma resposta indique outro.
fn from_host(url: &str, hosts: &[&str]) -> Result<reqwest::Url> {
    let u: reqwest::Url = url.parse()?;
    let host = u.host_str().unwrap_or_default();
    let known = hosts.iter().any(|h| host == *h || host.strip_suffix(h).is_some_and(|x| x.ends_with('.')));
    if u.scheme() != "https" || !known {
        bail!("servidor inesperado");
    }
    Ok(u)
}

const SC_HOSTS: &[&str] = &["sndcdn.com", "soundcloud.cloud", "soundcloud.com"];

// YouTube

struct Client {
    number: &'static str,
    version: &'static str,
    agent: &'static str,
}

const WEB: Client = Client { number: "1", version: "2.20260708.00.00", agent: BROWSER };
/// Entrega o endereço do áudio pronto, sem precisar executar o JavaScript do player.
const VISION: Client = Client {
    number: "101",
    version: "1.02",
    agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
};

/// Identificador anônimo de visitante, que o YouTube entrega em qualquer resposta.
static VISITOR: Mutex<Option<String>> = Mutex::const_new(None);

async fn innertube(c: &Client, what: &str, mut body: Value, visitor: Option<&str>) -> Result<Value> {
    body["context"] = json!({"client": match c.number {
        "1" => json!({"clientName": "WEB", "clientVersion": c.version, "hl": "pt", "gl": "BR"}),
        _ => json!({"clientName": "VISIONOS", "clientVersion": c.version, "deviceMake": "Apple",
            "deviceModel": "RealityDevice17,1", "osName": "visionOS", "osVersion": "26.5.23O471", "hl": "pt", "gl": "BR"}),
    }});
    let mut req = net::client()
        .post(format!("https://www.youtube.com/youtubei/v1/{what}?prettyPrint=false"))
        .timeout(WAIT)
        .header("user-agent", c.agent)
        .header("origin", "https://www.youtube.com")
        .header("x-youtube-client-name", c.number)
        .header("x-youtube-client-version", c.version)
        .json(&body);
    if let Some(v) = visitor {
        req = req.header("x-goog-visitor-id", v);
    }
    Ok(sent(req).await?.json().await?)
}

/// Envia e confere a resposta. O erro sai sem o endereço, que nos links de áudio traz o
/// IP de quem pediu.
async fn sent(req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let clean = reqwest::Error::without_url;
    Ok(req.send().await.map_err(clean)?.error_for_status().map_err(clean)?)
}

fn runs(v: &Value) -> String {
    match v["simpleText"].as_str() {
        Some(s) => s.into(),
        None => v["runs"].as_array().into_iter().flatten().filter_map(|r| r["text"].as_str()).collect(),
    }
}

/// `1:02:03` para milissegundos.
fn clock(s: &str) -> Option<u32> {
    s.split(':').try_fold(0u32, |a, p| a.checked_mul(60)?.checked_add(p.parse().ok()?))?.checked_mul(1000)
}

/// A capa que vem na busca é WebP; estes endereços entregam sempre JPEG.
pub fn thumbs(id: &str) -> (String, String) {
    let at = |n: &str| format!("https://i.ytimg.com/vi/{id}/{n}.jpg");
    (at("mqdefault"), at("hqdefault"))
}

fn video(v: &Value) -> Option<(bool, Track)> {
    let id = v["videoId"].as_str().filter(|i| i.len() == 11)?;
    let who = runs(&v["longBylineText"]);
    let (cover_small, cover_large) = thumbs(id);
    Some((
        who.ends_with(" - Topic"),
        Track {
            uri: format!("youtube:{id}"),
            name: Some(runs(&v["title"])).filter(|t| !t.is_empty())?,
            artists: vec![ArtistRef { name: who.trim_end_matches(" - Topic").into(), uri: String::new() }],
            album: "YouTube".into(),
            // Transmissões ao vivo não têm duração e não são músicas.
            duration_ms: clock(&runs(&v["lengthText"]))?,
            cover_small,
            cover_large,
            ..Default::default()
        },
    ))
}

fn videos(v: &Value) -> Vec<(bool, Track)> {
    v["contents"]["twoColumnSearchResultsRenderer"]["primaryContents"]["sectionListRenderer"]["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["itemSectionRenderer"]["contents"].as_array().into_iter().flatten())
        .filter_map(|i| video(&i["videoRenderer"]))
        .collect()
}

async fn yt_results(q: &str) -> Result<Vec<(bool, Track)>> {
    // O filtro deixa só vídeos nos resultados.
    let v = innertube(&WEB, "search", json!({"query": q, "params": "EgIQAfABAQ=="}), None).await?;
    if let Some(id) = v["responseContext"]["visitorData"].as_str() {
        // Um que já funciona vale mais que um novo: ver `with_visitor`.
        VISITOR.lock().await.get_or_insert_with(|| id.into());
    }
    let list = videos(&v);
    if list.is_empty() && v["contents"].is_null() {
        bail!("resposta inesperada da busca do YouTube");
    }
    Ok(list)
}

pub async fn yt_search(q: &str) -> Result<Vec<TrackRef>> {
    Ok(yt_results(q).await?.into_iter().map(|(_, t)| Arc::new(t)).collect())
}

async fn visitor() -> Result<String> {
    if let Some(v) = VISITOR.lock().await.clone() {
        return Ok(v);
    }
    let v = innertube(&WEB, "visitor_id", json!({}), None).await?;
    let id = v["responseContext"]["visitorData"].as_str().context("sem identificador de visitante")?.to_string();
    *VISITOR.lock().await = Some(id.clone());
    Ok(id)
}

/// Endereços de áudio e vídeo prontos para baixar.
async fn yt_player(id: &str) -> Result<Value> {
    let vis = visitor().await?;
    let body = json!({"videoId": id, "contentCheckOk": true, "racyCheckOk": true});
    let v = innertube(&VISION, "player", body, Some(&vis)).await?;
    let state = &v["playabilityStatus"];
    if state["status"] != "OK" {
        bail!("YouTube: {}", state["reason"].as_str().unwrap_or("vídeo indisponível"));
    }
    Ok(v)
}

/// Os servidores recusam o áudio de alguns identificadores de visitante e de outros não.
/// Numa recusa, troca o identificador e tenta de novo, o que custa menos de um segundo.
async fn with_visitor<T, F: Future<Output = Result<T>>>(again: impl Fn() -> bool, work: impl Fn() -> F) -> Result<T> {
    let mut tries = 0;
    loop {
        match work().await {
            Err(e) if tries < 3 && again() => {
                tries += 1;
                log::info!("novo visitante depois de: {e:#}");
                *VISITOR.lock().await = None;
            }
            r => return r,
        }
    }
}

/// Imagem de um vídeo, baixada por trechos.
pub struct Video {
    url: reqwest::Url,
}

impl Video {
    pub async fn part(&self, at: u64, size: u64) -> Result<Vec<u8>> {
        ensure!(size > 0 && size <= MAX_PART, "trecho de vídeo grande demais");
        let req = net::client().get(self.url.clone()).header("user-agent", VISION.agent);
        let res = sent(req.header("range", format!("bytes={at}-{}", at + size - 1)).timeout(Duration::from_secs(20))).await?;
        ensure!(res.status().as_u16() == 206, "o servidor ignorou o trecho pedido");
        let b = res.bytes().await.map_err(|e| e.without_url())?;
        ensure!(b.len() as u64 == size, "trecho de vídeo cortado");
        Ok(b.into())
    }
}

/// O vídeo e o começo do arquivo dele, até o fim do índice.
/// `side` é o maior lado menor aceito: 360 para o painel, 720 para a página.
pub async fn yt_video(id: &str, side: u64) -> Result<(Video, Vec<u8>)> {
    with_visitor(|| true, || async {
        let v = yt_player(id).await?;
        let f = picture(&v["streamingData"]["adaptiveFormats"], side).context("este vídeo não tem imagem em H.264")?;
        let head = f["indexRange"]["end"].as_str().and_then(|n| n.parse::<u64>().ok()).context("vídeo sem índice")? + 1;
        let v = Video { url: from_host(f["url"].as_str().context("sem endereço")?, &["googlevideo.com"])? };
        let start = v.part(0, head).await?;
        Ok((v, start))
    })
    .await
}

/// O melhor H.264 até `max` linhas e 30 quadros.
fn picture(formats: &Value, max: u64) -> Option<&Value> {
    formats
        .as_array()?
        .iter()
        .filter(|f| f["mimeType"].as_str().is_some_and(|m| m.starts_with("video/mp4") && m.contains("avc1")))
        .filter(|f| f["url"].is_string() && f["indexRange"]["end"].is_string())
        .filter(|f| {
            let side = f["width"].as_u64().unwrap_or(0).min(f["height"].as_u64().unwrap_or(0));
            (1..=max).contains(&side) && f["fps"].as_u64().unwrap_or(30) <= 30
        })
        .max_by_key(|f| f["width"].as_u64().unwrap_or(0) * f["height"].as_u64().unwrap_or(0))
}

/// O videoclipe de uma faixa de outro serviço. Sem `strict`, na falta de um clipe de
/// verdade serve outro vídeo da mesma música.
pub async fn yt_clip(t: &Track, strict: bool) -> Result<String> {
    let q = format!("{} {} clipe oficial", t.artist_line().replace(',', ""), t.name);
    let mut list = yt_results(&q).await?;
    // Os canais " - Topic" só têm a capa parada.
    list.retain(|(topic, _)| !topic);
    pick_clip(t, &list, strict).with_context(|| format!("não achei um clipe de “{}”", t.name))
}

fn pick_clip(t: &Track, list: &[(bool, Track)], strict: bool) -> Option<String> {
    let real: Vec<_> = list.iter().filter(|(_, g)| is_clip(t, g)).cloned().collect();
    // Clipes costumam ter abertura ou cena no fim.
    pick(t, &real, 90).or_else(|| if strict { None } else { best(t, list) })
}

/// Do canal de quem canta, ou anunciado como vídeo oficial; nunca letra ou capa parada.
fn is_clip(t: &Track, g: &Track) -> bool {
    let title = words(&g.name);
    let has = |l: &[&str]| title.iter().any(|w| l.contains(&w.as_str()));
    if has(&["lyric", "lyrics", "letra", "letras", "legendado", "tradução", "audio", "áudio", "visualizer", "visualiser", "visualizador", "teaser", "reaction", "react", "bastidores"]) {
        return false;
    }
    // Uma palavra trocada já é outra coisa: "Can't Make a Joke" é paródia de "Can't Take a Joke".
    let main = t.name.split(" (").next().and_then(|n| n.split(" - ").next()).unwrap_or(&t.name);
    if !words(main).iter().all(|w| title.contains(w)) || other_version(&words(&t.name), &title) > 0 {
        return false;
    }
    let glue = |s: &str| words(s).concat();
    let channel = glue(&g.artist_line());
    let channel = ["vevo", "oficial", "official"].iter().fold(channel.as_str(), |c, end| c.strip_suffix(end).unwrap_or(c));
    t.artists.iter().any(|a| !a.name.is_empty() && glue(&a.name) == channel)
        || (has(&["official", "oficial"]) && has(&["video", "vídeo", "clip", "clipe", "videoclip", "videoclipe", "mv"]))
}

/// Faixas parecidas com um vídeo: o Mix que o YouTube monta para ele.
pub async fn yt_related(id: &str) -> Result<Vec<TrackRef>> {
    let vis = visitor().await?;
    let v = innertube(&WEB, "next", json!({"videoId": id, "playlistId": format!("RD{id}")}), Some(&vis)).await?;
    Ok(mix(&v, id))
}

fn mix(v: &Value, id: &str) -> Vec<TrackRef> {
    let page = &v["contents"]["twoColumnWatchNextResults"];
    let items = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut list: Vec<Track> = items(&page["playlist"]["playlist"]["contents"])
        .iter()
        .filter_map(|i| Some(video(&i["playlistPanelVideoRenderer"])?.1))
        .collect();
    if list.len() < 2 {
        // Nem todo vídeo tem Mix; os relacionados vêm sempre.
        let more = items(&page["secondaryResults"]["secondaryResults"]["results"]);
        list = more.iter().filter_map(|i| lockup(&i["lockupViewModel"])).collect();
    }
    list.retain(|t| t.uri.strip_prefix("youtube:") != Some(id));
    list.into_iter().map(Arc::new).collect()
}

/// O cartão novo dos vídeos relacionados.
fn lockup(v: &Value) -> Option<Track> {
    let id = v["contentId"].as_str().filter(|i| i.len() == 11)?;
    let meta = &v["metadata"]["lockupMetadataViewModel"];
    let who = &meta["metadata"]["contentMetadataViewModel"]["metadataRows"][0]["metadataParts"][0]["text"]["content"];
    let (cover_small, cover_large) = thumbs(id);
    Some(Track {
        uri: format!("youtube:{id}"),
        name: meta["title"]["content"].as_str()?.into(),
        artists: vec![ArtistRef { name: who.as_str().unwrap_or("YouTube").trim_end_matches(" - Topic").into(), uri: String::new() }],
        album: "YouTube".into(),
        duration_ms: badge(&v["contentImage"])?,
        cover_small,
        cover_large,
        ..Default::default()
    })
}

/// A duração escrita sobre a miniatura, onde quer que ela esteja.
fn badge(v: &Value) -> Option<u32> {
    match v {
        Value::Object(o) => o
            .get("thumbnailBadgeViewModel")
            .and_then(|b| clock(b["text"].as_str()?))
            .or_else(|| o.values().find_map(badge)),
        Value::Array(a) => a.iter().find_map(badge),
        _ => None,
    }
}

pub async fn yt_pour(id: &str, w: &Writer) -> Result<()> {
    with_visitor(|| w.is_empty() && !w.abandoned(), || yt_pour_once(id, w)).await
}

async fn yt_pour_once(id: &str, w: &Writer) -> Result<()> {
    let v = yt_player(id).await?;
    let f = original(&v["streamingData"]["adaptiveFormats"]).context("sem áudio AAC")?;
    let url = from_host(f["url"].as_str().context("sem endereço")?, &["googlevideo.com"])?;
    let size: Option<u64> = f["contentLength"].as_str().and_then(|n| n.parse().ok());
    w.expect(size.unwrap_or(0));
    let mut at = 0;
    // Intervalos grandes, ou nenhum, saem no ritmo da reprodução: 20 MB levavam mais de
    // dez minutos. Aos pedaços a mesma faixa chega em dois segundos.
    while size.is_none_or(|s| at < s) {
        let end = size.map_or(at + PIECE, |s| s.min(at + PIECE));
        let req = net::client().get(url.clone()).header("user-agent", VISION.agent);
        let res = sent(req.header("range", format!("bytes={at}-{}", end - 1))).await?;
        let n = pour(res, w).await?;
        at += n;
        match size {
            Some(s) if at != end => bail!("o YouTube cortou o áudio em {at} de {s} bytes"),
            None if n < PIECE => break,
            _ => {}
        }
    }
    Ok(())
}

/// O AAC do vídeo. Nos dublados há um por idioma, e só o original interessa.
fn original(formats: &Value) -> Option<&Value> {
    let aac = || formats.as_array().into_iter().flatten().filter(|f| f["itag"] == 140 && f["url"].is_string());
    aac().find(|f| f["audioTrack"]["audioIsDefault"] == true).or_else(|| aac().next())
}

async fn pour(mut res: reqwest::Response, w: &Writer) -> Result<u64> {
    let mut n = 0;
    while let Some(part) = tokio::time::timeout(Duration::from_secs(20), res.chunk()).await.context("o download parou")?.map_err(|e| e.without_url())? {
        w.push(&part)?;
        n += part.len() as u64;
    }
    Ok(n)
}

/// Palavras em minúsculas, sem pontuação.
fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// O quanto um vídeo parece ser a faixa pedida. `None` descarta.
fn score(want: &Track, got: &Track, official: bool, slack: i32) -> Option<i32> {
    let off = want.duration_ms.abs_diff(got.duration_ms) as i32 / 1000;
    if off > slack {
        return None;
    }
    let all = words(&format!("{} {}", got.name, got.artist_line()));
    let title = words(&want.name);
    let hit = title.iter().filter(|w| all.contains(w)).count() as i32;
    if hit * 2 < title.len() as i32 {
        return None;
    }
    let artist = want.artists.first().map(|a| words(&a.name)).unwrap_or_default();
    let mut s = 40 * hit / title.len().max(1) as i32 - (2 * off).min(40);
    s += if !artist.is_empty() && artist.iter().all(|w| all.contains(w)) { 30 } else { 0 };
    s += if official { 25 } else { 0 };
    // Versões alteradas só servem quando a original também é uma.
    Some(s - 35 * other_version(&title, &all))
}

/// Quantas marcas de versão alterada estão em só um dos dois.
fn other_version(a: &[String], b: &[String]) -> i32 {
    ["live", "vivo", "cover", "karaoke", "remix", "slowed", "sped", "nightcore", "instrumental", "8d", "reverb", "bass", "parody", "paródia"]
        .iter()
        .filter(|w| a.iter().any(|x| x == *w) != b.iter().any(|x| x == *w))
        .count() as i32
}

/// O vídeo do YouTube que corresponde a uma faixa do Spotify.
pub async fn yt_match(t: &Track) -> Result<String> {
    let q = format!("{} {}", t.artist_line().replace(',', ""), t.name);
    let list = yt_results(&q).await?;
    best(t, &list).with_context(|| format!("não achei “{}” no YouTube", t.name))
}

fn best(t: &Track, list: &[(bool, Track)]) -> Option<String> {
    pick(t, list, 20)
}

/// `slack`: diferença de duração aceita, em segundos.
fn pick(t: &Track, list: &[(bool, Track)], slack: i32) -> Option<String> {
    list.iter()
        .enumerate()
        .filter_map(|(i, (topic, g))| Some((score(t, g, *topic, slack)? - i as i32, g)))
        .max_by_key(|(s, _)| *s)
        .and_then(|(_, g)| g.uri.strip_prefix("youtube:").map(String::from))
}

// SoundCloud

static SC_ID: Mutex<Option<String>> = Mutex::const_new(None);

fn find_id(text: &str, before: &str) -> Option<String> {
    let rest = &text[text.find(before)? + before.len()..];
    let rest = rest.trim_start_matches([' ', ':', '"', '\'']);
    let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    (id.len() == 32).then_some(id)
}

/// O identificador público que o site do SoundCloud usa para visitantes.
async fn sc_id() -> Result<String> {
    let mut slot = SC_ID.lock().await;
    if let Some(id) = &*slot {
        return Ok(id.clone());
    }
    let get = |u: String| async move {
        anyhow::Ok(sent(net::client().get(u).header("user-agent", BROWSER).timeout(WAIT)).await?.text().await?)
    };
    let page = get("https://soundcloud.com/".into()).await?;
    let mut id = page.find("\"apiClient\"").and_then(|i| find_id(&page[i..], "\"id\""));
    if id.is_none() {
        let js: Vec<&str> = page
            .split("src=\"")
            .skip(1)
            .filter_map(|s| s.split('"').next())
            .filter(|u| u.starts_with("https://a-v2.sndcdn.com/") && u.ends_with(".js"))
            .collect();
        for u in js.into_iter().rev() {
            id = find_id(&get(u.into()).await?, "client_id:");
            if id.is_some() {
                break;
            }
        }
    }
    *slot = id.clone();
    id.context("o SoundCloud mudou a página inicial")
}

async fn sc_get(url: &str, query: &[(&str, &str)]) -> Result<Value> {
    if !url.starts_with("https://api-v2.soundcloud.com/") {
        bail!("endereço inesperado do SoundCloud");
    }
    for again in [true, false] {
        let id = sc_id().await?;
        let res = net::client()
            .get(url)
            .query(query)
            .query(&[("client_id", id.as_str())])
            .header("user-agent", BROWSER)
            .timeout(WAIT)
            .send()
            .await
            .map_err(|e| e.without_url())?;
        if again && matches!(res.status().as_u16(), 401 | 403) {
            *SC_ID.lock().await = None;
            continue;
        }
        return Ok(res.error_for_status().map_err(|e| e.without_url())?.json().await?);
    }
    bail!("o SoundCloud recusou o pedido")
}

fn sc_track(v: &Value) -> Option<Track> {
    let art = v["artwork_url"].as_str().or(v["user"]["avatar_url"].as_str()).unwrap_or_default();
    let link = v["permalink_url"].as_str().filter(|u| u.starts_with("https://soundcloud.com/"))?;
    Some(Track {
        uri: format!("soundcloud:{link}"),
        name: v["title"].as_str()?.into(),
        artists: vec![ArtistRef { name: v["user"]["username"].as_str().unwrap_or("SoundCloud").into(), uri: String::new() }],
        album: "SoundCloud".into(),
        duration_ms: v["duration"].as_u64().unwrap_or(0) as u32,
        cover_small: art.replace("-large.", "-t120x120."),
        cover_large: art.replace("-large.", "-t500x500."),
        ..Default::default()
    })
}

/// Só faixas que tocam inteiras: as de assinantes vêm como prévia ou protegidas.
fn sc_stream(v: &Value) -> Option<&str> {
    let all = v["media"]["transcodings"].as_array()?;
    ["aac_160k", "aac_96k", "mp3"].iter().find_map(|p| {
        all.iter()
            .find(|t| {
                t["preset"].as_str().is_some_and(|x| x.starts_with(p))
                    && t["format"]["protocol"] == "hls"
                    && t["snipped"] != true
            })?["url"]
            .as_str()
    })
}

pub async fn sc_search(q: &str) -> Result<Vec<TrackRef>> {
    let v = sc_get("https://api-v2.soundcloud.com/search/tracks", &[("q", q), ("limit", "40")]).await?;
    let list = v["collection"].as_array().context("resposta inesperada do SoundCloud")?;
    Ok(list.iter().filter(|t| sc_stream(t).is_some()).filter_map(sc_track).map(Arc::new).collect())
}

/// Endereços dos trechos de uma lista HLS, começando pelo cabeçalho.
fn segments(list: &str, base: &reqwest::Url) -> Result<Vec<reqwest::Url>> {
    let mut out = vec![];
    for l in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if l.starts_with("#EXT-X-KEY") && !l.contains("METHOD=NONE") {
            bail!("faixa protegida");
        }
        let u = match l.strip_prefix("#EXT-X-MAP:") {
            Some(m) => m.split("URI=\"").nth(1).and_then(|s| s.split('"').next()),
            None if l.starts_with('#') => None,
            None => Some(l),
        };
        if let Some(u) = u {
            out.push(from_host(base.join(u)?.as_str(), SC_HOSTS)?);
        }
    }
    if out.is_empty() {
        bail!("lista de áudio vazia");
    }
    Ok(out)
}

pub async fn sc_related(link: &str) -> Result<Vec<TrackRef>> {
    let v = sc_get("https://api-v2.soundcloud.com/resolve", &[("url", link)]).await?;
    let id = v["id"].as_u64().context("faixa sem número")?;
    let v = sc_get(&format!("https://api-v2.soundcloud.com/tracks/{id}/related"), &[("limit", "30")]).await?;
    let list = v["collection"].as_array().context("resposta inesperada do SoundCloud")?;
    Ok(list.iter().filter(|t| sc_stream(t).is_some()).filter_map(sc_track).map(Arc::new).collect())
}

pub async fn sc_pour(link: &str, w: &Writer) -> Result<()> {
    let v = sc_get("https://api-v2.soundcloud.com/resolve", &[("url", link)]).await?;
    let api = sc_stream(&v).context("esta faixa só toca no app do SoundCloud")?;
    let auth = v["track_authorization"].as_str().unwrap_or_default();
    let v = sc_get(api, &[("track_authorization", auth)]).await?;
    let res = sent(net::client().get(from_host(v["url"].as_str().context("sem endereço")?, SC_HOSTS)?).timeout(WAIT)).await?;
    let base = res.url().clone();
    let parts = segments(&res.text().await.map_err(|e| e.without_url())?, &base)?;
    let mut got = iter(parts)
        .map(|u| async move {
            anyhow::Ok(sent(net::client().get(u).timeout(Duration::from_secs(20))).await?.bytes().await.map_err(|e| e.without_url())?)
        })
        .buffered(3);
    while let Some(b) = got.next().await {
        w.push(&b?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, artist: &str, secs: u32) -> Track {
        Track { uri: format!("youtube:{name}"), name: name.into(), artists: vec![ArtistRef { name: artist.into(), uri: String::new() }], duration_ms: secs * 1000, ..Default::default() }
    }

    #[test]
    fn reads_youtube_results() {
        let v = json!({"contents": {"twoColumnSearchResultsRenderer": {"primaryContents": {"sectionListRenderer": {"contents": [{"itemSectionRenderer": {"contents": [
            {"videoRenderer": {"videoId": "lj4VncsqFQw", "title": {"runs": [{"text": "Jazz "}, {"text": "Piano"}]}, "longBylineText": {"runs": [{"text": "Banda - Topic"}]}, "lengthText": {"simpleText": "1:02:03"}}},
            {"videoRenderer": {"videoId": "AAAAAAAAAAA", "title": {"runs": [{"text": "Ao vivo agora"}]}}},
            {"adSlotRenderer": {}}]}}]}}}}});
        let r = videos(&v);
        assert_eq!(r.len(), 1);
        assert!(r[0].0);
        assert_eq!((r[0].1.name.as_str(), r[0].1.artist_line().as_str(), r[0].1.duration_ms), ("Jazz Piano", "Banda", 3_723_000));
        assert!(r[0].1.cover_small.ends_with("/lj4VncsqFQw/mqdefault.jpg"));
    }

    #[test]
    fn picks_the_same_recording() {
        let want = t("Grammys", "Drake", 220);
        let list = vec![
            (false, t("Grammys (slowed + reverb)", "Drake fan", 222)),
            (false, t("Outra coisa", "Drake", 220)),
            (true, t("Grammys (feat. Future)", "Drake", 220)),
            (false, t("Drake - Grammys", "Letras", 900)),
        ];
        assert_eq!(best(&want, &list).unwrap(), "Grammys (feat. Future)");
        assert_eq!(best(&want, &list[1..2]), None);
        // Se a original já é acelerada, a versão acelerada é a certa.
        let want = t("On My Own (sped up)", "Darci", 143);
        let list = [(true, t("On My Own", "Darci", 150)), (false, t("On My Own (sped up)", "Darci", 143))];
        assert_eq!(best(&want, &list).unwrap(), "On My Own (sped up)");
    }

    #[test]
    fn the_panel_only_takes_real_clips() {
        let want = t("Poland", "Lil Yachty", 83);
        let lyric = (false, t("Lil Yachty - Poland (Lyrics)", "Classic Lyrics", 83));
        let audio = (false, t("Poland (Official Audio)", "Lil Yachty", 83));
        let fan = (false, t("Lil Yachty - Poland", "Fã", 83));
        let clip = (false, t("Lil Yachty - Poland (Directed by Cole Bennett)", "LilYachtyVEVO", 120));
        let label = (false, t("Lil Yachty - Poland (Official Video)", "Gravadora", 95));
        let list = [lyric.clone(), audio, fan];
        assert_eq!(pick_clip(&want, &list, true), None);
        assert!(pick_clip(&want, &list, false).is_some(), "na página, outro vídeo serve");
        for c in [clip, label] {
            assert_eq!(pick_clip(&want, &[lyric.clone(), c.clone()], true).as_deref(), c.1.uri.strip_prefix("youtube:"));
        }
        assert_eq!(pick_clip(&want, &[(false, t("Lil Yachty - Poland (Official Video)", "Lil Yachty", 400))], true), None);
        for (want, got) in [
            (t("Can't Take A Joke", "Drake", 163), t("Can't Make a Joke - Official Music Video (Rocket League Drake Parody)", "Outro", 160)),
            (t("On My Own (sped up)", "Darci", 143), t("Darci - On My Own (Skeler Remix) (Official)", "Darci", 150)),
        ] {
            assert_eq!(pick_clip(&want, &[(false, got)], true), None, "{}", want.name);
        }
        let got = t("Apashe - Majesty (ft. Wasiu) [Official Music Video]", "Trap City", 267);
        assert!(pick_clip(&t("Majesty (feat. Wasiu)", "Apashe", 267), &[(false, got)], true).is_some());
    }

    #[test]
    fn reads_soundcloud() {
        let tr = |p: &str, proto: &str, cut: bool| json!({"preset": p, "url": format!("https://api-v2.soundcloud.com/{p}"), "format": {"protocol": proto}, "snipped": cut});
        let mut v = json!({"title": "Som", "duration": 5000, "permalink_url": "https://soundcloud.com/f/som", "artwork_url": "https://i/a-large.jpg",
            "user": {"username": "Fulana"}, "media": {"transcodings": [tr("aac_96k", "hls", false), tr("aac_160k", "hls", false)]}});
        assert_eq!(sc_stream(&v), Some("https://api-v2.soundcloud.com/aac_160k"));
        assert_eq!(sc_track(&v).unwrap().cover_large, "https://i/a-t500x500.jpg");
        v["media"]["transcodings"] = json!([tr("aac_160k", "ctr-encrypted-hls", false), tr("mp3_1_0", "hls", true)]);
        assert_eq!(sc_stream(&v), None);
        let id = "a".repeat(32);
        assert_eq!(find_id(&format!("x,client_id:\"{id}\",y"), "client_id:"), Some(id));
    }

    #[test]
    fn picks_the_original_audio() {
        let f = |itag: u32, url: &str, main: Option<bool>| json!({"itag": itag, "url": url, "audioTrack": main.map(|m| json!({"audioIsDefault": m}))});
        let dubbed = json!([f(251, "x", Some(true)), f(140, "en", Some(false)), f(140, "pt", Some(true))]);
        assert_eq!(original(&dubbed).unwrap()["url"], "pt");
        assert_eq!(original(&json!([f(140, "a", None)])).unwrap()["url"], "a");
        assert!(original(&json!([{"itag": 140}])).is_none());
    }

    #[tokio::test]
    async fn retries_with_another_visitor() {
        let n = std::cell::Cell::new(0);
        let work = || async {
            n.set(n.get() + 1);
            if n.get() < 3 { bail!("403") } else { Ok(n.get()) }
        };
        assert_eq!(with_visitor(|| true, work).await.unwrap(), 3);
        n.set(0);
        assert!(with_visitor(|| false, work).await.is_err());
        assert_eq!(n.get(), 1);
    }

    #[test]
    fn picks_picture_and_mix() {
        let f = |mime: &str, w: u32, h: u32, fps: u32| json!({"mimeType": mime, "width": w, "height": h, "fps": fps, "url": "https://x", "indexRange": {"end": "9"}});
        let avc = "video/mp4; codecs=\"avc1.4d401f\"";
        let l = json!([f(avc, 1920, 1080, 25), f(avc, 1280, 720, 50), f(avc, 854, 480, 25), f(avc, 640, 360, 25), f("video/webm; codecs=\"vp9\"", 1280, 720, 25)]);
        assert_eq!(picture(&l, 720).unwrap()["height"], 480);
        assert_eq!(picture(&l, 360).unwrap()["height"], 360);
        assert_eq!(picture(&json!([f(avc, 720, 1280, 30)]), 720).unwrap()["height"], 1280);
        assert!(picture(&json!([{"mimeType": avc}]), 720).is_none());
        let item = |id: &str| json!({"playlistPanelVideoRenderer": {"videoId": id, "title": {"simpleText": "T"}, "longBylineText": {"runs": [{"text": "A"}]}, "lengthText": {"simpleText": "3:01"}}});
        let v = json!({"contents": {"twoColumnWatchNextResults": {"playlist": {"playlist": {"contents": [item("AAAAAAAAAAA"), item("BBBBBBBBBBB")]}}}}});
        let m = mix(&v, "AAAAAAAAAAA");
        assert_eq!((m.len(), m[0].uri.as_str(), m[0].duration_ms), (1, "youtube:BBBBBBBBBBB", 181_000));
        assert!(mix(&json!({}), "x").is_empty());
        let card = json!({"lockupViewModel": {"contentId": "CCCCCCCCCCC",
            "contentImage": {"thumbnailViewModel": {"overlays": [{"x": {"badges": [{"thumbnailBadgeViewModel": {"text": "2:05"}}]}}]}},
            "metadata": {"lockupMetadataViewModel": {"title": {"content": "C"}, "metadata": {"contentMetadataViewModel": {"metadataRows": [{"metadataParts": [{"text": {"content": "Banda"}}]}]}}}}}});
        let v = json!({"contents": {"twoColumnWatchNextResults": {"secondaryResults": {"secondaryResults": {"results": [card, {"continuationItemRenderer": {}}]}}}}});
        let m = mix(&v, "x");
        assert_eq!((m.len(), m[0].name.as_str(), m[0].artist_line().as_str(), m[0].duration_ms), (1, "C", "Banda", 125_000));
    }

    #[test]
    fn reads_hls() {
        let base = "https://h.sndcdn.com/a/list.m3u8?x=1".parse().unwrap();
        let s = segments("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?s=1\"\n#EXTINF:9,\nseg1.m4s\n#EXTINF:9,\nhttps://o.soundcloud.cloud/2\n", &base).unwrap();
        assert_eq!(s.iter().map(|u| u.as_str()).collect::<Vec<_>>(), ["https://h.sndcdn.com/a/init.mp4?s=1", "https://h.sndcdn.com/a/seg1.m4s", "https://o.soundcloud.cloud/2"]);
        assert!(segments("https://evil.net/x", &base).is_err() && segments("http://a.sndcdn.com/x", &base).is_err());
        assert!(from_host("https://evilsndcdn.com/x", SC_HOSTS).is_err());
        assert!(segments("#EXT-X-KEY:METHOD=SAMPLE-AES\nx", &base).is_err());
    }
}
