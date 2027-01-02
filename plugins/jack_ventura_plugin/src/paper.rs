//! Local, read-only Pine v6 revision 46 review. This module has no account,
//! order, scheduler, or runner interface.
use super::{duration, service, Candle, Frame, Level, Settings};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[cfg(any(
    feature = "jack-product",
    all(feature = "paper-early-depth", any(test, target_arch = "wasm32"))
))]
pub(crate) mod early_depth;

#[cfg(any(
    test,
    feature = "live-sweep",
    all(feature = "paper-workspace", target_arch = "wasm32")
))]
mod duet;

const STRATEGY: &str = "pine-v6-rev46";
const SEED_BARS: i64 = 720;
// Match the history available on a Basic TradingView intraday chart. The
// incremental snapshot continues from this seed without rolling zones away.
const ENTRY_HISTORY_BARS: i64 = 5_000;
const ENTRY_HISTORY_PAGE_BARS: i64 = 160;
const PAGE_BARS: i64 = 240;
const VOLUME_WINDOW: usize = 100 + 20;
const QUOTE_MAX_AGE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
const WEEK_MS: i64 = 7 * DAY_MS;
// The first Monday after the Unix epoch is 1970-01-05 00:00 UTC.
const MONDAY_MS: i64 = 4 * DAY_MS;
pub(crate) const SIGNAL_TIMEFRAMES: [&str; 3] = ["5m", "15m", "30m"];
#[cfg(any(
    test,
    feature = "live-first-sweep",
    all(feature = "paper-workspace", target_arch = "wasm32")
))]
pub(crate) const LADDER_TARGET_FRAMES: [&str; 5] = ["15m", "30m", "1h", "4h", "1d"];

#[cfg(any(
    test,
    feature = "live-first-sweep",
    all(feature = "paper-workspace", target_arch = "wasm32")
))]
pub(crate) const DUET_TARGET_FRAMES: [&str; 6] = ["5m", "15m", "30m", "1h", "4h", "1d"];

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configuration {
    pub symbol: String,
    pub signal_timeframe: String,
    pub context_timeframes: Vec<String>,
    pub detection_length: usize,
    pub margin: f64,
    pub visible_levels: usize,
    pub historical: bool,
    pub buyside_sweep_atr: f64,
    pub sellside_sweep_atr: f64,
    pub volume_multiplier: f64,
}

impl Default for Configuration {
    fn default() -> Self {
        Self {
            symbol: "BTC-USDT".into(),
            signal_timeframe: "15m".into(),
            context_timeframes: Vec::new(),
            detection_length: 7,
            margin: 6.9,
            visible_levels: 3,
            historical: false,
            buyside_sweep_atr: 2.3,
            sellside_sweep_atr: 2.3,
            volume_multiplier: 1.5,
        }
    }
}

impl Configuration {
    fn validate(&self) -> Result<()> {
        Settings {
            symbol: self.symbol.clone(),
            detection_length: self.detection_length,
            margin: self.margin,
            ..Settings::default()
        }
        .validate()?;
        if !SIGNAL_TIMEFRAMES.contains(&self.signal_timeframe.as_str()) {
            return Err("Signal timeframe must be 5m, 15m or 30m".into());
        }
        if self.context_timeframes.iter().enumerate().any(|(i, tf)| {
            !matches!(tf.as_str(), "4h" | "1d" | "1w") || self.context_timeframes[..i].contains(tf)
        }) {
            return Err("Context timeframes must be distinct 4h, 1d or 1w".into());
        }
        if !(1..=50).contains(&self.visible_levels)
            || !(1.5..=10.0).contains(&self.buyside_sweep_atr)
            || !(1.5..=10.0).contains(&self.sellside_sweep_atr)
            || !(1.0..=5.0).contains(&self.volume_multiplier)
        {
            return Err("Invalid Pine zone or volume settings".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandlePage {
    pub timeframe: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub limit: i64,
}

#[cfg(any(
    feature = "live-first-sweep-v2-entry-only",
    feature = "paper-early-depth"
))]
pub(super) const VOLUME_PROFILE_ROWS: usize = 5;

impl CandlePage {
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    pub(super) fn covering(timeframe: &str, from: i64, through: i64) -> Result<Self> {
        let span = frame_span(timeframe)?;
        let start_ms = bar_open(from, span);
        let end_ms = bar_open(through, span) + span;
        Ok(Self {
            timeframe: timeframe.into(),
            start_ms,
            end_ms,
            limit: (end_ms - start_ms) / span,
        })
    }

    #[cfg(any(
        feature = "live-first-sweep-v2-entry-only",
        feature = "paper-early-depth"
    ))]
    pub(super) fn estimated_volume_rows(
        &self,
        raw: &Value,
        bands: &[(f64, f64); VOLUME_PROFILE_ROWS],
        bottom: f64,
        top: f64,
    ) -> Result<[f64; VOLUME_PROFILE_ROWS]> {
        if top <= bottom {
            return Err("The observed sweep has no usable depth".into());
        }
        let mut rows = [0.0; VOLUME_PROFILE_ROWS];
        for Bar(candle, volume) in normalize_page(self, raw)? {
            let volume = volume.ok_or("A closed sweep candle is missing volume")?;
            let (high, low) = (candle.2, candle.3);
            if high == low {
                if (bottom..=top).contains(&low) {
                    // Attribute a point on a shared boundary to the deeper band.
                    if let Some(index) = bands.iter().rposition(|&(a, b)| (a..=b).contains(&low)) {
                        rows[index] += volume;
                    }
                }
                continue;
            }
            // Same uniform high-low estimate as the Pine sweep profile.
            for (row, &(band_bottom, band_top)) in rows.iter_mut().zip(bands) {
                let overlap =
                    (high.min(band_top).min(top) - low.max(band_bottom).max(bottom)).max(0.0);
                *row += volume * (overlap / (high - low));
            }
        }
        if rows.iter().any(|value| !value.is_finite()) {
            return Err("The estimated sweep volume is invalid".into());
        }
        Ok(rows)
    }

    pub fn public_url(&self, symbol: &str) -> Result<String> {
        Settings {
            symbol: symbol.into(),
            ..Settings::default()
        }
        .validate()?;
        frame_span(&self.timeframe)?;
        Ok(format!(
            "{}{}?symbol={symbol}&interval={}&startTime={}&endTime={}&limit={}",
            service::ORIGIN,
            service::CANDLES,
            self.timeframe,
            self.start_ms,
            self.end_ms,
            self.limit
        ))
    }

    pub(super) fn is_latest_at(&self, venue_ms: i64) -> Result<bool> {
        Ok(self.end_ms == bar_open(venue_ms, frame_span(&self.timeframe)?))
    }

    pub(super) fn final_minutes(&self) -> Result<Self> {
        let span = frame_span(&self.timeframe)?;
        Ok(Self {
            timeframe: "1m".into(),
            start_ms: self.end_ms - span,
            end_ms: self.end_ms,
            limit: span / 60_000,
        })
    }
}

