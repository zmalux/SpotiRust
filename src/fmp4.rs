//! Leitor mínimo de MP4 fragmentado com vídeo H.264, como o YouTube entrega.
//!
//! O cabeçalho traz o índice dos trechos, então cada um é baixado e lido sozinho.

use anyhow::{Context, Result, ensure};

/// Um trecho do arquivo: bytes `at..at + size`, começando em `start` ms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    pub at: u64,
    pub size: u64,
    pub start: u32,
}

#[derive(Debug)]
pub struct Head {
    pub segments: Vec<Segment>,
    /// SPS e PPS prontos para o decodificador.
    pub setup: Vec<u8>,
    timescale: u64,
    /// Bytes do tamanho de cada NAL.
    prefix: usize,
    /// Duração e tamanho padrão de uma amostra, de `trex`.
    defaults: (u32, u32),
}

pub struct Sample {
    /// Quando mostrar, em ms.
    pub at: u32,
    /// Quadro em Annex B.
    pub data: Vec<u8>,
}

/// Leitura que falha em vez de passar do fim: o conteúdo vem da rede.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n).context("vídeo cortado")?;
        self.0 = b;
        Ok(a)
    }
    fn num(&mut self, n: usize) -> Result<u64> {
        Ok(self.take(n)?.iter().fold(0, |a, b| a << 8 | *b as u64))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(self.num(4)? as u32)
    }
}

/// Átomos em sequência: nome, posição e conteúdo.
fn atoms(d: &[u8]) -> impl Iterator<Item = (&[u8], usize, &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let head = d.get(at..at.checked_add(8)?)?;
        let size = u32::from_be_bytes(head[..4].try_into().ok()?) as usize;
        let from = at;
        let body = d.get(at + 8..at.checked_add(size)?)?;
        at += size;
        Some((&head[4..], from, body))
    })
}

fn find<'a>(d: &'a [u8], path: &[&[u8]]) -> Option<&'a [u8]> {
    path.iter().try_fold(d, |d, name| atoms(d).find(|(n, ..)| n == name).map(|(.., b)| b))
}

impl Head {
    /// `d` vai do começo do arquivo até o fim do índice.
    pub fn read(d: &[u8]) -> Result<Head> {
        let moov = find(d, &[b"moov"]).context("vídeo sem cabeçalho")?;
        let media = find(moov, &[b"trak", b"mdia"]).context("vídeo sem faixa")?;
        let mut b = Bytes(find(media, &[b"mdhd"]).context("mdhd")?);
        let skip = if b.num(4)? >> 24 == 1 { 16 } else { 8 };
        b.take(skip)?;
        let timescale = b.num(4)?;
        ensure!(timescale > 0, "vídeo sem relógio");

        let mut b = Bytes(find(media, &[b"minf", b"stbl", b"stsd"]).context("stsd")?);
        b.take(8)?;
        // 78 bytes fixos de uma entrada de vídeo antes dos átomos dela.
        let entry = find(b.0, &[b"avc1"]).context("vídeo em formato não aceito")?;
        let mut b = Bytes(find(entry.get(78..).context("avc1")?, &[b"avcC"]).context("avcC")?);
        b.take(4)?;
        let prefix = (b.num(1)? & 3) as usize + 1;
        let mut setup = vec![];
        for mask in [31, 255] {
            for _ in 0..b.num(1)? & mask {
                let n = b.num(2)? as usize;
                push(&mut setup, b.take(n)?);
            }
        }

        let mut defaults = (0, 0);
        if let Some(t) = find(moov, &[b"mvex", b"trex"]) {
            let mut b = Bytes(t);
            b.take(12)?;
            defaults = (b.u32()?, b.u32()?);
        }

        let (_, from, sidx) = atoms(d).find(|(n, ..)| *n == b"sidx").context("vídeo sem índice")?;
        let mut b = Bytes(sidx);
        let wide = if b.num(4)? >> 24 == 0 { 4 } else { 8 };
        b.take(4)?;
        let scale = b.num(4)?;
        ensure!(scale > 0, "índice sem relógio");
        let mut t = b.num(wide)?;
        let mut at = (from + 8 + sidx.len()) as u64 + b.num(wide)?;
        b.take(2)?;
        let mut segments = vec![];
        for _ in 0..b.num(2)? {
            let size = b.num(4)?;
            ensure!(size >> 31 == 0, "índice em níveis");
            segments.push(Segment { at, size, start: (t * 1000 / scale) as u32 });
            at += size;
            t += b.num(4)?;
            b.take(4)?;
        }
        ensure!(!segments.is_empty(), "índice vazio");
        Ok(Head { segments, setup, timescale, prefix, defaults })
    }

    /// Trecho que contém o instante `ms`.
    pub fn segment_at(&self, ms: u32) -> usize {
        self.segments.partition_point(|s| s.start <= ms).saturating_sub(1)
    }

    /// Quadros de um trecho, na ordem de decodificação.
    pub fn samples(&self, d: &[u8]) -> Result<Vec<Sample>> {
        let mut out = vec![];
        for (_, from, moof) in atoms(d).filter(|(n, ..)| *n == b"moof") {
            let traf = find(moof, &[b"traf"]).context("traf")?;
            let (mut duration, mut size) = self.defaults;
            let mut b = Bytes(find(traf, &[b"tfhd"]).context("tfhd")?);
            let flags = b.u32()?;
            b.take(4)?;
            // Posição no arquivo inteiro: aqui o trecho é lido sozinho e só a relativa serve.
            ensure!(flags & 1 == 0, "trecho com posição absoluta");
            if flags & 2 != 0 {
                b.take(4)?;
            }
            if flags & 8 != 0 {
                duration = b.u32()?;
            }
            if flags & 16 != 0 {
                size = b.u32()?;
            }
            let mut b = Bytes(find(traf, &[b"tfdt"]).context("tfdt")?);
            let wide = if b.u32()? >> 24 == 0 { 4 } else { 8 };
            let mut t = b.num(wide)?;
            for (_, _, run) in atoms(traf).filter(|(n, ..)| *n == b"trun") {
                let mut b = Bytes(run);
                let flags = b.u32()?;
                let count = b.u32()?;
                let mut at = from;
                if flags & 1 != 0 {
                    at = at.checked_add_signed(b.u32()? as i32 as isize).context("trun")?;
                }
                if flags & 4 != 0 {
                    b.take(4)?;
                }
                for _ in 0..count {
                    let long = if flags & 0x100 != 0 { b.u32()? } else { duration };
                    let n = if flags & 0x200 != 0 { b.u32()? } else { size } as usize;
                    if flags & 0x400 != 0 {
                        b.take(4)?;
                    }
                    let shift = if flags & 0x800 != 0 { b.u32()? as i32 as i64 } else { 0 };
                    let mut nals = Bytes(d.get(at..at.checked_add(n).context("trun")?).context("vídeo cortado")?);
                    let mut data = Vec::with_capacity(n + 8);
                    while !nals.0.is_empty() {
                        let n = nals.num(self.prefix)? as usize;
                        push(&mut data, nals.take(n)?);
                    }
                    let shown = t.saturating_add_signed(shift);
                    out.push(Sample { at: (shown.saturating_mul(1000) / self.timescale) as u32, data });
                    at += n;
                    t = t.saturating_add(long as u64);
                }
            }
        }
        ensure!(!out.is_empty(), "trecho sem quadros");
        Ok(out)
    }
}

fn push(to: &mut Vec<u8>, nal: &[u8]) {
    to.extend_from_slice(&[0, 0, 0, 1]);
    to.extend_from_slice(nal);
}
