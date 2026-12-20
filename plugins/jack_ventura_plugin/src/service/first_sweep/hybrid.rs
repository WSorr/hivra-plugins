use super::{entry_only_quantities, round_entry_price, Quote, MAX_QUOTE_GAP_MS};
#[cfg(feature = "jack-product")]
use crate::paper::early_depth::{BandLimit, EntryProfile};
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
    NoTick {
        band: usize,
    },
    Limit {
        band: usize,
        price: f64,
    },
    InsufficientMargin {
        band: usize,
    },
    #[cfg(feature = "jack-product")]
    NotSent {
        price: f64,
        reason: String,
    },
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
            #[cfg(feature = "jack-product")]
            Self::NotSent { price, ref reason } => format!("Not sent at {price:.8} · {reason}"),
        }
    }
}

#[cfg(feature = "jack-product")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::service) struct SweepDepth {
    profile: EntryProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pre_entry_rows: Option<[f64; VOLUME_PROFILE_ROWS]>,
    start_ms: i64,
    pending: Option<CandlePage>,
    #[serde(default)]
    in_flight: bool,
    retry_at: i64,
    levels: [Option<AddOn>; 2],
    sized: [bool; 2],
    per_leg_cap: Option<f64>,
}

#[cfg(feature = "jack-product")]
impl SweepDepth {
    const MINUTE: i64 = 60_000;
    const MAX_SWEEP_MS: i64 = 60 * Self::MINUTE;

    fn new(zone: &EntryZone, fill_at: i64) -> Option<Self> {
        let start_ms = fill_at.div_euclid(Self::MINUTE) * Self::MINUTE;
        let window = EntryZone {
            origin_ms: start_ms,
            known_ms: start_ms + Self::MINUTE,
            ..zone.clone()
        };
        Some(Self {
            profile: EntryProfile::new(&window, "1m")?,
            pre_entry_rows: None,
            start_ms,
            pending: None,
            in_flight: false,
            retry_at: 0,
            levels: [None, None],
            sized: [false, false],
            per_leg_cap: None,
        })
    }

    pub(in crate::service) fn page(&mut self, zone: &EntryZone, now: i64) -> Option<CandlePage> {
        if self.levels.iter().all(Option::is_some) || now < self.retry_at {
            return None;
        }
        let closed = now
            .saturating_sub(CANDLE_SETTLE_MS)
            .div_euclid(Self::MINUTE)
            * Self::MINUTE;
        let window = EntryZone {
            known_ms: closed.min(self.start_ms + Self::MAX_SWEEP_MS),
            ..zone.clone()
        };
        if self.pending.is_none() {
            self.pending = self.profile.next_page(&window, "1m");
            if self.pending.is_none() && closed >= self.start_ms + Self::MAX_SWEEP_MS {
                for level in &mut self.levels {
                    if level.is_none() {
                        *level = Some(AddOn::NoVolume);
                    }
                }
            }
        }
        self.pending.clone()
    }

    pub(in crate::service) fn receive(
        &mut self,
        zone: &EntryZone,
        first: f64,
        precision: u32,
        result: &Value,
        now: i64,
    ) {
        self.in_flight = result["outcome"] == "pending";
        if self.in_flight {
            return;
        }
        let Some(page) = self.pending.take() else {
            return;
        };
        let window = EntryZone {
            known_ms: page.end_ms,
            ..zone.clone()
        };
        if service_response(result)
            .and_then(|raw| self.profile.ingest(&window, "1m", &page, &raw))
            .is_err()
        {
            self.retry_at = now.saturating_add(CANDLE_SETTLE_MS);
            self.pending = Some(page);
            return;
        }
        for (saved, proposed) in self
            .levels
            .iter_mut()
            .zip(self.profile.selection(&window, first, precision))
        {
            if saved.is_none() {
                if let BandLimit::Limit { band, price } = proposed {
                    *saved = Some(AddOn::Limit { band, price });
                }
            }
        }
    }

    pub(in crate::service) fn outstanding_page(&self) -> Option<CandlePage> {
        self.pending.clone().filter(|_| self.in_flight)
    }

    pub(in crate::service) fn has_unsized_limit(&self) -> bool {
        self.levels
            .iter()
            .zip(self.sized)
            .any(|(slot, sized)| !sized && matches!(slot, Some(AddOn::Limit { .. })))
    }