fn frame_span(timeframe: &str) -> Result<i64> {
    if timeframe == "1w" {
        Ok(WEEK_MS)
    } else {
        duration(timeframe)
    }
}

fn bar_open(now_ms: i64, span: i64) -> i64 {
    let origin = if span == WEEK_MS { MONDAY_MS } else { 0 };
    now_ms - (now_ms - origin).rem_euclid(span)
}

fn first_full_open(launch_ms: i64, span: i64) -> i64 {
    let aligned = bar_open(launch_ms, span);
    if aligned == launch_ms {
        aligned
    } else {
        aligned + span
    }
}

fn expected_open(now_ms: i64, span: i64) -> i64 {
    bar_open(now_ms, span) - span
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Bar(Candle, Option<f64>);

#[derive(Serialize, Deserialize)]
pub(super) struct CloseReference {
    candle: Candle,
    volume: f64,
    minutes: usize,
}

impl CloseReference {
    pub(super) fn from_minutes(page: &CandlePage, raw: &Value) -> Result<Self> {
        let rows = normalize_page(page, raw)?;
        let first = rows.first().ok_or("Missing BingX confirmation candles")?;
        let last = rows.last().ok_or("Missing BingX confirmation candles")?;
        let (high, low, volume) = rows.iter().try_fold(
            (first.0 .2, first.0 .3, 0.0),
            |(high, low, volume), Bar(candle, quantity)| {
                Ok::<_, String>((
                    high.max(candle.2),
                    low.min(candle.3),
                    volume + quantity.ok_or("Missing BingX confirmation volume")?,
                ))
            },
        )?;
        Ok(Self {
            candle: Candle(page.start_ms, first.0 .1, high, low, last.0 .4),
            volume,
            minutes: rows.len(),
        })
    }

    pub(super) fn agrees_with(&self, page: &CandlePage, raw: &Value) -> Result<bool> {
        let rows = normalize_page(page, raw)?;
        let Bar(candle, volume) = rows.last().ok_or("Missing BingX native candle")?;
        // Allow floating-point summation error only. A volume revision is
        // meaningful even when all four prices are unchanged.
        Ok(*candle == self.candle
            && volume.is_some_and(|v| {
                (v - self.volume).abs() <= self.volume * f64::EPSILON * self.minutes as f64
            }))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Geometry {
    origin_ms: i64,
    first_known_ms: i64,
    revised_ms: i64,
    line: f64,
    top: f64,
    bottom: f64,
}

impl From<Level> for Geometry {
    fn from(level: Level) -> Self {
        Self {
            origin_ms: level.origin,
            first_known_ms: level.first_known,
            revised_ms: level.first_known,
            line: level.price,
            top: level.top,
            bottom: level.bottom,
        }
    }
}

#[cfg(any(
    test,
    feature = "live-sweep",
    all(feature = "paper-workspace", target_arch = "wasm32")
))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct EntryZone {
    pub(crate) buy: bool,
    pub(crate) origin_ms: i64,
    pub(crate) known_ms: i64,
    pub(crate) line: f64,
    pub(crate) far: f64,
}

#[cfg(any(
    test,
    feature = "live-sweep",
    all(feature = "paper-workspace", target_arch = "wasm32")
))]
impl EntryZone {
    pub(crate) fn limit_prices(
        &self,
        edge: f64,
        target: f64,
        tick: f64,
    ) -> Result<([f64; 3], f64)> {
        self.resting_prices(edge, target, tick, [0.2, 0.5, 0.8])
    }

