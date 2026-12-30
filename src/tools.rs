//! Baixa e mantém em dia o yt-dlp e o QuickJS, usados só para YouTube e SoundCloud.
//!
//! Vêm das releases oficiais no GitHub, na primeira busca, e ficam em `<home>/tools`.
//! O yt-dlp envelhece rápido, por isso é conferido de tempos em tempos.

use crate::net;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::Mutex};

const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";
const DAY: Duration = Duration::from_secs(86_400);

/// Versão "em pasta" no Windows: abre bem mais rápido que o executável único, que se
/// extrai para a pasta temporária a cada uso.
const ASSET: &str = if cfg!(windows) {
    if cfg!(target_arch = "aarch64") { "yt-dlp_win_arm64.zip" } else { "yt-dlp_win.zip" }
} else if cfg!(target_os = "macos") {
    "yt-dlp_macos"
} else if cfg!(target_arch = "aarch64") {
    "yt-dlp_linux_aarch64"
} else {
    "yt-dlp_linux"
};
const EXE: &str = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };

/// O YouTube exige rodar um pouco de JavaScript. Versão fixa, com o hash conferido aqui.
const QJS_URL: &str = "https://github.com/quickjs-ng/quickjs/releases/download/v0.19.0";
const QJS: Option<(&str, &str)> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some(("qjs-windows-x86_64.exe", "b1315b129faab4fd7fa466946289f33446917476e86cbb5ad523124318e6628c"))
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some(("qjs-linux-x86_64", "a3ccc5e977de30b9441a9100fa07479f2e307330d9df6cd62dec0ea7e14393cb"))
} else {
    None
};

pub struct Tools {
    pub ytdlp: PathBuf,
    pub qjs: Option<PathBuf>,
}

static LOCK: Mutex<()> = Mutex::const_new(());

fn root(home: &Path) -> PathBuf {
    home.join("tools")
}

/// A versão instalada, se o executável ainda estiver lá.
fn installed(home: &Path) -> Option<(String, PathBuf)> {
    let tag = std::fs::read_to_string(root(home).join("yt-dlp.version")).ok()?;
    let exe = root(home).join(format!("yt-dlp-{tag}")).join(EXE);
    exe.is_file().then_some((tag, exe))
}

