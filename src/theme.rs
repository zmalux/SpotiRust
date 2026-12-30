//! Leitor de temas no formato `color.ini` do Spicetify.

use std::{collections::HashMap, path::Path};

pub const DEFAULT_THEME: &str = "Spotify";
/// Temas trazidos do Marketplace; os nomes já dizem a origem.
pub const MARKET_FILE: &str = "Marketplace.ini";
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
            text: 0xffffff,
            subtext: 0xb3b3b3,
            sidebar_text: 0xffffff,
            main: 0x121212,
            sidebar: 0x121212,
            player: 0x000000,
            card: 0x1f1f1f,
            hover: 0x2a2a2a,
            button: 0x1ed760,
            on_button: 0x000000,
            disabled: 0x4d4d4d,
        }
    }
}

pub fn luma(c: u32) -> u32 {
    (299 * (c >> 16 & 255) + 587 * (c >> 8 & 255) + 114 * (c & 255)) / 1000
}

pub fn mix(a: u32, b: u32, pct: u32) -> u32 {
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

/// Só as cores de um `color.ini`, com o nome do tema na frente de cada seção.
pub fn prefixed(src: &str, theme: &str) -> String {
    let clean = |n: &str| n.replace(['[', ']', '\r', '\n'], "").trim().to_string();
    let (mut out, mut any) = (String::new(), false);
    for line in src.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if let Some(n) = line.strip_prefix('[').and_then(|l| l.split(']').next()) {
            out += &format!("[{}/{}]\n", clean(theme), clean(n));
            any = true;
        } else if let Some((k, v)) = line.split_once('=')
            && any
            && let Some(c) = parse_color(v)
            && k.trim().bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            out += &format!("{}={c:06x}\n", k.trim());
        }
    }
    out
}

/// Escurece a cor da capa até o texto claro ficar legível, ou clareia num tema claro.
pub fn tint(c: u32, main: u32) -> u32 {
    if luma(main) > 128 {
        return mix(c, 0xffffff, 60);
    }
    let l = luma(c);
    if l > 85 { mix(c, 0, 100 - 8500 / l) } else { c }
}

/// Cor de destaque tirada da capa, com brilho suficiente para botões.
pub fn accent(c: u32, p: &mut Palette) {
    let light = luma(p.main) > 128;
    let mut c = c;
    for _ in 0..8 {
        if luma(c).abs_diff(luma(p.main)) >= 100 {
            break;
        }
        c = mix(c, if light { 0 } else { 0xffffff }, 18);
    }
    p.button = c;
    p.on_button = contrast(c, if light { 0xffffff } else { 0 });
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
                    .map(|(n, p)| (if f.ends_with(MARKET_FILE) { n } else { format!("{stem}/{n}") }, p)),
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
    fn rewrites_sections_and_keeps_only_colors() {
        let s = prefixed("antes = fff\n[Base]\ntext = #FFF ; oi\nmau = url(x)\n[Du\u{e9}s]\nmain=101010", "Lua ]x");
        assert_eq!(s, "[Lua x/Base]\ntext=ffffff\n[Lua x/Dués]\nmain=101010\n");
    }

    #[test]
    fn cover_colors_stay_readable() {
        assert!(luma(tint(0xf0e060, 0x121212)) <= 90);
        for c in [0x101020, 0xf0f0f0, 0x802020] {
            let mut p = Palette::default();
            accent(c, &mut p);
            assert!(luma(p.button).abs_diff(luma(p.on_button)) >= 90, "{c:x}");
        }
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
