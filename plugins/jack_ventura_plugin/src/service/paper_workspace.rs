#[cfg(any(test, all(feature = "paper-workspace", target_arch = "wasm32")))]
use super::PackageEnvelope;
use super::{market_access, Invocation, PackageOutput, R};
use crate::paper::{
    quote_observed_at, venue_time, CandlePage, CloseReference, Configuration, Review,
    VENUE_CLOCK_URL,
};
#[cfg(any(test, all(feature = "paper-workspace", target_arch = "wasm32")))]
use crate::INPUT_LIMIT;
use serde::{Deserialize, Serialize};
use serde_json::{
    json,
    value::{to_raw_value, RawValue},
    Value,
};
use std::collections::BTreeMap;

#[cfg(all(feature = "paper-early-depth", any(test, target_arch = "wasm32")))]
pub(crate) mod early_depth;
#[cfg(any(
    test,
    all(
        feature = "paper-workspace",
        not(feature = "paper-early-depth"),
        target_arch = "wasm32"
    )
))]
pub(crate) mod ladder;
pub(in crate::service) mod observation;

#[cfg(any(
    test,
    all(
        feature = "paper-workspace",
        not(feature = "paper-early-depth"),
        target_arch = "wasm32"
    )
))]
const ID: &str = "hivra.contract.jack-ventura-paper.v1";
const ICP: &str = "review_icp";
const MNT: &str = "review_mnt";
const ZIL: &str = "review_zil";
const CONTEXT: [&str; 3] = ["4h", "1d", "1w"];
const DEMO_FIRST: i64 = 1_795_424_400_000;
const DEMO_LAST: i64 = 1_796_071_500_000;
const DEMO_RECLAIM: i64 = 1_795_953_600_000;
const DEMO_CLOSE: i64 = DEMO_RECLAIM + 900_000;
const BINGX_CLOSE_GRACE_MS: i64 = 15_000;
const BINGX_CLOSE_RETRY_MS: u32 = 4_000;
const BINGX_PAGE_PACE_MS: u32 = 1_100;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    preset: Option<String>,
    #[serde(default, deserialize_with = "restore_review")]
    review: Option<Review>,
    #[serde(default)]
    revision: u64,
    report: Value,
    latest: Vec<Value>,
    historical: bool,
    #[serde(default)]
    interrupted: bool,
    #[serde(default)]
    context_errors: BTreeMap<String, String>,
    #[serde(default)]
    recorded: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verified_close_history: bool,
    #[serde(default)]
    generation: Option<String>,
    #[serde(default)]
    trade: Option<Trade>,
    #[serde(default)]
    manual_trade: Option<Trade>,
}

#[derive(Deserialize, Serialize)]
struct Trade {
    symbol: String,
    timeframe: String,
    signal: String,
    buy: bool,
    line: f64,
    far_boundary: f64,
    sweep_ms: i64,
    reclaim_ms: i64,
    entry: f64,
    stop: f64,
    target: f64,
    observed_ms: i64,
    placed: bool,
    filled: f64,
    average_entry: Option<f64>,
    exit: Option<Exit>,
}

#[derive(Deserialize, Serialize)]
struct Exit {
    reason: String,
    price: f64,
}

impl Trade {
    fn plan(signal: &Value, observed_ms: i64) -> Option<Self> {
        let buy = signal["side"] == "BUY";
        let entry = signal["reclaim_close"].as_f64()?;
        let stop = signal["actual_extreme"].as_f64()?;
        let target = signal["paper_target"]["price"].as_f64()?;
        if !(if buy {
            stop < entry && entry < target
        } else {
            target < entry && entry < stop
        }) {
            return None;
        }
        Some(Self {
            symbol: signal["symbol"].as_str()?.into(),
            timeframe: signal["timeframe"].as_str()?.into(),
            signal: signal["id"].as_str()?.into(),
            buy,
            line: signal["zone"]["line"].as_f64()?,
            far_boundary: signal["zone"][if buy { "bottom" } else { "top" }].as_f64()?,
            sweep_ms: signal["breach_open_ms"].as_i64()?,
            reclaim_ms: signal["trigger_open_ms"].as_i64()?,
            entry,
            stop,
            target,
            observed_ms,
            placed: false,
            filled: 0.0,
            average_entry: None,
            exit: None,
        })
    }

    #[cfg(test)]
    fn status(&self) -> &'static str {
        if self.exit.is_some() {
            "Closed"
        } else if self.filled == 1.0 {
            "Filled"
        } else if self.filled > 0.0 {
            "Partially filled"
        } else if self.placed {
            "Paper order working"
        } else {
            "Plan ready"
        }
    }

    fn observe(&mut self, book: &Value, clock_ms: i64, liquidity: f64) -> R<()> {
        let observed = quote_observed_at(book, &self.symbol)
            .filter(|at| (clock_ms.saturating_sub(60_000)..=clock_ms).contains(at))
            .ok_or("Paper order waiting for a fresh quote")?;
        if !self.placed || self.exit.is_some() || observed <= self.observed_ms {
            return Ok(());
        }
        let ticker = &book["data"]["book_ticker"];
        let bid = super::number(&ticker["bid_price"])?;
        let ask = super::number(&ticker["ask_price"])?;
        let (entry_quote, exit_quote) = if self.buy { (ask, bid) } else { (bid, ask) };
        let (hit_stop, hit_target, hit_entry) = if self.buy {
            (
                exit_quote <= self.stop,
                exit_quote >= self.target,
                entry_quote <= self.entry,
            )
        } else {
            (
                exit_quote >= self.stop,
                exit_quote <= self.target,
                entry_quote >= self.entry,
            )
        };
        self.observed_ms = observed;
        if self.filled > 0.0 && (hit_stop || hit_target) {
            self.exit = Some(Exit {
                reason: if hit_stop { "SL" } else { "TP" }.into(),
                price: exit_quote,
            });
        } else if hit_entry && !hit_stop && self.filled < 1.0 {
            let added = liquidity.min(1.0 - self.filled);
            let notional = self.average_entry.unwrap_or(0.0) * self.filled + entry_quote * added;
            self.filled += added;
            self.average_entry = Some(notional / self.filled);
        }
        Ok(())
    }
}

fn restore_review<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Review>, D::Error> {
    // Review 0.1.0 used a nested checksum envelope for the local debug tool.
    // Reconstruct its public cache once when opening the new package.
    let raw = Option::<Box<RawValue>>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| serde_json::from_str(value.get()).ok()))
}

#[derive(Deserialize, Serialize)]
enum Step {
    Clock,
    Listing,
    Page(CandlePage),
    CloseWait(CandlePage),
    CloseMinutes(CandlePage),
    CloseNative(CandlePage),
    Wait,
    Touch,
    Book,
    QuoteClock,
    OrderBook,
    OrderClock,
}

#[derive(Deserialize, Serialize)]
pub(in crate::service) struct Read {
    preset: String,
    base_revision: u64,
    context_frame: Option<String>,
    checked_short_page: bool,
    retry_short_page: bool,
    review: Option<Review>,
    clock: i64,
    step: Step,
    backfill: bool,
    history_reads: usize,
    latest: Vec<Value>,
    touch: Option<Value>,
    book: Option<Value>,
    retry: u8,
    generation: Option<String>,
    recorded_clock: Option<i64>,
    #[serde(default)]
    observing: bool,
    #[serde(default)]
    close_retries: u8,
    #[serde(default)]
    close_reference: Option<CloseReference>,
}