/// Há quanto tempo a versão foi conferida.
fn age(home: &Path) -> Duration {
    std::fs::metadata(root(home).join("yt-dlp.version"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .unwrap_or(DAY * 365)
}

/// Devolve as ferramentas prontas. `notify` avisa quando é preciso esperar o download.
pub async fn ensure(home: &Path, notify: &(dyn Fn(&str) + Send + Sync)) -> Result<Tools> {
    // Uma cópia posta à mão tem prioridade e nunca é atualizada pelo app.
    let own = home.join("bin").join(EXE);
    if own.is_file() {
        return Ok(Tools { ytdlp: own, qjs: qjs_path(home).filter(|p| p.is_file()) });
    }
    let _one = LOCK.lock().await;
    let ytdlp = match installed(home) {
        Some((_, exe)) => {
            if age(home) > DAY * 3 {
                let home = home.to_path_buf();
                tokio::spawn(async move {
                    if let Err(e) = update(&home, DAY * 3).await {
                        log::warn!("atualizar o yt-dlp: {e:#}");
                    }
                });
            }
            exe
        }
        None => {
            notify("Preparando YouTube e SoundCloud, só desta vez…");
            install(home).await.context("não consegui baixar o componente de YouTube e SoundCloud")?
        }
    };
    let qjs = match qjs(home).await {
        Ok(p) => p,
        Err(e) => {
            log::warn!("QuickJS: {e:#}");
            None
        }
    };
    Ok(Tools { ytdlp, qjs })
}

/// Troca o yt-dlp por uma versão nova, se a última conferência for mais velha que `min`.
/// Devolve `true` se algo mudou.
pub async fn update(home: &Path, min: Duration) -> Result<bool> {
    let _one = LOCK.lock().await;
    let Some((old, _)) = installed(home).filter(|_| age(home) > min) else { return Ok(false) };
    install(home).await?;
    let changed = installed(home).is_some_and(|(new, _)| new != old);
    if changed {
        // No Windows falha se ainda houver um yt-dlp aberto; sobra uma pasta, nada mais.
        let _ = std::fs::remove_dir_all(root(home).join(format!("yt-dlp-{old}")));
    }
    Ok(changed)
}

async fn install(home: &Path) -> Result<PathBuf> {
    // A soma oficial do pacote mais novo identifica a versão, sem consultar a API do GitHub.
    let get = |f: &str| {
        let url = format!("{YTDLP}/{f}");
        async move { anyhow::Ok(net::client().get(url).send().await?.error_for_status()?.bytes().await?) }
    };
    let (sums, sig) = tokio::try_join!(get("SHA2-256SUMS"), get("SHA2-256SUMS.sig"))?;
    signed(&sums, &sig).context("assinatura do yt-dlp")?;
    let sums = std::str::from_utf8(&sums)?;
    let sum = sum_of(sums, ASSET).context("arquivo sem soma de verificação")?;
    let tag = &sum[..16];
    let dir = root(home).join(format!("yt-dlp-{tag}"));
    let exe = dir.join(EXE);
    if !exe.is_file() {
        let tmp = root(home).join("baixando");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        let file = tmp.join(ASSET);
        download(&format!("{YTDLP}/{ASSET}"), &file, sum).await?;
        if ASSET.ends_with(".zip") {
            unzip(&file, &tmp).await?;
            std::fs::remove_file(&file)?;
        } else {
            std::fs::rename(&file, tmp.join(EXE))?;
        }
        if !tmp.join(EXE).is_file() {
            bail!("o pacote veio sem {EXE}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&tmp, &dir)?;
    }
    std::fs::write(root(home).join("yt-dlp.version"), tag)?;
    Ok(exe)
}

/// O `tar` do Windows 10 e 11 abre zip, o que dispensa mais uma biblioteca no app.
pub async fn unzip(file: &Path, dir: &Path) -> Result<()> {
    let sys = std::env::var_os("SystemRoot").map(|r| Path::new(&r).join("System32").join("tar.exe"));
    let mut cmd = tokio::process::Command::new(sys.unwrap_or_else(|| "tar".into()));
    cmd.arg("-xf").arg(file).arg("-C").arg(dir).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    if !cmd.status().await.context("tar")?.success() {
        bail!("não consegui abrir o pacote baixado");
    }
    Ok(())
}

fn qjs_path(home: &Path) -> Option<PathBuf> {
    QJS.map(|(name, _)| root(home).join(name))
}

async fn qjs(home: &Path) -> Result<Option<PathBuf>> {
    let (Some((name, sum)), Some(path)) = (QJS, qjs_path(home)) else { return Ok(None) };
    if !path.is_file() {
        let tmp = path.with_extension("baixando");
        download(&format!("{QJS_URL}/{name}"), &tmp, sum).await?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(Some(path))
}

/// Módulo RSA de 4096 bits da chave que assina as versões do yt-dlp
/// (AC0CBBE6848D6A873464AF4E57CF65933B5A7581, publicada em yt-dlp/public.key).
const SIGNER: &[u8] = include_bytes!("../assets/yt-dlp-key.bin");

/// Confere a assinatura OpenPGP (v4, RSA, SHA-512) da lista de somas. Sem ela, quem
/// trocasse os arquivos da release trocaria as somas junto.
fn signed(data: &[u8], sig: &[u8]) -> Result<()> {
    let body = match sig {
        [0x89, a, b, rest @ ..] => rest.get(..u16::from_be_bytes([*a, *b]) as usize),
        _ => None,
    }
    .context("formato desconhecido")?;
    // Versão 4, documento binário, RSA, SHA-512.
    if !body.starts_with(&[4, 0, 1, 10]) {
        bail!("tipo inesperado");
    }
    let two = |at: usize| body.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize).context("incompleta");
    let head = 6 + two(4)?;
    // Depois dos dados não assinados vêm dois bytes do resumo e o tamanho do número.
    let mpi = head + 2 + two(head)? + 2;
    let n = two(mpi)?.div_ceil(8);
    let mut value = vec![0; SIGNER.len().checked_sub(n).context("grande demais")?];
    value.extend_from_slice(body.get(mpi + 2..mpi + 2 + n).context("incompleta")?);
    let mut msg = data.to_vec();
    msg.extend_from_slice(body.get(..head).context("incompleta")?);
    msg.extend_from_slice(&[4, 0xff]);
    msg.extend_from_slice(&(head as u32).to_be_bytes());
    ring::signature::RsaPublicKeyComponents { n: SIGNER, e: &[1u8, 0, 1][..] }
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA512, &msg, &value)
        .map_err(|_| anyhow::anyhow!("não confere"))
}

fn sum_of<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().find_map(|l| {
        let (sum, file) = l.split_once(char::is_whitespace)?;
        (file.trim() == name && sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sum)
    })
}

/// Grava direto no disco, sem segurar o arquivo inteiro na memória.
async fn download(url: &str, to: &Path, sum: &str) -> Result<()> {
    let mut res = net::client().get(url).send().await?.error_for_status()?;
    let mut o = tokio::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    o.mode(0o755);
    let mut f = o.open(to).await?;
    let mut hash = Sha256::new();
    while let Some(part) = tokio::time::timeout(Duration::from_secs(60), res.chunk()).await.context("o download parou")?? {
        hash.update(&part);
        f.write_all(&part).await?;
    }
    f.flush().await?;
    drop(f);
    if format!("{:x}", hash.finalize()) != sum {
        let _ = std::fs::remove_file(to);
        bail!("o arquivo baixado não confere com a soma oficial");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_lists_signed_by_ytdlp() {
        let sums = include_bytes!("../tests/fixtures/ytdlp-sums.txt");
        let sig = include_bytes!("../tests/fixtures/ytdlp-sums.sig");
        signed(sums, sig).unwrap();
        let mut other = sums.to_vec();
        other[0] ^= 1;
        assert!(signed(&other, sig).is_err());
        let mut bad = sig.to_vec();
        *bad.last_mut().unwrap() ^= 1;
        assert!(signed(sums, &bad).is_err());
        for n in 0..sig.len() {
            assert!(signed(sums, &sig[..n]).is_err());
        }
    }

    #[test]
    fn finds_the_exact_asset() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let s = format!("{a}  yt-dlp\n{b}  yt-dlp.exe\nruim  yt-dlp_x");
        assert_eq!(sum_of(&s, "yt-dlp.exe"), Some(b.as_str()));
        assert_eq!(sum_of(&s, "yt-dlp"), Some(a.as_str()));
        assert_eq!(sum_of(&s, "yt-dlp_x"), None);
    }

    /// Baixa de verdade; rode com `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore = "usa a internet"]
    async fn installs_for_real() {
        let home = std::env::temp_dir().join(format!("spotirust-tools-{}", std::process::id()));
        let t = ensure(&home, &|m| println!("{m}")).await.unwrap();
        for p in [&t.ytdlp, t.qjs.as_ref().unwrap()] {
            let out = std::process::Command::new(p).arg("--version").output().unwrap();
            assert!(out.status.success(), "{}", p.display());
        }
        // Um hash errado nunca deixa o arquivo para trás.
        let (name, _) = QJS.unwrap();
        let bad = home.join("ruim");
        assert!(download(&format!("{QJS_URL}/{name}"), &bad, &"0".repeat(64)).await.is_err());
        assert!(!bad.exists());
        std::fs::remove_dir_all(home).unwrap();
    }
}
