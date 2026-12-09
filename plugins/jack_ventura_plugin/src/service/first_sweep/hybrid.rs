use super::{round_entry_price, Quote, MAX_QUOTE_GAP_MS};
use crate::paper::{CandlePage, EntryZone, VOLUME_PROFILE_ROWS};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_PROFILE_BARS: i64 = 100;
const CANDLE_SETTLE_MS: i64 = 15_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::service) enum HybridEntry {
    WaitingForCrossing {
        armed: bool,
    },
    Measuring {
        entered_at: i64,
        extreme: f64,
    },
    WaitingForVolume {
        page: CandlePage,
        edge: f64,
    },
    Confirmed {
        page: CandlePage,
        edge: f64,
        rows: [f64; VOLUME_PROFILE_ROWS],
        prices: [f64; 2],
    },
    FirstLimitOnly(String),
}

impl HybridEntry {
    pub(in crate::service) fn needs_book(&self) -> bool {
        matches!(
            self,
            Self::WaitingForCrossing { .. }
                | Self::Measuring { .. }
                | Self::WaitingForVolume { .. }
        )
    }

    pub(in crate::service) fn observe(
        &mut self,
        zone: &EntryZone,
        timeframe: &str,
        previous: Option<Quote>,
        quote: Quote,
    ) -> Result<(), String> {
        let price = quote.price(zone.buy);
        let continuous =
            previous.is_some_and(|previous| quote.at - previous.at <= MAX_QUOTE_GAP_MS);
        match self {
            Self::WaitingForCrossing { armed } => {
                if quote.outside(zone) {
                    *armed = true;
                } else if *armed && continuous && quote.inside(zone) {
                    *self = Self::Measuring {
                        entered_at: quote.at,
                        extreme: price,
                    };
                } else if !continuous {
                    // A contact can continue a fresh approach. A gap requires an outside reset.
                    *armed = false;
                }
            }
            Self::Measuring {
                entered_at,
                extreme,
            } => {
                let page = CandlePage::covering(timeframe, *entered_at, quote.at)?;
                if !continuous {
                    *self = Self::FirstLimitOnly(
                        "Quote coverage was interrupted during the sweep".into(),
                    );
                } else if page.limit > MAX_PROFILE_BARS {
                    *self =
                        Self::FirstLimitOnly("The sweep exceeded the volume profile window".into());
                } else if quote.outside(zone) {
                    let edge = if zone.buy {
                        extreme.max(zone.far)
                    } else {
                        extreme.min(zone.far)
                    };
                    *self = Self::WaitingForVolume { page, edge };
                } else {
                    *extreme = if zone.buy {
                        extreme.min(price)
                    } else {
                        extreme.max(price)
                    };
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(in crate::service) fn volume_due(&self, venue_ms: i64) -> Option<&CandlePage> {
        match self {
            Self::WaitingForVolume { page, .. } if venue_ms >= page.end_ms + CANDLE_SETTLE_MS => {
                Some(page)
            }
            _ => None,
        }
    }

    pub(in crate::service) fn confirm_volume(
        &mut self,
        raw: Result<Value, String>,
        zone: &EntryZone,
        first_price: f64,
        precision: u32,
    ) -> Result<(), String> {
        let Self::WaitingForVolume { page, edge } = self else {
            return Err("The hybrid entry is no longer waiting for volume".into());
        };
        let bottom = zone.line.min(*edge);
        let top = zone.line.max(*edge);
        let profile = raw.and_then(|raw| {
            let rows = page.estimated_volume_rows(&raw, bottom, top)?;
            let prices = add_on_prices(zone, first_price, precision, bottom, top, rows)
                .ok_or("The closed candles support fewer than two distinct add-on prices")?;
            Ok(Self::Confirmed {
                page: page.clone(),
                edge: *edge,
                rows,
                prices,
            })
        });
        *self = profile.unwrap_or_else(Self::FirstLimitOnly);
        Ok(())
    }

    pub(in crate::service) fn prices(&self) -> Option<[f64; 2]> {
        match self {
            Self::Confirmed { prices, .. } => Some(*prices),
            _ => None,
        }
    }

    pub(in crate::service) fn description(&self, zone: &EntryZone) -> String {
        match self {
            Self::WaitingForCrossing { .. } => {
                "Waiting for a fresh crossing of the selected line.".into()
            }
            Self::Measuring { extreme, .. } => format!(
                "Observed sweep depth {:.8}. Measuring until price returns outside the line.",
                (zone.line - extreme).abs()
            ),
            Self::WaitingForVolume { page, edge } => format!(
                "Frozen sweep depth {:.8}. Waiting for closed {} OHLCV through {} ms UTC.",
                (zone.line - edge).abs(),
                page.timeframe,
                page.end_ms
            ),
            Self::Confirmed { page, edge, .. } => {
                format!(
                "Frozen sweep depth {:.8}. Estimated volume profile from {} closed {} candle(s).",
                (zone.line - edge).abs(), page.limit, page.timeframe
            )
            }
            Self::FirstLimitOnly(reason) => format!("Hybrid add-ons skipped · {reason}."),
        }
    }
}

pub(super) fn initial_price(zone: &EntryZone, precision: u32) -> f64 {
    let rounded = round_entry_price(zone.line, zone.buy, precision);
    if if zone.buy {
        rounded < zone.line
    } else {
        rounded > zone.line
    } {
        return rounded;
    }
    let tick = 10_f64.powi(-(precision as i32));
    round_entry_price(
        rounded + if zone.buy { -tick } else { tick },
        zone.buy,
        precision,
    )
}

fn add_on_prices(
    zone: &EntryZone,
    first_price: f64,
    precision: u32,
    bottom: f64,
    top: f64,
    rows: [f64; VOLUME_PROFILE_ROWS],
) -> Option<[f64; 2]> {
    let width = (top - bottom) / VOLUME_PROFILE_ROWS as f64;
    let mut candidates = Vec::with_capacity(VOLUME_PROFILE_ROWS);
    for (index, volume) in rows
        .into_iter()
        .enumerate()
        .filter(|(_, volume)| *volume > 0.0)
    {
        let row_bottom = bottom + index as f64 * width;
        let row_top = (row_bottom + width).min(top);
        let midpoint = row_bottom + (row_top - row_bottom) / 2.0;
        let price = [zone.buy, !zone.buy]
            .map(|round_down| round_entry_price(midpoint, round_down, precision))
            .into_iter()
            .find(|price| {
                (row_bottom..=row_top).contains(price)
                    && if zone.buy {
                        zone.far < *price && *price < first_price
                    } else {
                        first_price < *price && *price < zone.far
                    }
            });
        if let Some(price) = price {
            candidates.push((volume, price));
        }
    }
    let distance = |price: f64| (zone.line - price).abs();
    candidates.sort_by(|(a_volume, a_price), (b_volume, b_price)| {
        b_volume
            .total_cmp(a_volume)
            .then_with(|| distance(*a_price).total_cmp(&distance(*b_price)))
    });
    let first = candidates.first()?.1;
    let mut prices = [
        first,
        candidates.iter().find(|(_, price)| *price != first)?.1,
    ];
    prices.sort_by(|a, b| distance(*a).total_cmp(&distance(*b)));
    Some(prices)
}
