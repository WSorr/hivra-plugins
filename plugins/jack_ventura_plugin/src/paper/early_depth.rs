use super::{
    frame_span, CandlePage, EntryZone, Result, Value, ENTRY_HISTORY_BARS, VOLUME_PROFILE_ROWS,
};
use serde::{Deserialize, Serialize};

const PROFILE_PAGE_BARS: i64 = 120;
const TIE_TOLERANCE: f64 = 1e-9;
type Rows = [f64; VOLUME_PROFILE_ROWS];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct EntryProfile {
    next_open: i64,
    rows: Rows,
}

pub(crate) enum BandLimit {
    NoVolume,
    Flat,
    NoTick(usize),
    Limit { band: usize, price: f64 },
}

impl EntryProfile {
    pub(crate) fn new(zone: &EntryZone, timeframe: &str) -> Option<Self> {
        let span = frame_span(timeframe).ok()?;
        let length = zone.known_ms.checked_sub(zone.origin_ms)?;
        (zone.origin_ms >= 0
            && zone.origin_ms % span == 0
            && length % span == 0
            && (1..=ENTRY_HISTORY_BARS).contains(&(length / span)))
        .then_some(Self {
            next_open: zone.origin_ms,
            rows: [0.0; VOLUME_PROFILE_ROWS],
        })
    }

    pub(crate) fn next_page(&self, zone: &EntryZone, timeframe: &str) -> Option<CandlePage> {
        let span = frame_span(timeframe).ok()?;
        let bars = ((zone.known_ms - self.next_open) / span).min(PROFILE_PAGE_BARS);
        (bars > 0).then(|| CandlePage {
            timeframe: timeframe.into(),
            start_ms: self.next_open,
            end_ms: self.next_open + span * bars,
            limit: bars,
        })
    }

    pub(crate) fn ingest(
        &mut self,
        zone: &EntryZone,
        timeframe: &str,
        page: &CandlePage,
        reply: &Value,
    ) -> Result<()> {
        if self.next_page(zone, timeframe).as_ref() != Some(page) {
            return Err("Unexpected pre-sweep profile page".into());
        }
        let rows = page.estimated_volume_rows(
            reply,
            &bands(zone),
            zone.line.min(zone.far),
            zone.line.max(zone.far),
        )?;
        let combined: Rows = std::array::from_fn(|i| self.rows[i] + rows[i]);
        if combined.iter().any(|value| !value.is_finite()) {
            return Err("Invalid pre-sweep profile volume".into());
        }
        self.rows = combined;
        self.next_open = page.end_ms;
        Ok(())
    }

    #[cfg(feature = "jack-product")]
    pub(crate) fn rows(&self) -> Rows {
        self.rows
    }

    #[cfg(feature = "jack-product")]
    pub(crate) fn has_volume(&self) -> bool {
        self.rows.iter().any(|&volume| volume > 0.0)
    }

    pub(crate) fn selection(&self, zone: &EntryZone, first: f64, price_dp: u32) -> [BandLimit; 2] {
        if self.next_open != zone.known_ms {
            return [BandLimit::NoVolume, BandLimit::NoVolume];
        }
        let ranges = bands(zone);
        let scale = 10_f64.powi(price_dp as i32);
        let min = self.rows.into_iter().fold(f64::INFINITY, f64::min);
        let max = self.rows.into_iter().fold(0.0, f64::max);
        if max <= 0.0 {
            return [BandLimit::NoVolume, BandLimit::NoVolume];
        } else if max - min <= max * TIE_TOLERANCE {
            return [BandLimit::Flat, BandLimit::Flat];
        }
        [1, 3].map(|i| {
            let j = i + 1;
            let r = if self.rows[j] - self.rows[i] > self.rows[j] * TIE_TOLERANCE {
                j
            } else {
                i
            };
            if self.rows[r] <= 0.0 {
                return BandLimit::NoVolume;
            }
            let (low, high) = ranges[r];
            let midpoint = (low + high) / 2.0;
            let ticks = midpoint * scale;
            let (down, up) = (ticks.floor(), ticks.ceil());
            let price = (if zone.buy { [down, up] } else { [up, down] })
                .map(|tick| tick / scale)
                .into_iter()
                .filter(|&p| low < p && p < high && if zone.buy { p < first } else { p > first })
                .min_by(|a, b| (a - midpoint).abs().total_cmp(&(b - midpoint).abs()));
            let band = r + 1;
            price.map_or(BandLimit::NoTick(band), |price| BandLimit::Limit {
                band,
                price,
            })
        })
    }