impl Read {
    fn begin(
        saved: &Saved,
        preset: String,
        context_frame: Option<String>,
        generation: Option<String>,
    ) -> Self {
        Self {
            preset,
            base_revision: saved.revision,
            context_frame,
            generation,
            checked_short_page: false,
            retry_short_page: false,
            review: None,
            clock: 0,
            step: Step::Clock,
            backfill: true,
            history_reads: 0,
            latest: Vec::new(),
            touch: None,
            book: None,
            retry: 0,
            recorded_clock: None,
            observing: false,
            close_retries: 0,
            close_reference: None,
        }
    }

    fn config(&self) -> Configuration {
        config(&self.preset)
    }

    fn frame(&self) -> String {
        self.context_frame
            .clone()
            .unwrap_or_else(|| self.config().signal_timeframe)
    }

    fn verifies_public_closes(&self) -> bool {
        self.observing && self.recorded_clock.is_none()
    }

    fn verifies_close(&self, page: &CandlePage) -> R<bool> {
        Ok(self.verifies_public_closes()
            && self.context_frame.is_none()
            && page.is_latest_at(self.clock)?)
    }

    fn next_history(&mut self, saved: &mut Saved) -> R<Option<Value>> {
        let review = self.review.as_ref().ok_or("Missing paper calculation")?;
        if self.context_frame.is_some() && self.history_reads != 0 {
            self.commit_context(saved)?;
            return Ok(None);
        }
        let request = if let Some(page) = review.workspace_page(self.clock)? {
            if self.verifies_close(&page)? {
                let delay = (page.end_ms + BINGX_CLOSE_GRACE_MS - self.clock).max(0) as u32;
                if delay > 0 {
                    self.step = Step::CloseWait(page);
                    wait(delay)
                } else {
                    self.read_close_minutes(page)?
                }
            } else {
                self.read_history_page(page)?
            }
        } else if self.context_frame.is_some() {
            self.commit_context(saved)?;
            return Ok(None);
        } else if let Some(page) = review.touch_page(self.clock).filter(|_| !self.observing) {
            self.step = Step::Touch;
            get("touch", page.public_url(&self.config().symbol)?)
        } else {
            self.step = Step::Book;
            get("book", review.book_url())
        };
        Ok(Some(request))
    }

    fn read_history_page(&mut self, page: CandlePage) -> R<Value> {
        let request = get("history", page.public_url(&self.config().symbol)?);
        self.step = Step::Page(page);
        Ok(request)
    }

    fn read_close_minutes(&mut self, page: CandlePage) -> R<Value> {
        let url = page.final_minutes()?.public_url(&self.config().symbol)?;
        self.step = Step::CloseMinutes(page);
        Ok(get("close-minutes", url))
    }

    fn retry_close(&mut self, page: CandlePage) -> R<Option<Value>> {
        if self.close_retries >= 2 {
            return Err(format!(
                "BingX {} candle is not finalized: native OHLCV and closed minute data could not be reconciled",
                page.timeframe
            ));
        }
        self.close_retries += 1;
        self.step = Step::CloseWait(page);
        Ok(Some(wait(BINGX_CLOSE_RETRY_MS)))
    }

    fn commit_context(&mut self, saved: &mut Saved) -> R<()> {
        self.commit_lane(saved)?;
        saved.context_errors.remove(&self.frame());
        Ok(())
    }

    fn commit_lane(&mut self, saved: &mut Saved) -> R<()> {
        let mut checkpoint = saved.calculation(&self.preset)?;
        let changed_epoch = checkpoint.merge_lane(
            self.review.take().ok_or("Missing paper calculation")?,
            self.clock,
        )?;
        if changed_epoch {
            saved.latest.clear();
            saved.report = Value::Null;
            saved.context_errors.clear();
            self.backfill = true;
        }
        saved.review = Some(checkpoint);
        saved.advance_revision()?;
        Ok(())
    }
}

impl Saved {
    fn detach(&mut self) -> R<()> {
        if self
            .trade
            .as_ref()
            .is_some_and(|trade| trade.exit.is_none())
        {
            let trade = self.trade.take().unwrap();
            if trade.placed {
                self.manual_trade = Some(trade);
            }
        }
        self.advance_revision()
    }

    fn select(&mut self, preset: &str, recorded: bool) -> R<()> {
        if self.preset.as_deref() != Some(preset) || self.recorded != recorded {
            self.detach()?;
            self.preset = Some(preset.into());
            self.recorded = recorded;
            self.review = None;
            self.trade = None;
            self.report = Value::Null;
            self.latest.clear();
            self.context_errors.clear();
            self.interrupted = false;
            self.verified_close_history = false;
        }
        Ok(())
    }

    fn advance_revision(&mut self) -> R<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("Paper revision overflow")?;
        Ok(())
    }

    fn calculation(&self, preset: &str) -> R<Review> {
        let config = config(preset);
        if self.preset.as_deref() == Some(preset) {
            if let Some(review) = self
                .review
                .as_ref()
                .filter(|review| review.compatible(&config))
            {
                return Ok(review.clone());
            }
        }
        Review::new(config)
    }
}

fn config(preset: &str) -> Configuration {
    let (symbol, timeframe) = match preset {
        ICP => ("ICP-USDT", "15m"),
        ZIL => ("ZIL-USDT", "15m"),
        MNT => ("MNT-USDT", "5m"),
        other => other.split_once('/').unwrap_or(("ICP-USDT", "15m")),
    };
    Configuration {
        symbol: symbol.into(),
        signal_timeframe: timeframe.into(),
        context_timeframes: CONTEXT.iter().map(|frame| (*frame).into()).collect(),
        ..Configuration::default()
    }
}

fn selection(input: Option<&Value>, saved: &Saved) -> R<String> {
    let previous = config(saved.preset.as_deref().unwrap_or(ICP));
    let input = input.unwrap_or(&Value::Null);
    let symbol = input["symbol"]
        .as_str()
        .unwrap_or(&previous.symbol)
        .trim()
        .to_ascii_uppercase();
    let timeframe = input["timeframe"]
        .as_str()
        .unwrap_or(&previous.signal_timeframe)
        .trim()
        .to_ascii_lowercase();
    let preset = match (symbol.as_str(), timeframe.as_str()) {
        ("ICP-USDT", "15m") => ICP.into(),
        ("MNT-USDT", "5m") => MNT.into(),
        ("ZIL-USDT", "15m") => ZIL.into(),
        _ => format!("{symbol}/{timeframe}"),
    };
    if preset.contains('/') && (symbol.contains('/') || timeframe.contains('/')) {
        return Err("Choose a valid BingX contract and signal timeframe".into());
    }
    Review::new(config(&preset))?;
    Ok(preset)
}

fn get(id: &str, url: String) -> Value {
    json!({"kind":"http.request", "id":id, "continuation":"paper_result",
        "method":"GET", "url":url, "max_response_bytes":16 * 1024})
}

