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
        Some(self.left().max(1))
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
