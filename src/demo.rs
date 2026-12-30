//! Modo `--demo`: catálogo fictício e relógio simulado, para ver a interface e medir
//! memória sem conta do Spotify. Nenhum pedido de rede é feito.

use crate::{lyrics::Lyrics, model::*};
use std::sync::Arc;

const ARTISTS: &[&str] = &["Lina Sereno", "Os Faróis", "Caju Elétrico", "Norte Vago", "Dona Garoa", "Trio Maresia", "Vento Baixo", "Iara Luz"];
const ALBUMS: &[&str] = &["Casa de Vidro", "Quilômetro Zero", "Fio Terra", "Domingo Inteiro", "Sal e Neon", "Mapa do Céu", "Rua de Trás", "Tempo Seco"];
const SONGS: &[&str] = &["Maré Alta", "Luz de Poste", "Café às Três", "Longe do Asfalto", "Janela Acesa", "Contramão", "Pés no Quintal", "Última Balsa", "Chuva Fina", "Só Mais Um Dia", "Varanda", "Trem das Onze e Meia"];
const LISTS: &[&str] = &["Manhã sem pressa", "Código e café", "Estrada", "Treino", "Domingo", "Para dormir", "Achados de 2026", "Festa em casa"];

pub fn track(i: usize) -> TrackRef {
    let a = i % ARTISTS.len();
    let al = (i / 3) % ALBUMS.len();
    let cover = format!("demo:{al}");
    Arc::new(Track {
        uri: format!("spotify:track:demo{i}"),
        name: SONGS[i * 5 % SONGS.len()].into(),
        artists: vec![ArtistRef { name: ARTISTS[a].into(), uri: format!("spotify:artist:{a}") }],
        album: ALBUMS[al].into(),
        album_uri: format!("spotify:album:{al}"),
        cover_small: cover.clone(),
        cover_large: cover,
        duration_ms: 150_000 + (i as u32 * 7919) % 120_000,
        explicit: i % 7 == 3,
    })
}

pub fn tracks(from: usize, n: usize) -> Vec<TrackRef> {
    (from..from + n).map(track).collect()
}

pub fn albums() -> Vec<Card> {
    ALBUMS
        .iter()
        .enumerate()
        .map(|(i, a)| Card {
            uri: format!("spotify:album:{i}"),
            title: (*a).into(),
            subtitle: format!("{} · {}", 2019 + i, ARTISTS[i]),
            cover: format!("demo:{i}"),
        })
        .collect()
}

pub fn artist(id: &str) -> String {
    ARTISTS[id.parse::<usize>().unwrap_or(0) % ARTISTS.len()].into()
}

pub fn playlists() -> Vec<PlaylistRef> {
    LISTS
        .iter()
        .enumerate()
        .map(|(i, n)| PlaylistRef { id: i.to_string(), name: (*n).into(), writable: true, cover: format!("demo:{}", (i + 3) % 8), owner: "Demonstração".into() })
        .collect()
}

pub fn lyrics() -> Lyrics {
    let text = ["A maré subiu sem avisar", "e a cidade inteira parou pra ver", "", "Deixa a janela acesa", "que eu volto antes de amanhecer", "", "Tem sal no vidro do carro", "tem vento dobrando a rua", "e um rádio baixo dizendo", "que a noite ainda é sua", "", "Deixa a janela acesa", "que eu volto antes de amanhecer"];
    Lyrics {
        lines: text.iter().enumerate().map(|(i, l)| (i as u32 * 4000, l.to_string())).collect(),
        synced: true,
        source: "demonstração",
    }
}

pub fn devices() -> Vec<Device> {
    vec![Device { id: "d1".into(), name: "Caixa da sala".into(), kind: "Speaker".into(), active: false }]
}