fn wait(ms: u32) -> Value {
    json!({"kind":"runtime.wait", "id":"wait", "continuation":"paper_result", "milliseconds":ms})
}

fn response(result: &Value, id: &str) -> R<Value> {
    if result["id"] != id || result["outcome"] != "response" || result["status"] != 200 {
        return Err(format!(
            "BingX {id} read did not return a complete response"
        ));
    }
    let raw = result["body"].as_str().ok_or("Missing BingX response")?;
    serde_json::from_str(raw).map_err(|_| "Invalid BingX response".into())
}

fn resume(saved: &mut Saved, run: &mut Read, result: &Value) -> R<Option<Value>> {
    let request = match &run.step {
        Step::Clock => {
            run.clock = venue_time(&response(result, "clock")?)?;
            let frame = run.frame();
            let mut review = saved.calculation(&run.preset)?.lane(&frame)?;
            let rebuild = run.verifies_public_closes()
                && run.context_frame.is_none()
                && !saved.verified_close_history;
            if rebuild {
                review.clear_lane(&frame)?;
            }
            run.backfill = saved.preset.as_deref() != Some(&run.preset)
                || saved.interrupted
                || rebuild
                || review.needs_listing();
            let needs_listing = review.needs_listing()
                || (run.context_frame.is_none() && review.workspace_page(run.clock)?.is_some());
            let contract_url = review.contract_url();
            run.review = Some(review);
            if needs_listing {
                run.step = Step::Listing;
                get("listing", contract_url)
            } else {
                return run.next_history(saved);
            }
        }
        Step::Listing => {
            let review = run.review.as_mut().ok_or("Missing paper calculation")?;
            let changed = review.assess_listing(&response(result, "listing")?, run.clock)?;
            if changed && run.observing && run.context_frame.is_some() {
                return Err("Daily listing differs from active history".into());
            }
            if run.retry_short_page {
                if !changed {
                    return Err("Missing candles in the verified contract history".into());
                }
                run.backfill = true;
                run.latest.clear();
                run.history_reads = 0;
            }
            return run.next_history(saved);
        }
        Step::Page(page) => {
            let response = response(result, "history")?;
            let close_reference = run.close_reference.take();
            let max_retries = if run.context_frame.is_some() { 1 } else { 2 };
            if response["code"] == 100410 && run.retry < max_retries {
                run.retry += 1;
                run.step = Step::Wait;
                return Ok(Some(wait(5_000 * u32::from(run.retry))));
            }
            let review = run.review.as_ref().ok_or("Missing paper calculation")?;
            if !run.checked_short_page && Review::short_page(&response, page.limit) {
                run.checked_short_page = true;
                run.retry_short_page = true;
                run.step = Step::Listing;
                return Ok(Some(get("listing", review.contract_url())));
            }
            if run.verifies_close(page)?
                && !close_reference.is_some_and(|reference| {
                    reference.agrees_with(page, &response).unwrap_or(false)
                })
            {
                return run.retry_close(page.clone());
            }
            run.history_reads += 1;
            run.backfill |= page.limit > 1 || run.history_reads > 1;
            let review = run.review.as_mut().ok_or("Missing paper calculation")?;
            let latest = review.stage_workspace_page(run.clock, page, &response)?;
            if !latest.is_empty() {
                run.latest = latest;
            }
            if run.context_frame.is_some() {
                run.commit_context(saved)?;
                return Ok(None);
            }
            run.step = Step::Wait;
            wait(if run.retry > 0 {
                5_000
            } else {
                BINGX_PAGE_PACE_MS
            })
        }
        Step::CloseWait(page) => {
            if result["id"] != "wait" {
                return Err("Mismatched BingX close continuation".into());
            }
            run.read_close_minutes(page.clone())?
        }
        Step::CloseMinutes(page) => {
            let minutes = page.final_minutes()?;
            match response(result, "close-minutes")
                .and_then(|raw| CloseReference::from_minutes(&minutes, &raw))
            {
                Ok(reference) => run.close_reference = Some(reference),
                Err(_) => return run.retry_close(page.clone()),
            }
            run.step = Step::CloseNative(page.clone());
            wait(BINGX_PAGE_PACE_MS)
        }
        Step::CloseNative(page) => {
            if result["id"] != "wait" {
                return Err("Mismatched BingX verification pacing continuation".into());
            }
            run.read_history_page(page.clone())?
        }
        Step::Wait => {
            if result["id"] != "wait" {
                return Err("Mismatched paper review continuation".into());
            }
            return run.next_history(saved);
        }
        Step::Touch => {
            run.touch = response(result, "touch").ok();
            run.step = Step::Book;
            get(
                "book",
                run.review
                    .as_ref()
                    .ok_or("Missing paper calculation")?
                    .book_url(),
            )
        }
        Step::Book => {
            run.book = response(result, "book").ok();
            run.step = Step::QuoteClock;
            get("quote-clock", VENUE_CLOCK_URL.into())
        }
        Step::QuoteClock => {
            let quote_at = response(result, "quote-clock")
                .and_then(|raw| venue_time(&raw))
                .ok();
            let review = run.review.as_mut().ok_or("Missing paper calculation")?;
            let report = review.apply(
                run.clock,
                &BTreeMap::new(),
                run.book.as_ref().zip(quote_at),
                run.touch.as_ref(),
            )?;
            if !report.closed_series_ready {
                return Err("Required closed history is incomplete".into());
            }
            run.commit_lane(saved)?;
            if run.verifies_public_closes() {
                saved.verified_close_history = true;
            }
            if !run.latest.is_empty() {
                for signal in &mut run.latest {
                    let decision = classify_target(
                        signal,
                        run.backfill,
                        report.live_quote_ready,
                        report.quote_observed_ms,
                        run.book.as_ref(),
                    );
                    signal["paper_decision"] = json!(decision.unwrap_or("Eligible to simulate"));
                    if decision.is_none() {
                        let blocked = if run.generation.is_none() {
                            Some("Blocked: runner generation unavailable")
                        } else if saved.manual_trade.as_ref().is_some_and(|trade| {
                            trade.symbol == signal["symbol"] && !saved.recorded
                        }) {
                            Some("Blocked: prior paper order on this contract is under manual management")
                        } else {
                            None
                        };
                        if let Some(reason) = blocked {
                            signal["paper_decision"] = json!(reason);
                        } else if saved.trade.as_ref().is_none_or(|trade| {
                            trade.exit.is_some() && trade.signal != signal["id"]
                        }) {
                            saved.trade = Trade::plan(signal, report.quote_observed_ms.unwrap());
                            if saved.trade.is_none() {
                                signal["paper_decision"] =
                                    json!("Blocked: invalid entry, stop and target geometry");
                            }
                        }
                    }
                }
                saved.latest = std::mem::take(&mut run.latest);
                saved.historical = run.backfill;
            } else if saved.preset.as_deref() != Some(&run.preset) {
                saved.latest.clear();
            }
            saved.preset = Some(run.preset.clone());
            saved.interrupted = false;
            saved.report = json!({"history_reads":run.history_reads,
                "venue_time_ms":report.venue_time_ms, "quote_ready": report.live_quote_ready,
                "touch_ready": report.touch_coverage_ready,
                "cursor":report.frames.values().next().and_then(|f| f.last_open_ms)});
            return Ok(None);
        }
        Step::OrderBook => {
            run.book = Some(response(result, "order-book")?);
            run.step = Step::OrderClock;
            get("order-clock", VENUE_CLOCK_URL.into())
        }
        Step::OrderClock => {
            let clock = venue_time(&response(result, "order-clock")?)?;
            if run.generation.is_some() {
                saved
                    .trade
                    .as_mut()
                    .ok_or("Paper assignment ended")?
                    .observe(run.book.as_ref().ok_or("Missing order quote")?, clock, 1.0)?;
                saved.advance_revision()?;
            }
            return Ok(None);
        }
    };
    Ok(Some(request))
}

