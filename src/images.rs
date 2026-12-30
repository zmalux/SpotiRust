//! Capas: baixa, reduz ao tamanho em que serão desenhadas e guarda poucas na memória.

use slint::{Rgb8Pixel, SharedPixelBuffer};
use tokio::sync::Semaphore;

const MAX_BYTES: usize = 8 << 20;

pub async fn load(url: &str, size: u32) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    if let Some(n) = url.strip_prefix("demo:") {
        return Some(demo_cover(n.parse().unwrap_or(0), size));
    }
    // As capas do Spotify vêm sempre por https.
    if !url.starts_with("https://") {
        return None;
    }
    static SLOTS: Semaphore = Semaphore::const_new(3);
    let _slot = SLOTS.acquire().await.ok()?;
    let res = crate::net::client().get(url).timeout(std::time::Duration::from_secs(20)).send().await.ok()?.error_for_status().ok()?;
    if res.content_length().is_some_and(|n| n as usize > MAX_BYTES) {
        return None;
    }
    let bytes = res.bytes().await.ok()?;
    tokio::task::spawn_blocking(move || decode(&bytes, size)).await.ok()?
}

fn decode(bytes: &[u8], size: u32) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let mut r = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    // Um arquivo pequeno pode declarar uma imagem gigante.
    let mut max = image::Limits::default();
    (max.max_image_width, max.max_image_height, max.max_alloc) = (Some(4096), Some(4096), Some(64 << 20));
    r.limits(max);
    let img = r.decode().ok()?;
    let img = if img.width().max(img.height()) > size {
        img.resize(size, size, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgb = img.into_rgb8();
    Some(SharedPixelBuffer::clone_from_slice(rgb.as_raw(), rgb.width(), rgb.height()))
}

/// Cor dominante, com peso maior para os tons vivos.
pub fn dominant(b: &SharedPixelBuffer<Rgb8Pixel>) -> u32 {
    let mut sum = [0u64; 4];
    for p in b.as_slice().iter().step_by(7) {
        let (hi, lo) = (p.r.max(p.g).max(p.b) as u64, p.r.min(p.g).min(p.b) as u64);
        let w = 4 + (hi - lo) * (hi - lo) / 64;
        for (s, c) in sum.iter_mut().zip([p.r, p.g, p.b]) {
            *s += c as u64 * w;
        }
        sum[3] += w;
    }
    let ch = |i: usize| (sum[i] / sum[3].max(1)) as u32;
    ch(0) << 16 | ch(1) << 8 | ch(2)
}

/// Capa abstrata do modo de demonstração.
fn demo_cover(n: u32, size: u32) -> SharedPixelBuffer<Rgb8Pixel> {
    const PAIRS: [([u8; 3], [u8; 3]); 8] = [
        ([24, 60, 74], [242, 200, 121]),
        ([232, 84, 58], [36, 20, 30]),
        ([34, 87, 60], [233, 226, 190]),
        ([240, 190, 60], [160, 40, 50]),
        ([28, 32, 70], [240, 120, 150]),
        ([120, 160, 190], [30, 40, 60]),
        ([205, 180, 150], [90, 50, 40]),
        ([60, 30, 60], [250, 150, 80]),
    ];
    let (a, b) = PAIRS[(n % 8) as usize];
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(size, size);
    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i as u32 % size, i as u32 / size);
        let (u, v) = (x as f32 / size as f32 - 0.5, y as f32 / size as f32 - 0.5);
        let on = match n % 4 {
            0 => u * u + (v - 0.1) * (v - 0.1) < 0.09 || v > 0.25,
            1 => ((u + v) * 8.0).rem_euclid(2.0) < 1.0,
            2 => (u.abs() + v.abs()) < 0.3,
            _ => (v + 0.12 * (u * 9.0).sin()) > 0.05,
        };
        let c = if on { b } else { a };
        *px = Rgb8Pixel { r: c[0], g: c[1], b: c[2] };
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinks_and_rejects_garbage() {
        let mut png = std::io::Cursor::new(vec![]);
        image::RgbImage::new(300, 150).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let b = decode(png.get_ref(), 64).unwrap();
        assert_eq!((b.width(), b.height()), (64, 32));
        assert!(decode(b"nada", 64).is_none());
        let mut c = SharedPixelBuffer::<Rgb8Pixel>::new(32, 32);
        for (i, p) in c.make_mut_slice().iter_mut().enumerate() {
            *p = if i % 2 == 0 { Rgb8Pixel { r: 200, g: 20, b: 20 } } else { Rgb8Pixel { r: 20, g: 20, b: 20 } };
        }
        assert!(dominant(&c) >> 16 > 180);
    }
}
