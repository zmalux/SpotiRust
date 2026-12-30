//! Fila de reprodução. O modo aleatório é um Fisher-Yates sem viés, que é o que o
//! Shuffle+ do Spicetify acrescenta ao Spotify.

use crate::model::TrackRef;
use rand::seq::SliceRandom;
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

impl Repeat {
    pub fn cycle(self) -> Self {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }
}

#[derive(Default)]
pub struct Queue {
    items: Vec<TrackRef>,
    /// Índices de `items` na ordem em que tocam.
    order: Vec<usize>,
    pos: usize,
    manual: VecDeque<TrackRef>,
    current: Option<TrackRef>,
    shuffle: bool,
    pub repeat: Repeat,
}

impl Queue {
    pub fn current(&self) -> Option<&TrackRef> {
        self.current.as_ref()
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    /// Troca o contexto. Com `start` a faixa escolhida toca primeiro mesmo no aleatório.
    pub fn load(&mut self, items: Vec<TrackRef>, start: Option<usize>) -> Option<TrackRef> {
        self.items = items;
        self.pos = 0;
        self.order = (0..self.items.len()).collect();
        let start = start.filter(|i| *i < self.items.len());
        if self.shuffle {
            self.order.shuffle(&mut rand::rng());
            if let Some(s) = start {
                self.bring_to_front(s);
            }
        } else {
            self.pos = start.unwrap_or(0);
        }
        self.current = self.at(self.pos);
        self.current.clone()
    }

    /// Esquece o resto da fila sem interromper a faixa atual.
    pub fn keep_current(&mut self) {
        self.items = self.current.iter().cloned().collect();
        self.order = (0..self.items.len()).collect();
        self.pos = 0;
        self.manual.clear();
    }

    pub fn contains(&self, uri: &str) -> bool {
        self.items.iter().chain(&self.manual).any(|t| t.uri == uri)
    }

    /// Acrescenta faixas de um contexto que ainda está carregando.
    pub fn extend(&mut self, more: Vec<TrackRef>) {
        let from = self.items.len();
        self.items.extend(more);
        self.order.extend(from..self.items.len());
        if self.shuffle && self.pos + 1 < self.order.len() {
            self.order[self.pos + 1..].shuffle(&mut rand::rng());
        }
    }

    fn at(&self, pos: usize) -> Option<TrackRef> {
        self.order.get(pos).map(|i| self.items[*i].clone())
    }

    fn bring_to_front(&mut self, item: usize) {
        if let Some(p) = self.order.iter().position(|i| *i == item) {
            self.order.swap(0, p);
        }
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle == on {
            return;
        }
        self.shuffle = on;
        let Some(&item) = self.order.get(self.pos) else {
            return;
        };
        if on {
            self.order.shuffle(&mut rand::rng());
            self.bring_to_front(item);
            self.pos = 0;
        } else {
            self.order = (0..self.items.len()).collect();
            self.pos = item;
        }
    }

    pub fn enqueue(&mut self, t: TrackRef) {
        self.manual.push_back(t);
    }

    pub fn play_next(&mut self, t: TrackRef) {
        self.manual.push_front(t);
    }

    /// `auto` indica fim natural da faixa: só nesse caso "repetir uma" repete.
    pub fn next(&mut self, auto: bool) -> Option<TrackRef> {
        if auto && self.repeat == Repeat::One && self.current.is_some() {
            return self.current.clone();
        }
        if let Some(t) = self.manual.pop_front() {
            self.current = Some(t);
            return self.current.clone();
        }
        if self.pos + 1 < self.order.len() {
            self.pos += 1;
        } else if self.repeat != Repeat::Off && !self.order.is_empty() {
            if self.shuffle {
                self.order.shuffle(&mut rand::rng());
            }
            self.pos = 0;
        } else {
            return None;
        }
        self.current = self.at(self.pos);
        self.current.clone()
    }

    pub fn prev(&mut self) -> Option<TrackRef> {
        self.pos = self.pos.saturating_sub(1);
        self.current = self.at(self.pos).or_else(|| self.current.clone());
        self.current.clone()
    }

    pub fn upcoming(&self, max: usize) -> Vec<TrackRef> {
        self.manual
            .iter()
            .cloned()
            .chain((self.pos + 1..self.order.len()).filter_map(|p| self.at(p)))
            .take(max)
            .collect()
    }

    /// Alinha a fila com o que outro aparelho está tocando.
    pub fn sync_to(&mut self, t: TrackRef) {
        if self.current.as_ref().is_some_and(|c| c.uri == t.uri) {
            return;
        }
        if self.manual.front().is_some_and(|m| m.uri == t.uri) {
            self.manual.pop_front();
        } else if let Some(p) = (0..self.order.len())
            .map(|d| (self.pos + d) % self.order.len())
            .find(|p| self.items[self.order[*p]].uri == t.uri)
        {
            self.pos = p;
        }
        self.current = Some(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Track;
    use std::sync::Arc;

    fn tracks(n: usize) -> Vec<TrackRef> {
        (0..n)
            .map(|i| {
                Arc::new(Track {
                    uri: format!("t{i}"),
                    ..Default::default()
                })
            })
            .collect()
    }
    fn uri(t: Option<TrackRef>) -> String {
        t.map(|t| t.uri.clone()).unwrap_or_default()
    }

    #[test]
    fn plays_in_order_and_stops() {
        let mut q = Queue::default();
        assert_eq!(uri(q.load(tracks(3), Some(1))), "t1");
        assert_eq!(uri(q.next(true)), "t2");
        assert!(q.next(true).is_none());
        assert_eq!(uri(q.prev()), "t1");
    }

    #[test]
    fn repeat_modes() {
        let mut q = Queue::default();
        q.load(tracks(2), Some(1));
        q.repeat = Repeat::All;
        assert_eq!(uri(q.next(true)), "t0");
        q.repeat = Repeat::One;
        assert_eq!(uri(q.next(true)), "t0");
        assert_eq!(uri(q.next(false)), "t1");
    }

    #[test]
    fn manual_queue_goes_first() {
        let mut q = Queue::default();
        let t = tracks(9);
        q.load(t[..3].to_vec(), Some(0));
        q.enqueue(t[7].clone());
        q.play_next(t[8].clone());
        let up: Vec<_> = q.upcoming(9).iter().map(|t| t.uri.clone()).collect();
        assert_eq!(up, ["t8", "t7", "t1", "t2"]);
        assert_eq!(uri(q.next(false)), "t8");
        assert_eq!(uri(q.next(false)), "t7");
        assert_eq!(uri(q.next(false)), "t1");
    }

    #[test]
    fn shuffle_plays_everything_once_and_restores_order() {
        let mut q = Queue::default();
        q.set_shuffle(true);
        let mut seen = vec![uri(q.load(tracks(50), Some(20)))];
        assert_eq!(seen[0], "t20");
        while let Some(t) = q.next(true) {
            seen.push(t.uri.clone());
        }
        assert_eq!(seen.len(), 50);
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 50);

        q.load(tracks(50), Some(20));
        q.set_shuffle(false);
        assert_eq!(uri(q.next(false)), "t21");
    }

    #[test]
    fn shuffle_is_unbiased() {
        // Cada faixa deve cair na primeira posição com frequência parecida.
        let mut hits = [0u32; 5];
        let mut q = Queue::default();
        q.set_shuffle(true);
        for _ in 0..10_000 {
            let u = uri(q.load(tracks(5), None));
            hits[u[1..].parse::<usize>().unwrap()] += 1;
        }
        assert!(hits.iter().all(|h| (1700..2300).contains(h)), "{hits:?}");
    }

    #[test]
    fn extend_keeps_played_part() {
        let mut q = Queue::default();
        q.load(tracks(2), Some(1));
        q.extend(tracks(4)[2..].to_vec());
        assert_eq!(uri(q.next(true)), "t2");
    }

    #[test]
    fn sync_follows_remote() {
        let mut q = Queue::default();
        let t = tracks(6);
        q.load(t[..4].to_vec(), Some(0));
        q.sync_to(t[2].clone());
        assert_eq!(uri(q.next(false)), "t3");
        q.sync_to(t[5].clone());
        assert_eq!(q.current().unwrap().uri, "t5");
    }

    #[test]
    fn empty_queue_is_harmless() {
        let mut q = Queue::default();
        q.repeat = Repeat::All;
        assert!(q.load(vec![], Some(0)).is_none());
        assert!(q.next(true).is_none());
        assert!(q.prev().is_none());
        q.set_shuffle(true);
    }
}