fn classify_target(
    signal: &Value,
    backfill: bool,
    quote_fresh: bool,
    quote_observed: Option<i64>,
    book: Option<&Value>,
) -> Option<&'static str> {
    if backfill {
        return Some("Historical only");
    }
    let Some(near) = signal["paper_target"]["near_boundary"].as_f64() else {
        return Some("Blocked: no eligible target");
    };
    if !quote_fresh
        || quote_observed
            .zip(signal["decision_ms"].as_i64())
            .is_none_or(|(quote, decision)| quote < decision)
    {
        return Some("Blocked: fresh post-reclaim quote required");
    }
    let ticker = book.map(|raw| &raw["data"]["book_ticker"]);
    let buy = signal["side"] == "BUY";
    let quote = ticker.and_then(|ticker| {
        super::number(&ticker[if buy { "ask_price" } else { "bid_price" }]).ok()
    });
    if !quote.is_some_and(|price| if buy { price < near } else { price > near }) {
        return Some("Blocked: quote reached target zone");
    }
    None
}

fn replay_tick() -> Value {
    json!({"kind":"runtime.yield","id":"replay","continuation":"paper_result"})
}

fn mock_response(id: &str, body: Value) -> Value {
    json!({"id":id,"outcome":"response","status":200,"body":body.to_string()})
}

fn quote(symbol: &str, time: i64, bid: f64, ask: f64) -> Value {
    json!({"code":0,"data":{"book_ticker":{
        "symbol":symbol,"time":time,"bid_price":bid,"ask_price":ask
    }}})
}

#[cfg(all(test, feature = "live-sweep"))]
pub(in crate::service) fn reply_to_live_fixture(mut read: Read, confirmation: bool) -> R<Value> {
    read.recorded_clock = Some(if confirmation {
        DEMO_CLOSE
    } else {
        DEMO_RECLAIM
    });
    public_fixture_reply(read)
}

#[cfg(test)]
fn public_fixture_reply(mut read: Read) -> R<Value> {
    if matches!(read.step, Step::CloseWait(_) | Step::CloseNative(_)) {
        return Ok(json!({"id":"wait"}));
    }
    if let Step::CloseMinutes(page) = &read.step {
        let minutes = page.final_minutes()?;
        read.step = Step::Page(page.clone());
        let native = response(&recorded_reply(&read)?, "history")?;
        let mut first = native["data"][0].clone();
        let close = first["close"].clone();
        first["time"] = json!(minutes.start_ms);
        let rows: Vec<_> = std::iter::once(first)
            .chain((1..minutes.limit).map(|offset| {
                json!({"time":minutes.start_ms + offset * 60_000,
                    "open":close,"high":close,"low":close,"close":close,"volume":0})
            }))
            .collect();
        return Ok(mock_response(
            "close-minutes",
            json!({"code":0,"data":rows}),
        ));
    }
    recorded_reply(&read)
}

fn recorded_reply(run: &Read) -> R<Value> {
    let clock = run.recorded_clock.ok_or("Missing replay clock")?;
    let reply = match &run.step {
        Step::Clock | Step::QuoteClock => mock_response(
            if matches!(run.step, Step::Clock) {
                "clock"
            } else {
                "quote-clock"
            },
            json!({"code":0,"data":{"serverTime":clock}}),
        ),
        // This is the coverage boundary in the recording.
        Step::Listing => mock_response(
            "listing",
            json!({"code":0,"data":[{"symbol":"ZIL-USDT","launchTime":DEMO_FIRST}]}),
        ),
        Step::Page(page) if page.timeframe == "15m" => {
            // The recording stores one newest-first candle per line. Slice the
            // bounded page before decoding it in the normal candle reader.
            let newest = page.end_ms - 900_000;
            if page.start_ms < DEMO_FIRST || newest > DEMO_LAST {
                return Err("Sample did not cover this candle range".into());
            }
            let lines = include_str!("../../tests/fixtures/ZIL-USDT-runtime-lanes.json")
                .split_once("\"signal\"")
                .and_then(|(_, signal)| signal.split_once('['))
                .ok_or("Missing ZIL signal recording")?
                .1;
            let rows = lines
                .trim_start()
                .lines()
                .skip(((DEMO_LAST - newest) / 900_000) as usize)
                .take(page.limit as usize)
                .map(|line| line.trim_end_matches(','))
                .collect::<Vec<_>>()
                .join(",");
            json!({"id":"history","outcome":"response","status":200,
                "body":format!("{{\"code\":0,\"data\":[{rows}]}}")})
        }
        Step::Page(_) => mock_response("history", json!({"code":100500,"data":[]})),
        Step::Wait => json!({"id":"wait"}),
        Step::Book => mock_response("book", quote("ZIL-USDT", clock, 0.000797, 0.000798)),
        _ => return Err("Sample did not cover this observation".into()),
    };
    Ok(reply)
}

#[cfg(test)]
fn recorded_order(trade: &mut Trade) -> R<()> {
    let (bid, ask, liquidity) = if trade.filled == 0.0 {
        (0.000796, 0.000797, 0.4)
    } else if trade.filled < 1.0 {
        (0.000795, 0.000796, 0.6)
    } else {
        (0.000825, 0.000826, 1.0)
    };
    let clock = trade.observed_ms + 1_000;
    trade.observe(&quote("ZIL-USDT", clock, bid, ask), clock, liquidity)
}