    #[cfg(any(test, feature = "paper-early-depth"))]
    pub(crate) fn levels(&self, zone: &EntryZone, first: f64, price_dp: u32) -> [Option<f64>; 2] {
        self.selection(zone, first, price_dp)
            .map(|limit| match limit {
                BandLimit::Limit { price, .. } => Some(price),
                _ => None,
            })
    }
}

#[cfg(feature = "jack-product")]
pub(crate) fn zone_stop_trigger(zone: &EntryZone, price_dp: u32, percent: f64) -> Option<f64> {
    let scale = 10_f64.powi(price_dp as i32);
    let offset = percent / 100.0;
    let factor = if zone.buy { 1.0 - offset } else { 1.0 + offset };
    let ticks = zone.far * factor * scale;
    let whole = ticks.round();
    let ticks = if (ticks - whole).abs() <= 4.0 * f64::EPSILON * ticks.abs() {
        whole
    } else {
        ticks
    };
    let price = (if zone.buy {
        ticks.floor()
    } else {
        ticks.ceil()
    }) / scale;
    (price.is_finite()
        && price > 0.0
        && if zone.buy {
            price < zone.far
        } else {
            price > zone.far
        })
    .then_some(price)
}

#[cfg(feature = "paper-early-depth")]
pub(crate) fn line_limit(zone: &EntryZone, price_dp: u32) -> Option<f64> {
    let scale = 10_f64.powi(price_dp as i32);
    let mut ticks = zone.line * scale;
    if (ticks - ticks.round()).abs() <= 2.0 * ticks.abs() * f64::EPSILON {
        ticks = ticks.round();
    }
    let price = if zone.buy {
        ticks.floor()
    } else {
        ticks.ceil()
    } / scale;
    (price.is_finite()
        && price > 0.0
        && zone.line.min(zone.far) <= price
        && price <= zone.line.max(zone.far))
    .then_some(price)
}

fn bands(zone: &EntryZone) -> [(f64, f64); VOLUME_PROFILE_ROWS] {
    let edge = |i| {
        if i == VOLUME_PROFILE_ROWS {
            zone.far
        } else {
            zone.line + (zone.far - zone.line) * i as f64 / VOLUME_PROFILE_ROWS as f64
        }
    };
    std::array::from_fn(|i| {
        let (a, b) = (edge(i), edge(i + 1));
        (a.min(b), a.max(b))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn profile_ends_at_confirmation_and_never_uses_a_later_candle() {
        let tf = "15m";
        let span = frame_span(tf).unwrap();
        let zone = EntryZone {
            buy: true,
            line: 100.0,
            far: 90.0,
            origin_ms: 0,
            known_ms: 4 * span,
        };
        let candle =
            |i, p, v| json!({"time":i * span,"open":p,"high":p,"low":p,"close":p,"volume":v});
        let original = [
            candle(0, 97.0, 10.0),
            candle(1, 95.0, 20.0),
            candle(2, 93.0, 12.0),
            candle(3, 91.0, 1.0),
        ];
        let mut profile = EntryProfile::new(&zone, tf).unwrap();
        let page = profile.next_page(&zone, tf).unwrap();
        assert_eq!(page.end_ms, zone.known_ms);
        assert_eq!(profile.levels(&zone, 100.0, 2), [None, None]);
        let future = [original.as_slice(), &[candle(4, 91.0, 1000.0)]].concat();
        assert!(profile
            .ingest(&zone, tf, &page, &json!({"code":0,"data":future}))
            .is_err());
        assert_eq!(profile.next_page(&zone, tf), Some(page.clone()));
        profile
            .ingest(&zone, tf, &page, &json!({"code":0,"data":original}))
            .unwrap();
        assert!(profile.next_page(&zone, tf).is_none());
        assert_eq!(profile.levels(&zone, 100.0, 2), [Some(95.0), Some(93.0)]);
    }
}
