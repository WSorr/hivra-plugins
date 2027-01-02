//! Closed-bar confluence for Ventura Duet. Only JackV supplies execution geometry.
use super::{Candle, EntryZone, Geometry};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Pair {
    count: u8,
    atr: f64,
    previous: Option<f64>,
    upper: Book,
    lower: Book,
    pub(super) entry: Option<EntryZone>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Book {
    seeds: Vec<Band>,
    live: Vec<Band>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Band {
    origin: i64,
    axis: f64,
    radius: f64,
    separation: f64,
    visits: u8,
    departed: Option<i64>,
    breach: Option<i64>,
}

impl Band {
    fn contains(&self, price: f64) -> bool {
        (price - self.axis).abs() <= self.radius
    }
}

impl Book {
    fn pivot(&mut self, time: i64, span: i64, price: f64, atr: f64) {
        if atr <= 0.0 || self.live.iter().any(|b| b.contains(price)) {
            return;
        }
        let nearest = self
            .seeds
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                b.breach.is_none() && time - b.origin <= 240 * span && b.contains(price)
            })
            .min_by(|(_, a), (_, b)| (price - a.axis).abs().total_cmp(&(price - b.axis).abs()))
            .map(|(i, _)| i);
        let Some(i) = nearest else {
            self.seeds.push(Band {
                origin: time - span,
                axis: price,
                radius: 0.35 * atr,
                separation: atr,
                visits: 1,
                departed: None,
                breach: None,
            });
            if self.seeds.len() > 40 {
                self.seeds.remove(0);
            }
            return;
        };
        let b = &mut self.seeds[i];
        if b.departed.is_some_and(|t| t < time - span) {
            b.visits += 1;
            b.departed = None;
            if b.visits == 3 {
                self.live.push(self.seeds.remove(i));
                if self.live.len() > 10 {
                    self.live.remove(0);
                }
            }
        }
    }

    fn advance(&mut self, bar: &Candle, span: i64, side: f64) -> Vec<Band> {
        let extreme = if side > 0.0 { bar.2 } else { bar.3 };
        let opposite = if side > 0.0 { bar.3 } else { bar.2 };
        let mut returns = Vec::new();
        // Dashed bands still expire and absorb contacts, but never authorize a trade.
        for (solid, levels) in [(false, &mut self.seeds), (true, &mut self.live)] {
            levels.retain_mut(|b| {
                if b.breach.is_none() {
                    if !solid && bar.0 - b.origin > 240 * span {
                        return false;
                    }
                    if side * (extreme - b.axis) > b.radius {
                        if side * (opposite - b.axis) > b.radius
                            || (!solid && (b.visits != 2 || b.departed.is_none()))
                        {
                            return false;
                        }
                        b.breach = Some(bar.0);
                    }
                }
                if let Some(start) = b.breach {
                    if side * (b.axis - bar.4) > b.radius {
                        if solid {
                            returns.push(b.clone());
                        }
                        return false;
                    }
                    return bar.0 - start < 2 * span
                        && (solid || side * (b.axis - extreme) <= b.radius);
                }
                if !solid
                    && b.departed.is_none()
                    && side * (b.axis - bar.4) >= b.radius + b.separation
                {
                    b.departed = Some(bar.0);
                }
                true
            });
        }
        returns
    }
}

impl Pair {
    // Use ATR(14) from the pivot, not the later confirmation candle.
    pub(super) fn observe(
        &mut self,
        bar: &Candle,
        past: &[Candle],
        length: usize,
        span: i64,
    ) -> [Vec<Band>; 2] {
        self.entry = None;
        if self.count == 14 && past.len() > length {
            let (last, left) = past.split_last().unwrap();
            let window = &left[left.len() - length..];
            if last.2 > bar.2 && window.iter().all(|b| b.2 <= last.2) {
                self.upper.pivot(bar.0, span, last.2, self.atr);
            }
            if last.3 < bar.3 && window.iter().all(|b| b.3 >= last.3) {
                self.lower.pivot(bar.0, span, last.3, self.atr);
            }
        }
        let tr = self
            .previous
            .map_or(bar.2 - bar.3, |p| bar.2.max(p) - bar.3.min(p));
        self.previous = Some(bar.4);
        if self.count < 14 {
            self.count += 1;
            self.atr += (tr - self.atr) / f64::from(self.count);
        } else {
            self.atr = (13.0 * self.atr + tr) / 14.0;
        }
        [
            self.upper.advance(bar, span, 1.0),
            self.lower.advance(bar, span, -1.0),
        ]
    }