#[cfg(test)]
fn view(saved: &Saved, reading: bool, error: Option<&str>, known: bool) -> Value {
    let status = if reading {
        "Reading closed BingX candles".into()
    } else if let Some(error) = error {
        format!("Paper review unavailable. {error}")
    } else if let Some(preset) = saved.preset.as_deref() {
        let config = config(preset);
        let ready = saved.review.is_some() && saved.report.is_object() && !saved.interrupted;
        let status = if ready {
            "Closed history ready at last review"
        } else {
            "Signal history pending"
        };
        format!("{} · {} · {status}", config.symbol, config.signal_timeframe)
    } else {
        "Choose a market or load the recorded ZIL 15m demo".into()
    };
    let mut details = if saved.report.is_object() {
        format!("Closed candle open (UTC ms): {}\nHistory pages: {}\nAt review: quote {} · closed-minute coverage {}",
            saved.report["cursor"], saved.report["history_reads"],
            if saved.report["quote_ready"] == true { "fresh" } else { "unavailable or stale" },
            if saved.report["touch_ready"] == true { "ready" } else { "incomplete" })
    } else {
        "Confirmed sweeps and reclaims · JackV rev46".into()
    };
    if let Some(preset) = saved.preset.as_deref().filter(|_| !reading) {
        if let Some(review) = saved
            .review
            .as_ref()
            .filter(|review| review.compatible(&config(preset)))
        {
            let clock = review.latest_venue_time().unwrap_or(0);
            for tf in CONTEXT {
                let status = if let Some(error) = saved.context_errors.get(tf) {
                    error.as_str()
                } else if review.frame_is_current(tf, clock) {
                    "Ready"
                } else {
                    "Pending"
                };
                details.push_str(&format!("\n{} context: {status}", tf.to_uppercase()));
            }
        }
    }
    let rows: Vec<_> = saved
        .latest
        .iter()
        .map(|s| {
            let evidence = if saved.historical {
                "Historical"
            } else {
                "Observed"
            };
            let side = s["side"].as_str().unwrap_or("");
            let target = s["paper_target"]["price"]
                .as_f64()
                .map_or_else(|| "—".into(), |price| price.to_string());
            let decision = s["paper_decision"].as_str().unwrap_or("Historical only");
            json!([
                format!("{evidence} {side}"),
                s["trigger_open_ms"].to_string(),
                s["zone"]["line"].to_string(),
                s["reclaim_close"].to_string(),
                s["marker"].to_string(),
                format!("{target} · {decision}")
            ])
        })
        .collect();
    let mut message = status;
    if let Some(trade) = &saved.trade {
        message.push_str(&format!(
            "\n{} {} · {}",
            trade.symbol,
            trade.timeframe,
            trade.status()
        ));
        message.push_str(&format!(
            "\n{} plan  ·  Entry {}  ·  SL {}  ·  TP {}",
            if trade.buy { "BUY" } else { "SELL" },
            trade.entry,
            trade.stop,
            trade.target
        ));
        if let Some(fill) = trade.average_entry {
            message.push_str(&format!(
                "\nSimulated entry fill: {fill:.8}  ·  {}/1 unit",
                trade.filled
            ));
        }
        if let Some(exit) = &trade.exit {
            message.push_str(&format!(
                "\nClosed by {}  ·  Simulated exit fill: {:.8}",
                exit.reason, exit.price
            ));
        }
        details.push_str(&format!(
            "\n\nSignal: sweep beyond {} followed by the first closed reclaim of {}.\nSweep candle: {} UTC ms · Reclaim candle: {} UTC ms.\nStop at the sweep extreme. Fixed target at the opposite unswept {} zone.",
            trade.far_boundary, trade.line, trade.sweep_ms, trade.reclaim_ms, trade.timeframe
        ));
    }
    if let Some(trade) = &saved.manual_trade {
        message.push_str(&format!(
            "\nPrevious {} {} · Manual management · {} filled out of 1",
            trade.symbol, trade.timeframe, trade.filled
        ));
        details.push_str(&format!(
            "\nPrevious assignment · {} · Entry {} · Last fill {} · SL {} · TP {}. This paper order and position are frozen.",
            trade.status(), trade.entry, trade.average_entry.map_or_else(|| "—".into(), |price| price.to_string()), trade.stop, trade.target
        ));
    }
    if !known {
        message.push_str("\nOrder changes paused · Runner generation unavailable");
    }
    if let Some(reason) = saved
        .latest
        .last()
        .and_then(|signal| signal["paper_decision"].as_str())
        .filter(|reason| reason.starts_with("Blocked:"))
    {
        message.push_str(&format!("\n{reason}"));
    }
    if saved.context_errors.contains_key("1d") {
        message.push_str("\n1D context unavailable · Signal timeframe operates independently");
    }
    let mut buttons = Vec::new();
    if known {
        match saved.trade.as_ref() {
            Some(trade) if !trade.placed => buttons.push(json!({"id":"place_paper","label":"Place paper order","settings":false})),
            Some(trade) if trade.exit.is_none() && !saved.recorded => buttons.push(json!({
                "id":"refresh_paper_order","label":"Refresh paper order","host":"workspace.authorize","settings":false
            })),
            _ => {}
        }
    }
    if saved.recorded
        && (saved.report["cursor"] == DEMO_RECLAIM - 900_000
            || (known
                && saved
                    .trade
                    .as_ref()
                    .is_some_and(|trade| trade.placed && trade.exit.is_none())))
    {
        buttons.push(json!({"id":"demo_next","label":"Replay next observation","settings":false}));
    }
    buttons.push(json!({"id":"demo","label":"Load recorded ZIL 15m demo","settings":false}));
    buttons.push(json!({"id":"review_market","label":"Review selected market","host":"workspace.authorize","settings":true}));
    let config = config(saved.preset.as_deref().unwrap_or(ICP));
    let mut fields = vec![
        json!({"id":"symbol","type":"text","label":"BingX contract","value":config.symbol}),
        json!({"id":"timeframe","type":"text","label":"Signal timeframe (5m, 15m, 30m)","value":config.signal_timeframe}),
    ];
    if saved.preset.is_some() {
        fields.push(json!({"id":"context_timeframe","type":"text","label":"Context timeframe (4h, 1d, 1w)","value":"1d"}));
        buttons.push(if saved.recorded {
            json!({"id":"context","label":"Refresh context","settings":true})
        } else {
            json!({"id":"context","label":"Refresh context","host":"workspace.authorize","settings":true})
        });
    }
    let source = if saved.recorded {
        "Recorded BingX candles and simulated quotes"
    } else {
        "Public market data"
    };
    json!({"title":"Jack Ventura Paper","summary":format!("Simulation only · {source}"),"message":message,"details":details,"fields":fields,
        "actions":buttons,"columns":["Signal","Candle open (UTC ms)","Zone line","Reclaim close","Marker","Fixed paper target"],
        "rows":rows,"access":market_access()})
}

