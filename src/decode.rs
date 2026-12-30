//! Decodificador das fontes externas.
//!
//! O do rodio limita os pulos à duração do cabeçalho, que é zero no MP4 fragmentado do
//! YouTube e do SoundCloud: qualquer pulo voltava ao começo da música.

use rodio::{ChannelCount, SampleRate, Source, source::SeekError};
use std::time::Duration;
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, Decoder},
    errors::{Error, Result},
    formats::{FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    units::Time,
};

/// O rodio reinicia a conversão de taxa a cada bloco que a fonte anuncia, com um estalo na
/// emenda. Aqui o som já sai na taxa da placa, e o tamanho só precisa ser múltiplo de
/// qualquer número de canais comum.
const SPAN: usize = 8 * 3 * 5 * 7 * 16;

pub struct Song {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track: u32,
    buf: Option<SampleBuffer<f32>>,
    at: usize,
    channels: ChannelCount,
    rate: SampleRate,
}

impl Song {
    pub fn open(from: impl MediaSource + 'static) -> Result<Song> {
        let stream = MediaSourceStream::new(Box::new(from), Default::default());
        let format = symphonia::default::get_probe()
            .format(&Default::default(), stream, &Default::default(), &Default::default())?
            .format;
        let t = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or(Error::Unsupported("sem áudio"))?;
        let (track, decoder) = (t.id, symphonia::default::get_codecs().make(&t.codec_params, &Default::default())?);
        let mut s = Song { format, decoder, track, buf: None, at: 0, channels: 2, rate: 44_100 };
        // O primeiro pacote confirma o formato e revela canais e taxa.
        s.fill()?;
        Ok(s)
    }

    fn fill(&mut self) -> Result<()> {
        loop {
            let packet = self.format.next_packet()?;
            if packet.track_id() != self.track {
                continue;
            }
            let got = match self.decoder.decode(&packet) {
                Ok(b) if b.frames() > 0 => b,
                // Pacote vazio ou com defeito: segue para o próximo.
                Ok(_) | Err(Error::DecodeError(_)) => continue,
                Err(e) => return Err(e),
            };
            let spec = *got.spec();
            // Trocar de formato no meio deixaria os canais fora de lugar.
            if self.buf.is_some() && (spec.channels.count() as ChannelCount, spec.rate) != (self.channels, self.rate) {
                continue;
            }
            let mut b = SampleBuffer::new(got.capacity() as u64, spec);
            b.copy_interleaved_ref(got);
            (self.channels, self.rate) = (spec.channels.count() as ChannelCount, spec.rate);
            (self.buf, self.at) = (Some(b), 0);
            return Ok(());
        }
    }

    fn left(&self) -> usize {
        self.buf.as_ref().map_or(0, |b| b.len()) - self.at
    }

    fn jump(&mut self, to: Duration) -> Result<()> {
        let to = SeekTo::Time { time: Time::from(to), track_id: Some(self.track) };
        let got = self.format.seek(SeekMode::Accurate, to)?;
        self.decoder.reset();
        let base = self.decoder.codec_params().time_base;
        self.fill()?;
        // O arquivo para no começo de um pacote; o resto é descartado aqui.
        let skip = base.map_or(0.0, |b| {
            let t = b.calc_time(got.required_ts.saturating_sub(got.actual_ts));
            t.seconds as f64 + t.frac
        });
        let mut skip = (skip * self.rate as f64) as usize * self.channels as usize;
        while skip > self.left() {
            skip -= self.left();
            self.fill()?;
        }
        self.at += skip;
        Ok(())
    }
}

impl Iterator for Song {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.left() == 0 {
            self.fill().ok()?;
        }
        let s = self.buf.as_ref()?.samples()[self.at];
        self.at += 1;
        Some(s)
    }
}