    pub(crate) fn resting_prices<const N: usize>(
        &self,
        edge: f64,
        target: f64,
        tick: f64,
        depths: [f64; N],
    ) -> Result<([f64; N], f64)> {
        let direction = if self.buy { -1.0 } else { 1.0 };
        let depth = direction * (edge - self.line);
        if depth <= 0.0 || !depth.is_finite() {
            return Err("The tracked zone has no usable depth behind its line".into());
        }
        let price_at_tick = |price: f64| {
            let ticks = price / tick;
            let nearest = ticks.round();
            let ticks = if (ticks - nearest).abs() <= 2.0 * f64::EPSILON * ticks.abs() {
                nearest
            } else {
                ticks
            };
            (if self.buy {
                ticks.floor()
            } else {
                ticks.ceil()
            }) * tick
        };
        let stop = price_at_tick(edge) + direction * tick;
        let prices = depths.map(|fraction| price_at_tick(self.line + direction * depth * fraction));
        if stop <= 0.0
            || prices.iter().any(|price| {
                !price.is_finite()
                    || *price <= 0.0
                    || direction * (price - self.line) <= 0.0
                    || direction * (edge - price) < -tick * 1e-8
                    || direction * (stop - price) <= 0.0
                    || direction * (price - target) <= 0.0
            })
            || prices.windows(2).any(|p| direction * (p[1] - p[0]) <= 0.0)
        {
            return Err(if N == 1 {
                "Price rounding cannot produce a valid limit behind the zone line"
            } else {
                "Price rounding cannot produce three distinct limits behind the zone line"
            }
            .into());
        }
        Ok((prices, stop))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Sweep {
    breach_open_ms: i64,
    zone: Geometry,
    drawn_extreme: f64,
    actual_extreme: f64,
    active: bool,
    fired: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum ZoneSweep {
    Breach(i64),
    Review(Sweep),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Zone {
    #[serde(flatten)]
    geometry: Geometry,
    touched: bool,
    sweep: Option<ZoneSweep>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Signal {
    pub id: String,
    pub venue: &'static str,
    pub symbol: String,
    pub timeframe: String,
    pub strategy: &'static str,
    pub side: &'static str,
    pub breach_open_ms: i64,
    pub trigger_open_ms: i64,
    pub decision_ms: i64,
    pub reclaim_close: f64,
    pub actual_extreme: f64,
    pub drawn_extreme: f64,
    pub marker: f64,
    zone: Geometry,
    pub estimated_volume: Option<Volume>,
    pub estimated_reclaim_delta_percent: Option<f64>,
    pub volume_backed: Option<bool>,
    #[serde(skip)]
    reclaim_volume: Option<f64>,
    pub paper_target: Option<PaperTarget>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaperTarget {
    pub timeframe: String,
    pub price: f64,
    pub near_boundary: f64,
    pub zone_origin_ms: i64,
    pub zone_first_known_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Volume {
    pub relative_peak: f64,
    pub sweep_share: f64,
    pub elevated: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ReviewFrame {
    #[cfg(any(
        test,
        feature = "live-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duet: Option<duet::Pair>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    duet_wicks: Vec<(i64, f64, f64)>,
    calculation: Frame,
    formation_from_ms: Option<i64>,
    bars: Vec<Bar>,
    buyside: Vec<Zone>,
    sellside: Vec<Zone>,
    interrupted: bool,
}

impl ReviewFrame {
    fn advance(
        &mut self,
        bar: Bar,
        config: &Configuration,
        timeframe: &str,
        span: i64,
        settings_hash: Option<&str>,
    ) -> Vec<Signal> {
        let candle = &bar.0;
        let known = candle.0 + span;
        #[cfg(any(
            test,
            feature = "live-sweep",
            all(feature = "paper-workspace", target_arch = "wasm32")
        ))]
        let returns = (crate::DUET && timeframe == config.signal_timeframe).then(|| {
            self.duet.get_or_insert_with(Default::default).observe(
                candle,
                &self.calculation.bars,
                config.detection_length,
                span,
            )
        });
        // A closed weekly or daily zone cannot see what happened inside the
        // next unfinished period. Retain only the running range, not a second tape.
        #[cfg(any(
            test,
            feature = "live-first-sweep",
            all(feature = "paper-workspace", target_arch = "wasm32")
        ))]
        if crate::DUET
            && (timeframe == "5m" || (timeframe == "1m" && timeframe == config.signal_timeframe))
        {
            for (i, tf) in DUET_TARGET_FRAMES.iter().enumerate() {
                let open = bar_open(candle.0, frame_span(tf).expect("fixed TP interval"));
                if i == self.duet_wicks.len() {
                    self.duet_wicks.push((open, candle.2, candle.3));
                }
                let w = &mut self.duet_wicks[i];
                if w.0 != open {
                    *w = (open, candle.2, candle.3);
                } else {
                    w.1 = w.1.max(candle.2);
                    w.2 = w.2.min(candle.3);
                }
            }
        }
        self.calculation.advance_swings(
            candle,
            config.detection_length,
            |frame, direction, pivot| {
                if self.formation_from_ms.is_some_and(|from| candle.0 < from) {
                    return;
                }
                let Some(atr) = frame.atr else { return };
                let Some(level) =
                    frame.cluster_geometry(direction, pivot, atr / (10.0 / config.margin), known)
                else {
                    return;
                };
                let levels = if direction == 1 {
                    &mut self.buyside
                } else {
                    &mut self.sellside
                };
                let mut geometry = Geometry::from(level);
                if let Some(latest) = levels
                    .first_mut()
                    .filter(|latest| latest.geometry.origin_ms == geometry.origin_ms)
                {
                    geometry.first_known_ms = latest.geometry.first_known_ms;
                    latest.geometry = geometry;
                } else {
                    levels.insert(
                        0,
                        Zone {
                            geometry,
                            touched: false,
                            sweep: None,
                        },
                    );
                    levels.truncate(config.visible_levels);
                }
            },
        );
        let is_signal_frame = settings_hash.is_some() && timeframe == config.signal_timeframe;
        self.bars.push(bar);
        let capacity = if is_signal_frame { VOLUME_WINDOW } else { 1 };
        if self.bars.len() > capacity {
            self.bars.remove(0);
        }
        let Some(atr) = self.calculation.atr else {
            return Vec::new();
        };
        let candle = &self.bars.last().unwrap().0;
        let mut signals = Vec::with_capacity(2);
        for (direction, sweep_atr, zones) in [
            (1.0, config.buyside_sweep_atr, &mut self.buyside),
            (-1.0, config.sellside_sweep_atr, &mut self.sellside),
        ] {
            let mut selected = None;
            let range = sweep_atr * atr;
            let extreme = if direction == 1.0 { candle.2 } else { candle.3 };
            for zone in zones {
                let geometry = &zone.geometry;
                let (near, far) = if direction == 1.0 {
                    (geometry.bottom, geometry.top)
                } else {
                    (geometry.top, geometry.bottom)
                };
                // A newly confirmed zone first sees the full confirmation bar
                // when it closes, just as the Pine series does.
                zone.touched |= direction * (extreme - near) >= 0.0;
                if settings_hash.is_none() && !(crate::DUET && timeframe == config.signal_timeframe)
                {
                    // The entry executor only needs to know when the zone was
                    // breached. Reclaim markers and volume are review data.
                    if zone.sweep.is_none() && direction * (extreme - far) > 0.0 {
                        zone.sweep = Some(ZoneSweep::Breach(candle.0));
                    }
                    continue;
                }
                if let Some(ZoneSweep::Review(sweep)) = &mut zone.sweep {
                    if !sweep.active {
                        continue;
                    }
                    sweep.extend(candle, geometry.line, range, direction);
                } else if zone.sweep.is_none() && direction * (extreme - far) > 0.0 {
                    sweep_start(zone, candle.0, extreme, range, direction);
                }
                if let Some(ZoneSweep::Review(sweep)) = &mut zone.sweep {
                    if sweep.active
                        && !sweep.fired
                        && direction * (candle.4 - sweep.zone.line) < 0.0
                    {
                        sweep.fired = true;
                        // Pine assigns the last qualifying zone on each side.
                        selected = Some(sweep);
                    }
                }
            }
            #[cfg(any(
                test,
                feature = "live-sweep",
                all(feature = "paper-workspace", target_arch = "wasm32")
            ))]
            if let (Some(sweep), Some(returns), Some(pair)) =
                (selected.as_deref(), returns.as_ref(), self.duet.as_mut())
            {
                pair.confirm(
                    returns,
                    usize::from(direction < 0.0),
                    &sweep.zone,
                    sweep.breach_open_ms,
                    known,
                );
            }
            if let (Some(sweep), Some(settings_hash)) =
                (selected.filter(|_| is_signal_frame), settings_hash)
            {
                let side = if direction == 1.0 { "SELL" } else { "BUY" };
                let zone = &sweep.zone;
                signals.push(Signal {
                    id: service::hash(&json!([
                        "BingX",
                        config.symbol,
                        timeframe,
                        STRATEGY,
                        settings_hash,
                        side,
                        zone.origin_ms,
                        zone.first_known_ms,
                        candle.0,
                        known
                    ])),
                    venue: "BingX",
                    symbol: config.symbol.clone(),
                    timeframe: timeframe.into(),
                    strategy: STRATEGY,
                    side,
                    breach_open_ms: sweep.breach_open_ms,
                    trigger_open_ms: candle.0,
                    decision_ms: known,
                    reclaim_close: candle.4,
                    actual_extreme: sweep.actual_extreme,
                    drawn_extreme: sweep.drawn_extreme,
                    marker: (zone.line + sweep.drawn_extreme) / 2.0,
                    zone: zone.clone(),
                    estimated_volume: sweep_volume(&self.bars, sweep, config.volume_multiplier),
                    estimated_reclaim_delta_percent: None,
                    volume_backed: None,
                    reclaim_volume: self.bars.last().unwrap().1,
                    paper_target: None,
                });
            }
        }
        // Observe both sides of the reclaim candle before evaluating targets.
        // Otherwise a simultaneous touch on the opposite side would be missed.
        for signal in &mut signals {
            let buy = signal.side == "BUY";
            signal.paper_target =
                opposite_target(self, timeframe, buy, signal.reclaim_close, known);
        }
        signals
    }
}