    fn size(
        &mut self,
        account: &crate::AccountSnapshot,
        available: f64,
    ) -> [Option<(f64, f64)>; 2] {
        let share = *self.per_leg_cap.get_or_insert(available / 2.0);
        std::array::from_fn(|i| {
            let Some(AddOn::Limit { band, price }) = self.levels[i] else {
                return None;
            };
            if self.sized[i] {
                return None;
            }
            self.sized[i] = true;
            match entry_only_quantities(account, [price], share.min(available)) {
                Ok([quantity]) => Some((price, quantity)),
                Err(_) => {
                    self.levels[i] = Some(AddOn::InsufficientMargin { band });
                    None
                }
            }
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::service) enum HybridEntry {
    #[cfg(feature = "jack-product")]
    WaitingForClosedSweep,
    #[cfg(feature = "jack-product")]
    SweepDepth(SweepDepth),
    #[cfg(feature = "jack-product")]
    FrozenDepth {
        rows: [f64; VOLUME_PROFILE_ROWS],
        selection: AddOnSelection,
    },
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
    #[cfg(feature = "jack-product")]
    pub(in crate::service) fn sweep_depth(
        &mut self,
        zone: &EntryZone,
        fill_at: i64,
    ) -> Option<&mut SweepDepth> {
        match self {
            Self::WaitingForClosedSweep => {
                *self = Self::SweepDepth(SweepDepth::new(zone, fill_at)?);
            }
            Self::FrozenDepth { rows, selection }
                if selection
                    .slots
                    .iter()
                    .any(|slot| matches!(slot, AddOn::NoVolume)) =>
            {
                let mut depth = SweepDepth::new(zone, fill_at)?;
                depth.pre_entry_rows = Some(*rows);
                for (index, slot) in selection.slots.iter().enumerate() {
                    if !matches!(slot, AddOn::NoVolume) {
                        depth.levels[index] = Some(slot.clone());
                        depth.sized[index] = selection.sized;
                    }
                }
                *self = Self::SweepDepth(depth);
            }
            _ => {}
        }
        match self {
            Self::SweepDepth(depth) => Some(depth),
            _ => None,
        }
    }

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

    #[cfg(not(feature = "jack-product"))]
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
    pub(in crate::service) fn frozen_depth(
        profile: &EntryProfile,
        zone: &EntryZone,
        first_price: f64,
        precision: u32,
    ) -> Self {
        let slots = profile
            .selection(zone, first_price, precision)
            .map(|limit| match limit {
                BandLimit::NoVolume => AddOn::NoVolume,
                BandLimit::Flat => AddOn::FlatProfile,
                BandLimit::NoTick(band) => AddOn::NoTick { band },
                BandLimit::Limit { band, price } => AddOn::Limit { band, price },
            });
        Self::FrozenDepth {
            rows: profile.rows(),
            selection: AddOnSelection {
                slots,
                sized: false,
            },
        }
    }

    pub(in crate::service) fn may_add(&self, has_planned_orders: bool) -> bool {
        let selection = match self {
            #[cfg(feature = "jack-product")]
            Self::SweepDepth(depth) => {
                return has_planned_orders || depth.has_unsized_limit();
            }
            #[cfg(feature = "jack-product")]
            Self::FrozenDepth { selection, .. } => selection,
            Self::Confirmed {
                selection: Some(selection),
                ..
            } => selection,
            _ => return false,
        };
        has_planned_orders
            || (!selection.sized
                && selection
                    .slots
                    .iter()
                    .any(|slot| matches!(slot, AddOn::Limit { .. })))
    }

    pub(super) fn size_add_ons(
        &mut self,
        account: &crate::AccountSnapshot,
        available: f64,
    ) -> [Option<(f64, f64)>; 2] {
        let selection = match self {
            #[cfg(feature = "jack-product")]
            Self::SweepDepth(depth) => return depth.size(account, available),
            #[cfg(feature = "jack-product")]
            Self::FrozenDepth { selection, .. } => selection,
            Self::Confirmed {
                selection: Some(selection),
                ..
            } => selection,
            _ => return [None; 2],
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

    pub(in crate::service) fn skip_without_order(&mut self, reason: &str) {
        #[cfg(feature = "jack-product")]
        if let Self::FrozenDepth { selection, .. } = self {
            for slot in &mut selection.slots {
                if let AddOn::Limit { price, .. } = *slot {
                    *slot = AddOn::NotSent {
                        price,
                        reason: reason.into(),
                    };
                }
            }
            return;
        }
        if !matches!(self, Self::FirstLimitOnly(_)) {
            *self = Self::FirstLimitOnly(reason.into());
        }
    }

    #[cfg(feature = "jack-product")]
    pub(super) fn closed_slot_note(&self, index: usize) -> String {
        let slot = match self {
            Self::FrozenDepth { selection, .. } => Some(&selection.slots[index]),
            Self::SweepDepth(depth) => depth.levels[index].as_ref(),
            Self::FirstLimitOnly(reason) => return format!("Not sent · {reason}"),
            _ => None,
        };
        match slot {
            Some(AddOn::Limit { price, .. }) => {
                format!("Not sent at {price:.8} before the position closed")
            }
            Some(outcome) => outcome.description(),
            None => "No confirmed add-on level before the position closed".into(),
        }
    }

    pub(in crate::service) fn description(&self, zone: &EntryZone) -> String {
        match self {
            #[cfg(feature = "jack-product")]
            Self::WaitingForClosedSweep => {
                "No usable pre-entry volume. After L1 fills, read closed 1m sweep volume.".into()
            }
            #[cfg(feature = "jack-product")]
            Self::SweepDepth(depth) => {
                let mut status = if let Some(rows) = depth.pre_entry_rows {
                    format!("Pre-entry band volumes {rows:.4?}. Checking missing slots against closed 1m sweep volume.")
                } else {
                    "Using closed 1m sweep volume inside the zone.".to_owned()
                };
                for (i, slot) in depth.levels.iter().enumerate() {
                    let note = slot
                        .as_ref()
                        .map_or_else(|| "Waiting for sweep volume".into(), AddOn::description);
                    status.push_str(&format!("\nAdd-on {} · {note}.", i + 2));
                }
                status
            }
            #[cfg(feature = "jack-product")]
            Self::FrozenDepth { rows, selection } => {
                let mut status = format!("Volume profile frozen at zone confirmation from closed candles. Band volumes {rows:.4?}.");
                for (index, slot) in selection.slots.iter().enumerate() {
                    status.push_str(&format!("\nAdd-on {} · {}.", index + 2, slot.description()));
                }
                status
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
