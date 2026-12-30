use super::{hash, structural_quantities, R};
use crate::paper::{EntryZone, PaperTarget};
use crate::State;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[cfg(feature = "live-first-sweep-v2-entry-only")]
pub(super) mod hybrid;

const MAX_QUOTE_GAP_MS: i64 = 15_000;
pub(super) const ENTRY_ACCOUNT_MAX_AGE_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(super) enum PositionSide {
    #[default]
    Both,
    Long,
    Short,
}

impl PositionSide {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Both => "BOTH",
            Self::Long => "LONG",
            Self::Short => "SHORT",
        }
    }

    pub(super) fn is_both(&self) -> bool {
        *self == Self::Both
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    pub(super) fn hedge_entry(buy: bool) -> Self {
        if buy {
            Self::Long
        } else {
            Self::Short
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Quote {
    pub(super) bid: f64,
    pub(super) ask: f64,
    pub(super) at: i64,
}

impl Quote {
    pub(super) fn validate(self, now: i64) -> R<()> {
        if self.bid <= 0.0
            || self.ask < self.bid
            || !self.bid.is_finite()
            || !self.ask.is_finite()
            || !(now.saturating_sub(MAX_QUOTE_GAP_MS)..=now).contains(&self.at)
        {
            return Err("Fresh BingX bid and ask are unavailable".into());
        }
        Ok(())
    }

    pub(super) fn price(self, buy: bool) -> f64 {
        if buy {
            self.ask
        } else {
            self.bid
        }
    }

    #[cfg(feature = "live-first-sweep")]
    pub(super) fn outside(self, zone: &EntryZone) -> bool {
        if zone.buy {
            self.ask > zone.line
        } else {
            self.bid < zone.line
        }
    }

    #[cfg(feature = "live-first-sweep")]
    pub(super) fn inside(self, zone: &EntryZone) -> bool {
        if zone.buy {
            self.ask < zone.line
        } else {
            self.bid > zone.line
        }
    }

    #[cfg(feature = "live-first-sweep")]
    pub(super) fn can_rest(self, zone: &EntryZone, mode: crate::EntryMode) -> bool {
        if cfg!(feature = "jack-product") {
            return self.outside(zone);
        }
        match mode {
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            crate::EntryMode::Hybrid => !self.inside(zone),
            _ => self.outside(zone),
        }
    }
}

/// Stage 1 entry prices for the isolated three-order mock. The market leg
/// uses the observed executable side; the other prices are percentages of
/// the line itself, independent of zone depth.
#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
pub(super) fn stage_one_entry_prices(
    line: f64,
    buy: bool,
    quote: Quote,
    price_precision: u32,
) -> R<[f64; 3]> {
    if !line.is_finite() || line <= 0.0 || price_precision > 12 {
        return Err("Invalid entry line or price precision".into());
    }
    let first = round_entry_price(line * if buy { 0.99 } else { 1.01 }, buy, price_precision);
    let second = round_entry_price(line * if buy { 0.98 } else { 1.02 }, buy, price_precision);
    if first <= 0.0
        || second <= 0.0
        || (buy && !(second < first && first < line))
        || (!buy && !(line < first && first < second))
    {
        return Err("Two distinct limits cannot be placed beyond this line".into());
    }
    Ok([quote.price(buy), first, second])
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
pub(super) fn round_entry_price(price: f64, buy: bool, precision: u32) -> f64 {
    let scale = 10_f64.powi(precision as i32);
    let raw = price * scale;
    let tick = raw.round();
    let stable = if (raw - tick).abs() <= 4.0 * f64::EPSILON * raw.abs().max(1.0) {
        tick
    } else {
        raw
    };
    if buy {
        stable.floor() / scale
    } else {
        stable.ceil() / scale
    }
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
pub(super) fn passive_price(
    zone: &EntryZone,
    mode: crate::EntryMode,
    precision: u32,
) -> Option<f64> {
    let price = match mode {
        crate::EntryMode::Hybrid => hybrid::initial_price(zone, precision),
        crate::EntryMode::OneLimit => round_entry_price(
            zone.line + (zone.far - zone.line) / 2.0,
            zone.buy,
            precision,
        ),
        crate::EntryMode::FirstSweep => return None,
    };
    let fits = if cfg!(feature = "jack-product") && mode == crate::EntryMode::Hybrid {
        if zone.buy {
            zone.far < price && price <= zone.line + price.abs() * 1e-14
        } else {
            zone.line - price.abs() * 1e-14 <= price && price < zone.far
        }
    } else if zone.buy {
        zone.far <= price && price < zone.line
    } else {
        zone.line < price && price <= zone.far
    };
    (price > 0.0 && fits && (mode != crate::EntryMode::Hybrid || price != zone.far))
        .then_some(price)
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
pub(super) fn stage_one_entry_budget(
    state: &State,
    zone: &EntryZone,
    quote: Quote,
    now: i64,
) -> R<([f64; 3], [f64; 3], f64)> {
    quote.validate(now)?;
    let account = state.account.as_ref().ok_or("Account limits unavailable")?;
    let prices = stage_one_entry_prices(zone.line, zone.buy, quote, account.price_precision)?;
    let tick = 10_f64.powi(-(account.price_precision as i32));
    let stop = if zone.buy {
        zone.far.min(prices[2]) - tick
    } else {
        zone.far.max(prices[2]) + tick
    };
    let quantities = if cfg!(feature = "live-first-sweep-v2-entry-only") {
        // Entry v2 is sized against one margin ceiling. Protection belongs to
        // a separate pass and must not veto an otherwise valid entry.
        entry_only_quantities(account, prices, entry_only_cap(state, zone.buy, now)?)?
    } else {
        let side = if zone.buy { "long" } else { "short" };
        structural_quantities(state, side, prices, stop, now)?.0
    };
    Ok((prices, quantities, stop))
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
fn entry_only_cap(state: &State, buy: bool, now: i64) -> R<f64> {
    state.settings.validate()?;
    let account = state.account.as_ref().ok_or("Account limits unavailable")?;
    account.validate()?;
    if account.symbol != state.settings.symbol
        || !(now.saturating_sub(ENTRY_ACCOUNT_MAX_AGE_MS)..=now).contains(&account.observed_at_ms)
    {
        return Err("Fresh account limits for this contract are required".into());
    }
    let leverage = if buy {
        account.long_leverage
    } else {
        account.short_leverage
    };
    let cap = state.settings.entry_margin.min(account.available_margin) * f64::from(leverage);
    if !cap.is_finite() || cap <= 0.0 {
        return Err("Insufficient available margin for the entry".into());
    }
    Ok(cap)
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
pub(super) fn entry_only_quantities<const N: usize>(
    account: &crate::AccountSnapshot,
    prices: [f64; N],
    cap: f64,
) -> R<[f64; N]> {
    let scale = 10_f64.powi(account.quantity_precision as i32);
    let mut minimum_units = [0.0; N];
    for (i, price) in prices.iter().copied().enumerate() {
        if !price.is_finite() || price <= 0.0 {
            return Err("Invalid entry price".into());
        }
        minimum_units[i] = minimum_entry_units(account, price, scale);
    }
    let notional = |units: &[f64; N]| {
        units
            .iter()
            .zip(prices)
            .map(|(units, price)| units / scale * price)
            .sum::<f64>()
    };
    let minimum = notional(&minimum_units);
    if !minimum.is_finite() || minimum > cap {
        return Err(format!(
            "Exchange minimums for {N} leg(s) exceed the available margin cap"
        ));
    }
    let additional = ((cap - minimum) * scale / prices.iter().sum::<f64>()).floor();
    if !additional.is_finite()
        || minimum_units
            .iter()
            .any(|min| min + additional >= (1_u64 << 53) as f64)
    {
        return Err("Authorized quantity exceeds the exact exchange step range".into());
    }
    let mut units = minimum_units.map(|minimum| minimum + additional);
    if notional(&units) > cap {
        units = minimum_units.map(|minimum| minimum + (additional - 1.0).max(0.0));
    }
    if notional(&units) > cap {
        return Err("Rounded sizes exceed the authorized entry margin".into());
    }
    Ok(units.map(|units| units / scale))
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
fn minimum_entry_units(account: &crate::AccountSnapshot, price: f64, scale: f64) -> f64 {
    let required = account.min_quantity.max(account.min_notional / price);
    let units = (required * scale).ceil().max(1.0);
    if units / scale < account.min_quantity || units / scale * price < account.min_notional {
        units + 1.0
    } else {
        units
    }
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StageOneOrder {
    pub(super) kind: String,
    pub(super) leg: Leg,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) average_fill: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<String>,
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
impl StageOneOrder {
    fn new(kind: &str, id: String, price: f64, quantity: f64) -> Self {
        Self {
            kind: kind.into(),
            leg: Leg {
                id,
                #[cfg(feature = "live-first-sweep")]
                exchange_id: None,
                #[cfg(feature = "live-first-sweep")]
                terminal_confirmed: false,
                price,
                quantity,
                filled: 0.0,
                status: Status::Planned,
            },
            average_fill: None,
            note: None,
        }
    }
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StageOnePlan {
    pub(super) zone: EntryZone,
    pub(super) stop_reference: f64,
    pub(super) orders: Vec<StageOneOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) entry_cap: Option<f64>,
    #[serde(default, skip_serializing_if = "PositionSide::is_both")]
    pub(super) position_side: PositionSide,
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) hybrid: Option<hybrid::HybridEntry>,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) zone_stop: Option<super::first_sweep_runner::zone_stop::ZoneStop>,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) zone_take: Option<super::first_sweep_runner::zone_stop::CloseOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) crossing: Option<(Quote, Quote)>,
    #[serde(default)]
    pub(super) position_confirmed: bool,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed_position: Option<crate::PositionObservation>,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) add_ons_closed: bool,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(super) recent_open_orders: std::collections::BTreeMap<String, i64>,
    #[serde(default)]
    pub(super) stops: Vec<Leg>,
    #[serde(default)]
    pub(super) takes: Vec<Leg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) target: Option<PaperTarget>,
    pub(super) activated_at: i64,
    #[serde(default)]
    pub(super) reconcile_cursor: usize,
    #[serde(default)]
    pub(super) exiting: bool,
    #[serde(default)]
    pub(super) exit_cursor: usize,
}

#[cfg(any(
    test,
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
))]
impl StageOnePlan {
    pub(super) fn new(
        state: &State,
        zone: EntryZone,
        quote: Quote,
        generation: &str,
        revision: u64,
        now: i64,
    ) -> R<Self> {
        if generation.is_empty() || quote.at < zone.known_ms {
            return Err("The runner and closed zone must precede activation".into());
        }
        quote.validate(now)?;
        let entry_only = cfg!(feature = "live-first-sweep-v2-entry-only");
        #[cfg(feature = "live-first-sweep")]
        let single = entry_only && state.settings.entry_mode.rests_in_zone();
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        let hybrid = (state.settings.entry_mode == crate::EntryMode::Hybrid).then(|| {
            #[cfg(feature = "jack-product")]
            return hybrid::HybridEntry::FirstLimitOnly("No frozen entry profile".into());
            #[cfg(not(feature = "jack-product"))]
            return hybrid::HybridEntry::WaitingForCrossing { armed: true };
        });
        let entry_cap = entry_only
            .then(|| entry_only_cap(state, zone.buy, now))
            .transpose()?;
        let (legs, stop_reference) = if single {
            let account = state.account.as_ref().ok_or("Account limits unavailable")?;
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            let price = passive_price(&zone, state.settings.entry_mode, account.price_precision)
                .ok_or("No passive limit price fits this zone and the exchange tick")?;
            #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
            let price = round_entry_price(
                zone.line + (zone.far - zone.line) / 2.0,
                zone.buy,
                account.price_precision,
            );
            #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
            if price <= 0.0
                || if zone.buy {
                    !(zone.far <= price && price < zone.line)
                } else {
                    !(zone.line < price && price <= zone.far)
                }
            {
                return Err("No passive limit price fits this zone and the exchange tick".into());
            }
            if !quote.can_rest(&zone, state.settings.entry_mode) {
                return Err("The quote left the entry side during preflight".into());
            }
            let cap = entry_cap.unwrap();
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            let cap = if hybrid.is_some() {
                let scale = 10_f64.powi(account.quantity_precision as i32);
                let minimum = minimum_entry_units(account, price, scale) / scale * price;
                (cap / 3.0).max(minimum).min(cap)
            } else {
                cap
            };
            let [quantity] = entry_only_quantities(account, [price], cap)?;
            (vec![(price, quantity)], zone.far)
        } else {
            let (prices, quantities, stop) = stage_one_entry_budget(state, &zone, quote, now)?;
            (prices.into_iter().zip(quantities).collect(), stop)
        };
        let orders = legs
            .into_iter()
            .enumerate()
            .map(|(index, (price, quantity))| {
                let id = hash(&json!([
                    if crate::SAINT_JULIA {
                        crate::PLUGIN_ID
                    } else {
                        "entry_v2"
                    },
                    generation,
                    revision,
                    state.settings.symbol,
                    zone.origin_ms,
                    zone.known_ms,
                    zone.buy,
                    quote.at,
                    index
                ]));
                StageOneOrder::new(
                    if index == 0 && !single {
                        "MARKET"
                    } else {
                        "LIMIT"
                    },
                    id[..40].to_owned(),
                    price,
                    quantity,
                )
            })
            .collect();
        Ok(Self {
            zone,
            stop_reference,
            orders,
            entry_cap,
            position_side: PositionSide::Both,
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            hybrid,
            #[cfg(feature = "jack-product")]
            zone_stop: None,
            #[cfg(feature = "jack-product")]
            zone_take: None,
            crossing: None,
            position_confirmed: false,
            #[cfg(feature = "jack-product")]
            confirmed_position: None,
            #[cfg(feature = "jack-product")]
            add_ons_closed: false,
            #[cfg(feature = "jack-product")]
            recent_open_orders: std::collections::BTreeMap::new(),
            stops: Vec::new(),
            takes: Vec::new(),
            target: None,
            activated_at: quote.at,
            reconcile_cursor: 0,
            exiting: false,
            exit_cursor: 0,
        })
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    pub(super) fn plan_hybrid_add_ons(&mut self, account: &crate::AccountSnapshot, available: f64) {
        let Some(hybrid) = &mut self.hybrid else {
            return;
        };
        let placements = hybrid.size_add_ons(account, available);
        let first = self.orders[0].leg.id.clone();
        self.orders.extend(
            placements
                .into_iter()
                .enumerate()
                .filter_map(|(index, placement)| {
                    let (price, quantity) = placement?;
                    Some(StageOneOrder::new(
                        "LIMIT",
                        hybrid_add_on_id(&first, index),
                        price,
                        quantity,
                    ))
                }),
        );
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    pub(super) fn can_reconcile_unconfirmed_add_ons(&self) -> bool {
        cfg!(feature = "jack-product")
            && self.position_confirmed
            && self.orders.first().is_some_and(|first| {
                first.leg.terminal_confirmed && first.leg.status == Status::Filled
            })
    }

    #[cfg(feature = "jack-product")]
    pub(super) fn closed_add_ons(&self) -> String {
        let Some(hybrid) = &self.hybrid else {
            return String::new();
        };
        let first = &self.orders[0].leg.id;
        let mut details = String::new();
        for index in 0..2 {
            let id = hybrid_add_on_id(first, index);
            let number = index + 2;
            if let Some(order) = self.orders.iter().find(|order| order.leg.id == id) {
                let leg = &order.leg;
                let outcome = if leg.status == Status::DeliveryUnknown {
                    match &leg.exchange_id {
                        Some(id) => format!("Delivery unconfirmed at clearance · order {id}"),
                        None => "Delivery unconfirmed at clearance".into(),
                    }
                } else if !leg.terminal_confirmed
                    && matches!(leg.status, Status::Open | Status::Partial)
                {
                    format!(
                        "No longer open · final status unconfirmed · {} confirmed filled",
                        leg.filled
                    )
                } else if let Some(exchange) = &leg.exchange_id {
                    format!(
                        "{:?} · order {exchange} · {} filled",
                        leg.status, leg.filled
                    )
                } else {
                    order
                        .note
                        .clone()
                        .unwrap_or_else(|| format!("{:?}", leg.status))
                };
                details.push_str(&format!(
                    "\nPrevious add-on {number} at {:.8} · {outcome}",
                    leg.price
                ));
            } else {
                details.push_str(&format!(
                    "\nPrevious add-on {number} · {}",
                    hybrid.closed_slot_note(index)
                ));
            }
        }
        details
    }
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
pub(super) fn hybrid_add_on_id(first: &str, index: usize) -> String {
    hash(&json!(["hybrid_add_on", first, index + 2]))[..40].to_owned()
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Crossing {
    previous: Option<Quote>,
    entered: bool,
}

impl Crossing {
    #[cfg(feature = "live-first-sweep")]
    pub(super) fn previous_quote(&self) -> Option<Quote> {
        self.previous
    }

    #[cfg(feature = "live-first-sweep")]
    pub(super) fn arm_quote(&self, zone: &EntryZone, now: i64) -> Option<Quote> {
        self.previous.filter(|quote| {
            quote.at >= zone.known_ms
                && quote.validate(now).is_ok()
                && if cfg!(feature = "live-first-sweep-v2-entry-only") {
                    !self.entered && !quote.inside(zone)
                } else {
                    quote.outside(zone)
                }
        })
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    pub(super) fn wait_for_outside() -> Self {
        Self {
            previous: None,
            entered: true,
        }
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    pub(super) fn observe(&mut self, zone: &EntryZone, quote: Quote, now: i64) -> R<bool> {
        quote.validate(now)?;
        if quote.at < zone.known_ms || self.previous.is_some_and(|p| quote.at <= p.at) {
            return Ok(false);
        }
        let crossed = quote.inside(zone) && self.arm_quote(zone, now).is_some();
        if quote.outside(zone) {
            self.entered = false;
        } else if quote.inside(zone) {
            self.entered = true;
        } else {
            // An unbroken run of boundary ticks stays armed. A return from inside
            // or an observation gap needs a new, genuine outside quote.
            self.entered |= self
                .previous
                .is_some_and(|p| p.inside(zone) || p.validate(now).is_err());
        }
        self.previous = Some(quote);
        Ok(crossed)
    }

    #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
    pub(super) fn observe(&mut self, zone: &EntryZone, quote: Quote, now: i64) -> R<bool> {
        if let Err(error) = quote.validate(now) {
            self.previous = None;
            return Err(error);
        }
        if quote.at < zone.known_ms {
            return Ok(false);
        }
        if self.entered {
            if quote.outside(zone) {
                self.entered = false;
                self.previous = Some(quote);
            }
            return Ok(false);
        }
        let previous = self.previous;
        if previous.is_some_and(|p| quote.at <= p.at) {
            return Ok(false);
        }
        let direction = if zone.buy { -1.0 } else { 1.0 };
        let depth = direction * (quote.price(zone.buy) - zone.line);
        let fresh = previous.filter(|p| quote.at - p.at <= MAX_QUOTE_GAP_MS);
        let armed = fresh.is_some_and(|p| direction * (p.price(zone.buy) - zone.line) < 0.0);
        // Keep the outside sample when a quote lands exactly on the line.
        if depth != 0.0 || !armed {
            self.previous = Some(quote);
        }
        self.entered = armed && depth > 0.0;
        Ok(self.entered)
    }

    #[cfg(test)]
    pub(super) fn clear_quote(&mut self) {
        self.previous = None;
    }
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
pub(super) mod watch_checkpoint {
    use super::{Crossing, EntryZone, Quote};
    use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

    type Watch = (EntryZone, Crossing);
    // Keep exact geometry and refer to shared quotes by index. Fifty levels
    // on each side must fit together with the order and journal checkpoint.
    type SavedWatch = (bool, i64, i64, f64, f64, Option<usize>, bool);

    #[derive(Serialize, Deserialize)]
    struct Compact {
        quotes: Vec<Quote>,
        watches: Vec<SavedWatch>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Compact(Compact),
        Legacy(Vec<Watch>),
    }

    pub(in crate::service) fn serialize<S: Serializer>(
        watches: &[Watch],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut quotes = Vec::new();
        let watches = watches
            .iter()
            .map(|(zone, crossing)| {
                let quote_index = crossing.previous.map(|quote| {
                    quotes
                        .iter()
                        .position(|saved| *saved == quote)
                        .unwrap_or_else(|| {
                            quotes.push(quote);
                            quotes.len() - 1
                        })
                });
                (
                    zone.buy,
                    zone.origin_ms,
                    zone.known_ms,
                    zone.line,
                    zone.far,
                    quote_index,
                    crossing.entered,
                )
            })
            .collect();
        Compact { quotes, watches }.serialize(serializer)
    }

    pub(in crate::service) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Watch>, D::Error> {
        match Saved::deserialize(deserializer)? {
            Saved::Legacy(watches) => Ok(watches),
            Saved::Compact(Compact { quotes, watches }) => watches
                .into_iter()
                .map(
                    |(buy, origin_ms, known_ms, line, far, quote_index, entered)| {
                        let previous = quote_index
                            .map(|index| {
                                quotes
                                    .get(index)
                                    .copied()
                                    .ok_or_else(|| D::Error::custom("Invalid saved quote index"))
                            })
                            .transpose()?;
                        Ok((
                            EntryZone {
                                buy,
                                origin_ms,
                                known_ms,
                                line,
                                far,
                            },
                            Crossing { previous, entered },
                        ))
                    },
                )
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Leg {
    pub(super) id: String,
    #[cfg(feature = "live-first-sweep")]
    #[serde(default)]
    pub(super) exchange_id: Option<String>,
    #[cfg(feature = "live-first-sweep")]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) terminal_confirmed: bool,
    pub(super) price: f64,
    pub(super) quantity: f64,
    pub(super) status: Status,
    pub(super) filled: f64,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Status {
    Planned,
    DeliveryUnknown,
    Open,
    Partial,
    Filled,
    Cancelled,
    Rejected,
}

impl Status {
    pub(super) fn terminal(self) -> bool {
        matches!(self, Self::Filled | Self::Cancelled | Self::Rejected)
    }
}

impl Leg {
    pub(super) fn begin_dispatch(&mut self) -> R<()> {
        if self.status != Status::Planned {
            return Err("Reconcile the existing client order ID before sending a mutation".into());
        }
        self.status = Status::DeliveryUnknown;
        Ok(())
    }

    pub(super) fn observe(&mut self, status: Status, filled: f64) -> R<()> {
        if !filled.is_finite() || filled < self.filled || filled > self.quantity {
            return Err("Invalid or regressed executed quantity".into());
        }
        let compatible = if self.status.terminal() {
            self.status == status && self.filled == filled
        } else {
            !matches!(self.status, Status::Planned)
        };
        let valid = match status {
            Status::Planned | Status::DeliveryUnknown => false,
            Status::Open | Status::Rejected => filled == 0.0,
            Status::Partial => (0.0..self.quantity).contains(&filled) && filled > 0.0,
            Status::Filled => filled == self.quantity,
            Status::Cancelled => filled < self.quantity,
        };
        if !compatible || !valid {
            return Err("Conflicting evidence for the managed limit order".into());
        }
        self.status = status;
        self.filled = filled;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Ladder {
    pub(super) zone: EntryZone,
    pub(super) stop: f64,
    pub(super) target: PaperTarget,
    pub(super) legs: Vec<Leg>,
    pub(super) activated_at: i64,
}

impl Ladder {
    pub(super) fn plan(
        state: &State,
        zone: EntryZone,
        mut target: PaperTarget,
        quote: Quote,
        generation: &str,
        revision: u64,
        now: i64,
    ) -> R<Self> {
        quote.validate(now)?;
        if generation.is_empty()
            || quote.at < zone.known_ms
            || target.zone_first_known_ms > quote.at
        {
            return Err("The runner and closed candle snapshots must precede activation".into());
        }
        let account = state
            .account
            .as_ref()
            .ok_or("Connect a BingX LIVE account")?;
        account.validate()?;
        let scale = 10_f64.powi(account.price_precision as i32);
        target.price = if zone.buy {
            (target.price * scale).floor() / scale
        } else {
            (target.price * scale).ceil() / scale
        };
        #[cfg(feature = "live-first-sweep")]
        let single_limit = state.settings.entry_mode == crate::EntryMode::OneLimit;
        #[cfg(not(feature = "live-first-sweep"))]
        let single_limit = false;
        let market = quote.price(zone.buy);
        let side = if zone.buy { "long" } else { "short" };
        let (orders, stop) = if single_limit {
            let outside = if zone.buy {
                market > zone.line
            } else {
                market < zone.line
            };
            if !outside {
                return Err(
                    "The quote reached the zone before the resting limit could be sent".into(),
                );
            }
            let (prices, stop) = zone.resting_prices(zone.far, target.price, 1.0 / scale, [0.5])?;
            let (quantities, _, _) = structural_quantities(state, side, prices, stop, now)?;
            (prices.into_iter().zip(quantities).collect::<Vec<_>>(), stop)
        } else {
            let (prices, stop) = zone.limit_prices(zone.far, target.price, 1.0 / scale)?;
            let inside = if zone.buy {
                prices[0] < market && market < zone.line
            } else {
                zone.line < market && market < prices[0]
            };
            if !inside {
                return Err(
                    "First Sweep would cross the current quote or chase missed limits".into(),
                );
            }
            let (quantities, _, _) = structural_quantities(state, side, prices, stop, now)?;
            (prices.into_iter().zip(quantities).collect(), stop)
        };
        let legs = orders
            .into_iter()
            .enumerate()
            .map(|(index, (price, quantity))| Leg {
                id: hash(&json!([
                    "first_sweep",
                    generation,
                    revision,
                    state.settings.symbol,
                    zone.origin_ms,
                    zone.known_ms,
                    zone.buy,
                    quote.at,
                    index
                ]))[..40]
                    .to_owned(),
                #[cfg(feature = "live-first-sweep")]
                exchange_id: None,
                #[cfg(feature = "live-first-sweep")]
                terminal_confirmed: false,
                price,
                quantity,
                filled: 0.0,
                status: Status::Planned,
            })
            .collect();
        Ok(Self {
            zone,
            stop,
            target,
            legs,
            activated_at: quote.at,
        })
    }

    pub(super) fn filled(&self) -> f64 {
        self.legs.iter().map(|leg| leg.filled).sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Protection {
    pub(super) stop: Leg,
    pub(super) take: Leg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Managed {
    pub(super) ladder: Ladder,
    pub(super) protection: Vec<Protection>,
    pub(super) exiting: bool,
    flat_at: Option<i64>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Decision {
    ReadOrders,
    Protect,
    CancelEntries,
    CancelProtection,
    WaitForFlat,
    Closed,
}

impl Managed {
    pub(super) fn new(ladder: Ladder) -> Self {
        Self {
            ladder,
            protection: Vec::new(),
            exiting: false,
            flat_at: None,
        }
    }

    pub(super) fn confirmed_coverage(&self) -> (f64, f64) {
        let open = |leg: &Leg| match leg.status {
            Status::Open | Status::Partial => leg.quantity - leg.filled,
            _ => 0.0,
        };
        (
            self.protection.iter().map(|p| open(&p.stop)).sum(),
            self.protection.iter().map(|p| open(&p.take)).sum(),
        )
    }

    pub(super) fn decide(&mut self, quantity: f64, now: i64) -> R<Decision> {
        if !quantity.is_finite() || quantity < 0.0 {
            return Err("Invalid confirmed position quantity".into());
        }
        let exit_orders = self.protection.iter().flat_map(|p| [&p.stop, &p.take]);
        let exited: f64 = exit_orders.clone().map(|leg| leg.filled).sum();
        self.exiting |= exited > 0.0
            || self
                .ladder
                .legs
                .iter()
                .any(|leg| leg.status == Status::Rejected);
        let entered = self.ladder.filled();
        let delta = entered - exited;
        if quantity > 0.0 {
            self.flat_at = None;
        }
        if !crate::same_price(quantity, delta) {
            self.flat_at = None;
            return Ok(Decision::ReadOrders);
        }
        if self
            .ladder
            .legs
            .iter()
            .any(|e| e.status == Status::DeliveryUnknown)
            || exit_orders
                .clone()
                .any(|e| e.status == Status::DeliveryUnknown)
        {
            self.flat_at = None;
            return Ok(Decision::ReadOrders);
        }
        if quantity > 0.0 {
            let (stop, target) = self.confirmed_coverage();
            if !crate::same_price(stop, quantity) || !crate::same_price(target, quantity) {
                if self.exiting
                    && !crate::same_price(stop, target)
                    && !self
                        .protection
                        .iter()
                        .flat_map(|p| [&p.stop, &p.take])
                        .any(|leg| leg.status == Status::Planned)
                {
                    return Ok(Decision::CancelProtection);
                }
                return Ok(Decision::Protect);
            }
            if self.exiting && self.ladder.legs.iter().any(|leg| !leg.status.terminal()) {
                return Ok(Decision::CancelEntries);
            }
            return Ok(Decision::WaitForFlat);
        }
        if self.exiting && self.ladder.legs.iter().any(|leg| !leg.status.terminal()) {
            self.flat_at = None;
            return Ok(Decision::CancelEntries);
        }
        if self.ladder.legs.iter().any(|leg| !leg.status.terminal()) {
            return Ok(Decision::WaitForFlat);
        }
        if exit_orders.clone().any(|leg| !leg.status.terminal()) {
            return Ok(Decision::CancelProtection);
        }
        if self.flat_at.is_some_and(|at| now > at) {
            Ok(Decision::Closed)
        } else {
            self.flat_at = Some(now);
            Ok(Decision::WaitForFlat)
        }
    }

    pub(super) fn plan_protection(&mut self, quantity: f64) -> R<()> {
        if !(quantity > 0.0 && quantity.is_finite())
            || self.protection.len() >= 16
            || self
                .protection
                .iter()
                .flat_map(|p| [&p.stop, &p.take])
                .any(|leg| matches!(leg.status, Status::Planned | Status::DeliveryUnknown))
        {
            return Err("Resolve existing protection before sizing additional coverage".into());
        }
        let (stop, take) = self.confirmed_coverage();
        if !crate::same_price(stop, take) || stop >= quantity {
            return Err(
                "Resolve unequal or excessive exit coverage before placing protection".into(),
            );
        }
        let index = self.protection.len();
        let leg = |role: &str, price| Leg {
            id: hash(&json!([self.ladder.legs[0].id, role, index]))[..40].to_owned(),
            #[cfg(feature = "live-first-sweep")]
            exchange_id: None,
            #[cfg(feature = "live-first-sweep")]
            terminal_confirmed: false,
            price,
            quantity: quantity - stop,
            status: Status::Planned,
            filled: 0.0,
        };
        self.protection.push(Protection {
            stop: leg("stop", self.ladder.stop),
            take: leg("take", self.ladder.target.price),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccountSnapshot, Settings, ENVIRONMENT};

    const NOW: i64 = 1_796_190_321_000;

    fn doge() -> State {
        let mut state = State::new(Settings {
            symbol: "DOGE-USDT".into(),
            entry_margin: 1.0,
            stop_percent: 20.0,
            ..Settings::default()
        });
        state.account = Some(AccountSnapshot {
            symbol: "DOGE-USDT".into(),
            endpoint: ENVIRONMENT.into(),
            account_id: "a".repeat(64),
            account_label: "Mock DOGE".into(),
            available_margin: 1.0,
            long_leverage: 300,
            short_leverage: 300,
            price_precision: 5,
            quantity_precision: 0,
            min_quantity: 1.0,
            min_notional: 2.0,
            observed_at_ms: NOW,
        });
        state
    }

    fn zone() -> EntryZone {
        // This is a separate synthetic 4H Sellside scenario.
        EntryZone {
            buy: true,
            origin_ms: NOW - 28_800_000,
            known_ms: NOW - 14_400_000,
            line: 0.06000,
            far: 0.05970,
        }
    }

    fn target() -> PaperTarget {
        PaperTarget {
            timeframe: "30m".into(),
            price: 0.06050,
            near_boundary: 0.06045,
            zone_origin_ms: NOW - 1_800_000,
            zone_first_known_ms: NOW - 1000,
        }
    }

    fn quote(at: i64, ask: f64) -> Quote {
        Quote {
            bid: ask - 0.00001,
            ask,
            at,
        }
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    #[test]
    fn line_contact_uses_adjacent_fresh_samples_not_elapsed_time_since_first_touch() {
        let zone = zone();
        let mut gate = Crossing::default();
        for offset in [0, 15_000, 30_000] {
            let q = quote(NOW + offset, zone.line);
            assert!(!gate.observe(&zone, q, q.at).unwrap());
        }
        let next = quote(NOW + 45_000, 0.05999);
        assert!(gate.observe(&zone, next, next.at).unwrap());
        let old_outside = quote(next.at - 1, 0.06001);
        assert!(!gate.observe(&zone, old_outside, next.at).unwrap());
        let equal = quote(next.at + 1, zone.line);
        assert!(!gate.observe(&zone, equal, equal.at).unwrap());
        let inside = quote(equal.at + 1, 0.05999);
        assert!(!gate.observe(&zone, inside, inside.at).unwrap());
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    #[test]
    fn an_interrupted_contact_cannot_rearm_until_outside() {
        let zone = zone();
        let mut gate = Crossing::default();
        let q = quote(NOW, zone.line);
        assert!(!gate.observe(&zone, q, NOW).unwrap());
        for (dt, price) in [(15_001, zone.line), (16_001, 0.05999), (17_001, zone.line)] {
            let q = quote(NOW + dt, price);
            assert!(!gate.observe(&zone, q, q.at).unwrap());
        }
        let q = quote(NOW + 18_001, 0.06001);
        assert!(!gate.observe(&zone, q, q.at).unwrap());
        let q = quote(NOW + 18_002, 0.05999);
        assert!(gate.observe(&zone, q, q.at).unwrap());
    }

    fn entered(at: i64) -> Ladder {
        let mut gate = Crossing::default();
        let zone = zone();
        assert!(!gate.observe(&zone, quote(at - 1000, 0.06001), at).unwrap());
        assert!(gate.observe(&zone, quote(at, 0.05999), at).unwrap());
        assert!(!gate.observe(&zone, quote(at, 0.05999), at).unwrap());
        Ladder::plan(
            &doge(),
            zone,
            target(),
            quote(at, 0.05999),
            "generation",
            1,
            at,
        )
        .unwrap()
    }

    #[test]
    fn rejected_preflight_can_rearm_only_after_a_new_outside_quote() {
        let zone = zone();
        let mut crossing = Crossing::default();
        assert!(!crossing.observe(&zone, quote(NOW, 0.06001), NOW).unwrap());
        assert!(crossing
            .observe(&zone, quote(NOW + 1000, 0.05999), NOW + 1000)
            .unwrap());
        assert!(!crossing
            .observe(&zone, quote(NOW + 2000, 0.05998), NOW + 2000)
            .unwrap());
        assert!(!crossing
            .observe(&zone, quote(NOW + 3000, 0.06001), NOW + 3000)
            .unwrap());
        assert!(crossing
            .observe(&zone, quote(NOW + 4000, 0.05999), NOW + 4000)
            .unwrap());
    }

    fn dispatch_and_open(ladder: &mut Ladder) {
        for leg in &mut ladder.legs {
            leg.begin_dispatch().unwrap();
            leg.observe(Status::Open, 0.0).unwrap();
        }
    }

    #[test]
    fn stage_one_market_and_limits_use_line_percentages_after_fresh_crossing() {
        let zone = zone();
        let mut crossing = Crossing::default();
        assert!(!crossing.observe(&zone, quote(NOW, 0.05999), NOW).unwrap());
        let outside = quote(NOW + 1000, 0.06001);
        assert!(!crossing.observe(&zone, outside, outside.at).unwrap());
        let inside = quote(NOW + 2000, 0.05999);
        assert!(crossing.observe(&zone, inside, inside.at).unwrap());
        assert!(!crossing.observe(&zone, inside, inside.at).unwrap());
        assert_eq!(
            stage_one_entry_prices(zone.line, true, inside, 5).unwrap(),
            [0.05999, 0.05940, 0.05880]
        );
        assert_eq!(
            stage_one_entry_prices(0.06000, false, inside, 5).unwrap(),
            [inside.bid, 0.06060, 0.06120]
        );
        assert!(stage_one_entry_prices(0.00001, true, inside, 3).is_err());
        let (prices, quantities, stop) =
            stage_one_entry_budget(&doge(), &zone, inside, inside.at).unwrap();
        assert_eq!(prices, [0.05999, 0.05940, 0.05880]);
        assert!(stop < prices[2]);
        let notional: f64 = prices.iter().zip(quantities).map(|(p, q)| p * q).sum();
        assert!(notional <= 300.0);
        assert!(prices.iter().zip(quantities).all(|(p, q)| p * q >= 2.0));
        let risk: f64 = prices
            .iter()
            .zip(quantities)
            .map(|(p, q)| (p - stop) * q)
            .sum();
        if cfg!(feature = "live-first-sweep-v2-entry-only") {
            assert!(risk > 0.20, "entry-only sizing must not use the SL budget");
            let mut too_small = doge();
            too_small.settings.entry_margin = 0.01;
            assert!(stage_one_entry_budget(&too_small, &zone, inside, inside.at)
                .unwrap_err()
                .contains("margin cap"));
        } else {
            assert!(risk <= 0.20);
        }
        let plan =
            StageOnePlan::new(&doge(), zone.clone(), inside, "generation", 1, inside.at).unwrap();
        assert_eq!(
            plan.orders
                .iter()
                .map(|order| order.kind.as_str())
                .collect::<Vec<_>>(),
            ["MARKET", "LIMIT", "LIMIT"]
        );
        assert_ne!(plan.orders[0].leg.id, plan.orders[1].leg.id);
        assert_ne!(plan.orders[1].leg.id, plan.orders[2].leg.id);
        let replay = StageOnePlan::new(&doge(), zone, inside, "generation", 1, inside.at).unwrap();
        assert_eq!(plan.orders[0].leg.id, replay.orders[0].leg.id);
    }

    #[test]
    fn first_sweep_requires_outside_then_inside_and_uses_one_budget() {
        let mut gate = Crossing::default();
        let zone = zone();
        assert!(!gate.observe(&zone, quote(NOW, 0.05999), NOW).unwrap());
        let outside = quote(NOW + 1000, 0.06001);
        assert!(!gate.observe(&zone, outside, outside.at).unwrap());
        let inside_after_gap = quote(NOW + 17_000, 0.05999);
        assert!(!gate
            .observe(&zone, inside_after_gap, inside_after_gap.at)
            .unwrap());
        gate.clear_quote();
        assert!(!gate
            .observe(&zone, quote(NOW + 18_000, 0.05999), NOW + 18_000)
            .unwrap());
        let ladder = entered(NOW);
        assert_eq!(
            ladder
                .legs
                .iter()
                .map(|leg| (leg.price * 100_000.0).round() as i64)
                .collect::<Vec<_>>(),
            [5994, 5985, 5976]
        );
        let ladder = entered(NOW);
        assert_eq!(ladder.target.timeframe, "30m");
        let risk: f64 = ladder
            .legs
            .iter()
            .map(|leg| (leg.price - ladder.stop) * leg.quantity)
            .sum();
        let notional: f64 = ladder.legs.iter().map(|leg| leg.price * leg.quantity).sum();
        assert!(risk <= 0.2 && notional <= 300.0);
        assert!(ladder.legs.iter().all(|l| l.price * l.quantity >= 2.0));
        assert!(Ladder::plan(
            &doge(),
            zone,
            target(),
            quote(NOW, 0.05980),
            "generation",
            1,
            NOW
        )
        .is_err());
    }

    #[test]
    fn two_managed_ladders_reconcile_protection_and_the_unfilled_remainder() {
        let mut first = Managed::new(entered(NOW));
        let first_ids: Vec<_> = first.ladder.legs.iter().map(|leg| leg.id.clone()).collect();
        dispatch_and_open(&mut first.ladder);
        first.ladder.legs[0].observe(Status::Partial, 10.0).unwrap();
        assert_eq!(first.decide(10.0, NOW + 1000).unwrap(), Decision::Protect);
        first.plan_protection(10.0).unwrap();
        let guard = &mut first.protection[0];
        for leg in [&mut guard.stop, &mut guard.take] {
            leg.begin_dispatch().unwrap();
            leg.observe(Status::Open, 0.0).unwrap();
        }
        assert_eq!(first.confirmed_coverage(), (10.0, 10.0));
        first.protection[0]
            .stop
            .observe(Status::Filled, 10.0)
            .unwrap();
        assert_eq!(
            first.decide(0.0, NOW + 2000).unwrap(),
            Decision::CancelEntries
        );
        // A late partial execution changes the position during cancellation.
        first.ladder.legs[0].observe(Status::Partial, 12.0).unwrap();
        assert_eq!(first.decide(0.0, NOW + 3000).unwrap(), Decision::ReadOrders);
        first.ladder.legs[0]
            .observe(Status::Cancelled, 12.0)
            .unwrap();
        for leg in &mut first.ladder.legs[1..] {
            leg.observe(Status::Cancelled, 0.0).unwrap();
        }
        assert_ne!(first.decide(2.0, NOW + 4000).unwrap(), Decision::Closed);
        first.protection[0]
            .take
            .observe(Status::Cancelled, 0.0)
            .unwrap();
        first.plan_protection(2.0).unwrap();
        let guard = &mut first.protection[1];
        guard.stop.begin_dispatch().unwrap();
        guard.stop.observe(Status::Filled, 2.0).unwrap();
        guard.take.begin_dispatch().unwrap();
        guard.take.observe(Status::Cancelled, 0.0).unwrap();
        assert_eq!(
            first.decide(0.0, NOW + 5000).unwrap(),
            Decision::WaitForFlat
        );
        assert_eq!(
            first.decide(0.0, NOW + 5000).unwrap(),
            Decision::WaitForFlat
        );
        assert_eq!(first.decide(0.0, NOW + 6000).unwrap(), Decision::Closed);

        let mut second = Managed::new(entered(NOW + 7000));
        assert_ne!(
            first_ids,
            second
                .ladder
                .legs
                .iter()
                .map(|leg| leg.id.clone())
                .collect::<Vec<_>>()
        );
        dispatch_and_open(&mut second.ladder);
        let size = second.ladder.legs[0].quantity;
        second.ladder.legs[0].observe(Status::Filled, size).unwrap();
        assert_eq!(second.decide(size, NOW + 8000).unwrap(), Decision::Protect);
        second.plan_protection(size).unwrap();
        let guard = &mut second.protection[0];
        guard.stop.begin_dispatch().unwrap();
        guard.stop.observe(Status::Open, 0.0).unwrap();
        guard.take.begin_dispatch().unwrap();
        guard.take.observe(Status::Filled, size).unwrap();
        assert_eq!(
            second.decide(0.0, NOW + 9000).unwrap(),
            Decision::CancelEntries
        );
        for leg in &mut second.ladder.legs[1..] {
            leg.observe(Status::Cancelled, 0.0).unwrap();
        }
        assert_eq!(
            second.decide(0.0, NOW + 10_000).unwrap(),
            Decision::CancelProtection
        );
        second.protection[0]
            .stop
            .observe(Status::Cancelled, 0.0)
            .unwrap();
        assert_eq!(
            second.decide(0.0, NOW + 11_000).unwrap(),
            Decision::WaitForFlat
        );
        assert_eq!(second.decide(0.0, NOW + 12_000).unwrap(), Decision::Closed);
    }

    #[test]
    fn separate_legs_with_a_rejection_and_lost_receipt_must_be_reconciled() {
        let mut run = Managed::new(entered(NOW));
        for leg in &mut run.ladder.legs {
            leg.begin_dispatch().unwrap();
        }
        run.ladder.legs[0].observe(Status::Open, 0.0).unwrap();
        run.ladder.legs[1].observe(Status::Rejected, 0.0).unwrap();
        assert_eq!(run.decide(0.0, NOW + 1000).unwrap(), Decision::ReadOrders);
        assert!(run.ladder.legs[2].begin_dispatch().is_err());
        run.ladder.legs[2].observe(Status::Open, 0.0).unwrap();
        assert_eq!(
            run.decide(0.0, NOW + 2000).unwrap(),
            Decision::CancelEntries
        );
        run.ladder.legs[0].observe(Status::Cancelled, 0.0).unwrap();
        run.ladder.legs[2].observe(Status::Cancelled, 0.0).unwrap();
        assert_eq!(run.decide(0.0, NOW + 3000).unwrap(), Decision::WaitForFlat);
        assert_eq!(run.decide(0.0, NOW + 4000).unwrap(), Decision::Closed);
    }
}