#[cfg(test)]
fn run(raw: &[u8]) -> R<PackageOutput> {
    if raw.len() > INPUT_LIMIT {
        return Err("Paper invocation exceeds its bound".into());
    }
    let input: Invocation = serde_json::from_slice(raw).map_err(|_| "Invalid paper invocation")?;
    if input.api_version != 2
        || input.schema_version != 1
        || input.plugin_id != ID
        || input.host_method != "workspace"
    {
        return Err("Paper review requires its own Capsule workspace".into());
    }
    let mut saved: Saved = input
        .state
        .map(|raw| serde_json::from_str(raw.get()))
        .transpose()
        .map_err(|_| "Invalid paper checkpoint")?
        .unwrap_or_default();
    let mut reading = None;
    let mut failure = None;
    let generation = input.execution.as_ref().and_then(super::runner_generation);
    let current_generation = generation.map(str::to_owned);
    let action = input.action.as_str();
    if action != "paper_result" && generation.is_some() && saved.generation != current_generation {
        saved.detach()?;
        saved.generation = current_generation.clone();
    }
    let requests = match action {
        "open" => Vec::new(),
        "place_paper" => {
            if generation.is_none() {
                return Err("Runner generation unavailable; paper order is read-only".into());
            }
            let trade = saved.trade.as_mut().ok_or("No confirmed paper plan")?;
            if !trade.placed {
                if !saved.recorded
                    && input.observed_at_ms > trade.observed_ms.saturating_add(60_000)
                {
                    return Err("Paper plan quote expired; review the next confirmed signal".into());
                }
                trade.placed = true;
                saved.advance_revision()?;
            }
            Vec::new()
        }
        "demo_next"
            if saved.recorded
                && saved
                    .trade
                    .as_ref()
                    .is_some_and(|trade| trade.placed && trade.exit.is_none()) =>
        {
            if generation.is_none() {
                return Err("Runner generation unavailable; paper order is read-only".into());
            }
            recorded_order(saved.trade.as_mut().unwrap())?;
            saved.advance_revision()?;
            Vec::new()
        }
        "review_market" | "context" | "demo" | "demo_next" | "refresh_paper_order" => {
            let frame = if action == "context" {
                let frame = input
                    .settings
                    .as_ref()
                    .and_then(|settings| settings["context_timeframe"].as_str())
                    .unwrap_or("1d");
                if !CONTEXT.contains(&frame) {
                    return Err("Choose 4h, 1d or 1w for context".into());
                }
                Some(frame.to_owned())
            } else {
                None
            };
            let preset = match action {
                "review_market" => {
                    let preset = selection(input.settings.as_ref(), &saved)?;
                    saved.select(&preset, false)?;
                    preset
                }
                "demo" => {
                    saved.select(ZIL, true)?;
                    if saved.report["cursor"]
                        .as_i64()
                        .is_some_and(|cursor| cursor >= DEMO_RECLAIM)
                    {
                        saved.detach()?;
                        saved.review = None;
                        saved.trade = None;
                        saved.latest.clear();
                        saved.report = Value::Null;
                    }
                    ZIL.into()
                }
                _ => saved.preset.clone().ok_or("Choose a signal market first")?,
            };
            let mut work = Read::begin(&saved, preset, frame, current_generation.clone());
            let request = if action == "refresh_paper_order" {
                if saved.recorded
                    || !saved
                        .trade
                        .as_ref()
                        .is_some_and(|trade| trade.placed && trade.exit.is_none())
                {
                    return Err("No active paper order to refresh".into());
                }
                work.step = Step::OrderBook;
                get("order-book", saved.calculation(&work.preset)?.book_url())
            } else if saved.recorded {
                work.recorded_clock = Some(match action {
                    "demo" => DEMO_RECLAIM,
                    "demo_next" if saved.report["cursor"] == DEMO_RECLAIM - 900_000 => DEMO_CLOSE,
                    "context" => saved
                        .review
                        .as_ref()
                        .and_then(Review::latest_venue_time)
                        .unwrap_or(DEMO_RECLAIM),
                    _ => return Err("No next observation in this recorded assignment".into()),
                });
                replay_tick()
            } else {
                if action == "demo_next" {
                    return Err("Load the recording before replay".into());
                }
                get("clock", VENUE_CLOCK_URL.into())
            };
            reading = Some(work);
            vec![request]
        }
        "paper_result" => {
            let mut work: Read =
                serde_json::from_str(input.context.ok_or("Missing paper continuation")?.get())
                    .map_err(|_| "Invalid paper continuation")?;
            if work.base_revision != saved.revision || work.generation != current_generation {
                return Err("The paper assignment changed before this continuation".into());
            }
            let result = input.result.as_ref().ok_or("Missing paper read result")?;
            let recorded = work.recorded_clock.is_some();
            let mock;
            let result = if recorded {
                if result["id"] != "replay" {
                    return Err("Mismatched recorded continuation".into());
                }
                mock = recorded_reply(&work)?;
                &mock
            } else {
                result
            };
            match resume(&mut saved, &mut work, result) {
                Ok(Some(request)) => {
                    reading = Some(work);
                    vec![if recorded { replay_tick() } else { request }]
                }
                Ok(None) => {
                    if recorded && work.context_frame.is_none() {
                        saved
                            .context_errors
                            .insert("1d".into(), "Unavailable in recording".into());
                    }
                    Vec::new()
                }
                Err(error) => {
                    if let Some(frame) = work.context_frame {
                        saved.context_errors.insert(frame, error);
                        saved.advance_revision()?;
                    } else {
                        if !matches!(work.step, Step::OrderBook | Step::OrderClock) {
                            saved.interrupted = true;
                            saved.advance_revision()?;
                        }
                        failure = Some(error);
                    }
                    Vec::new()
                }
            }
        }
        _ => return Err("Action unavailable in the paper workspace".into()),
    };
    let state = to_raw_value(&saved).map_err(|_| "Invalid paper checkpoint")?;
    let context = to_raw_value(&reading).map_err(|_| "Invalid paper continuation")?;
    if state.get().len() > 32 * 1024 || context.get().len() > 16 * 1024 {
        return Err("Paper checkpoint exceeds its workspace bound".into());
    }
    Ok(PackageOutput {
        state,
        context,
        view: view(
            &saved,
            reading.is_some(),
            failure.as_deref(),
            generation.is_some(),
        ),
        requests,
    })
}