fn opposite_target(
    frame: &ReviewFrame,
    timeframe: &str,
    buy: bool,
    reference: f64,
    known: i64,
) -> Option<PaperTarget> {
    let zones = if buy { &frame.buyside } else { &frame.sellside };
    zones
        .iter()
        .filter(|zone| {
            let g = &zone.geometry;
            !zone.touched
                && zone.sweep.is_none()
                && g.first_known_ms <= known
                && if buy {
                    g.bottom > reference && g.line > reference
                } else {
                    g.top < reference && g.line < reference
                }
        })
        .min_by(|a, b| {
            let distance = |zone: &Zone| (zone.geometry.line - reference).abs();
            distance(a)
                .total_cmp(&distance(b))
                .then(a.geometry.first_known_ms.cmp(&b.geometry.first_known_ms))
                .then(a.geometry.origin_ms.cmp(&b.geometry.origin_ms))
        })
        .map(|zone| PaperTarget {
            timeframe: timeframe.into(),
            price: zone.geometry.line,
            near_boundary: if buy {
                zone.geometry.bottom
            } else {
                zone.geometry.top
            },
            zone_origin_ms: zone.geometry.origin_ms,
            zone_first_known_ms: zone.geometry.first_known_ms,
        })
}

impl Sweep {
    fn new(zone: Geometry, time: i64, extreme: f64, range: f64, direction: f64) -> Self {
        let delta = direction * (extreme - zone.line);
        Self {
            breach_open_ms: time,
            drawn_extreme: zone.line + direction * delta.min(range),
            actual_extreme: extreme,
            zone,
            active: true,
            fired: false,
        }
    }

    fn extend(&mut self, candle: &Candle, line: f64, range: f64, direction: f64) {
        if candle.3 > line - range && candle.2 < line + range {
            let extreme = if direction > 0.0 { candle.2 } else { candle.3 };
            self.drawn_extreme =
                direction * (direction * self.drawn_extreme).max(direction * extreme);
            self.actual_extreme =
                direction * (direction * self.actual_extreme).max(direction * extreme);
        } else {
            self.active = false;
        }
    }
}

fn sweep_start(zone: &mut Zone, time: i64, extreme: f64, range: f64, direction: f64) {
    zone.sweep = Some(ZoneSweep::Review(Sweep::new(
        zone.geometry.clone(),
        time,
        extreme,
        range,
        direction,
    )));
}

fn sweep_volume(bars: &[Bar], sweep: &Sweep, multiplier: f64) -> Option<Volume> {
    let start = bars
        .iter()
        .position(|bar| bar.0 .0 == sweep.breach_open_ms)?;
    if start < 20 || bars.len() - start > 100 {
        return None;
    }
    let baseline = bars[start - 20..start]
        .iter()
        .try_fold(0.0, |sum, bar| Some(sum + bar.1?))?
        / 20.0;
    let bottom = sweep.zone.line.min(sweep.drawn_extreme);
    let top = sweep.zone.line.max(sweep.drawn_extreme);
    if !baseline.is_finite() || baseline <= 0.0 || top <= bottom {
        return None;
    }
    let (mut inside, mut total, mut peak) = (0.0, 0.0, 0.0_f64);
    for bar in &bars[start..] {
        let (high, low, volume) = (bar.0 .2, bar.0 .3, bar.1?);
        total += volume;
        let overlap = (top.min(high) - bottom.max(low)).max(0.0);
        if overlap > 0.0 {
            inside += volume * overlap / (high - low);
            peak = peak.max(volume);
        } else if high == low && (bottom..=top).contains(&low) {
            inside += volume;
            peak = peak.max(volume);
        }
    }
    (total.is_finite() && total > 0.0 && inside > 0.0).then(|| {
        let relative_peak = peak / baseline;
        let sweep_share = (inside / total).min(1.0);
        Volume {
            relative_peak,
            sweep_share,
            elevated: relative_peak >= multiplier && sweep_share >= 0.20,
        }
    })
}

impl Signal {
    /// Fetch a bounded lower-timeframe lookback to establish the previous
    /// nonzero direction, then verify the exact reclaim bucket.
    pub fn delta_page(&self) -> CandlePage {
        let step = if self.timeframe == "30m" {
            300_000
        } else {
            60_000
        };
        let start_ms = (self.trigger_open_ms - 20 * step).max(0);
        CandlePage {
            timeframe: if step == 60_000 { "1m" } else { "5m" }.into(),
            start_ms,
            end_ms: self.decision_ms,
            limit: (self.decision_ms - start_ms) / step,
        }
    }

    pub fn assess_reclaim_delta(&mut self, raw: &Value) -> Result<()> {
        self.estimated_reclaim_delta_percent = None;
        self.volume_backed = None;
        let candles = normalize_page(&self.delta_page(), raw)?;
        let mut previous_close: Option<f64> = None;
        let mut direction = 0.0;
        let (mut volume, mut delta) = (0.0, 0.0);
        for Bar(Candle(time, open, _, _, close), amount) in candles {
            if close != open {
                direction = (close - open).signum();
            } else if let Some(previous) = previous_close {
                if close != previous {
                    direction = (close - previous).signum();
                }
            }
            previous_close = Some(close);
            if time >= self.trigger_open_ms {
                let amount = amount.ok_or("Lower timeframe reclaim volume is missing")?;
                if direction == 0.0 && amount > 0.0 {
                    return Err("Lower timeframe direction is not established".into());
                }
                volume += amount;
                delta += direction * amount;
            }
        }
        let reclaim_volume = self
            .reclaim_volume
            .ok_or("Signal candle volume is missing")?;
        if !volume.is_finite()
            || volume <= 0.0
            || reclaim_volume <= 0.0
            || (volume / reclaim_volume - 1.0).abs() > 0.05
        {
            return Err("Lower timeframe reclaim volume does not cover the signal candle".into());
        }
        self.estimated_reclaim_delta_percent = Some(delta / volume * 100.0);
        self.volume_backed = self.estimated_volume.as_ref().map(|sweep| {
            sweep.elevated
                && if self.side == "BUY" {
                    delta > 0.0
                } else {
                    delta < 0.0
                }
        });
        Ok(())
    }
}

pub fn venue_time(raw: &Value) -> Result<i64> {
    if raw["code"] != 0 {
        return Err(format!("BingX rejected venue time (code {})", raw["code"]));
    }
    raw["data"]["serverTime"]
        .as_i64()
        .ok_or("BingX venue time is missing".into())
}

pub const VENUE_CLOCK_URL: &str = "https://open-api.bingx.com/openApi/swap/v2/server/time";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Review {
    strategy: String,
    config: Configuration,
    frames: BTreeMap<String, ReviewFrame>,
    last_venue_time_ms: Option<i64>,
    #[serde(default)]
    listing_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    entry_history: bool,
}

#[derive(Debug, Serialize)]
pub struct FrameStatus {
    pub expected_open_ms: i64,
    pub last_open_ms: Option<i64>,
    pub closed_series_ready: bool,
    pub error: Option<String>,
    pub buyside: Vec<Zone>,
    pub sellside: Vec<Zone>,
}

