use super::{
    market_access, to_raw_value, Invocation, PackageEnvelope, PackageOutput, Saved, Trade, ID,
    INPUT_LIMIT, R,
};
use crate::paper::{
    quote_observed_at, Configuration, EntryZone, PaperTarget, Review, LADDER_TARGET_FRAMES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

mod feed;
#[cfg(test)]
mod tests;

const ACTIVE: &str = "15m";
const ZONES: &str = "4h";
const BAR: i64 = 900_000;
const QUOTE_MAX_AGE: i64 = 60_000;
const DEMO_SYMBOL: &str = "BTC-USDT";
const SCHEMA: u32 = 2;
const MARKET_CYCLE: &str = "paper_market_cycle";
const MARKET_INTERVAL_SECONDS: u32 = 15;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Mode {
    #[default]
    FirstSweep,
    ConfirmedRetest,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::FirstSweep => "First Sweep",
            Self::ConfirmedRetest => "Confirmed Retest",
        }
    }

    fn from_label(value: &str) -> R<Self> {
        match value {
            "First Sweep" => Ok(Self::FirstSweep),
            "Confirmed Retest" => Ok(Self::ConfirmedRetest),
            _ => Err("Choose a supported paper entry mode".into()),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Selection {
    symbol: String,
    mode: Mode,
    budget: f64,
    recorded: bool,
    #[serde(default)]
    scenario: Scenario,
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
enum Scenario {
    #[default]
    Priority,
    ThirtyMinutes,
    Daily,
}

impl Scenario {
    const ALL: [Self; 3] = [Self::Priority, Self::ThirtyMinutes, Self::Daily];

    fn label(self) -> &'static str {
        match self {
            Self::Priority => "15m priority",
            Self::ThirtyMinutes => "30m fallback",
            Self::Daily => "1D fallback, then 15m recovers",
        }
    }

    fn has_initial_frame(self, frame: &str) -> bool {
        match self {
            Self::Priority => true,
            Self::ThirtyMinutes => frame != ACTIVE,
            Self::Daily => matches!(frame, ZONES | "1d"),
        }
    }
}

impl Default for Selection {
    fn default() -> Self {
        Self {
            symbol: DEMO_SYMBOL.into(),
            mode: Mode::FirstSweep,
            budget: 3.0,
            recorded: false,
            scenario: Scenario::default(),
        }
    }
}

impl Selection {
    fn calculation(&self) -> R<Review> {
        let mut review = Review::new(Configuration {
            symbol: self.symbol.clone(),
            signal_timeframe: ACTIVE.into(),
            context_timeframes: vec![ZONES.into()],
            ..Configuration::default()
        })?;
        review.enable_ladder_target_frames();
        Ok(review)
    }

    fn read(value: Option<&Value>, previous: &Self, recorded: bool) -> R<Self> {
        let value = value.unwrap_or(&Value::Null);
        let mode = value["mode"]
            .as_str()
            .map(Mode::from_label)
            .transpose()?
            .unwrap_or(previous.mode);
        let budget = if value["risk_budget"].is_null() {
            previous.budget
        } else {
            super::super::number(&value["risk_budget"])?
        };
        if !budget.is_finite() || !(0.01..=100_000.0).contains(&budget) {
            return Err("Enter a paper risk budget from 0.01 to 100000 USDT".into());
        }
        let symbol = if recorded {
            DEMO_SYMBOL.into()
        } else {
            value["symbol"]
                .as_str()
                .unwrap_or(&previous.symbol)
                .trim()
                .to_ascii_uppercase()
        };
        let selection = Self {
            symbol,
            mode,
            budget,
            recorded,
            scenario: match value["scenario"].as_str() {
                Some(label) => Scenario::ALL
                    .into_iter()
                    .find(|scenario| scenario.label() == label)
                    .ok_or("Choose a supported recorded target scenario")?,
                None => previous.scenario,
            },
        };
        selection.calculation()?;
        Ok(selection)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Tick {
    price_dp: u32,
    qty_dp: u32,
}

impl Tick {
    fn steps(self) -> (f64, f64) {
        (
            10_f64.powi(-(self.price_dp as i32)),
            10_f64.powi(-(self.qty_dp as i32)),
        )
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Book {
    at: i64,
    bid: f64,
    ask: f64,
    bid_qty: Option<f64>,
    ask_qty: Option<f64>,
}

impl Book {
    fn read(raw: &Value, symbol: &str, clock: i64) -> Option<Self> {
        let at = quote_observed_at(raw, symbol)?;
        if !(clock.saturating_sub(QUOTE_MAX_AGE)..=clock).contains(&at) {
            return None;
        }
        let ticker = &raw["data"]["book_ticker"];
        let positive = |key| {
            super::super::number(&ticker[key])
                .ok()
                .filter(|n| n.is_finite() && *n > 0.0)
        };
        Some(Self {
            at,
            bid: positive("bid_price")?,
            ask: positive("ask_price")?,
            bid_qty: positive("bid_qty").or_else(|| positive("bid_volume")),
            ask_qty: positive("ask_qty").or_else(|| positive("ask_volume")),
        })
    }

    fn midpoint(self) -> f64 {
        (self.bid + self.ask) / 2.0
    }

    fn entry_price(self, buy: bool) -> f64 {
        if buy {
            self.ask
        } else {
            self.bid
        }
    }

    fn crossed(self, buy: bool, price: f64) -> bool {
        if buy {
            self.ask <= price
        } else {
            self.bid >= price
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Leg {
    price: f64,
    units: u64,
    filled: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct End {
    reason: String,
    at: i64,
    price: Option<f64>,
    closed_units: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Ladder {
    zone: EntryZone,
    depth_edge: f64,
    stop: f64,
    target: PaperTarget,
    quantity_step: f64,
    legs: [Leg; 3],
    activated_at: i64,
    last_quote_at: i64,
    risk_budget: f64,
    reserved_risk: f64,
    average_entry: Option<f64>,
    end: Option<End>,
}

struct Activation {
    mode: Mode,
    zone: EntryZone,
    edge: f64,
    target: PaperTarget,
    tick: Tick,
    budget: f64,
    book: Book,
}

impl Ladder {
    fn place(plan: Activation) -> R<Self> {
        let Activation {
            mode,
            zone,
            edge,
            target,
            tick,
            budget,
            book,
        } = plan;
        let (price_step, quantity_step) = tick.steps();
        let direction = if zone.buy { -1.0 } else { 1.0 };
        let depth = direction * (edge - zone.line);
        if depth <= 0.0 || !depth.is_finite() {
            return Err("The tracked 4H zone has no usable depth behind its line".into());
        }
        let price_at_tick = |price: f64| {
            let ticks = price / price_step;
            (if zone.buy {
                ticks.floor()
            } else {
                ticks.ceil()
            }) * price_step
        };
        let stop = price_at_tick(edge) + direction * price_step;
        let prices =
            [0.2, 0.5, 0.8].map(|fraction| price_at_tick(zone.line + direction * depth * fraction));
        if stop <= 0.0
            || prices.iter().any(|price| {
                !price.is_finite()
                    || *price <= 0.0
                    || direction * (price - zone.line) <= 0.0
                    || direction * (edge - price) < -price_step * 1e-8
                    || direction * (stop - price) <= 0.0
                    || direction * (price - target.price) <= 0.0
            })
            || prices.windows(2).any(|p| direction * (p[1] - p[0]) <= 0.0)
        {
            return Err(
                "Price rounding cannot produce three distinct limits behind the 4H line".into(),
            );
        }
        if book.crossed(zone.buy, prices[0]) {
            return Err(format!(
                "{} limits would cross the current quote; waiting without chasing",
                mode.label()
            ));
        }
        let mut reserved_risk = 0.0;
        let mut legs = prices.map(|price| Leg {
            price,
            units: 0,
            filled: 0,
        });
        for leg in &mut legs {
            let loss_per_unit = (leg.price - stop).abs() * quantity_step;
            let units = (budget / (3.0 * loss_per_unit)).floor();
            if !units.is_finite() || !(1.0..=1_000_000_000_000.0).contains(&units) {
                return Err(
                    "One risk budget cannot fund all three minimum-size paper limits".into(),
                );
            }
            leg.units = units as u64;
            reserved_risk += units * loss_per_unit;
        }
        if reserved_risk > budget * (1.0 + 1e-12) {
            return Err("Rounded limits exceed the shared paper risk budget".into());
        }
        Ok(Self {
            zone,
            depth_edge: edge,
            stop,
            target,
            quantity_step,
            legs,
            activated_at: book.at,
            last_quote_at: book.at,
            risk_budget: budget,
            reserved_risk,
            average_entry: None,
            end: None,
        })
    }

    fn filled(&self) -> u64 {
        self.legs.iter().map(|leg| leg.filled).sum()
    }

    fn quantity(&self, units: u64) -> f64 {
        units as f64 * self.quantity_step
    }

    fn observe(&mut self, book: Book) {
        if self.end.is_some() || book.at <= self.last_quote_at {
            return;
        }
        self.last_quote_at = book.at;
        let (entry_quote, exit_quote, liquidity) = if self.zone.buy {
            (book.ask, book.bid, book.ask_qty)
        } else {
            (book.bid, book.ask, book.bid_qty)
        };
        let (stop, target) = if self.zone.buy {
            (exit_quote <= self.stop, exit_quote >= self.target.price)
        } else {
            (exit_quote >= self.stop, exit_quote <= self.target.price)
        };
        let filled = self.filled();
        if stop || target {
            let boundary = if stop { "SL" } else { "TP" };
            self.end = Some(End {
                reason: if filled == 0 {
                    format!("Invalidated at {boundary} before a fill")
                } else {
                    boundary.into()
                },
                at: book.at,
                price: (filled > 0).then_some(exit_quote),
                closed_units: filled,
            });
            return;
        }
        let Some(liquidity) = liquidity else { return };
        let mut available = (liquidity / self.quantity_step).floor() as u64;
        let mut added = 0;
        for leg in &mut self.legs {
            if book.crossed(self.zone.buy, leg.price) {
                let fill = (leg.units - leg.filled).min(available);
                leg.filled += fill;
                added += fill;
                available -= fill;
            }
        }
        if added > 0 {
            self.average_entry = Some(
                (self.average_entry.unwrap_or(0.0) * filled as f64 + entry_quote * added as f64)
                    / (filled + added) as f64,
            );
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Sweep {
    breached_at: i64,
    extreme: f64,
    reclaimed_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct FirstSweepQuote {
    at: i64,
    armed: bool,
}

#[derive(Serialize, Deserialize)]
struct Retired {
    symbol: String,
    #[serde(default)]
    ladder: Option<Ladder>,
    #[serde(default)]
    legacy: Option<Trade>,
}

#[derive(Serialize, Deserialize)]
struct State {
    paper_ladder_version: u32,
    selection: Selection,
    generation: Option<String>,
    revision: u64,
    review: Option<Review>,
    tick: Option<Tick>,
    watch: Option<EntryZone>,
    sweep: Option<Sweep>,
    #[serde(default)]
    first_sweep_quote: Option<FirstSweepQuote>,
    ladder: Option<Ladder>,
    manual: Vec<Retired>,
    step: u8,
    gap: bool,
    note: String,
    #[serde(default)]
    maintenance_index: usize,
    #[serde(default)]
    market_clock: Option<i64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            paper_ladder_version: SCHEMA, selection: Selection::default(), generation: None,
            revision: 0, review: None, tick: None, watch: None, sweep: None,
            first_sweep_quote: None, ladder: None,
            manual: Vec::new(), step: 0, gap: false, maintenance_index: 0, market_clock: None,
            note: "Choose an entry mode and load a recorded scenario or start a public market simulation.".into(),
        }
    }
}

impl State {
    fn read(raw: Option<&serde_json::value::RawValue>) -> R<Self> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        let marker: Value = serde_json::from_str(raw.get()).map_err(|_| "Invalid paper state")?;
        if matches!(marker["paper_ladder_version"].as_u64(), Some(1 | 2)) {
            let mut state: Self =
                serde_json::from_str(raw.get()).map_err(|_| "Invalid paper ladder state")?;
            if let Some(review) = &mut state.review {
                review.enable_ladder_target_frames();
            }
            if state.paper_ladder_version != SCHEMA {
                state.paper_ladder_version = SCHEMA;
                if state.selection.recorded && state.selection.mode == Mode::FirstSweep {
                    // This recording now has a different observation timeline.
                    state.retire_execution();
                    state.reset_market();
                    state.note = "Load the updated First Sweep recording.".into();
                }
            }
            return Ok(state);
        }
        let previous: Saved =
            serde_json::from_str(raw.get()).map_err(|_| "Unsupported paper state")?;
        let mut state = Self::default();
        for trade in [previous.manual_trade, previous.trade]
            .into_iter()
            .flatten()
            .filter(|trade| trade.placed && trade.exit.is_none())
        {
            state.manual.push(Retired {
                symbol: trade.symbol.clone(),
                ladder: None,
                legacy: Some(trade),
            });
        }
        Ok(state)
    }

    fn retire_execution(&mut self) {
        if let Some(ladder) = self.ladder.take().filter(|ladder| ladder.end.is_none()) {
            self.manual.push(Retired {
                symbol: self.selection.symbol.clone(),
                ladder: Some(ladder),
                legacy: None,
            });
        }
        self.clear_watch();
        self.gap = true;
        self.revision += 1;
    }

    fn clear_watch(&mut self) {
        self.watch = None;
        self.sweep = None;
        self.first_sweep_quote = None;
    }

    fn reset_market(&mut self) {
        self.review = None;
        self.tick = None;
        self.step = 0;
        self.maintenance_index = 0;
        self.market_clock = None;
    }

    fn bind(&mut self, generation: &str) {
        if self.generation.as_deref() == Some(generation) {
            return;
        }
        self.retire_execution();
        if self.selection.recorded {
            self.reset_market();
        }
        self.generation = Some(generation.into());
        self.note = if self.manual.is_empty() {
            "Choose an entry mode and load a recorded scenario or start a public market simulation."
                .into()
        } else {
            "Runner changed. Previous paper orders and protection remain under manual management."
                .into()
        };
    }

    fn begin(&mut self, selection: Selection) -> R<()> {
        if self.review.is_some() && self.selection == selection {
            return Ok(());
        }
        self.retire_execution();
        if selection.recorded
            || self.selection.recorded
            || self.selection.symbol != selection.symbol
        {
            self.reset_market();
        }
        if self.review.is_none() {
            self.review = Some(selection.calculation()?);
        }
        self.selection = selection;
        self.note = "Waiting for closed 4H history and a fresh quote. Target snapshots update independently.".into();
        Ok(())
    }

    fn first_sweep_crossing(&mut self, zone: &EntryZone, book: Book) -> Option<bool> {
        let previous = self.first_sweep_quote.as_ref();
        if previous.is_some_and(|sample| book.at <= sample.at) {
            return None;
        }
        let from_outside = previous.is_some_and(|sample| {
            sample.armed && book.at.saturating_sub(sample.at) <= QUOTE_MAX_AGE
        });
        // Use the executable side consistently for both samples of the crossing.
        let price = book.entry_price(zone.buy);
        let penetration = if zone.buy {
            zone.line - price
        } else {
            price - zone.line
        };
        self.first_sweep_quote = Some(FirstSweepQuote {
            at: book.at,
            armed: penetration < 0.0 || (penetration == 0.0 && from_outside),
        });
        Some(penetration > 0.0 && from_outside)
    }

    fn decide(
        &mut self,
        clock: i64,
        old_15m: Option<i64>,
        book: Option<Book>,
        problem: Option<&str>,
    ) -> R<()> {
        if clock > 0 {
            self.market_clock = Some(clock);
        }
        if let Some(problem) = problem {
            self.gap = true;
            self.clear_watch();
            self.note = format!("New entry blocked · {problem}. Existing paper orders use fresh quote observations.");
            return Ok(());
        }
        if self.ladder.is_some() {
            return Ok(());
        }
        if self
            .manual
            .iter()
            .any(|previous| previous.symbol == self.selection.symbol)
        {
            self.note = "New entry blocked · Previous paper orders or position on this contract are under manual management.".into();
            return Ok(());
        }
        let review = self.review.as_ref().ok_or("Paper lane not initialized")?;
        let decision_clock = book.map_or(clock, |quote| quote.at.max(clock));
        self.market_clock = Some(decision_clock);
        if !review.frame_is_current(ZONES, decision_clock) {
            self.clear_watch();
            self.gap = true;
            self.note = "New entry blocked · Confirmed 4H history is not current.".into();
            return Ok(());
        }
        let candle = review
            .closed_candle(ACTIVE)
            .filter(|_| {
                self.selection.mode == Mode::ConfirmedRetest
                    && review.frame_is_current(ACTIVE, decision_clock)
            })
            .cloned();
        if self.selection.mode == Mode::ConfirmedRetest && candle.is_none() {
            self.clear_watch();
            self.gap = true;
            self.note =
                "New entry blocked · Confirmed Retest needs current closed 15m history.".into();
            return Ok(());
        }
        if let Some(candle) = &candle {
            let timely = !self.gap && old_15m.is_some_and(|open| open + BAR == candle.0);
            if old_15m.is_some_and(|open| open != candle.0) && !timely {
                self.clear_watch();
            }
            if let Some(zone) = &self.watch {
                if timely && zone.known_ms <= candle.0 {
                    let (extreme, side) = if zone.buy {
                        (candle.3, -1.0)
                    } else {
                        (candle.2, 1.0)
                    };
                    if side * (extreme - zone.far) > 0.0 && self.sweep.is_none() {
                        self.sweep = Some(Sweep {
                            breached_at: candle.0 + BAR,
                            extreme,
                            reclaimed_at: None,
                        });
                    }
                    if let Some(sweep) = &mut self.sweep {
                        if sweep.reclaimed_at.is_none() {
                            if side * (extreme - sweep.extreme) > 0.0 {
                                sweep.extreme = extreme;
                            }
                            if side * (candle.4 - zone.line) < 0.0 {
                                sweep.reclaimed_at = Some(candle.0 + BAR);
                            }
                        }
                    }
                }
            }
        }
        self.gap = false;
        if self.selection.mode == Mode::FirstSweep && book.is_none() {
            self.first_sweep_quote = None;
            self.note = "New entry blocked · Fresh paper bid and ask are unavailable.".into();
            return Ok(());
        }
        if self.watch.is_none() {
            let reference = book
                .map(Book::midpoint)
                .or_else(|| candle.as_ref().map(|bar| bar.4));
            self.watch = self
                .review
                .as_ref()
                .and_then(|review| review.entry_zone(clock, reference?));
        }
        let Some(zone) = self.watch.clone() else {
            self.note = "Waiting for a known, unswept 4H zone with usable depth.".into();
            return Ok(());
        };
        let (edge, reference, known) = match self.selection.mode {
            Mode::FirstSweep => {
                let Some(book) = book else {
                    self.first_sweep_quote = None;
                    self.note =
                        "New entry blocked · Fresh paper bid and ask are unavailable.".into();
                    return Ok(());
                };
                if book.at < zone.known_ms {
                    self.first_sweep_quote = None;
                    self.note = "Waiting for a quote after confirmation of the 4H line.".into();
                    return Ok(());
                }
                match self.first_sweep_crossing(&zone, book) {
                    None => return Ok(()),
                    Some(false) => {
                        self.note = "Waiting for a fresh quote outside the 4H line followed by a quote inside the zone.".into();
                        return Ok(());
                    }
                    Some(true) => (zone.far, book.midpoint(), book.at),
                }
            }
            Mode::ConfirmedRetest => {
                let Some(sweep) = &self.sweep else {
                    self.note =
                        "Waiting for a 15m sweep beyond the far edge of the tracked 4H zone."
                            .into();
                    return Ok(());
                };
                let Some(reclaimed) = sweep.reclaimed_at else {
                    self.note = "4H boundary swept · Waiting for the first 15m close back through the 4H line.".into();
                    return Ok(());
                };
                if book.is_some_and(|quote| quote.at < reclaimed) {
                    self.note = "Waiting for a quote after the confirmed 15m reclaim.".into();
                    return Ok(());
                }
                (
                    sweep.extreme,
                    candle.expect("confirmed retest requires a candle").4,
                    decision_clock,
                )
            }
        };
        let Some(book) = book else {
            self.note = "New entry blocked · Fresh paper bid and ask are unavailable.".into();
            return Ok(());
        };
        let Some(target) = self
            .review
            .as_ref()
            .and_then(|review| review.ladder_target(zone.buy, reference, known))
        else {
            self.note =
                "New entry blocked · No eligible unused opposite zone in current 15m, 30m, 1H, 4H or 1D snapshots."
                    .into();
            return Ok(());
        };
        let tick = self
            .tick
            .ok_or("Contract price and quantity precision are unavailable")?;
        match Ladder::place(Activation {
            mode: self.selection.mode,
            zone,
            edge,
            target,
            tick,
            budget: self.selection.budget,
            book,
        }) {
            Ok(ladder) => {
                self.note = match self.selection.mode {
                    Mode::FirstSweep => format!(
                        "First observed crossing into the 4H zone at {} · {} {:.8} · Placed three paper limits.",
                        at(book.at),
                        if ladder.zone.buy { "ask" } else { "bid" },
                        book.entry_price(ladder.zone.buy),
                    ),
                    Mode::ConfirmedRetest =>
                        "The 15m reclaim confirmed · Placed three paper limits for a subsequent retest.".into(),
                };
                self.ladder = Some(ladder);
            }
            Err(reason) => self.note = format!("New entry blocked · {reason}."),
        }
        Ok(())
    }
}

fn at(time: i64) -> String {
    let second = time.div_euclid(1000).rem_euclid(86400);
    format!(
        "{:02}:{:02}:{:02} UTC",
        second / 3600,
        second / 60 % 60,
        second % 60
    )
}

fn close_label(review: Option<&Review>, frame: &str, clock: Option<i64>) -> String {
    review
        .and_then(|review| Some((review, review.closed_candle(frame)?)))
        .map_or_else(
            || "Unavailable".into(),
            |(review, bar)| {
                let close = at(bar.0 + crate::duration(frame).expect("known Paper timeframe"));
                if clock.is_some_and(|clock| review.frame_is_current(frame, clock)) {
                    close
                } else {
                    format!("{close} (not current)")
                }
            },
        )
}

fn frame_label(frame: &str) -> &str {
    match frame {
        "1h" => "1H",
        "4h" => "4H",
        "1d" => "1D",
        _ => frame,
    }
}

fn view(state: &State, known: bool, running: bool) -> Value {
    let selection = &state.selection;
    let review = state.review.as_ref();
    let mut message = format!(
        "{} · {}\n{}",
        selection.symbol,
        selection.mode.label(),
        state.note
    );
    if !known {
        message.push_str("\nPaper changes are paused until the executor generation is available.");
    }
    let mut details = LADDER_TARGET_FRAMES
        .into_iter()
        .map(|frame| {
            format!(
                "Closed {} snapshot: {}",
                frame_label(frame),
                close_label(review, frame, state.market_clock)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(zone) = state
        .ladder
        .as_ref()
        .map(|plan| &plan.zone)
        .or(state.watch.as_ref())
    {
        message.push_str(&format!(
            "\n4H {} line {:.8} · far boundary {:.8}",
            if zone.buy { "Sellside" } else { "Buyside" },
            zone.line,
            zone.far
        ));
        details.push_str(&format!(
            "\n4H line geometry known at {}.",
            at(zone.known_ms)
        ));
    }
    if let Some(sweep) = &state.sweep {
        details.push_str(&format!(
            "\n15m sweep confirmed at {} · extreme {:.8}",
            at(sweep.breached_at),
            sweep.extreme
        ));
        if let Some(reclaimed) = sweep.reclaimed_at {
            details.push_str(&format!(
                "\nFirst 15m reclaim of the 4H line: {}",
                at(reclaimed)
            ));
        }
    }
    let mut rows = Vec::new();
    if let Some(ladder) = &state.ladder {
        let filled = ladder.filled();
        let working = ladder.end.is_none();
        let quantity = ladder.quantity(filled);
        let all: u64 = ladder.legs.iter().map(|leg| leg.units).sum();
        let status = if let Some(end) = &ladder.end {
            end.price.map_or_else(
                || end.reason.clone(),
                |price| {
                    format!(
                        "Closed by {} · Simulated exit {:.8} · Closed quantity {:.8}",
                        end.reason,
                        price,
                        ladder.quantity(end.closed_units)
                    )
                },
            )
        } else if filled == 0 {
            "Three limit orders working".into()
        } else if filled < all {
            "Partially filled".into()
        } else {
            "Fully filled".into()
        };
        message.push_str(&format!("\n{status}\nFixed {} TP {:.8} · SL {:.8}\nFilled {:.8} of {:.8} · Protected quantity {:.8}",
            frame_label(&ladder.target.timeframe),
            ladder.target.price,ladder.stop,quantity,ladder.quantity(all),if working { quantity } else {0.0}));
        if let Some(price) = ladder.average_entry {
            details.push_str(&format!("\nAverage simulated entry {:.8}", price));
        }
        details.push_str(&format!("\nPlan activated at {} · Depth edge {:.8} · Shared risk {:.8} / {:.8} USDT\n{} target geometry known at {}.",
            at(ladder.activated_at),ladder.depth_edge,ladder.reserved_risk,ladder.risk_budget,
            frame_label(&ladder.target.timeframe),at(ladder.target.zone_first_known_ms)));
        if let Some(end) = &ladder.end {
            details.push_str(&format!("\nClosed or invalidated at {}. Unfilled remnants are cancelled inside this simulation.",at(end.at)));
        }
        for (index, leg) in ladder.legs.iter().enumerate() {
            let depth = ["20%", "50%", "80%"][index];
            let status = if leg.filled == leg.units {
                "Filled"
            } else if !working && leg.filled > 0 {
                "Partial · remainder cancelled"
            } else if !working {
                "Cancelled"
            } else if leg.filled > 0 {
                "Partial"
            } else {
                "Working"
            };
            rows.push(json!([
                depth,
                format!("{:.8}", leg.price),
                format!("{:.8}", ladder.quantity(leg.units)),
                format!("{:.8}", ladder.quantity(leg.filled)),
                status
            ]));
        }
    } else {
        message.push_str("\nPaper orders: 0");
    }
    for previous in &state.manual {
        if let Some(ladder) = &previous.ladder {
            details.push_str(&format!(
                "\nPrevious {} · Manual management · {:.8} filled · SL {:.8} · TP {:.8}",
                previous.symbol,
                ladder.quantity(ladder.filled()),
                ladder.stop,
                ladder.target.price
            ));
            for leg in &ladder.legs {
                details.push_str(&format!(
                    "\nPrevious limit {:.8} · {:.8} of {:.8} filled",
                    leg.price,
                    ladder.quantity(leg.filled),
                    ladder.quantity(leg.units)
                ));
            }
        } else if let Some(legacy) = &previous.legacy {
            details.push_str(&format!(
                "\nPrevious {} · Manual management · {:.8} filled · SL {:.8} · TP {:.8}",
                previous.symbol, legacy.filled, legacy.stop, legacy.target
            ));
        }
    }
    if !state.manual.is_empty() {
        message.push_str(&format!(
            "\nPrevious assignments under manual management: {}",
            state.manual.len()
        ));
    }

    let mut actions = Vec::new();
    if known {
        if running {
            actions.push(json!({"id":"stop_ladder_market","label":"Stop public paper review","host":"workspace.stop","settings":false}));
        } else {
            actions
                .push(json!({"id":"load_ladder_demo","label":"Load recorded BTC 4H/15m scenario"}));
            actions.push(json!({"id":"start_ladder_market","label":"Start public paper review","host":"workspace.start"}));
            if state.review.is_some() && selection.recorded && state.step < 5 {
                actions.push(
                json!({"id":"advance_ladder_demo","label":"Replay next observation","settings":false})
                );
            }
        }
    }
    json!({
        "title":"Jack Ventura Paper",
        "summary":if selection.recorded { format!("Simulation only · Recorded BTC data · {}",selection.scenario.label()) } else { "Simulation only · Public BingX market data".to_owned() },
        "message":message,"details":details,"details_title":"Paper calculation and execution",
        "actions":actions,"access":market_access(),
        "schedule":{"version":2,"action":MARKET_CYCLE,"interval_seconds":MARKET_INTERVAL_SECONDS,
            "access":market_access(),"description":"Observe a public BingX order book and update confirmed candles for local simulated orders. Uses public reads only."},
        "fields":[{"id":"symbol","type":"text","label":"BingX contract","value":selection.symbol},
            {"id":"mode","type":"choice","label":"Entry mode","value":selection.mode.label(),"source":{"action":"ladder_modes"}},
            {"id":"scenario","type":"choice","label":"Recorded take-profit scenario","value":selection.scenario.label(),"source":{"action":"ladder_scenarios"}},
            {"id":"risk_budget","type":"text","label":"Shared paper risk (USDT)","value":selection.budget}],
        "columns":["Depth","Limit price","Quantity","Filled","Status"],"rows":rows
    })
}

fn choices(action: &str) -> Value {
    let (title, options) = if action == "ladder_modes" {
        (
            "Choose entry mode",
            vec![Mode::FirstSweep.label(), Mode::ConfirmedRetest.label()],
        )
    } else {
        (
            "Choose recorded take-profit scenario",
            Scenario::ALL.map(Scenario::label).to_vec(),
        )
    };
    json!({"title":title,"message":"","details":"","options":options,"fields":[],"actions":[],"columns":[],"rows":[]})
}

fn run(raw: &[u8]) -> R<PackageOutput> {
    if raw.len() > INPUT_LIMIT {
        return Err("Paper invocation exceeds its limit".into());
    }
    let input: Invocation = serde_json::from_slice(raw).map_err(|_| "Invalid paper invocation")?;
    if input.api_version != 2
        || input.schema_version != 1
        || input.plugin_id != ID
        || input.host_method != "workspace"
    {
        return Err("Paper requires its own Capsule workspace".into());
    }
    let generation = input
        .execution
        .as_ref()
        .and_then(super::super::runner_generation);
    if matches!(input.action.as_str(), "ladder_modes" | "ladder_scenarios") {
        return Ok(PackageOutput {
            state: input
                .state
                .map(ToOwned::to_owned)
                .unwrap_or(to_raw_value(&Value::Null).unwrap()),
            context: to_raw_value(&Value::Null).unwrap(),
            view: choices(&input.action),
            requests: Vec::new(),
        });
    }
    let mut state = State::read(input.state)?;
    let execution = input.execution.as_ref().unwrap_or(&Value::Null);
    let running = execution["running"] == true
        && execution["scope"]["action"] == MARKET_CYCLE
        && execution["scope"]["access"] == market_access();
    let preparing = input.action == "start_ladder_market" && execution["preparing_start"] == true;
    let result_action = input.action == feed::CONTINUATION;
    if !result_action {
        if let Some(generation) = generation {
            state.bind(generation);
        }
    }

    let reading = match input.action.as_str() {
        "open" | "present" => None,
        "start_ladder_market" if preparing => {
            generation.ok_or("Executor generation unavailable; paper is read-only")?;
            if execution["running"] == true {
                return Err("Stop the current paper review before starting a new one".into());
            }
            let selection = Selection::read(input.settings.as_ref(), &state.selection, false)?;
            if state.selection == selection && state.review.is_some() {
                state.retire_execution();
                state.note = "Waiting for a fresh observation in the new paper assignment.".into();
            } else {
                state.begin(selection)?;
            }
            None
        }
        "load_ladder_demo" if !running => {
            let generation =
                generation.ok_or("Executor generation unavailable; paper is read-only")?;
            let selection = Selection::read(input.settings.as_ref(), &state.selection, true)?;
            // Explicitly loading a finished recording starts a new simulation.
            if state.selection == selection
                && state
                    .ladder
                    .as_ref()
                    .is_some_and(|ladder| ladder.end.is_some())
            {
                state.retire_execution();
                state.reset_market();
            }
            state.begin(selection)?;
            state.revision += 1;
            Some(feed::Read::begin(&state, generation))
        }
        "advance_ladder_demo" if !running => {
            let generation =
                generation.ok_or("Executor generation unavailable; paper is read-only")?;
            if state.review.is_none() || !state.selection.recorded {
                return Err("Choose a paper market and entry mode first".into());
            }
            if state.step >= 5 {
                return Err("This recorded scenario is complete".into());
            }
            state.step += 1;
            state.revision += 1;
            Some(feed::Read::begin(&state, generation))
        }
        MARKET_CYCLE if running && !state.selection.recorded => {
            let generation =
                generation.ok_or("Executor generation unavailable; paper is read-only")?;
            state.revision += 1;
            Some(feed::Read::begin(&state, generation))
        }
        feed::CONTINUATION => {
            if !state.selection.recorded && !running {
                return Err("Public Paper observation is stopped".into());
            }
            let context = input.context.ok_or("Missing paper continuation")?;
            let mut read: feed::Read =
                serde_json::from_str(context.get()).map_err(|_| "Invalid paper continuation")?;
            if generation != Some(read.generation.as_str())
                || state.generation.as_deref() != generation
                || read.revision != state.revision
            {
                return Err("Paper continuation belongs to a previous assignment".into());
            }
            let result = input.result.as_ref().ok_or("Missing paper response")?;
            if read.receive(&mut state, result)? {
                Some(read)
            } else {
                None
            }
        }
        _ => return Err("Unsupported paper workspace action".into()),
    };
    let requests = reading
        .as_ref()
        .map(|read| read.request(&state))
        .transpose()?
        .into_iter()
        .collect();
    let rendered = view(&state, generation.is_some(), running || preparing);
    let state = to_raw_value(&state).map_err(|_| "Cannot persist paper state")?;
    let context = to_raw_value(&reading).map_err(|_| "Cannot persist paper continuation")?;
    if state.get().len() > 32 * 1024 || context.get().len() > 16 * 1024 {
        return Err(
            "Paper calculation or manual assignments exceed available workspace storage".into(),
        );
    }
    Ok(PackageOutput {
        state,
        context,
        view: rendered,
        requests,
    })
}

pub(crate) fn evaluate(input: &[u8]) -> Vec<u8> {
    let envelope = match run(input) {
        Ok(result) => PackageEnvelope {
            schema_version: 1,
            status: "executed",
            result: Some(result),
            error_code: None,
            error_message: None,
        },
        Err(message) => PackageEnvelope {
            schema_version: 1,
            status: "rejected",
            result: None,
            error_code: Some("invalid_args"),
            error_message: Some(message),
        },
    };
    serde_json::to_vec(&envelope).unwrap_or_default()
}
