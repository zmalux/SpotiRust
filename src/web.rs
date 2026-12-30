//! Caminho rápido do YouTube e do SoundCloud: as mesmas consultas que os players deles
//! fazem para visitantes, sem abrir um processo. Quando algo falha, `ext` usa o yt-dlp.

use crate::{
    model::*,
    net,
    stream::Writer,
};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{StreamExt, stream::iter};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const WAIT: Duration = Duration::from_secs(12);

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
    Ok(req.send().await?.error_for_status()?.json().await?)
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
        *VISITOR.lock().await = Some(id.into());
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

pub async fn yt_pour(id: &str, w: &Writer) -> Result<()> {
    let vis = visitor().await?;
    let body = json!({"videoId": id, "contentCheckOk": true, "racyCheckOk": true});
    let v = innertube(&VISION, "player", body, Some(&vis)).await?;
    let state = &v["playabilityStatus"];
    if state["status"] != "OK" {
        *VISITOR.lock().await = None;
        bail!("YouTube: {}", state["reason"].as_str().unwrap_or("vídeo indisponível"));
    }
    let f = v["streamingData"]["adaptiveFormats"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f["itag"] == 140 && f["url"].is_string())
        .context("sem áudio AAC")?;
    let url = from_host(f["url"].as_str().context("sem endereço")?, &["googlevideo.com"])?;
    let size: Option<u64> = f["contentLength"].as_str().and_then(|n| n.parse().ok());
    let mut req = net::client().get(url).header("user-agent", VISION.agent);
    if let Some(n) = size {
        // Pedindo a faixa inteira como intervalo ela vem em menos de um segundo; sem
        // isso o YouTube entrega no ritmo da reprodução.
        req = req.header("range", format!("bytes=0-{}", n.saturating_sub(1)));
    }
    let res = req.send().await?.error_for_status()?;
    w.expect(size.unwrap_or(0));
    let n = pour(res, w).await?;
    match size {
        Some(s) if s != n => Err(anyhow!("o YouTube cortou o áudio em {n} de {s} bytes")),
        _ => Ok(()),
    }
}

async fn pour(mut res: reqwest::Response, w: &Writer) -> Result<u64> {
    let mut n = 0;
    while let Some(part) = tokio::time::timeout(Duration::from_secs(20), res.chunk()).await.context("o download parou")?? {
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
fn score(want: &Track, got: &Track, official: bool) -> Option<i32> {
    let off = want.duration_ms.abs_diff(got.duration_ms) as i32 / 1000;
    if off > 20 {
        return None;
    }
    let all = words(&format!("{} {}", got.name, got.artist_line()));
    let title = words(&want.name);
    let hit = title.iter().filter(|w| all.contains(w)).count() as i32;
    if hit * 2 < title.len() as i32 {
        return None;
    }
    let artist = want.artists.first().map(|a| words(&a.name)).unwrap_or_default();
    let mut s = 40 * hit / title.len().max(1) as i32 - 2 * off;
    s += if !artist.is_empty() && artist.iter().all(|w| all.contains(w)) { 30 } else { 0 };
    s += if official { 25 } else { 0 };
    // Versões alteradas só servem quando a original também é uma.
    for w in ["live", "vivo", "cover", "karaoke", "remix", "slowed", "sped", "nightcore", "instrumental", "8d", "reverb", "bass"] {
        if all.iter().any(|a| a == w) != title.iter().any(|a| a == w) {
            s -= 35;
        }
    }
    Some(s)
}

/// O vídeo do YouTube que corresponde a uma faixa do Spotify.
pub async fn yt_match(t: &Track) -> Result<String> {
    let q = format!("{} {}", t.artist_line().replace(',', ""), t.name);
    let list = yt_results(&q).await?;
    best(t, &list).with_context(|| format!("não achei “{}” no YouTube", t.name))
}

fn best(t: &Track, list: &[(bool, Track)]) -> Option<String> {
    list.iter()
        .enumerate()
        .filter_map(|(i, (topic, g))| Some((score(t, g, *topic)? - i as i32, g)))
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
        anyhow::Ok(net::client().get(u).header("user-agent", BROWSER).timeout(WAIT).send().await?.error_for_status()?.text().await?)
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

pub async fn sc_pour(link: &str, w: &Writer) -> Result<()> {
    let v = sc_get("https://api-v2.soundcloud.com/resolve", &[("url", link)]).await?;
    let api = sc_stream(&v).context("esta faixa só toca no app do SoundCloud")?;
    let auth = v["track_authorization"].as_str().unwrap_or_default();
    let v = sc_get(api, &[("track_authorization", auth)]).await?;
    let res = net::client().get(from_host(v["url"].as_str().context("sem endereço")?, SC_HOSTS)?).timeout(WAIT).send().await?.error_for_status()?;
    let base = res.url().clone();
    let parts = segments(&res.text().await?, &base)?;
    let mut got = iter(parts)
        .map(|u| async move {
            anyhow::Ok(net::client().get(u).timeout(Duration::from_secs(20)).send().await?.error_for_status()?.bytes().await?)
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
    fn reads_hls() {
        let base = "https://h.sndcdn.com/a/list.m3u8?x=1".parse().unwrap();
        let s = segments("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?s=1\"\n#EXTINF:9,\nseg1.m4s\n#EXTINF:9,\nhttps://o.soundcloud.cloud/2\n", &base).unwrap();
        assert_eq!(s.iter().map(|u| u.as_str()).collect::<Vec<_>>(), ["https://h.sndcdn.com/a/init.mp4?s=1", "https://h.sndcdn.com/a/seg1.m4s", "https://o.soundcloud.cloud/2"]);
        assert!(segments("https://evil.net/x", &base).is_err() && segments("http://a.sndcdn.com/x", &base).is_err());
        assert!(from_host("https://evilsndcdn.com/x", SC_HOSTS).is_err());
        assert!(segments("#EXT-X-KEY:METHOD=SAMPLE-AES\nx", &base).is_err());
    }
}