#[derive(Debug, Serialize)]
pub struct Cycle {
    pub venue_time_ms: i64,
    pub closed_series_ready: bool,
    pub live_quote_ready: bool,
    pub quote_observed_ms: Option<i64>,
    pub quote_clock_ms: Option<i64>,
    pub touch_coverage_ready: bool,
    pub touch_coverage_through_ms: Option<i64>,
    pub frames: BTreeMap<String, FrameStatus>,
    pub backfilled_signals: Vec<Signal>,
    pub new_observations: Vec<Signal>,
}

fn provider_rows(raw: &Value) -> Result<&Vec<Value>> {
    if raw["code"] != 0 {
        return Err(format!(
            "BingX rejected public candles (code {})",
            raw["code"]
        ));
    }
    raw["data"]
        .as_array()
        .ok_or("Missing BingX candle data".into())
}

fn normalize_page(page: &CandlePage, raw: &Value) -> Result<Vec<Bar>> {
    let rows = provider_rows(raw)?;
    if rows.len() > PAGE_BARS as usize * 2 {
        return Err("Public candle page exceeds the bounded response size".into());
    }
    let mut chronological = BTreeMap::new();
    for row in rows {
        if !row.is_object() {
            return Err("Expected named BingX OHLCV fields".into());
        }
        let candle = service::candle(row)?;
        let volume = service::number(&row["volume"]).ok();
        let open = candle.0;
        let bar = Bar(candle, volume);
        if let Some(previous) = chronological.insert(open, bar.clone()) {
            if previous != bar {
                return Err(format!("Conflicting candles at {open}"));
            }
        }
    }
    let span = frame_span(&page.timeframe)?;
    if chronological.len() != page.limit as usize {
        return Err(format!(
            "Expected {} closed candles from {} to {}, received {}",
            page.limit,
            page.start_ms,
            page.end_ms,
            chronological.len()
        ));
    }
    chronological
        .into_iter()
        .enumerate()
        .map(|(i, (open, bar))| {
            let expected = page.start_ms + span * i as i64;
            if open != expected {
                return Err(format!(
                    "Candle gap or unexpected open: expected {expected}, got {open}"
                ));
            }
            Ok(bar)
        })
        .collect()
}

impl Review {
    #[cfg(any(test, all(feature = "paper-workspace", target_arch = "wasm32")))]
    pub(crate) fn closed_candle(&self, timeframe: &str) -> Option<&Candle> {
        self.frames.get(timeframe)?.bars.last().map(|bar| &bar.0)
    }