#[cfg(test)]
pub(crate) fn evaluate(raw: &[u8]) -> Vec<u8> {
    let envelope = match run(raw) {
        Ok(output) => PackageEnvelope {
            schema_version: 1,
            status: "executed",
            result: Some(output),
            error_code: None,
            error_message: None,
        },
        Err(error) => PackageEnvelope {
            schema_version: 1,
            status: "rejected",
            result: None,
            error_code: Some("invalid_args"),
            error_message: Some(error),
        },
    };
    serde_json::to_vec(&envelope).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(action: &str, previous: &Value, result: Value) -> Value {
        let market = matches!(action, ICP | MNT | ZIL).then(|| config(action));
        json!({"schema_version":1,"api_version":2,"plugin_id":ID,"host_method":"workspace",
            "action":if market.is_some() {"review_market"} else {action},
            "settings":market.map(|m|json!({"symbol":m.symbol,"timeframe":m.signal_timeframe})),
            "observed_at_ms":1796040000000_i64,"state":previous["state"],
            "context":previous["context"],"result":result})
    }

    fn invocation(action: &str, previous: &Value, result: Value) -> Value {
        let envelope: Value = serde_json::from_slice(&evaluate(
            &serde_json::to_vec(&input(action, previous, result)).unwrap(),
        ))
        .unwrap();
        assert_eq!(envelope["status"], "executed", "{envelope}");
        envelope["result"].clone()
    }

    fn read(id: &str, body: Value) -> Value {
        json!({"id":id,"outcome":"response","status":200,"body":body.to_string()})
    }

    #[cfg(not(any(
        feature = "live-first-sweep-mock",
        feature = "live-first-sweep-v2-sandbox"
    )))]
    #[test]
    fn workspace_streams_public_reads_and_commits_only_the_complete_review() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/ICP-USDT-15m.json")).unwrap();
        let bars = fixture["candles"].as_array().unwrap();
        let end = fixture["metadata"]["end_ms"].as_i64().unwrap();
        let initial = invocation("open", &Value::Null, Value::Null);
        assert!(initial["requests"].as_array().unwrap().is_empty());

        let mut output = invocation(ICP, &initial, Value::Null);
        let checkpoint = output["state"].clone();
        let mut reads = 0;
        while let Some(request) = output["requests"].as_array().unwrap().first() {
            let id = request["id"].as_str().unwrap();
            let reply = if id == "wait" {
                assert_eq!(request["kind"], "runtime.wait");
                json!({"id":"wait"})
            } else {
                assert_eq!(request["kind"], "http.request");
                assert_eq!(request["method"], "GET");
                assert!(request["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("https://open-api.bingx.com/"));
                for field in ["credential", "auth", "body"] {
                    assert!(request.get(field).is_none());
                }
                match id {
                    "clock" | "quote-clock" => {
                        read(id, json!({"code":0,"data":{"serverTime":end}}))
                    }
                    "listing" => read(
                        id,
                        json!({"code":0,"data":[{"symbol":"ICP-USDT","launchTime":1635350400000_i64}]}),
                    ),
                    "history" => {
                        reads += 1;
                        let begin = (reads - 1) * 48;
                        let rows: Vec<_> = bars[begin..begin+48].iter().map(|b| {
                            json!({"time":b[0],"open":b[1],"high":b[2],"low":b[3],"close":b[4],"volume":b[5]})
                        }).collect();
                        if reads == 2 {
                            let failed = invocation(
                                "paper_result",
                                &output,
                                read(id, json!({"code":100500,"data":[]})),
                            );
                            assert_eq!(failed["state"]["review"], checkpoint["review"]);
                            assert_eq!(failed["state"]["report"], checkpoint["report"]);
                            assert!(failed["view"]["message"]
                                .as_str()
                                .unwrap()
                                .contains("unavailable"));
                        }
                        read(id, json!({"code":0,"data":rows}))
                    }
                    "book" => read(
                        id,
                        json!({"code":0,"data":{"book_ticker":{
                            "symbol":"ICP-USDT","bid_price":"1.939","ask_price":"1.94","time":end
                        }}}),
                    ),
                    other => panic!("Unexpected request {other}"),
                }
            };
            assert_eq!(output["state"], checkpoint);
            output = invocation("paper_result", &output, reply);
        }
        assert_eq!(reads, 15);
        assert_eq!(output["state"]["report"]["cursor"], end - 900_000);
        assert_eq!(output["state"]["report"]["quote_ready"], true);
        assert_eq!(output["state"]["historical"], true);
        assert_eq!(
            output["state"]["latest"][0]["id"].as_str().unwrap().len(),
            64
        );
        let config = config(ICP);
        let restored: Review = serde_json::from_value(output["state"]["review"].clone()).unwrap();
        assert!(restored.compatible(&config));
        assert!(restored
            .lane("15m")
            .unwrap()
            .workspace_page(end)
            .unwrap()
            .is_none());
        let opened = invocation("open", &output, Value::Null);
        assert_eq!(output["state"], opened["state"]);
        for blocked in [
            "start",
            "cycle",
            "place_entry",
            "cancel_entry",
            "service_result",
        ] {
            let reply: Value = serde_json::from_slice(&evaluate(
                &serde_json::to_vec(&input(blocked, &opened, Value::Null)).unwrap(),
            ))
            .unwrap();
            assert_eq!(reply["status"], "rejected");
        }
    }

    fn with_runner(action: &str, previous: &Value, reply: Value, runner: Option<&str>) -> Value {
        let mut input = input(action, previous, reply);
        input["execution"] = json!({"runner_generation":runner});
        serde_json::from_slice(&evaluate(&serde_json::to_vec(&input).unwrap())).unwrap()
    }

    fn replay(action: &str, previous: &Value, runner: &str) -> Value {
        let response = |action, previous: &Value, reply| {
            let result = with_runner(action, previous, reply, Some(runner));
            assert_eq!(result["status"], "executed", "{result}");
            result["result"].clone()
        };
        let mut result = response(action, previous, Value::Null);
        while let Some(request) = result["requests"].as_array().unwrap().first() {
            assert_eq!(request["kind"], "runtime.yield");
            result = response("paper_result", &result, json!({"id":"replay"}));
        }
        result
    }

    #[test]
    fn recorded_cycle_calculates_the_signal_and_fixed_target_then_fills_and_closes() {
        let runner = "a".repeat(64);
        let warm = replay("demo", &Value::Null, &runner);
        assert_eq!(warm["state"]["report"]["cursor"], DEMO_RECLAIM - 900_000);
        assert!(warm["state"]["context_errors"]["1d"].is_string());
        assert!(warm["state"]["trade"].is_null());
        let plan = replay("demo_next", &warm, &runner);
        let trade = &plan["state"]["trade"];
        assert_eq!(
            trade["reclaim_ms"], DEMO_RECLAIM,
            "{}",
            plan["state"]["latest"]
        );
        assert_eq!(trade["entry"], 0.000798);
        assert_eq!(trade["stop"], 0.000789);
        assert_eq!(trade["target"], 0.000824);
        let placed = replay("place_paper", &plan, &runner);
        assert_eq!(
            replay("place_paper", &placed, &runner)["state"],
            placed["state"]
        );
        let partial = replay("demo_next", &placed, &runner);
        assert_eq!(partial["state"]["trade"]["filled"], 0.4);
        let filled = replay("demo_next", &partial, &runner);
        assert_eq!(filled["state"]["trade"]["filled"], 1.0);
        assert_ne!(filled["state"]["trade"]["average_entry"], trade["entry"]);
        let closed = replay("demo_next", &filled, &runner);
        assert_eq!(closed["state"]["trade"]["exit"]["reason"], "TP");
        assert_eq!(closed["state"]["trade"]["target"], trade["target"]);
        assert_ne!(closed["state"]["trade"]["exit"]["price"], trade["target"]);
    }

    #[test]
    fn partial_paper_order_is_frozen_on_restart_and_market_change() {
        let old = "a".repeat(64);
        let new = "b".repeat(64);
        let warm = replay("demo", &Value::Null, &old);
        let plan = replay("demo_next", &warm, &old);
        let placed = replay("place_paper", &plan, &old);
        let partial = replay("demo_next", &placed, &old);
        let old_trade = &partial["state"]["trade"];
        let reopened = replay("open", &partial, &old);
        assert_eq!(reopened["state"], partial["state"]);
        let missing = with_runner("demo_next", &reopened, Value::Null, None);
        assert_eq!(missing["status"], "rejected");
        let restarted = replay("open", &reopened, &new);
        assert_eq!(restarted["state"]["manual_trade"], *old_trade);
        assert_eq!(restarted["state"]["review"], partial["state"]["review"]);
        assert!(restarted["state"]["trade"].is_null());
        let changed = with_runner(ICP, &partial, Value::Null, Some(&old));
        assert_eq!(changed["result"]["state"]["manual_trade"], *old_trade);
        assert!(changed["result"]["state"]["trade"].is_null());
        let mut public = partial.clone();
        public["state"]["recorded"] = json!(false);
        let pending = with_runner("refresh_paper_order", &public, Value::Null, Some(&old));
        assert_eq!(pending["result"]["requests"][0]["id"], "order-book");
        let time = DEMO_CLOSE + 10_000;
        let ready = with_runner(
            "paper_result",
            &pending["result"],
            mock_response("order-book", quote("ZIL-USDT", time, 0.000795, 0.000796)),
            Some(&old),
        );
        assert_eq!(ready["result"]["requests"][0]["id"], "order-clock");
        let old_reply = mock_response("order-clock", json!({"code":0,"data":{"serverTime":time}}));
        let in_assignment = with_runner(
            "paper_result",
            &ready["result"],
            old_reply.clone(),
            Some(&old),
        );
        assert_eq!(in_assignment["result"]["state"]["trade"]["filled"], 1.0);
        let mut delayed = ready["result"].clone();
        delayed["state"] = restarted["state"].clone();
        let late = with_runner("paper_result", &delayed, old_reply, Some(&new));
        assert_eq!(late["status"], "rejected");
    }

    #[test]
    fn zil_fourth_daily_page_rechecks_listing_without_entering_signal_lane() {
        let data: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/ZIL-USDT-runtime-lanes.json"
        ))
        .unwrap();
        let dataset = |name: &str| data[name]["data"].as_array().unwrap();
        let clock = dataset("signal")
            .iter()
            .map(|row| row["time"].as_i64().unwrap())
            .max()
            .unwrap()
            + 900_000;
        let old_epoch = dataset("daily-prefix")
            .iter()
            .map(|row| row["time"].as_i64().unwrap())
            .min()
            .unwrap();
        let old_listing = json!({"code":0,"data":[{"symbol":"ZIL-USDT","launchTime":old_epoch}]});
        let close_of_prefix = 1_769_040_000_000_i64;
        let mut checkpoint = Review::new(config(ZIL)).unwrap();
        checkpoint.assess_listing(&old_listing, clock).unwrap();
        let response_for = |name: &str, page: &CandlePage| {
            let rows: Vec<_> = dataset(name)
                .iter()
                .filter(|row| (page.start_ms..page.end_ms).contains(&row["time"].as_i64().unwrap()))
                .collect();
            json!({"code":0,"data":rows})
        };
        let mut daily = checkpoint.lane("1d").unwrap();
        for _ in 0..3 {
            let page = daily.workspace_page(clock).unwrap().unwrap();
            assert_eq!(page.limit, 96);
            daily
                .stage_workspace_page(clock, &page, &response_for("daily-prefix", &page))
                .unwrap();
        }
        let fourth = daily.workspace_page(clock).unwrap().unwrap();
        assert_eq!(fourth.start_ms, close_of_prefix);
        assert_eq!(fourth.limit, 96);
        assert_eq!(dataset("daily-short").len(), 76);
        checkpoint.merge_lane(daily, clock).unwrap();
        let original = json!({"state":Saved {preset:Some(ZIL.into()), review:Some(checkpoint), ..Saved::default()}});
        let mut step = invocation("context", &original, Value::Null);
        step = invocation(
            "paper_result",
            &step,
            read("clock", json!({"code":0,"data":{"serverTime":clock}})),
        );
        assert_eq!(step["context"]["step"]["Page"]["start_ms"], close_of_prefix);
        let short = invocation(
            "paper_result",
            &step,
            read("history", data["daily-short"].clone()),
        );
        assert_eq!(short["requests"][0]["id"], "listing");
        assert_eq!(short["state"]["review"], original["state"]["review"]);
        let rebased = invocation(
            "paper_result",
            &short,
            read("listing", data["contract"].clone()),
        );
        let page: CandlePage =
            serde_json::from_value(rebased["context"]["step"]["Page"].clone()).unwrap();
        let launch = data["contract"]["data"][0]["launchTime"].as_i64().unwrap();
        assert!(page.start_ms >= launch);
        assert!(page.start_ms - launch < 86_400_000);
        let finished = invocation(
            "paper_result",
            &rebased,
            read("history", response_for("daily-relisted", &page)),
        );
        assert!(finished["requests"].as_array().unwrap().is_empty());
        assert_eq!(finished["state"]["review"]["listing_ms"], launch);
        assert_eq!(
            finished["state"]["review"]["frames"]["1d"]["calculation"]["last_open"],
            page.end_ms - 86_400_000
        );

        // A post-listing daily hole remains a daily failure. Interleave the
        // signal action from that very checkpoint, without any daily HTTP.
        let mut context = invocation("context", &finished, Value::Null);
        context = invocation(
            "paper_result",
            &context,
            read("clock", json!({"code":0,"data":{"serverTime":clock}})),
        );
        context = invocation(
            "paper_result",
            &context,
            read("history", json!({"code":0,"data":[]})),
        );
        context = invocation(
            "paper_result",
            &context,
            read("listing", data["contract"].clone()),
        );
        assert!(context["state"]["context_errors"]["1d"].is_string());
        assert_eq!(context["state"]["review"], finished["state"]["review"]);
        let mut signal = invocation(ZIL, &context, Value::Null);
        let mut history_reads = 0;
        while let Some(request) = signal["requests"].as_array().unwrap().first() {
            let id = request["id"].as_str().unwrap();
            let reply = match id {
                "clock" | "quote-clock" => read(id, json!({"code":0,"data":{"serverTime":clock}})),
                "listing" => read(id, data["contract"].clone()),
                "wait" => json!({"id":"wait"}),
                "book" => read(
                    id,
                    json!({"code":0,"data":{"book_ticker":{
                        "symbol":"ZIL-USDT","bid_price":"0.000819","ask_price":"0.000820","time":clock
                    }}}),
                ),
                "history" => {
                    let page: CandlePage =
                        serde_json::from_value(signal["context"]["step"]["Page"].clone()).unwrap();
                    assert_eq!(page.timeframe, "15m");
                    history_reads += 1;
                    read(id, response_for("signal", &page))
                }
                other => panic!("Unexpected request {other}"),
            };
            signal = invocation("paper_result", &signal, reply);
        }
        assert_eq!(history_reads, 15);
        assert_eq!(signal["state"]["report"]["cursor"], clock - 900_000);
        assert_eq!(signal["state"]["historical"], true);
        assert!(signal["state"]["context_errors"]["1d"].is_string());
        assert_eq!(
            signal["state"]["review"]["frames"]["1d"],
            context["state"]["review"]["frames"]["1d"]
        );

        let next = invocation(ZIL, &signal, Value::Null);
        let same_bar = invocation(
            "paper_result",
            &next,
            read("clock", json!({"code":0,"data":{"serverTime":clock}})),
        );
        assert_eq!(same_bar["requests"][0]["id"], "book");
        let later = clock + 900_000;
        let next_bar = invocation(
            "paper_result",
            &next,
            read("clock", json!({"code":0,"data":{"serverTime":later}})),
        );
        let next_bar = invocation(
            "paper_result",
            &next_bar,
            read("listing", data["contract"].clone()),
        );
        assert_eq!(next_bar["context"]["step"]["Page"]["limit"], 1);
        let gap = invocation(
            "paper_result",
            &next_bar,
            read("history", json!({"code":0,"data":[]})),
        );
        let gap = invocation(
            "paper_result",
            &gap,
            read("listing", data["contract"].clone()),
        );
        assert_eq!(gap["state"]["review"], signal["state"]["review"]);
        assert_eq!(gap["state"]["interrupted"], true);
        assert!(gap["requests"].as_array().unwrap().is_empty());
    }
}