impl Source for Song {
    fn current_span_len(&self) -> Option<usize> {
        Some(SPAN)
    }
    fn channels(&self) -> ChannelCount {
        self.channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn try_seek(&mut self, to: Duration) -> std::result::Result<(), SeekError> {
        self.jump(to).map_err(|e| SeekError::Other(Box::new(e)))
    }
}

/// Amostras vizinhas usadas em cada ponto da conversão.
const TAPS: usize = 32;

/// A música na taxa da placa de som, convertida sem emendas por um filtro sinc.
pub struct Resampled {
    song: Song,
    rate: SampleRate,
    /// Razão entre as taxas, já simplificada: `up` amostras saem a cada `down` que entram.
    up: usize,
    down: usize,
    /// Um filtro de `TAPS` pesos para cada fração de amostra.
    filters: Vec<f32>,
    phase: usize,
    /// Últimas `TAPS` amostras de cada canal, intercaladas.
    past: Vec<f32>,
    out: Vec<f32>,
    at: usize,
    /// Quadros de silêncio que ainda empurram o final da música para fora do filtro.
    tail: usize,
}

impl Resampled {
    pub fn new(song: Song, rate: SampleRate) -> Resampled {
        let (mut a, mut b) = (rate, song.rate);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let (up, down) = ((rate / a) as usize, (song.rate / a) as usize);
        // Ao diminuir a taxa, corta o que não cabe nela.
        let cut = 0.94 * (up as f64 / down as f64).min(1.0);
        let mut filters = Vec::with_capacity(up * TAPS);
        if up != down {
            for p in 0..up {
                let w: Vec<f64> = (0..TAPS)
                    .map(|k| {
                        let x = k as f64 + 1.0 - (TAPS / 2) as f64 - p as f64 / up as f64;
                        let t = std::f64::consts::PI * x;
                        let sinc = if x.abs() < 1e-9 { cut } else { (t * cut).sin() / t };
                        let u = 2.0 * t / TAPS as f64;
                        sinc * (0.42 + 0.5 * u.cos() + 0.08 * (2.0 * u).cos())
                    })
                    .collect();
                let sum: f64 = w.iter().sum();
                filters.extend(w.iter().map(|w| (w / sum) as f32));
            }
        }
        let n = song.channels as usize;
        let mut r = Resampled { song, rate, up, down, filters, phase: 0, past: vec![0.0; TAPS * n], out: vec![0.0; n], at: n, tail: TAPS / 2 };
        r.prime();
        r
    }

    /// Enche metade do filtro, para o primeiro som sair no instante certo.
    fn prime(&mut self) {
        self.past.fill(0.0);
        (self.phase, self.at, self.tail) = (0, self.out.len(), TAPS / 2);
        if self.up != self.down {
            for _ in 0..=TAPS / 2 {
                self.pull();
            }
        }
    }

    /// Traz mais um quadro da música. Falso quando ela já saiu inteira.
    fn pull(&mut self) -> bool {
        let n = self.out.len();
        self.past.copy_within(n.., 0);
        let end = self.past.len() - n;
        for i in 0..n {
            match self.song.next() {
                Some(s) => self.past[end + i] = s,
                None if self.tail == 0 => return false,
                None => {
                    self.tail -= (i == 0) as usize;
                    self.past[end + i] = 0.0;
                }
            }
        }
        true
    }

    fn frame(&mut self) -> Option<()> {
        let n = self.out.len();
        while self.phase >= self.up {
            self.phase -= self.up;
            if !self.pull() {
                return None;
            }
        }
        let w = &self.filters[self.phase * TAPS..][..TAPS];
        self.out.fill(0.0);
        for (frame, w) in self.past.chunks_exact(n).zip(w) {
            for (o, s) in self.out.iter_mut().zip(frame) {
                *o += s * w;
            }
        }
        self.phase += self.down;
        self.at = 0;
        Some(())
    }
}

impl Iterator for Resampled {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.up == self.down {
            return self.song.next();
        }
        if self.at == self.out.len() {
            self.frame()?;
        }
        self.at += 1;
        Some(self.out[self.at - 1])
    }
}

impl Source for Resampled {
    fn current_span_len(&self) -> Option<usize> {
        Some(SPAN)
    }
    fn channels(&self) -> ChannelCount {
        self.song.channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn try_seek(&mut self, to: Duration) -> std::result::Result<(), SeekError> {
        self.song.try_seek(to)?;
        self.prime();
        Ok(())
    }
}