    pub(super) fn confirm(
        &mut self,
        levels: &[Vec<Band>; 2],
        side: usize,
        g: &Geometry,
        breach: i64,
        known: i64,
    ) {
        let buy = side == 1;
        let far = if buy { g.bottom } else { g.top };
        let matches = levels[side]
            .iter()
            .any(|b| b.contains(g.line) && b.breach == Some(breach));
        if matches && levels[1 - side].is_empty() && if buy { far < g.line } else { far > g.line } {
            self.entry = Some(EntryZone {
                buy,
                origin_ms: g.origin_ms,
                known_ms: known,
                line: g.line,
                far,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upper() -> Book {
        let mut book = Book::default();
        for t in [10, 20, 30] {
            book.pivot(t, 1, 100.0, 2.0);
            book.advance(&Candle(t, 97.0, 98.0, 96.0, 97.0), 1, 1.0);
        }
        assert_eq!(book.live.len(), 1);
        book
    }

    #[test]
    fn one_departure_cannot_confirm_two_visits() {
        let mut book = Book::default();
        for i in 1..=4 {
            book.pivot(i, 1, 100., 2.);
        }
        assert!(book.live.is_empty());
        assert_eq!(book.seeds[0].visits, 1);
        // Departure on the pivot candle itself cannot confirm the next visit.
        book.advance(&Candle(5, 98., 101., 96., 97.), 1, 1.);
        assert!(book.seeds.is_empty());
        let mut book = Book::default();
        book.pivot(5, 1, 100., 2.);
        book.advance(&Candle(6, 98., 99., 96., 97.), 1, 1.);
        book.pivot(7, 1, 100., 2.);
        assert_eq!(book.seeds[0].visits, 1);
        book.pivot(8, 1, 100., 2.);
        assert_eq!(book.seeds[0].visits, 2);
    }

    #[test]
    fn only_a_traded_breach_and_a_timely_close_can_pair() {
        let mut skipped = upper();
        assert!(skipped
            .advance(&Candle(31, 102., 103., 101., 102.), 1, 1.)
            .is_empty());
        assert!(skipped.live.is_empty());
        let mut pending = upper();
        for t in [31, 32] {
            assert!(pending
                .advance(&Candle(t, 99., 101., 98., 100.), 1, 1.)
                .is_empty());
        }
        let restored: Book =
            serde_json::from_slice(&serde_json::to_vec(&pending).unwrap()).unwrap();
        let mut expired = restored;
        let confirmed = pending.advance(&Candle(33, 100., 101., 98., 99.), 1, 1.);
        assert_eq!(confirmed.len(), 1);
        assert!(expired
            .advance(&Candle(33, 100., 101., 98., 100.), 1, 1.)
            .is_empty());
        assert!(expired
            .advance(&Candle(34, 100., 101., 98., 99.), 1, 1.)
            .is_empty());

        let mut pair = Pair::default();
        let mut g = Geometry {
            origin_ms: 10,
            first_known_ms: 26,
            revised_ms: 28,
            line: 100.,
            top: 100.8,
            bottom: 99.2,
        };
        let levels = [confirmed, vec![]];
        pair.confirm(&levels, 0, &g, 32, 34);
        assert!(pair.entry.is_none(), "Unrelated breach");
        g.line = 99.0;
        pair.confirm(&levels, 0, &g, 31, 34);
        assert!(pair.entry.is_none(), "Nearby but different band");
        g.line = 100.;
        pair.confirm(&levels, 0, &g, 31, 34);
        let zone = pair.entry.as_ref().unwrap();
        assert!(!zone.buy);
        assert_eq!((zone.known_ms, zone.line, zone.far), (34, 100., 100.8));
        pair.observe(&Candle(34, 99., 99.5, 98., 99.), &[], 7, 1);
        assert!(
            pair.entry.is_none(),
            "No stale confirmation on the next bar"
        );
    }
}