    #[cfg(any(test, all(feature = "paper-workspace", target_arch = "wasm32")))]
    pub(crate) fn entry_zone(&self, known: i64, reference: f64) -> Option<EntryZone> {
        self.entry_zones(known)
            .into_iter()
            .filter(|zone| {
                if zone.buy {
                    zone.line < reference
                } else {
                    reference < zone.line
                }
            })
            .min_by(|a, b| {
                (a.line - reference)
                    .abs()
                    .total_cmp(&(b.line - reference).abs())
                    .then(a.known_ms.cmp(&b.known_ms))
                    .then(a.origin_ms.cmp(&b.origin_ms))
            })
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn entry_zones(&self, known: i64) -> Vec<EntryZone> {
        self.entry_zones_for("4h", known)
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn duet_entries(&self, timeframe: &str, clock: i64) -> Vec<EntryZone> {
        let Ok(span) = frame_span(timeframe) else {
            return Vec::new();
        };
        self.frames
            .get(timeframe)
            .filter(|frame| {
                !frame.interrupted
                    && frame.calculation.last_open == Some(expected_open(clock, span))
            })
            .and_then(|frame| frame.duet.as_ref()?.entry.clone())
            .filter(|entry| entry.known_ms <= clock && clock - entry.known_ms < span)
            .into_iter()
            .collect()
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn entry_zones_for(&self, timeframe: &str, known: i64) -> Vec<EntryZone> {
        let Some(frame) = self.frames.get(timeframe) else {
            return Vec::new();
        };
        [(true, &frame.sellside), (false, &frame.buyside)]
            .into_iter()
            .flat_map(|(buy, zones)| {
                zones.iter().filter_map(move |zone| {
                    let g = &zone.geometry;
                    let far = if buy { g.bottom } else { g.top };
                    (g.revised_ms <= known
                        && zone.sweep.is_none()
                        && if buy { far < g.line } else { g.line < far })
                    .then_some(EntryZone {
                        buy,
                        origin_ms: g.origin_ms,
                        known_ms: g.revised_ms,
                        line: g.line,
                        far,
                    })
                })
            })
            .collect()
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn ladder_target(
        &self,
        buy: bool,
        reference: f64,
        known: i64,
    ) -> Option<PaperTarget> {
        LADDER_TARGET_FRAMES.into_iter().find_map(|timeframe| {
            let frame = self.frames.get(timeframe)?;
            if !self.frame_is_current(timeframe, known) {
                return None;
            }
            opposite_target(frame, timeframe, buy, reference, known)
        })
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn enable_ladder_target_frames(&mut self) {
        self.compact_ladder_observations();
        for timeframe in LADDER_TARGET_FRAMES {
            self.enable_ladder_frame(timeframe);
        }
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn enable_ladder_frame(&mut self, timeframe: &str) {
        if !self.frames.contains_key(timeframe) {
            self.frames.insert(timeframe.into(), ReviewFrame::default());
            self.config.context_timeframes.push(timeframe.into());
        }
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn compact_ladder_observations(&mut self) {
        // The ladder reads the last candle and zone geometry. Signal volume
        // windows are unused, and the swing and ATR state live separately.
        if let Some(frame) = self.frames.get_mut(&self.config.signal_timeframe) {
            let older = frame.bars.len().saturating_sub(1);
            frame.bars.drain(..older);
        }
    }

    pub fn new(config: Configuration) -> Result<Self> {
        config.validate()?;
        let frames = std::iter::once(&config.signal_timeframe)
            .chain(&config.context_timeframes)
            .map(|tf| (tf.clone(), ReviewFrame::default()))
            .collect();
        Ok(Self {
            strategy: STRATEGY.into(),
            config,
            frames,
            last_venue_time_ms: None,
            listing_ms: None,
            entry_history: false,
        })
    }

    #[cfg(feature = "paper-early-depth")]
    pub(crate) fn for_paper_entry(config: Configuration) -> Result<Self> {
        let mut review = Self::new(config)?;
        review.entry_history = true;
        Ok(review)
    }

    #[cfg(feature = "live-first-sweep")]
    pub(super) fn for_entry(settings: &Settings) -> Result<Self> {
        settings.validate()?;
        frame_span(&settings.zone_timeframe)?;
        let config = Configuration {
            symbol: settings.symbol.clone(),
            signal_timeframe: settings.zone_timeframe.clone(),
            detection_length: settings.detection_length,
            margin: settings.margin,
            // Replay older active zones instead of using the chart's Present window.
            historical: true,
            visible_levels: 50,
            ..Configuration::default()
        };
        Ok(Self {
            strategy: STRATEGY.into(),
            frames: BTreeMap::from([(config.signal_timeframe.clone(), ReviewFrame::default())]),
            config,
            last_venue_time_ms: None,
            listing_ms: None,
            entry_history: true,
        })
    }

    #[cfg(feature = "live-first-sweep")]
    pub(super) fn entry_history_for(&self, timeframe: &str) -> bool {
        self.entry_history && self.config.signal_timeframe == timeframe
    }

    pub fn restore(config: Configuration, checkpoint: Value) -> Result<Self> {
        config.validate()?;
        let state = &checkpoint["state"];
        if checkpoint["sha256"] != service::hash(state) {
            return Err("Review checkpoint failed its integrity check".into());
        }
        let stored: Self = serde_json::from_value(state.clone()).map_err(|e| e.to_string())?;
        if !stored.compatible(&config) {
            return Err(
                "Review checkpoint is incompatible or corrupt; a new cold review is required"
                    .into(),
            );
        }
        Ok(stored)
    }

    pub(super) fn compatible(&self, config: &Configuration) -> bool {
        let expected = std::iter::once(&config.signal_timeframe).chain(&config.context_timeframes);
        self.strategy == STRATEGY
            && self.listing_ms.is_none_or(|launch| {
                launch > 0 && self.last_venue_time_ms.is_none_or(|time| launch <= time)
            })
            && &self.config == config
            && self.frames.len() == 1 + config.context_timeframes.len()
            && expected.into_iter().all(|tf| self.frames.contains_key(tf))
            && self.frames.iter().all(|(tf, frame)| {
                let span = frame_span(tf).expect("validated timeframe");
                frame.bars.len() <= VOLUME_WINDOW
                    && frame.calculation.swings.len() <= 50
                    && frame.calculation.bars.len() <= config.detection_length + 1
                    && frame.buyside.len() <= config.visible_levels
                    && frame.sellside.len() <= config.visible_levels
                    && frame.calculation.last_open == frame.bars.last().map(|bar| bar.0 .0)
                    && frame.calculation.last_open.is_none_or(|open| {
                        self.listing_ms
                            .is_none_or(|launch| open >= first_full_open(launch, span))
                            && bar_open(open, span) == open
                            && self
                                .last_venue_time_ms
                                .is_some_and(|now| open <= expected_open(now, span))
                    })
            })
    }

    pub fn checkpoint(&self) -> Value {
        let state = json!(self);
        json!({"sha256": service::hash(&state), "state": state})
    }

    pub fn plan(&self, venue_time_ms: i64) -> Result<Vec<CandlePage>> {
        if !(0..=253_402_300_799_999).contains(&venue_time_ms)
            || self
                .last_venue_time_ms
                .is_some_and(|last| venue_time_ms < last)
        {
            return Err("BingX venue time is invalid or regressed".into());
        }
        let mut requests = Vec::new();
        for tf in
            std::iter::once(&self.config.signal_timeframe).chain(&self.config.context_timeframes)
        {
            let Some(frame) = self.frames.get(tf) else {
                continue;
            };
            let span = frame_span(tf)?;
            let end = expected_open(venue_time_ms, span) + span;
            let listed_from = self
                .listing_ms
                .map_or(if span == WEEK_MS { MONDAY_MS } else { 0 }, |launch| {
                    first_full_open(launch, span)
                });
            let seed_bars =
                if self.entry_history && (!crate::DUET || tf == &self.config.signal_timeframe) {
                    ENTRY_HISTORY_BARS
                } else {
                    SEED_BARS
                };
            let seed_from = (end - seed_bars * span).max(listed_from);
            let mut from = frame
                .calculation
                .last_open
                .map_or(seed_from, |open| open + span)
                .max(seed_from);
            while from < end {
                let to = (from + PAGE_BARS * span).min(end);
                requests.push(CandlePage {
                    timeframe: tf.clone(),
                    start_ms: from,
                    end_ms: to,
                    limit: (to - from) / span,
                });
                from = to;
            }
        }
        Ok(requests)
    }

    pub fn contract_url(&self) -> String {
        format!(
            "{}{}?symbol={}",
            service::ORIGIN,
            service::CONTRACT,
            self.config.symbol
        )
    }

    pub fn assess_listing(&mut self, raw: &Value, venue_time_ms: i64) -> Result<bool> {
        self.plan(venue_time_ms)?;
        if raw["code"] != 0 {
            return Err(format!(
                "BingX rejected contract data (code {})",
                raw["code"]
            ));
        }
        let launch = service::contract_launch(&raw["data"], &self.config.symbol, venue_time_ms)?;
        if self.listing_ms.is_some_and(|retained| retained > launch) {
            return Err("BingX reported an older contract listing epoch".into());
        }
        if self.listing_ms == Some(launch) {
            return Ok(false);
        }
        // Unverified history and earlier incarnations cannot donate swings,
        // ATR, zones or decisions to a verified listing.
        for frame in self.frames.values_mut() {
            *frame = ReviewFrame::default();
        }
        self.listing_ms = Some(launch);
        Ok(true)
    }

    pub fn short_page(raw: &Value, limit: i64) -> bool {
        provider_rows(raw).is_ok_and(|rows| rows.len() < limit as usize)
    }

    pub(super) fn lane(&self, timeframe: &str) -> Result<Self> {
        let frame = self.frames.get(timeframe).ok_or("Unknown candle frame")?;
        Ok(Self {
            strategy: self.strategy.clone(),
            config: self.config.clone(),
            frames: BTreeMap::from([(timeframe.into(), frame.clone())]),
            last_venue_time_ms: self.last_venue_time_ms,
            listing_ms: self.listing_ms,
            entry_history: self.entry_history,
        })
    }

    pub(super) fn merge_lane(&mut self, mut lane: Self, clock_ms: i64) -> Result<bool> {
        self.plan(clock_ms)?;
        if lane.config != self.config
            || lane.strategy != self.strategy
            || lane.entry_history != self.entry_history
            || lane.frames.len() != 1
            || self
                .listing_ms
                .zip(lane.listing_ms)
                .is_some_and(|(current, next)| next < current)
            || (self.listing_ms.is_some() && lane.listing_ms.is_none())
        {
            return Err("Incompatible candle snapshot".into());
        }
        let changed_epoch = lane.listing_ms != self.listing_ms;
        if changed_epoch {
            for frame in self.frames.values_mut() {
                *frame = ReviewFrame::default();
            }
            self.listing_ms = lane.listing_ms;
        }
        let (timeframe, frame) = lane.frames.pop_first().ok_or("Missing candle snapshot")?;
        *self
            .frames
            .get_mut(&timeframe)
            .ok_or("Unknown candle frame")? = frame;
        self.last_venue_time_ms = Some(clock_ms);
        Ok(changed_epoch)
    }

    pub(super) fn needs_listing(&self) -> bool {
        self.listing_ms.is_none()
    }

    pub(super) fn clear_lane(&mut self, timeframe: &str) -> Result<()> {
        *self
            .frames
            .get_mut(timeframe)
            .ok_or("Unknown candle frame")? = ReviewFrame::default();
        Ok(())
    }

    #[cfg(any(test, all(feature = "paper-workspace", target_arch = "wasm32")))]
    pub(super) fn latest_venue_time(&self) -> Option<i64> {
        self.last_venue_time_ms
    }

    pub(super) fn frame_is_current(&self, timeframe: &str, clock_ms: i64) -> bool {
        self.frames.get(timeframe).is_some_and(|frame| {
            let span = frame_span(timeframe).expect("validated timeframe");
            !frame.interrupted && frame.calculation.last_open == Some(expected_open(clock_ms, span))
        })
    }

    #[cfg(feature = "live-first-sweep")]
    pub(super) fn interrupt_frame(&mut self, timeframe: &str) -> Result<()> {
        self.frames
            .get_mut(timeframe)
            .ok_or("Unknown candle frame")?
            .interrupted = true;
        Ok(())
    }

    #[cfg(any(test, feature = "live-first-sweep"))]
    pub(super) fn entry_snapshot_ready(&self, timeframe: &str, clock_ms: i64) -> bool {
        self.listing_ms.is_some()
            && self.frames.get(timeframe).is_some_and(|frame| {
                let span = frame_span(timeframe).expect("validated timeframe");
                frame.calculation.last_open.is_some_and(|open| {
                    open >= if cfg!(feature = "jack-product") {
                        expected_open(clock_ms.saturating_sub(15_000), span)
                    } else {
                        expected_open(clock_ms, span) - span
                    } && open <= expected_open(clock_ms, span)
                }) && !frame.interrupted
            })
    }

    #[cfg(feature = "jack-product")]
    pub(super) fn duet_target(
        &self,
        buy: bool,
        reference: f64,
        clock: i64,
        round: impl Fn(f64) -> f64,
    ) -> Option<PaperTarget> {
        let signal = self.config.signal_timeframe.as_str();
        let mut candidates = Vec::new();
        for tf in
            std::iter::once(signal).chain(DUET_TARGET_FRAMES.into_iter().filter(|tf| *tf != signal))
        {
            if !self.frame_is_current(tf, clock) {
                continue;
            }
            let frame = &self.frames[tf];
            let mut edge = reference;
            if let Some(i) = DUET_TARGET_FRAMES.iter().position(|&s| s == tf) {
                for lower in ["1m", "5m"] {
                    if lower == tf || !self.frame_is_current(lower, clock) {
                        continue;
                    }
                    if let Some(&(start, hi, lo)) = self.frames[lower].duet_wicks.get(i) {
                        if start == bar_open(clock, frame_span(tf).ok()?) {
                            edge = if buy { edge.max(hi) } else { edge.min(lo) };
                        }
                    }
                }
            }
            let levels = if buy { &frame.buyside } else { &frame.sellside };
            for level in levels {
                let g = &level.geometry;
                let near = if buy { g.bottom } else { g.top };
                if level.touched
                    || level.sweep.is_some()
                    || g.revised_ms > clock
                    || (if buy { near <= edge } else { near >= edge })
                {
                    continue;
                }
                let price = round(g.line);
                let fits = if buy {
                    price >= near && price > edge
                } else {
                    price <= near && price < edge
                };
                if !fits || price <= 0.0 || !price.is_finite() {
                    continue;
                }
                candidates.push((g, tf, price, near));
            }
        }
        // Do not skip the first liquidity band for a distant daily level.
        // Within that band prefer the line confirmed by the largest interval.
        let distance = |price: f64| (price - reference).abs();
        let (first, _, _, _) = candidates.iter().min_by(|a, b| {
            distance(a.3)
                .total_cmp(&distance(b.3))
                .then_with(|| distance(a.2).total_cmp(&distance(b.2)))
        })?;
        let (g, tf, price, near) = candidates
            .iter()
            .filter(|(_, _, p, _)| *p >= first.bottom && *p <= first.top)
            .min_by(|a, b| {
                frame_span(b.1)
                    .unwrap()
                    .cmp(&frame_span(a.1).unwrap())
                    .then_with(|| distance(a.2).total_cmp(&distance(b.2)))
                    .then(a.0.origin_ms.cmp(&b.0.origin_ms))
            })?;
        Some(PaperTarget {
            timeframe: tf.to_string(),
            price: *price,
            near_boundary: *near,
            zone_origin_ms: g.origin_ms,
            zone_first_known_ms: g.first_known_ms,
        })
    }

    #[cfg(feature = "jack-product")]
    pub(super) fn take_profit_target(
        &self,
        timeframe: &str,
        buy: bool,
        reference: f64,
        clock_ms: i64,
    ) -> Option<PaperTarget> {
        if !self.entry_snapshot_ready(timeframe, clock_ms) {
            return None;
        }
        opposite_target(
            self.frames.get(timeframe)?,
            timeframe,
            buy,
            reference,
            clock_ms,
        )
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn ladder_frame_progress(&self, timeframe: &str, clock_ms: i64) -> String {
        if self.needs_listing() {
            return "Listing boundary not confirmed".into();
        }
        let Some(frame) = self.frames.get(timeframe) else {
            return "Snapshot not configured".into();
        };
        let span = frame_span(timeframe).expect("validated timeframe");
        let expected = expected_open(self.last_venue_time_ms.unwrap_or(clock_ms), span);
        match frame.calculation.last_open {
            None => "No confirmed closed candle yet".into(),
            Some(last) if last < expected => {
                format!("{} closed candle(s) behind", (expected - last) / span)
            }
            Some(last) if last == expected => "Current through the expected close".into(),
            Some(_) => "Snapshot clock is ahead of the venue".into(),
        }
    }

    #[cfg(any(
        test,
        feature = "live-first-sweep",
        all(feature = "paper-workspace", target_arch = "wasm32")
    ))]
    pub(crate) fn ladder_snapshot_age_ms(&self, now_ms: i64) -> Option<i64> {
        self.last_venue_time_ms.map(|last| (now_ms - last).max(0))
    }

    pub fn touch_page(&self, venue_time_ms: i64) -> Option<CandlePage> {
        let span = frame_span(&self.config.signal_timeframe).expect("validated timeframe");
        let start_ms = venue_time_ms - venue_time_ms % span;
        let end_ms = venue_time_ms - venue_time_ms % 60_000;
        (start_ms < end_ms).then(|| CandlePage {
            timeframe: "1m".into(),
            start_ms,
            end_ms,
            limit: (end_ms - start_ms) / 60_000,
        })
    }

    pub fn book_url(&self) -> String {
        format!(
            "{}/openApi/swap/v2/quote/bookTicker?symbol={}",
            service::ORIGIN,
            self.config.symbol
        )
    }

    pub(super) fn workspace_page(&self, clock_ms: i64) -> Result<Option<CandlePage>> {
        let Some(mut page) = self.plan(clock_ms)?.into_iter().next() else {
            return Ok(None);
        };
        let step = frame_span(&page.timeframe)?;
        page.limit = page.limit.min(if self.entry_history {
            ENTRY_HISTORY_PAGE_BARS
        } else if page.timeframe == self.config.signal_timeframe {
            48
        } else {
            96
        });
        page.end_ms = page.start_ms + page.limit * step;
        Ok(Some(page))
    }

    /// A workspace continuation owns this staging copy. Its cursor becomes
    /// durable only when all required pages have been received and validated.
    pub(super) fn stage_workspace_page(
        &mut self,
        clock_ms: i64,
        page: &CandlePage,
        response: &Value,
    ) -> Result<Vec<Value>> {
        if self.workspace_page(clock_ms)?.as_ref() != Some(page) {
            return Err("Unexpected public candle page".into());
        }
        let bars = normalize_page(page, response)?;
        let step = frame_span(&page.timeframe)?;
        let target = expected_open(clock_ms, step);
        let frame = self
            .frames
            .get_mut(&page.timeframe)
            .ok_or("Missing signal frame")?;
        if frame
            .calculation
            .last_open
            .is_none_or(|open| open + step != page.start_ms)
        {
            *frame = ReviewFrame::default();
            frame.formation_from_ms = (!self.config.historical).then_some(target - 500 * step);
        }
        let mut latest = Vec::with_capacity(2);
        let settings_hash = (!self.entry_history).then(|| self.settings_hash());
        let frame = self
            .frames
            .get_mut(&page.timeframe)
            .ok_or("Missing signal frame")?;
        for bar in bars {
            let signals = frame.advance(
                bar,
                &self.config,
                &page.timeframe,
                step,
                settings_hash.as_deref(),
            );
            if !signals.is_empty() {
                latest = signals.iter().map(|signal| json!(signal)).collect();
            }
        }
        frame.interrupted = false;
        self.last_venue_time_ms = Some(clock_ms);
        Ok(latest)
    }

    fn settings_hash(&self) -> String {
        service::hash(&json!([
            self.config.detection_length,
            self.config.margin,
            self.config.visible_levels,
            self.config.historical,
            self.config.buyside_sweep_atr,
            self.config.sellside_sweep_atr,
            self.listing_ms
        ]))
    }

    /// Responses are indexed by each planned page's timeframe and inclusive
    /// start, so a missing, delayed, or reordered page cannot advance a cursor.
    pub fn apply(
        &mut self,
        venue_time_ms: i64,
        responses: &BTreeMap<(String, i64), Value>,
        book_quote: Option<(&Value, i64)>,
        touch_observations: Option<&Value>,
    ) -> Result<Cycle> {
        let requests = self.plan(venue_time_ms)?;
        let settings_hash = (!self.entry_history).then(|| self.settings_hash());
        let mut frames = BTreeMap::new();
        let mut backfilled_signals = Vec::new();
        let mut new_observations = Vec::new();
        for (tf, frame) in &mut self.frames {
            let span = frame_span(tf)?;
            let expected = expected_open(venue_time_ms, span);
            let mut pages = requests
                .iter()
                .filter(|page| &page.timeframe == tf)
                .peekable();
            let cold = pages.peek().is_some_and(|first| {
                frame
                    .calculation
                    .last_open
                    .is_none_or(|open| open + span != first.start_ms)
            });
            let rows: Result<Vec<_>> = pages
                .map(|page| {
                    let raw = responses.get(&(tf.clone(), page.start_ms)).ok_or_else(|| {
                        format!("Missing {tf} closed candle page from {}", page.start_ms)
                    })?;
                    normalize_page(page, raw)
                })
                .collect();
            let mut error = self.listing_ms.and_then(|launch| {
                (first_full_open(launch, span) > expected)
                    .then(|| "No closed candle is available after the contract launch".into())
            });
            match rows {
                Ok(pages) if !pages.is_empty() => {
                    let on_time = !cold
                        && !frame.interrupted
                        && frame.calculation.last_open == Some(expected - span);
                    if cold {
                        *frame = ReviewFrame::default();
                        frame.formation_from_ms =
                            (!self.config.historical).then_some(expected - 500 * span);
                    }
                    for bar in pages.into_iter().flatten() {
                        let signals =
                            frame.advance(bar, &self.config, tf, span, settings_hash.as_deref());
                        if *tf == self.config.signal_timeframe {
                            if on_time {
                                new_observations.extend(signals);
                            } else {
                                backfilled_signals.extend(signals);
                            }
                        }
                    }
                    frame.interrupted = false;
                }
                Err(reason) => {
                    frame.interrupted = true;
                    error = Some(reason);
                }
                _ => {}
            }
            frames.insert(
                tf.clone(),
                FrameStatus {
                    expected_open_ms: expected,
                    last_open_ms: frame.calculation.last_open,
                    closed_series_ready: frame.calculation.last_open == Some(expected),
                    error,
                    buyside: frame.buyside.clone(),
                    sellside: frame.sellside.clone(),
                },
            );
        }
        self.last_venue_time_ms = Some(venue_time_ms);
        let closed_series_ready = frames
            .get(&self.config.signal_timeframe)
            .is_some_and(|frame| frame.closed_series_ready);
        // Additional closed minute coverage ends at the latest minute boundary.
        // The open minute remains unobserved; this is not a trades tape.
        let touch_coverage_ready = closed_series_ready
            && self.touch_page(venue_time_ms).is_none_or(|page| {
                touch_observations.is_some_and(|raw| normalize_page(&page, raw).is_ok())
            });
        let quote_observed_ms =
            book_quote.and_then(|(raw, _)| quote_observed_at(raw, &self.config.symbol));
        let quote_clock_ms = book_quote.map(|(_, at)| at);
        let live_quote_ready =
            quote_observed_ms
                .zip(quote_clock_ms)
                .is_some_and(|(observed, at)| {
                    at >= venue_time_ms
                        && (at.saturating_sub(QUOTE_MAX_AGE_MS)..=at).contains(&observed)
                });
        let cycle = Cycle {
            venue_time_ms,
            closed_series_ready,
            live_quote_ready,
            quote_observed_ms,
            quote_clock_ms,
            touch_coverage_ready,
            touch_coverage_through_ms: touch_coverage_ready
                .then_some(venue_time_ms - venue_time_ms % 60_000),
            frames,
            backfilled_signals,
            new_observations,
        };
        Ok(cycle)
    }
}

pub(super) fn quote_observed_at(raw: &Value, symbol: &str) -> Option<i64> {
    if raw["code"] != 0 {
        return None;
    }
    let data = &raw["data"]["book_ticker"];
    let bid = service::number(&data["bid_price"]).ok()?;
    let ask = service::number(&data["ask_price"]).ok()?;
    let time = service::number(&data["time"]).ok()?;
    (data["symbol"] == symbol
        && bid > 0.0
        && ask >= bid
        && time.fract() == 0.0
        && time < i64::MAX as f64)
        .then_some(time as i64)
}

#[cfg(test)]
mod tests;
