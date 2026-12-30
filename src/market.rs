//! Traz as cores dos temas publicados no Marketplace do Spicetify.
//!
//! O Marketplace é uma busca por tópico no GitHub; cada repositório tem um
//! `manifest.json` que aponta para o seu `color.ini`. Só as cores são lidas: nada do
//! CSS nem do JavaScript dos temas é baixado.

use crate::{net, theme};
use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use serde_json::Value;
use std::{collections::HashSet, path::Path, time::Duration};

const RAW: &str = "https://raw.githubusercontent.com/";
const MAX_FILE: usize = 256 << 10;

async fn text(url: &str) -> Result<String> {
    let mut res = net::client().get(url).timeout(Duration::from_secs(15)).send().await?.error_for_status()?;
    let mut data = vec![];
    while let Some(b) = res.chunk().await? {
        data.extend_from_slice(&b);
        anyhow::ensure!(data.len() <= MAX_FILE.max(4 << 20), "arquivo grande demais");
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

struct Repo {
    name: String,
    branch: String,
}

async fn repos() -> Result<Vec<Repo>> {
    let list = text(&format!("{RAW}spicetify/marketplace/main/resources/blacklist.json")).await.context("lista de bloqueio")?;
    let list: Value = serde_json::from_str(&list)?;
    let blocked: HashSet<String> = list["repos"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| Some(u.as_str()?.trim_start_matches("https://github.com/").trim_end_matches('/').to_lowercase()))
        .collect();
    let mut out = vec![];
    for page in 1..=10 {
        let v = text(&format!("https://api.github.com/search/repositories?q=topic:spicetify-themes&per_page=100&page={page}")).await?;
        let v: Value = serde_json::from_str(&v)?;
        let items = v["items"].as_array().context("busca do GitHub")?;
        out.extend(items.iter().filter(|r| r["archived"] != true).filter_map(|r| {
            let name = r["full_name"].as_str()?;
            (!blocked.contains(&name.to_lowercase()))
                .then(|| Some(Repo { name: name.into(), branch: r["default_branch"].as_str()?.into() }))?
        }));
        if items.len() < 100 {
            break;
        }
    }
    Ok(out)
}

/// Nome e endereço de cada `color.ini` citado num manifesto.
fn schemes(manifest: &Value, repo: &str, branch: &str) -> Vec<(String, String)> {
    let one = std::slice::from_ref(manifest);
    manifest
        .as_array()
        .map_or(one, |a| a.as_slice())
        .iter()
        .filter_map(|m| {
            let path = m["schemes"].as_str()?.trim();
            let branch = m["branch"].as_str().unwrap_or(branch);
            let url = if path.contains("://") {
                path.starts_with(RAW).then(|| path.to_string())?
            } else {
                format!("{RAW}{repo}/{branch}/{}", path.trim_start_matches("./").trim_start_matches('/').replace(' ', "%20"))
            };
            let name = m["name"].as_str().unwrap_or(repo.split('/').next_back()?);
            Some((name.trim().to_string(), url))
        })
        .collect()
}

async fn of_repo(r: Repo) -> Result<String> {
    let m = text(&format!("{RAW}{}/{}/manifest.json", r.name, r.branch)).await?;
    let m: Value = serde_json::from_str(m.trim_start_matches('\u{feff}'))?;
    let mut out = String::new();
    for (name, url) in schemes(&m, &r.name, &r.branch).into_iter().take(12) {
        match text(&url).await {
            Ok(ini) if ini.len() <= MAX_FILE => out += &theme::prefixed(&ini, &name),
            Ok(_) => {}
            Err(e) => log::info!("cores de {}: {e:#}", r.name),
        }
    }
    Ok(out)
}

/// Baixa tudo para `dir/Marketplace.ini` e devolve quantos esquemas vieram.
pub async fn fetch(dir: &Path) -> Result<usize> {
    let mut parts: Vec<String> = stream::iter(repos().await?)
        .map(of_repo)
        .buffer_unordered(8)
        .filter_map(|r| async { r.ok().filter(|s| !s.is_empty()) })
        .collect()
        .await;
    parts.sort_by_key(|p| p.to_lowercase());
    let all = parts.concat();
    let n = theme::parse_ini(&all).len();
    anyhow::ensure!(n > 0, "nenhum tema veio");
    crate::config::write_private(&dir.join(theme::MARKET_FILE), all.as_bytes())?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_color_files() {
        let m = json!([{"name": "Lua", "schemes": "./src/color.ini"}, {"name": "Só CSS", "usercss": "x"},
            {"name": "Fora", "schemes": "https://evil.net/color.ini"}, {"schemes": "a b.ini", "branch": "dev"}]);
        assert_eq!(schemes(&m, "ana/tema", "main"), [
            ("Lua".to_string(), format!("{RAW}ana/tema/main/src/color.ini")),
            ("tema".to_string(), format!("{RAW}ana/tema/dev/a%20b.ini")),
        ]);
    }

    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn live_marketplace() {
        let dir = std::env::temp_dir().join(format!("spotirust-market-{}", std::process::id()));
        let t = std::time::Instant::now();
        let n = fetch(&dir).await.unwrap();
        println!("{n} esquemas em {:?}, {} KB", t.elapsed(), std::fs::metadata(dir.join(theme::MARKET_FILE)).unwrap().len() / 1024);
        assert!(theme::load_all(&dir).len() > n);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
