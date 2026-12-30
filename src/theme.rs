//! Leitor de temas no formato `color.ini` do Spicetify.

use std::{collections::HashMap, path::Path};

pub const DEFAULT_THEME: &str = "SpotiRust";
const BUNDLED: &str = include_str!("../assets/themes.ini");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub text: u32,
    pub subtext: u32,
    pub sidebar_text: u32,
    pub main: u32,
    pub sidebar: u32,
    pub player: u32,
    pub card: u32,
    pub hover: u32,
    pub button: u32,
    pub on_button: u32,
    pub disabled: u32,
}

impl Default for Palette {
    fn default() -> Self {
        Palette {
            text: 0xf4f1ec,
            subtext: 0xa9a5a0,
            sidebar_text: 0xf4f1ec,
            main: 0x141416,
            sidebar: 0x0c0c0d,
            player: 0x0c0c0d,
            card: 0x1f1f22,
            hover: 0x29292d,
            button: 0xf2703f,
            on_button: 0x141416,
            disabled: 0x47474c,
        }
    }
}

fn luma(c: u32) -> u32 {
    (299 * (c >> 16 & 255) + 587 * (c >> 8 & 255) + 114 * (c & 255)) / 1000
}

fn mix(a: u32, b: u32, pct: u32) -> u32 {
    let ch = |s: u32| ((a >> s & 255) * (100 - pct) + (b >> s & 255) * pct) / 100;
    ch(16) << 16 | ch(8) << 8 | ch(0)
}

fn contrast(bg: u32, preferred: u32) -> u32 {
    if luma(bg).abs_diff(luma(preferred)) >= 90 {
        preferred
    } else if luma(bg) > 128 {
        0x101010
    } else {
        0xffffff
    }
}

impl Palette {
    fn from_keys(k: &HashMap<String, u32>) -> Self {
        let d = Palette::default();
        let get = |names: &[&str]| names.iter().find_map(|n| k.get(*n)).copied();
        let main = get(&["main"]).unwrap_or(d.main);
        let text = contrast(main, get(&["text"]).unwrap_or(d.text));
        let sidebar = get(&["sidebar"]).unwrap_or(main);
        let button = get(&["button", "button-active"]).unwrap_or(d.button);
        let card = get(&["card"]).unwrap_or(main);
        // Muitos temas usam card = main, o que esconderia os cartões.
        let card = if card == main { mix(main, text, 7) } else { card };
        Palette {
            text,
            subtext: get(&["subtext"]).unwrap_or(mix(text, main, 35)),
            sidebar_text: contrast(sidebar, get(&["sidebar-text"]).unwrap_or(text)),
            main,
            sidebar,
            player: get(&["player"]).unwrap_or(sidebar),
            card,
            hover: mix(main, text, 14),
            button,
            on_button: contrast(button, main),
            disabled: mix(main, text, 28),
        }
    }
}

fn parse_color(v: &str) -> Option<u32> {
    let v = v.trim().trim_start_matches('#');
    let v = v.split([';', ' ', '\t']).next()?;
    match v.len() {
        6 => u32::from_str_radix(v, 16).ok(),
        3 => {
            let n = u32::from_str_radix(v, 16).ok()?;
            Some((n >> 8 & 15) * 0x110000 | (n >> 4 & 15) * 0x1100 | (n & 15) * 0x11)
        }
        _ => None,
    }
}

pub fn parse_ini(src: &str) -> Vec<(String, Palette)> {
    let mut out: Vec<(String, HashMap<String, u32>)> = vec![];
    for line in src.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.split(']').next()) {
            out.push((name.trim().to_string(), HashMap::new()));
        } else if let (Some((k, v)), Some((_, keys))) = (line.split_once('='), out.last_mut())
            && let Some(c) = parse_color(v)
        {
            keys.insert(k.trim().to_lowercase(), c);
        }
    }
    out.into_iter()
        .filter(|(_, k)| !k.is_empty())
        .map(|(n, k)| (n, Palette::from_keys(&k)))
        .collect()
}

/// Temas embutidos mais os `.ini` que a pessoa colocar em `dir`.
pub fn load_all(dir: &Path) -> Vec<(String, Palette)> {
    let mut all = vec![(DEFAULT_THEME.to_string(), Palette::default())];
    all.extend(parse_ini(BUNDLED));
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "ini"))
        .collect();
    files.sort();
    for f in files {
        let stem = f.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        match std::fs::read_to_string(&f) {
            Ok(s) => all.extend(
                parse_ini(&s)
                    .into_iter()
                    .map(|(n, p)| (format!("{stem}/{n}"), p)),
            ),
            Err(e) => log::warn!("tema {} ignorado: {e}", f.display()),
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spicetify_ini() {
        let t = parse_ini("\u{feff}[Nord]\n; nota\ntext = eceff4\nmain=#2E3440 ; fundo\nbutton = 8af\nruim = zzz\n[vazio]\n");
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].0, "Nord");
        assert_eq!(t[0].1.main, 0x2e3440);
        assert_eq!(t[0].1.button, 0x88aaff);
        assert_eq!(t[0].1.text, 0xeceff4);
    }

    #[test]
    fn bundled_themes_are_readable() {
        let all = parse_ini(BUNDLED);
        assert!(all.len() > 60);
        for (n, p) in all {
            assert!(luma(p.main).abs_diff(luma(p.text)) >= 90, "{n}");
            assert!(luma(p.button).abs_diff(luma(p.on_button)) >= 90, "{n}");
        }
    }
}
