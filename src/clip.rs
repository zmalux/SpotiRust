//! Videoclipe: imagem do YouTube no ritmo do áudio que está tocando.
//!
//! Só um trecho de poucos segundos fica na memória por vez, mais o próximo, que já vem
//! baixando. O relógio é o do áudio: adiantado espera, atrasado descarta quadros.

use crate::{
    fmp4::{Head, Sample},
    web,
};
use anyhow::{Result, ensure};
use openh264::{
    OpenH264API,
    decoder::{Decoder, DecoderConfig, Flush},
    formats::YUVSource,
};
use slint::{Rgb8Pixel, SharedPixelBuffer};
use std::{
    collections::BinaryHeap,
    cmp::Reverse,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Posição do áudio, compartilhada com a thread do vídeo.
pub struct Clock(Mutex<(u32, Instant, bool)>);

impl Default for Clock {
    fn default() -> Self {
        Clock(Mutex::new((0, Instant::now(), false)))
    }
}

impl Clock {
    pub fn set(&self, ms: u32, running: bool) {
        *self.0.lock().unwrap() = (ms, Instant::now(), running);
    }
    fn now(&self) -> (u32, bool) {
        let (ms, at, running) = *self.0.lock().unwrap();
        (if running { ms.saturating_add(at.elapsed().as_millis() as u32) } else { ms }, running)
    }
}

/// Um quadro pronto. Enquanto a interface não o solta, os seguintes são pulados.
pub struct Frame {
    pub picture: SharedPixelBuffer<Rgb8Pixel>,
    busy: Arc<AtomicBool>,
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}

/// O vídeo para quando isto é solto.
pub struct Clip(Arc<AtomicBool>);

impl Drop for Clip {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub fn play(id: String, side: u64, clock: Arc<Clock>, show: impl Fn(Frame) + Send + 'static, fail: impl FnOnce(String) + Send + 'static) -> Clip {
    let stop = Arc::new(AtomicBool::new(false));
    let clip = Clip(stop.clone());
    let rt = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("videoclipe".into())
        .spawn(move || {
            let r = open(&rt, &id, side).and_then(|(v, head)| run(&rt, Arc::new(v), &head, &clock, &stop, show));
            if let Err(e) = r
                && !stop.load(Ordering::Relaxed)
            {
                log::warn!("videoclipe: {e:#}");
                fail(format!("{e:#}"));
            }
        })
        .expect("thread do vídeo");
    clip
}

fn open(rt: &tokio::runtime::Handle, id: &str, side: u64) -> Result<(Origin, Head)> {
    #[cfg(debug_assertions)]
    if let Some(path) = id.strip_prefix("file:") {
        let d = std::fs::read(path)?;
        let head = Head::read(&d)?;
        return Ok((Origin::File(d), head));
    }
    rt.block_on(async {
        let (v, start) = web::yt_video(id, side).await?;
        Ok((Origin::Net(v), Head::read(&start)?))
    })
}

enum Origin {
    Net(web::Video),
    /// Para ver a página do clipe na demonstração, sem internet.
    #[cfg(debug_assertions)]
    File(Vec<u8>),
}

/// De onde vêm os trechos; nos testes, de um arquivo.
pub trait Parts: Send + Sync + 'static {
    fn part(&self, at: u64, size: u64) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

impl Parts for Origin {
    async fn part(&self, at: u64, size: u64) -> Result<Vec<u8>> {
        match self {
            Origin::Net(v) => match v.part(at, size).await {
                Ok(b) => Ok(b),
                Err(_) => v.part(at, size).await,
            },
            #[cfg(debug_assertions)]
            Origin::File(d) => Ok(d[at as usize..(at + size) as usize].to_vec()),
        }
    }
}

fn decoder() -> Result<Decoder> {
    let conf = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    Ok(Decoder::with_api_config(OpenH264API::from_source(), conf)?)
}

/// O que fazer com um quadro que deveria aparecer em `at`.
enum Turn {
    Show,
    Late,
    Jumped,
    Stop,
}

/// Espera a hora de `at`. Um pulo na música muda o relógio para fora do que está vindo.
fn wait(at: u32, last: &mut u32, clock: &Clock, stop: &AtomicBool) -> Turn {
    loop {
        if stop.load(Ordering::Relaxed) {
            return Turn::Stop;
        }
        let (now, running) = clock.now();
        if now + 700 < *last || now > at.max(*last) + 3000 {
            return Turn::Jumped;
        }
        *last = now;
        if now > at + 120 {
            return Turn::Late;
        }
        if now >= at {
            return Turn::Show;
        }
        let nap = if running { (at - now).min(20) } else { 40 };
        std::thread::sleep(Duration::from_millis(nap.max(1) as u64));
    }
}

fn run<P: Parts>(rt: &tokio::runtime::Handle, from: Arc<P>, head: &Head, clock: &Clock, stop: &AtomicBool, show: impl Fn(Frame)) -> Result<()> {
    let busy = Arc::new(AtomicBool::new(false));
    let fetch = |i: usize| {
        let (from, s) = (from.clone(), head.segments[i]);
        rt.spawn(async move { from.part(s.at, s.size).await })
    };
    'seek: loop {
        let mut last = clock.now().0;
        let start = last;
        let mut i = head.segment_at(start);
        let mut next = Some(fetch(i));
        let mut dec = decoder()?;
        // O decodificador devolve os quadros na ordem de exibição, atrasados.
        let mut times = BinaryHeap::new();
        dec.decode(&head.setup)?;
        let mut first = true;
        let mut bad = 0;
        while let Some(job) = next.take() {
            // Espera o trecho sem perder um pulo ou o fim.
            while !job.is_finished() {
                if stop.load(Ordering::Relaxed) {
                    job.abort();
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let data = rt.block_on(job)??;
            i += 1;
            next = (i < head.segments.len()).then(|| fetch(i));
            for Sample { at, data } in head.samples(&data)? {
                times.push(Reverse(at));
                let got = match dec.decode(&data) {
                    Ok(f) => f,
                    Err(e) => {
                        bad += 1;
                        ensure!(bad < 100, "o vídeo não abriu: {e}");
                        continue;
                    }
                };
                let Some(frame) = got else { continue };
                let at = times.pop().map_or(at, |t| t.0);
                // Antes do ponto pedido só decodifica; o primeiro aparece mesmo em pausa.
                if at + 60 < start {
                    continue;
                }
                match wait(if first { at.min(clock.now().0) } else { at }, &mut last, clock, stop) {
                    Turn::Stop => return Ok(()),
                    Turn::Jumped => continue 'seek,
                    Turn::Late if !first => continue,
                    _ => {}
                }
                if busy.swap(true, Ordering::Acquire) {
                    continue;
                }
                first = false;
                let (w, h) = frame.dimensions();
                let mut picture = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
                frame.write_rgb8(picture.make_mut_bytes());
                show(Frame { picture, busy: busy.clone() });
            }
        }
        // Acabou a imagem: só um pulo para trás traz mais.
        let end = clock.now().0;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if clock.now().0 + 700 < end {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const FILE: &[u8] = include_bytes!("../tests/fixtures/clip.mp4");

    struct Local;
    impl Parts for Local {
        async fn part(&self, at: u64, size: u64) -> Result<Vec<u8>> {
            Ok(FILE[at as usize..(at + size) as usize].to_vec())
        }
    }

    fn color(f: &Frame) -> &'static str {
        let p = f.picture.as_slice()[64 * 24 + 32];
        match (p.r > 128, p.g > 128, p.b > 128) {
            (true, false, false) => "vermelho",
            (false, true, false) => "verde",
            (false, false, true) => "azul",
            (true, true, true) => "branco",
            _ => "?",
        }
    }

    #[test]
    fn reads_the_index() {
        let h = Head::read(FILE).unwrap();
        assert_eq!(h.segments.iter().map(|s| s.start).collect::<Vec<_>>().len(), 4);
        assert_eq!((h.segment_at(0), h.segment_at(2500), h.segment_at(99_000)), (0, 1, 3));
        let last = h.segments[3];
        assert_eq!(&FILE[(last.at + last.size) as usize + 4..][..4], b"mfra");
        assert_eq!(h.samples(&FILE[last.at as usize..][..last.size as usize]).unwrap().len(), 48);
        // Dados estranhos dão erro, nunca pânico.
        for n in (0..FILE.len()).step_by(7) {
            let _ = Head::read(&FILE[..n]);
            let _ = h.samples(&FILE[n..]);
            let mut bent = FILE.to_vec();
            bent[n] ^= 0xff;
            let _ = Head::read(&bent);
            let _ = h.samples(&bent);
        }
    }

    #[test]
    fn follows_the_audio_clock() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (clock, stop) = (Arc::new(Clock::default()), Arc::new(AtomicBool::new(false)));
        clock.set(2500, false);
        let (tx, rx) = mpsc::channel();
        let (c, s, handle) = (clock.clone(), stop.clone(), rt.handle().clone());
        let t = std::thread::spawn(move || {
            let head = Head::read(FILE).unwrap();
            run(&handle, Arc::new(Local), &head, &c, &s, |f| { let _ = tx.send(color(&f)); }).unwrap();
        });
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Em pausa mostra um quadro do ponto certo e para.
        assert_eq!(next(), "verde");
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_iter().count() < 4);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        // Tocando, atravessa para o próximo trecho.
        clock.set(3700, true);
        let mut seen = vec![next()];
        while *seen.last().unwrap() != "azul" {
            seen.push(next());
        }
        assert!(seen.len() > 4, "{seen:?}");
        // Pulos para a frente e para trás.
        for (ms, want) in [(7000, "branco"), (500, "vermelho")] {
            clock.set(ms, true);
            let end = Instant::now() + Duration::from_secs(5);
            while next() != want {
                assert!(Instant::now() < end, "{want}");
            }
        }
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
    }

    /// Um clipe de verdade, de pontos diferentes, com o custo de cada quadro.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "usa a internet"]
    async fn live_clip() {
        for id in ["hFCjGiawJi4", "fJ9rUzIMcZQ"] {
            let clock = Arc::new(Clock::default());
            clock.set(60_000, true);
            let (tx, rx) = mpsc::channel();
            let (ftx, t0) = (tx.clone(), Instant::now());
            let clip = play(id.into(), 720, clock.clone(), move |f| { let _ = tx.send(Ok((f.picture.width(), f.picture.height()))); }, move |e| { let _ = ftx.send(Err(e)); });
            let first = rx.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
            println!("{id}: {}x{} em {:?}", first.0, first.1, t0.elapsed());
            std::thread::sleep(Duration::from_secs(10));
            println!("{id}: {} quadros em 10 s", rx.try_iter().filter(|f| f.is_ok()).count());
            clock.set(120_000, true);
            let t0 = Instant::now();
            std::thread::sleep(Duration::from_millis(60));
            while rx.try_recv().is_ok() {}
            rx.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
            println!("{id}: depois de pular, {:?}", t0.elapsed());
            drop(clip);
        }
    }
}
