//! Áudio que toca enquanto ainda está baixando.

use anyhow::{Result, anyhow, bail};
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

/// Bytes suficientes para o decodificador reconhecer o formato e começar.
const HEAD: usize = 96 << 10;
/// Teto por faixa: cerca de uma hora em 160 kbps.
const MAX: usize = 80 << 20;

#[derive(Default)]
struct Buf {
    data: Vec<u8>,
    done: bool,
    failed: Option<String>,
}

#[derive(Default)]
pub struct Audio {
    buf: Mutex<Buf>,
    more: Condvar,
    ready: Notify,
}

pub type AudioRef = Arc<Audio>;

impl Audio {
    #[cfg(test)]
    pub fn whole(data: &[u8]) -> AudioRef {
        let a = Audio::default();
        *a.buf.lock().unwrap() = Buf { data: data.to_vec(), done: true, failed: None };
        Arc::new(a)
    }

    pub fn is_done(&self) -> bool {
        self.buf.lock().unwrap().done
    }

    pub fn failed(&self) -> bool {
        self.buf.lock().unwrap().failed.is_some()
    }

    pub fn len(&self) -> usize {
        self.buf.lock().unwrap().data.len()
    }

    /// Espera haver o bastante para começar a tocar.
    pub async fn wait_head(&self) -> Result<()> {
        loop {
            let woke = self.ready.notified();
            {
                let b = self.buf.lock().unwrap();
                if b.data.len() >= HEAD || (b.done && !b.data.is_empty() && b.failed.is_none()) {
                    return Ok(());
                }
                if let Some(e) = &b.failed {
                    bail!("{e}");
                }
                if b.done {
                    bail!("a faixa veio vazia");
                }
            }
            woke.await;
        }
    }

    pub fn reader(self: &Arc<Self>, stop: Arc<AtomicBool>, whole: bool) -> Reader {
        Reader { audio: self.clone(), pos: 0, stop, whole }
    }
}

/// Lado de quem baixa. Se ninguém mais quiser o áudio, `push` falha e o download para.
pub struct Writer(Weak<Audio>);

pub fn channel() -> (AudioRef, Writer) {
    let a = Arc::new(Audio::default());
    let w = Writer(Arc::downgrade(&a));
    (a, w)
}

impl Writer {
    /// Ninguém mais espera por este áudio.
    pub fn abandoned(&self) -> bool {
        self.0.strong_count() == 0
    }

    pub fn is_empty(&self) -> bool {
        self.0.upgrade().is_none_or(|a| a.buf.lock().unwrap().data.is_empty())
    }

    /// Reserva o tamanho exato, para o buffer não crescer além do arquivo.
    pub fn expect(&self, size: u64) {
        if let Some(a) = self.0.upgrade() {
            a.buf.lock().unwrap().data.reserve_exact((size as usize).min(MAX));
        }
    }

    /// Quantos bytes de `part`, na posição `at`, já chegaram. Falha se forem diferentes.
    pub fn matches(&self, at: usize, part: &[u8]) -> Result<usize> {
        let a = self.0.upgrade().ok_or_else(|| anyhow!("cancelado"))?;
        let b = a.buf.lock().unwrap();
        let have = b.data.get(at..).unwrap_or_default();
        let n = have.len().min(part.len());
        if have[..n] != part[..n] {
            bail!("a faixa foi interrompida e a outra fonte tem um arquivo diferente");
        }
        Ok(n)
    }

    pub fn push(&self, part: &[u8]) -> Result<()> {
        let a = self.0.upgrade().ok_or_else(|| anyhow!("cancelado"))?;
        let mut b = a.buf.lock().unwrap();
        if b.data.len() + part.len() > MAX {
            bail!("a faixa é longa demais para tocar aqui");
        }
        b.data.extend_from_slice(part);
        drop(b);
        a.more.notify_all();
        a.ready.notify_one();
        Ok(())
    }

    pub fn finish(self, r: Result<()>) {
        let Some(a) = self.0.upgrade() else { return };
        let mut b = a.buf.lock().unwrap();
        b.done = true;
        b.failed = r.err().map(|e| format!("{e:#}"));
        if let Some(e) = &b.failed {
            log::warn!("download da faixa: {e}");
        }
        drop(b);
        a.more.notify_all();
        a.ready.notify_one();
    }
}

pub struct Reader {
    audio: AudioRef,
    pos: usize,
    stop: Arc<AtomicBool>,
    whole: bool,
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut b = self.audio.buf.lock().unwrap();
        while self.pos >= b.data.len() && !b.done {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(0);
            }
            b = self.audio.more.wait_timeout(b, Duration::from_millis(100)).unwrap().0;
        }
        let from = self.pos.min(b.data.len());
        let n = out.len().min(b.data.len() - from);
        out[..n].copy_from_slice(&b.data[from..from + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::Current(n) => self.pos as i64 + n,
            SeekFrom::End(n) => self.audio.len() as i64 + n,
        };
        self.pos = usize::try_from(at).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(at as u64)
    }
}

impl symphonia::core::io::MediaSource for Reader {
    fn is_seekable(&self) -> bool {
        self.whole
    }
    fn byte_len(&self) -> Option<u64> {
        self.whole.then(|| self.audio.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reader_waits_for_the_download() {
        let (a, w) = channel();
        let r = a.reader(Default::default(), false);
        let t = std::thread::spawn(move || {
            let mut v = vec![];
            let mut r = r;
            r.read_to_end(&mut v).unwrap();
            v
        });
        w.push(b"ab").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        w.push(b"cd").unwrap();
        w.finish(Ok(()));
        assert_eq!(t.join().unwrap(), b"abcd");
        a.wait_head().await.unwrap();
    }

    #[test]
    fn a_second_source_continues_the_same_file() {
        let (a, w) = channel();
        w.push(b"abcd").unwrap();
        assert_eq!(w.matches(0, b"abc").unwrap(), 3);
        assert_eq!(w.matches(3, b"def").unwrap(), 1);
        assert_eq!(w.matches(9, b"x").unwrap(), 0);
        assert!(w.matches(0, b"zz").is_err());
        drop(a);
        assert!(w.abandoned());
    }

    #[tokio::test]
    async fn stops_when_nobody_listens_and_reports_failures() {
        let (a, w) = channel();
        drop(a);
        assert!(w.push(b"x").is_err());
        let (a, w) = channel();
        w.finish(Err(anyhow!("caiu")));
        assert!(a.wait_head().await.unwrap_err().to_string().contains("caiu"));
    }
}
