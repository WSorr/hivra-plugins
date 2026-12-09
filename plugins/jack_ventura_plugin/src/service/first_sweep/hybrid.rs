use super::{entry_only_quantities, round_entry_price, Quote, MAX_QUOTE_GAP_MS};
use crate::paper::{CandlePage, EntryZone, Review, VOLUME_PROFILE_ROWS};
use crate::service::service_response;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_PROFILE_BARS: i64 = 100;
const CANDLE_SETTLE_MS: i64 = 15_000;
const VOLUME_READ_ATTEMPTS: u8 = 3;
const VOLUME_RETRY_MS: i64 = 10_000;
const VOLUME_TIE_TOLERANCE: f64 = 1e-9;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::service) struct AddOnSelection {
    slots: [AddOn; 2],
    sized: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum AddOn {
    NoVolume,
    FlatProfile,
    NoTick { band: usize },
    Limit { band: usize, price: f64 },
    InsufficientMargin { band: usize },
}

impl AddOn {
    fn description(&self) -> String {
        match *self {
            Self::NoVolume => "No estimated volume in this pair".into(),
            Self::FlatProfile => "The five volume bands are flat".into(),
            Self::NoTick { band } => {
                format!("Band {band} has no eligible tick in the observed range")
            }
            Self::Limit { band, price } => format!("Band {band} at {price:.8}"),
            Self::InsufficientMargin { band } => {
                format!("Band {band} cannot meet exchange minimums within its margin share")
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::service) enum HybridEntry {
    #[cfg(feature = "jack-product")]
    WaitingForClosedSweep,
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
        #[serde(default)]
        observed_extreme: Option<f64>,
        #[serde(default)]
        attempts: u8,
        #[serde(default)]
        retry_at_ms: i64,
    },
    Confirmed {
        page: CandlePage,
        edge: f64,
        rows: [f64; VOLUME_PROFILE_ROWS],
        #[serde(default)]
        observed_extreme: Option<f64>,
        // Checkpoints from hybrid.1 have a different grid and no selection.
        #[serde(default)]
        selection: Option<AddOnSelection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grade: Option<(f64, f64)>,
    },
    FirstLimitOnly(String),
}

impl HybridEntry {
    pub(in crate::service) fn needs_book(&self) -> bool {
        #[cfg(feature = "jack-product")]
        if matches!(self, Self::WaitingForClosedSweep) {
            return true;
        }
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
                    *self = Self::WaitingForVolume {
                        page,
                        edge,
                        observed_extreme: Some(*extreme),
                        attempts: 0,
                        retry_at_ms: 0,
                    };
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

    pub(in crate::service) fn begin_volume_read(
        &mut self,
        venue_ms: i64,
        now: i64,
    ) -> Option<CandlePage> {
        let Self::WaitingForVolume {
            page,
            attempts,
            retry_at_ms,
            ..
        } = self
        else {
            return None;
        };
        if venue_ms < page.end_ms + CANDLE_SETTLE_MS || now < *retry_at_ms {
            return None;
        }
        if *attempts >= VOLUME_READ_ATTEMPTS {
            *self = Self::FirstLimitOnly("The closed volume read exhausted its attempts".into());
            return None;
        }
        *attempts += 1;
        *retry_at_ms = now + VOLUME_RETRY_MS;
        Some(page.clone())
    }

    pub(in crate::service) fn confirm_volume(
        &mut self,
        result: &Value,
        zone: &EntryZone,
        first_price: f64,
        precision: u32,
        now: i64,
    ) -> Result<(), String> {
        let Self::WaitingForVolume {
            page,
            edge,
            observed_extreme,
            attempts,
            retry_at_ms,
        } = self
        else {
            return Err("The hybrid entry is no longer waiting for volume".into());
        };
        let raw = service_response(result);
        let temporary_error = if result["outcome"] == "response" && result["status"] == 429 {
            Some("The venue rate-limited the closed volume request")
        } else if raw
            .as_ref()
            .is_ok_and(|raw| Review::short_page(raw, page.limit))
        {
            Some("The venue did not publish the entire closed volume window")
        } else {
            None
        };
        if let Some(reason) = temporary_error {
            if *attempts < VOLUME_READ_ATTEMPTS {
                *retry_at_ms = now + VOLUME_RETRY_MS;
            } else {
                *self = Self::FirstLimitOnly(format!("{reason} after {attempts} attempts"));
            }
            return Ok(());
        }
        let bands = price_bands(zone);
        let visited = (zone.line.min(*edge), zone.line.max(*edge));
        let profile = raw.and_then(|raw| {
            let rows = page.estimated_volume_rows(&raw, &bands, visited.0, visited.1)?;
            let highest = rows.into_iter().fold(0.0, f64::max);
            let lowest = rows.into_iter().fold(f64::INFINITY, f64::min);
            let slots = if highest == 0.0 {
                [AddOn::NoVolume, AddOn::NoVolume]
            } else if tied_volume(highest, lowest) {
                [AddOn::FlatProfile, AddOn::FlatProfile]
            } else {
                [1, 3].map(|first| {
                    pick_add_on(
                        first,
                        &rows,
                        &bands,
                        visited,
                        zone.buy,
                        first_price,
                        precision,
                    )
                })
            };
            Ok(Self::Confirmed {
                page: page.clone(),
                edge: *edge,
                observed_extreme: *observed_extreme,
                rows,
                selection: Some(AddOnSelection {
                    slots,
                    sized: false,
                }),
                grade: None,
            })
        });
        *self = profile.unwrap_or_else(Self::FirstLimitOnly);
        Ok(())
    }

    #[cfg(feature = "jack-product")]
    pub(in crate::service) fn use_closed_sweep(
        &mut self,
        profile: crate::paper::ClosedSweep,
        zone: &EntryZone,
        first_price: f64,
        precision: u32,
    ) {
        if !matches!(self, Self::WaitingForClosedSweep) {
            return;
        }
        let (page, edge, rows, grade) = match profile {
            crate::paper::ClosedSweep::Confirmed {
                page,
                edge,
                rows,
                relative_peak,
                sweep_share,
            } => (page, edge, rows, (relative_peak, sweep_share)),
            crate::paper::ClosedSweep::Skipped(reason) => {
                *self = Self::FirstLimitOnly(reason);
                return;
            }
        };
        let visited = (zone.line.min(edge), zone.line.max(edge));
        let bands = price_bands(&EntryZone {
            far: edge,
            ..zone.clone()
        });
        let highest = rows.into_iter().fold(0.0, f64::max);
        let lowest = rows.into_iter().fold(f64::INFINITY, f64::min);
        let slots = if highest == 0.0 || tied_volume(highest, lowest) {
            [AddOn::FlatProfile, AddOn::FlatProfile]
        } else {
            [1, 3].map(|start| {
                pick_add_on(
                    start,
                    &rows,
                    &bands,
                    visited,
                    zone.buy,
                    first_price,
                    precision,
                )
            })
        };
        *self = Self::Confirmed {
            page,
            edge,
            observed_extreme: None,
            rows,
            selection: Some(AddOnSelection {
                slots,
                sized: false,
            }),
            grade: Some(grade),
        };
    }

    pub(in crate::service) fn may_add(&self, has_planned_orders: bool) -> bool {
        matches!(self, Self::Confirmed { selection: Some(selection), .. }
            if has_planned_orders || (!selection.sized && selection.slots.iter().any(|slot| matches!(slot, AddOn::Limit { .. }))))
    }

    pub(super) fn size_add_ons(
        &mut self,
        account: &crate::AccountSnapshot,
        available: f64,
    ) -> [Option<(f64, f64)>; 2] {
        let Self::Confirmed {
            selection: Some(selection),
            ..
        } = self
        else {
            return [None; 2];
        };
        if selection.sized {
            return [None; 2];
        }
        selection.sized = true;
        std::array::from_fn(|index| {
            let slot = &mut selection.slots[index];
            let AddOn::Limit { band, price } = *slot else {
                return None;
            };
            // Each slot owns half of the remaining budget even when its sibling is skipped.
            match entry_only_quantities(account, [price], available / 2.0) {
                Ok([quantity]) => Some((price, quantity)),
                Err(_) => {
                    *slot = AddOn::InsufficientMargin { band };
                    None
                }
            }
        })
    }

    pub(in crate::service) fn description(&self, zone: &EntryZone) -> String {
        match self {
            #[cfg(feature = "jack-product")]
            Self::WaitingForClosedSweep => {
                "Waiting for a breach and a closed reclaim on the selected timeframe.".into()
            }
            Self::WaitingForCrossing { .. } => {
                "Waiting for a fresh crossing of the selected line.".into()
            }
            Self::Measuring { extreme, .. } => format!(
                "Observed sweep depth {:.8}. Measuring until price returns outside the line.",
                (zone.line - extreme).abs()
            ),
            Self::WaitingForVolume {
                page,
                edge,
                observed_extreme,
                attempts,
                ..
            } => {
                let depth = (zone.line - observed_extreme.unwrap_or(*edge)).abs();
                let mut status = format!(
                    "Frozen sweep depth {depth:.8}. Waiting for closed {} OHLCV through {} ms UTC.",
                    page.timeframe, page.end_ms
                );
                if *attempts > 0 {
                    status.push_str(" Retrying the same candle window.");
                }
                status
            }
            Self::Confirmed {
                page,
                edge,
                observed_extreme,
                rows,
                selection,
                grade,
            } => {
                let depth = (zone.line - observed_extreme.unwrap_or(*edge)).abs();
                let mut status = format!("Frozen sweep depth {depth:.8}. Estimated volume profile from {} closed {} candle(s).", page.limit, page.timeframe);
                if let Some((peak, share)) = grade {
                    status.push_str(&format!(
                        " Peak {peak:.2}x; {:.0}% estimated inside.",
                        share * 100.0
                    ));
                }
                if let Some(selection) = selection {
                    status.push_str(&format!(
                        "\nBand volumes from line to far boundary {rows:.4?}."
                    ));
                    for (index, slot) in selection.slots.iter().enumerate() {
                        status.push_str(&format!(
                            "\nAdd-on {} · {}.",
                            index + 2,
                            slot.description()
                        ));
                    }
                } else {
                    status.push_str(" Manage the earlier profile and its orders manually.");
                }
                status
            }
            Self::FirstLimitOnly(reason) => format!("Hybrid add-ons skipped · {reason}."),
        }
    }
}

pub(super) fn initial_price(zone: &EntryZone, precision: u32) -> f64 {
    let rounded = round_entry_price(zone.line, zone.buy, precision);
    if cfg!(feature = "jack-product") {
        return rounded;
    }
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

fn price_bands(zone: &EntryZone) -> [(f64, f64); VOLUME_PROFILE_ROWS] {
    let bound = |index| {
        if index == VOLUME_PROFILE_ROWS {
            zone.far
        } else {
            zone.line + (zone.far - zone.line) * index as f64 / VOLUME_PROFILE_ROWS as f64
        }
    };
    std::array::from_fn(|index| {
        let a = bound(index);
        let b = bound(index + 1);
        (a.min(b), a.max(b))
    })
}

fn tied_volume(a: f64, b: f64) -> bool {
    (a - b).abs() <= VOLUME_TIE_TOLERANCE * a.max(b)
}

fn pick_add_on(
    first: usize,
    rows: &[f64; VOLUME_PROFILE_ROWS],
    bands: &[(f64, f64); VOLUME_PROFILE_ROWS],
    visited: (f64, f64),
    buy: bool,
    first_price: f64,
    precision: u32,
) -> AddOn {
    let second = first + 1;
    // Break numerical ties toward the line, independently in each pair.
    let index = if rows[second] > rows[first] && !tied_volume(rows[first], rows[second]) {
        second
    } else {
        first
    };
    if rows[index] <= 0.0 {
        return AddOn::NoVolume;
    }
    let band = index + 1;
    let (low, high) = bands[index];
    let middle = low + (high - low) / 2.0;
    let target = middle.clamp(visited.0, visited.1);
    let price = [buy, !buy]
        .map(|round_down| round_entry_price(target, round_down, precision))
        .into_iter()
        .filter(|&p| {
            low < p
                && p < high
                && (visited.0..=visited.1).contains(&p)
                && if buy {
                    p < first_price
                } else {
                    p > first_price
                }
        })
        .min_by(|a, b| (a - middle).abs().total_cmp(&(b - middle).abs()));
    price.map_or(AddOn::NoTick { band }, |price| AddOn::Limit { band, price })
}
