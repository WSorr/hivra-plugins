//! Offline trading-runner candidate. The same workspace ABI and persistence
//! boundary apply to every generated exchange request.
use super::first_sweep::{Crossing, Ladder, Leg, Managed, Quote, Status};
use super::{
    access, hash, number, runner_generation, service_response, text, uri, Checkpoint, Invocation,
    PackageOutput, CONTRACT, ENTRY_BOOK, OPEN, ORDER, POSITIONS, R,
};
use crate::paper::{
    CandlePage, Configuration, EntryZone, Review, LADDER_TARGET_FRAMES, VENUE_CLOCK_URL,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::to_raw_value, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MOCK: &str = "https://bingx-mock.invalid";
pub(super) const START: &str = "start_first_sweep";
const CYCLE: &str = "first_sweep_cycle";
const RESULT: &str = "first_sweep_result";
const BATCH: &str = "/openApi/swap/v2/trade/batchOrders";

#[derive(Serialize, Deserialize)]
pub(super) struct Runner {
    review: Review,
    generation: Option<String>,
    watched: Option<(EntryZone, Crossing)>,
    consumed: BTreeSet<(i64, bool)>,
    managed: Option<Managed>,
    note: String,
    target_index: usize,
    last_closed: Option<String>,
    context_errors: BTreeMap<String, String>,
    #[serde(default)]
    pending_id: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Selector {
    Entry(usize),
    Stop(usize),
    Take(usize),
}

#[derive(Clone, Serialize, Deserialize)]
struct Candidate {
    zone: EntryZone,
    target: crate::paper::PaperTarget,
    quote: Quote,
}

#[derive(Clone, Serialize, Deserialize)]
enum Step {
    Clock,
    Book(i64),
    Listing(i64),
    History(i64, CandlePage),
    CheckPosition(Candidate),
    CheckOrders(Candidate),
    CheckMode(Candidate),
    AccountUid(Candidate),
    Balance(Candidate),
    Leverage(Candidate, f64),
    Recheck(Candidate, crate::AccountSnapshot),
    Batch,
    Exact(Selector),
    Position,
    Protect(Selector),
    Cancel(Selector),
}

#[derive(Serialize, Deserialize)]
struct Pending {
    generation: String,
    revision: u64,
    request_id: String,
    step: Step,
}

pub(super) fn schedule() -> Value {
    json!({"version":2,"action":CYCLE,"interval_seconds":5,"access":permissions(),
        "description":"First Sweep — confirm 4H zones, then monitor fresh public quotes. Signed requests are addressed to the offline exchange mock."})
}

fn permissions() -> Value {
    let mut access = access(true);
    for rule in access["network"].as_array_mut().unwrap() {
        rule["origin"] = json!(MOCK);
        if rule["credential"].is_string() {
            rule["methods"] = json!(["GET", "POST", "DELETE"]);
        }
    }
    access
}

fn io(path: &str, method: &str, fields: &[(&str, String)], signed: bool, now: i64) -> Value {
    let mut query: BTreeMap<String, String> = fields
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    if signed {
        query.insert("timestamp".into(), now.to_string());
    }
    let url = uri(MOCK, path, &query);
    let mut request = json!({"kind":"http.request","method":method,"url":url,"max_response_bytes":16*1024,
        "id":hash(&json!([url,method,now]))[..24],"continuation":RESULT});
    if signed {
        request["credential"] = json!("default");
        request["auth"] = json!({"headers":{"X-BX-APIKEY":{"field":"api_key"}},
            "hmac_query":{"parameter":"signature","field":"secret_key"}});
    }
    request
}

fn response(result: &Value) -> R<Value> {
    let p = service_response(result)?;
    if p["code"] != 0 {
        return Err("The mock returned a service error".into());
    }
    Ok(p["data"].clone())
}

fn key(zone: &EntryZone) -> (i64, bool) {
    (zone.origin_ms, zone.buy)
}

impl Runner {
    fn new(c: &Checkpoint, generation: Option<&str>) -> R<Self> {
        let config = Configuration {
            symbol: c.engine.settings.symbol.clone(),
            detection_length: c.engine.settings.detection_length,
            margin: c.engine.settings.margin,
            ..Configuration::default()
        };
        let mut review = Review::new(config)?;
        review.enable_ladder_target_frames();
        Ok(Self {
            review,
            generation: generation.map(str::to_owned),
            watched: None,
            consumed: BTreeSet::new(),
            managed: None,
            note: "Waiting for confirmed 4H history and a fresh outside quote.".into(),
            target_index: 0,
            last_closed: None,
            context_errors: BTreeMap::new(),
            pending_id: None,
        })
    }

    pub(super) fn has_open_authority(&self) -> bool {
        self.managed.as_ref().is_some_and(|run| {
            run.ladder
                .legs
                .iter()
                .any(|leg| leg.status != Status::Planned)
        })
    }

    fn history(&mut self, clock: i64, symbol: &str) -> R<Option<(Step, Value)>> {
        if self.review.needs_listing() {
            return Ok(Some((
                Step::Listing(clock),
                io(CONTRACT, "GET", &[("symbol", symbol.into())], false, clock),
            )));
        }
        let frames: Vec<_> = if self.review.frame_is_current("4h", clock) {
            let frame = LADDER_TARGET_FRAMES[self.target_index % LADDER_TARGET_FRAMES.len()];
            self.target_index = (self.target_index + 1) % LADDER_TARGET_FRAMES.len();
            vec![frame]
        } else {
            vec!["4h"]
        };
        for frame in frames {
            let lane = self.review.lane(frame)?;
            if let Some(page) = lane.workspace_page(clock)? {
                if (page.end_ms..page.end_ms + 15_000).contains(&clock) {
                    continue;
                }
                // Keep the quote tick bounded. Injected historical responses use the
                // same native candle page parser and incremental snapshot storage.
                let request = io(
                    super::CANDLES,
                    "GET",
                    &[
                        ("symbol", symbol.into()),
                        ("interval", frame.into()),
                        ("startTime", page.start_ms.to_string()),
                        ("endTime", page.end_ms.to_string()),
                        ("limit", page.limit.to_string()),
                    ],
                    false,
                    clock,
                );
                return Ok(Some((Step::History(clock, page), request)));
            }
        }
        Ok(None)
    }

    fn selected(&mut self, quote: Quote, clock: i64) -> R<Option<EntryZone>> {
        if !self.review.frame_is_current("4h", clock) {
            self.watched = None;
            self.note = "Blocked · confirmed 4H history is not ready.".into();
            return Ok(None);
        }
        let zones = self.review.entry_zones(clock);
        if self
            .watched
            .as_ref()
            .is_some_and(|(zone, _)| !zones.contains(zone))
        {
            self.watched = None;
        }
        if self.watched.is_none() {
            let reference = (quote.bid + quote.ask) / 2.0;
            self.watched = zones
                .into_iter()
                .filter(|zone| {
                    !self.consumed.contains(&key(zone))
                        && if zone.buy {
                            zone.line < reference
                        } else {
                            reference < zone.line
                        }
                })
                .min_by(|a, b| {
                    (a.line - reference)
                        .abs()
                        .total_cmp(&(b.line - reference).abs())
                })
                .map(|zone| (zone, Crossing::default()));
        }
        let Some((zone, crossing)) = self.watched.as_mut() else {
            self.note = "Waiting for an unused 4H zone outside the current quote.".into();
            return Ok(None);
        };
        if !crossing.observe(zone, quote, clock)? {
            self.note = "Waiting for the first fresh crossing from outside the 4H line.".into();
            return Ok(None);
        }
        let (zone, _) = self.watched.take().unwrap();
        self.consumed.insert(key(&zone));
        Ok(Some(zone))
    }

    fn status(
        &self,
        symbol: &str,
        running: bool,
        limits: Option<&crate::AccountSnapshot>,
    ) -> Value {
        let price_dp = limits.map_or(8, |account| account.price_precision as usize);
        let qty_dp = limits.map_or(8, |account| account.quantity_precision as usize);
        let mut view = json!({"title":"Jack Ventura First Sweep","summary":format!("{symbol} · 4H First Sweep · Offline exchange mock"),
            "message":self.note,"details":"","details_title":"Orders and protection","fields":[],"actions":[],
            "rows":[],"columns":["Client order ID","Price","Quantity","Filled","Status"],"schedule":schedule()});
        if running {
            view["actions"] = json!([{"id":"stop","label":"Stop new entries","settings":false}]);
        }
        if let Some(last) = &self.last_closed {
            view["details"] = json!(last);
        }
        if let Some(run) = &self.managed {
            let (stop, target) = run.confirmed_coverage();
            view["details"] = json!(format!(
                "4H line {:.8}, stop {:.8}, {} TP {:.8}. Confirmed stop coverage {} and TP coverage {}.",
                run.ladder.zone.line,run.ladder.stop,run.ladder.target.timeframe,
                run.ladder.target.price,stop,target));
            view["rows"] = json!(run
                .ladder
                .legs
                .iter()
                .map(|leg| json!([
                    leg.id,
                    format!("{:.*}", price_dp, leg.price),
                    format!("{:.*}", qty_dp, leg.quantity),
                    format!("{:.*}", qty_dp, leg.filled),
                    format!("{:?}", leg.status)
                ]))
                .collect::<Vec<_>>());
        }
        if !self.context_errors.is_empty() {
            view["message"] = json!(format!(
                "{} Optional target history unavailable for {}.",
                self.note,
                self.context_errors
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        view
    }
}

impl Managed {
    fn has_leg(&self, selector: Selector) -> bool {
        match selector {
            Selector::Entry(i) => i < self.ladder.legs.len(),
            Selector::Stop(i) | Selector::Take(i) => i < self.protection.len(),
        }
    }

    fn leg(&self, selector: Selector) -> &Leg {
        match selector {
            Selector::Entry(i) => &self.ladder.legs[i],
            Selector::Stop(i) => &self.protection[i].stop,
            Selector::Take(i) => &self.protection[i].take,
        }
    }

    fn leg_mut(&mut self, selector: Selector) -> &mut Leg {
        match selector {
            Selector::Entry(i) => &mut self.ladder.legs[i],
            Selector::Stop(i) => &mut self.protection[i].stop,
            Selector::Take(i) => &mut self.protection[i].take,
        }
    }

    fn order_kind(selector: Selector) -> &'static str {
        match selector {
            Selector::Entry(_) => "LIMIT",
            Selector::Stop(_) => "STOP_MARKET",
            Selector::Take(_) => "TAKE_PROFIT_MARKET",
        }
    }

    fn side(&self, selector: Selector) -> &'static str {
        if self.ladder.zone.buy == matches!(selector, Selector::Entry(_)) {
            "BUY"
        } else {
            "SELL"
        }
    }

    fn orders(&self) -> impl Iterator<Item = Selector> {
        (0..3)
            .map(Selector::Entry)
            .chain((0..self.protection.len()).flat_map(|i| [Selector::Stop(i), Selector::Take(i)]))
    }

    fn read_exact(&self, after: Option<Selector>, symbol: &str, now: i64) -> (Step, Value) {
        let mut orders = self.orders().peekable();
        if let Some(after) = after {
            for selector in orders.by_ref() {
                if self.leg(selector).id == self.leg(after).id {
                    break;
                }
            }
        }
        let next = orders.find(|&s| {
            self.leg(s).status != Status::Planned
                && (matches!(s, Selector::Entry(_)) || self.leg(s).exchange_id.is_some())
        });
        match next {
            Some(selector) => {
                let leg = self.leg(selector);
                let identity = leg
                    .exchange_id
                    .as_ref()
                    .map(|id| ("orderId", id.clone()))
                    .unwrap_or_else(|| ("clientOrderId", leg.id.clone()));
                let fields = [("symbol", symbol.into()), identity];
                (Step::Exact(selector), io(ORDER, "GET", &fields, true, now))
            }
            None => (
                Step::Position,
                io(POSITIONS, "GET", &[("symbol", symbol.into())], true, now),
            ),
        }
    }

    fn observe_exact(&mut self, selector: Selector, symbol: &str, raw: &Value) -> R<()> {
        let row = raw.get("order").unwrap_or(raw);
        let leg = self.leg(selector);
        let entry = matches!(selector, Selector::Entry(_));
        let exchange_id = text(row.get("orderID").unwrap_or(&row["orderId"]))?;
        if exchange_id.len() > 30
            || !exchange_id.bytes().all(|b| b.is_ascii_digit())
            || leg
                .exchange_id
                .as_ref()
                .is_some_and(|id| id != &exchange_id)
            || row["symbol"] != symbol
            || row["type"] != Self::order_kind(selector)
            || row["positionSide"] != "BOTH"
            || row["side"] != self.side(selector)
            || (entry && row["clientOrderId"] != leg.id)
            || !crate::same_price(number(&row["origQty"])?, leg.quantity)
            || !crate::same_price(
                number(&row[if entry { "price" } else { "stopPrice" }])?,
                leg.price,
            )
            || (!entry && row["reduceOnly"] != true && row["reduceOnly"] != "true")
        {
            return Err(
                "The order receipt does not match the owned client identity and scope".into(),
            );
        }
        let status = match row["status"].as_str() {
            Some("NEW" | "PENDING") => Status::Open,
            Some("PARTIALLYFILLED" | "PARTIALLY_FILLED") => Status::Partial,
            Some("FILLED") => Status::Filled,
            Some("CANCELLED" | "CANCELED" | "EXPIRED") => Status::Cancelled,
            Some("FAILED" | "REJECTED") => Status::Rejected,
            _ => return Err("The exchange order status is unknown".into()),
        };
        let leg = self.leg_mut(selector);
        leg.observe(status, number(&row["executedQty"])?)?;
        leg.exchange_id = Some(exchange_id);
        Ok(())
    }

    fn order_fields(
        &self,
        selector: Selector,
        symbol: &str,
        c: &Checkpoint,
    ) -> R<Vec<(&'static str, String)>> {
        let leg = self.leg(selector);
        let account = c
            .engine
            .account
            .as_ref()
            .ok_or("Account limits unavailable")?;
        let mut fields = vec![
            ("symbol", symbol.to_string()),
            ("side", self.side(selector).into()),
            ("positionSide", "BOTH".into()),
            ("type", Self::order_kind(selector).into()),
            (
                "quantity",
                format!("{:.*}", account.quantity_precision as usize, leg.quantity),
            ),
        ];
        let price = format!("{:.*}", account.price_precision as usize, leg.price);
        if matches!(selector, Selector::Entry(_)) {
            fields.extend([
                ("price", price),
                ("timeInForce", "GTC".into()),
                ("clientOrderId", leg.id.clone()),
            ]);
        } else {
            fields.extend([
                ("stopPrice", price),
                ("reduceOnly", "true".into()),
                ("workingType", "CONTRACT_PRICE".into()),
            ]);
        }
        Ok(fields)
    }

    fn prepare_batch(&mut self, c: &Checkpoint, symbol: &str, now: i64) -> R<(Step, Value)> {
        let mut orders = Vec::new();
        for i in 0..3 {
            let fields = self.order_fields(Selector::Entry(i), symbol, c)?;
            orders.push(json!(fields.into_iter().collect::<BTreeMap<_, _>>()));
        }
        for leg in &mut self.ladder.legs {
            leg.begin_dispatch()?;
        }
        let fields = [(
            "batchOrders",
            serde_json::to_string(&orders).map_err(|_| "Cannot encode batch")?,
        )];
        Ok((Step::Batch, io(BATCH, "POST", &fields, true, now)))
    }

    fn apply_batch(&mut self, result: &Value, symbol: &str) -> R<()> {
        if result["outcome"] == "not_dispatched" {
            for l in &mut self.ladder.legs {
                l.observe(Status::Rejected, 0.0)?;
            }
            return Ok(());
        }
        let Ok(raw) = response(result) else {
            return Ok(());
        };
        for i in 0..3 {
            let selector = Selector::Entry(i);
            let id = self.leg(selector).id.clone();
            let reported_named = |row: &&Value| row["clientOrderId"] == id;
            if let Some(rows) = raw["orders"].as_array() {
                if let Some(row) = rows.iter().find(reported_named) {
                    self.observe_exact(selector, symbol, row)?;
                }
            }
            if self.leg(selector).status == Status::DeliveryUnknown {
                if let Some(rows) = raw["errors"].as_array() {
                    if rows.iter().any(|row| {
                        row["clientOrderId"] == id && row["code"].as_i64().is_some_and(|x| x != 0)
                    }) {
                        self.leg_mut(selector).observe(Status::Rejected, 0.0)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn dispatch_protection(
        &mut self,
        selector: Selector,
        c: &Checkpoint,
        symbol: &str,
        now: i64,
    ) -> R<(Step, Value)> {
        let fields = self.order_fields(selector, symbol, c)?;
        self.leg_mut(selector).begin_dispatch()?;
        Ok((
            Step::Protect(selector),
            io(ORDER, "POST", &fields, true, now),
        ))
    }

    fn pending_protection(&self) -> Option<Selector> {
        self.orders()
            .find(|&s| !matches!(s, Selector::Entry(_)) && self.leg(s).status == Status::Planned)
    }
}

fn next_for_position(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    raw: &Value,
    now: i64,
) -> R<Option<(Step, Value)>> {
    use super::first_sweep::Decision;
    let run = runner.managed.as_mut().ok_or("Missing managed ladder")?;
    let positions = super::positions(raw, &json!(symbol))?;
    let rows = positions.as_array().unwrap();
    let quantity = match rows.as_slice() {
        [] => 0.0,
        [row] if row["side"] == if run.ladder.zone.buy { "long" } else { "short" } => {
            number(&row["quantity"])?
        }
        _ => return Err("Conflicting position on the managed contract".into()),
    };
    match run.decide(quantity, now)? {
        Decision::ReadOrders => {
            runner.note =
                "Blocked · order delivery or executable position needs reconciliation.".into()
        }
        Decision::Protect => {
            if let Some(next) = run.pending_protection() {
                return run.dispatch_protection(next, c, symbol, now).map(Some);
            }
            run.plan_protection(quantity)?;
            let index = run.protection.len() - 1;
            return run
                .dispatch_protection(Selector::Stop(index), c, symbol, now)
                .map(Some);
        }
        kind @ (Decision::CancelEntries | Decision::CancelProtection) => {
            for selector in run.orders() {
                if matches!(selector, Selector::Entry(_)) != (kind == Decision::CancelEntries) {
                    continue;
                }
                let leg = run.leg(selector);
                if matches!(leg.status, Status::Open | Status::Partial) {
                    runner.note =
                        "Closing · waiting for terminal receipts and a confirmed flat position."
                            .into();
                    return Ok(Some((
                        Step::Cancel(selector),
                        io(
                            ORDER,
                            "DELETE",
                            &[
                                ("symbol", symbol.into()),
                                (
                                    "orderId",
                                    leg.exchange_id.clone().ok_or(
                                        "Cancellation requires a verified exchange order ID",
                                    )?,
                                ),
                            ],
                            true,
                            now,
                        ),
                    )));
                }
            }
        }
        Decision::WaitForFlat => {
            runner.note = "Waiting · exchange orders and protection are being reconciled.".into()
        }
        Decision::Closed => {
            let reason = if run.protection.iter().any(|p| p.stop.filled > 0.0) {
                "SL"
            } else if run.protection.iter().any(|p| p.take.filled > 0.0) {
                "TP"
            } else {
                "No execution"
            };
            runner.last_closed = Some(format!("Last ladder closed · {reason} · Filled {} · residual orders and position confirmed absent.",run.ladder.filled()));
            runner.managed = None;
            runner.note = "Waiting for a new outside-to-inside crossing.".into();
        }
    }
    Ok(None)
}

fn receive(
    runner: &mut Runner,
    c: &Checkpoint,
    step: Step,
    result: &Value,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let symbol = c.engine.settings.symbol.as_str();
    let symbol_field = [("symbol", symbol.to_string())];
    let read = |step, path| Some((step, io(path, "GET", &symbol_field, true, now)));
    match step {
        Step::Clock => {
            let raw = service_response(result)?;
            let clock = crate::paper::venue_time(&raw)?;
            Ok(Some((
                Step::Book(clock),
                io(ENTRY_BOOK, "GET", &symbol_field, false, now),
            )))
        }
        Step::Book(clock) => {
            let raw = service_response(result)?;
            let at = crate::paper::quote_observed_at(&raw, symbol)
                .ok_or("Fresh BingX bid and ask are unavailable")?;
            let quote = Quote {
                at,
                bid: number(&raw["data"]["book_ticker"]["bid_price"])?,
                ask: number(&raw["data"]["book_ticker"]["ask_price"])?,
            };
            if !c.new_entries || c.blocked_symbols.contains(symbol) {
                runner.watched = None;
                runner.note = "Blocked · new entries are disabled or earlier orders remain under manual management.".into();
                return Ok(None);
            }
            if let Some(zone) = runner.selected(quote, now.max(clock))? {
                let Some(target) = runner.review.ladder_target(
                    zone.buy,
                    (quote.bid + quote.ask) / 2.0,
                    now.max(clock),
                ) else {
                    runner.note = "Blocked · no eligible target in the ready 15m, 30m, 1H, 4H or 1D snapshots.".into();
                    return Ok(None);
                };
                return Ok(read(
                    Step::CheckPosition(Candidate {
                        zone,
                        target,
                        quote,
                    }),
                    POSITIONS,
                ));
            }
            // One optional page may follow a quote tick. A detected crossing or
            // an open ladder never waits for a candle request.
            runner.history(clock, symbol)
        }
        Step::Listing(clock) => {
            if runner
                .review
                .assess_listing(&service_response(result)?, clock)?
            {
                runner.watched = None;
                runner.consumed.clear();
            }
            Ok(None)
        }
        Step::History(clock, page) => {
            let staged = (|| {
                let mut lane = runner.review.lane(&page.timeframe)?;
                lane.stage_workspace_page(clock, &page, &service_response(result)?)?;
                lane.compact_ladder_observations();
                runner.review.merge_lane(lane, clock)?;
                Ok(())
            })();
            if page.timeframe == "4h" {
                staged?;
            } else if let Err(reason) = staged {
                runner.context_errors.insert(page.timeframe, reason);
            } else {
                runner.context_errors.remove(&page.timeframe);
            }
            Ok(None)
        }
        Step::CheckPosition(quote) => {
            let positions = super::positions(&response(result)?, &json!(symbol))?;
            if !positions.as_array().unwrap().is_empty() {
                return Err(
                    "An existing position on this contract remains under manual management".into(),
                );
            }
            Ok(read(Step::CheckOrders(quote), OPEN))
        }
        Step::CheckOrders(quote) => {
            let raw = response(result)?;
            let orders = super::open_orders(&raw, &json!(symbol))?;
            if !orders.as_array().unwrap().is_empty() {
                return Err(
                    "An existing order on this contract remains under manual management".into(),
                );
            }
            Ok(read(Step::CheckMode(quote), super::MODE))
        }
        Step::CheckMode(candidate) => {
            let mode = response(result)?;
            if mode["dualSidePosition"] != false && mode["dualSidePosition"] != "false" {
                return Err("The mock candidate requires one-way mode for quantity-scoped reduce-only protection".into());
            }
            Ok(Some((
                Step::AccountUid(candidate),
                io(super::UID, "GET", &[], true, now),
            )))
        }
        Step::AccountUid(candidate) => {
            let raw = response(result)?;
            let account = c
                .engine
                .account
                .as_ref()
                .ok_or("Account binding is unavailable")?;
            if super::account_id(&text(&raw["uid"])?) != account.account_id {
                return Err("The connected account differs from the authorized account".into());
            }
            Ok(Some((
                Step::Balance(candidate),
                io(super::BALANCE, "GET", &[], true, now),
            )))
        }
        Step::Balance(candidate) => {
            let raw = response(result)?;
            let rows = raw.as_array().ok_or("Missing account balance")?;
            let mut matching = rows.iter().filter(|row| row["asset"] == "USDT");
            let value = matching.next().ok_or("Missing USDT balance")?;
            if matching.next().is_some() {
                return Err("Ambiguous USDT balance".into());
            }
            Ok(read(
                Step::Leverage(candidate, number(&value["availableMargin"])?),
                super::LEVERAGE,
            ))
        }
        Step::Leverage(candidate, available) => {
            let raw = response(result)?;
            let mut account = c
                .engine
                .account
                .clone()
                .ok_or("Account limits unavailable")?;
            let leverage = |key| -> R<u32> {
                let v = number(&raw[key])?;
                if !(1.0..=10000.0).contains(&v) || v.fract() != 0.0 {
                    return Err("Invalid account leverage".into());
                }
                Ok(v as u32)
            };
            account.available_margin = available;
            account.long_leverage = leverage("longLeverage")?;
            account.short_leverage = leverage("shortLeverage")?;
            account.observed_at_ms = now;
            Ok(Some((
                Step::Recheck(candidate, account),
                io(ENTRY_BOOK, "GET", &symbol_field, false, now),
            )))
        }
        Step::Recheck(candidate, account) => {
            if !c.new_entries || !(candidate.quote.at..=candidate.quote.at + 15_000).contains(&now)
            {
                return Err(
                    "Preflight outlived the observed crossing or new entries were stopped".into(),
                );
            }
            let raw = service_response(result)?;
            let at = crate::paper::quote_observed_at(&raw, symbol)
                .ok_or("Fresh BingX bid and ask are unavailable")?;
            let new_quote = Quote {
                at,
                bid: number(&raw["data"]["book_ticker"]["bid_price"])?,
                ask: number(&raw["data"]["book_ticker"]["ask_price"])?,
            };
            if at < candidate.quote.at || at > now || now - at > 15_000 {
                return Err("Quote is stale after account preflight".into());
            }
            let generation = runner
                .generation
                .as_deref()
                .ok_or("Runner identity is unavailable")?;
            let mut sizing = crate::State::new(c.engine.settings.clone());
            sizing.account = Some(account);
            let ladder = Ladder::plan(
                &sizing,
                candidate.zone,
                candidate.target,
                new_quote,
                generation,
                c.assignment_revision,
                now,
            )?;
            runner.managed = Some(Managed::new(ladder));
            let run = runner.managed.as_mut().unwrap();
            runner.note = "Three GTC limits dispatched · waiting for each exchange receipt.".into();
            run.prepare_batch(c, symbol, now).map(Some)
        }
        Step::Batch => {
            let run = runner.managed.as_mut().ok_or("Missing dispatched ladder")?;
            run.apply_batch(result, symbol)?;
            Ok(Some(run.read_exact(None, symbol, now)))
        }
        Step::Exact(selector) => {
            let run = runner
                .managed
                .as_mut()
                .ok_or("Missing managed order ledger")?;
            if let Ok(raw) = response(result) {
                run.observe_exact(selector, symbol, &raw)?;
            } else if !run.leg(selector).status.terminal() {
                runner.note = "Blocked · exact order evidence is unavailable.".into();
            }
            Ok(Some(run.read_exact(Some(selector), symbol, now)))
        }
        Step::Position => next_for_position(runner, c, symbol, &response(result)?, now),
        Step::Protect(selector) => {
            let run = runner
                .managed
                .as_mut()
                .ok_or("Missing managed protection")?;
            let Ok(raw) = response(result) else {
                runner.note =
                    "Blocked · protection delivery needs exact client-ID reconciliation.".into();
                return Ok(None);
            };
            run.observe_exact(selector, symbol, &raw)?;
            if matches!(run.leg(selector).status, Status::Open | Status::Partial) {
                if let Some(next) = run.pending_protection() {
                    return run.dispatch_protection(next, c, symbol, now).map(Some);
                }
            }
            let (stop, target) = run.confirmed_coverage();
            runner.note = format!(
                "Confirmed protection · stop quantity {stop} · take-profit quantity {target}."
            );
            Ok(None)
        }
        Step::Cancel(selector) => {
            if let Ok(raw) = response(result) {
                let run = runner
                    .managed
                    .as_mut()
                    .ok_or("Missing managed order to cancel")?;
                run.observe_exact(selector, symbol, &raw)?;
            }
            // The next cycle re-reads both order and position evidence,
            // including late executions before an exchange cancellation.
            Ok(None)
        }
    }
}

pub(super) fn handles(action: &str, c: &Checkpoint) -> bool {
    action == START
        || (c.first_sweep.is_some() && matches!(action, "open" | "stop" | CYCLE | RESULT))
}

pub(super) fn workspace(input: &Invocation, mut c: Checkpoint) -> R<PackageOutput> {
    let execution = input.execution.as_ref().unwrap_or(&Value::Null);
    let generation = runner_generation(execution);
    let active = execution["running"] == true
        && execution["scope"]["action"] == CYCLE
        && execution["scope"]["access"] == permissions();
    let action = input.action.as_str();
    let now = input.observed_at_ms;
    if action == START {
        if execution["preparing_start"] != true {
            return Err("Owner-authorized Start for First Sweep is required".into());
        }
        let account = c
            .engine
            .account
            .as_ref()
            .ok_or("Connect the mock Futures account first")?;
        if account.symbol != c.engine.settings.symbol {
            return Err("Refresh the mock account limits for the selected contract".into());
        }
        if let Some(configured) = &input.settings {
            let next: crate::Settings = serde_json::from_value(configured.clone())
                .map_err(|_| "Invalid First Sweep settings")?;
            next.validate()?;
            if next.symbol != account.symbol {
                return Err("Connect the mock account to this instrument before Start".into());
            }
            c.engine.settings = next;
        }
        c.retire_assignment()?;
        c.observation = None;
        c.sweep_assignment = false;
        c.first_sweep = Some(Runner::new(&c, generation)?);
        c.new_entries = true;
    }
    let mut runner = c
        .first_sweep
        .take()
        .ok_or("First Sweep has not been started")?;
    let request = match action {
        START | "open" => None,
        "stop" => {
            c.new_entries = false;
            runner.note =
                "New entries disabled · previously accepted orders still require reconciliation."
                    .into();
            None
        }
        CYCLE | RESULT if !active || generation.is_none() => {
            if action == RESULT {
                return Err("An active runner generation is required".into());
            }
            runner.watched = None;
            runner.note = "Blocked · runner authority is unavailable.".into();
            None
        }
        CYCLE => {
            if runner.generation.is_none() {
                runner.generation = generation.map(str::to_owned);
            }
            if runner.generation.as_deref() != generation {
                if runner.has_open_authority() {
                    c.blocked_symbols.insert(c.engine.settings.symbol.clone());
                    runner.note = "Previous runner stopped · its orders, position and SL/TP remain under manual management.".into();
                }
                runner.managed = None;
                runner.watched = None;
                runner.generation = generation.map(str::to_owned);
                c.assignment_revision = c
                    .assignment_revision
                    .checked_add(1)
                    .ok_or("Runner revision exhausted")?;
                None
            } else if let Some(run) = &runner.managed {
                Some(run.read_exact(None, &c.engine.settings.symbol, now))
            } else {
                let path = VENUE_CLOCK_URL
                    .split_once(".com")
                    .map(|(_, path)| path)
                    .ok_or("Venue clock path is unavailable")?;
                Some((Step::Clock, io(path, "GET", &[], false, now)))
            }
        }
        RESULT => {
            let context: Pending = serde_json::from_str(
                input
                    .context
                    .ok_or("Missing First Sweep continuation")?
                    .get(),
            )
            .map_err(|_| "Invalid First Sweep continuation")?;
            let result = input
                .result
                .as_ref()
                .ok_or("Missing First Sweep exchange receipt")?;
            if Some(context.generation.as_str()) != generation
                || context.revision != c.assignment_revision
                || runner.generation.as_deref() != generation
                || result["id"] != context.request_id
                || runner.pending_id.as_deref() != Some(context.request_id.as_str())
            {
                return Err("The receipt belongs to a previous or unauthorized runner".into());
            }
            if let Step::Exact(selector) | Step::Protect(selector) | Step::Cancel(selector) =
                &context.step
            {
                if !runner
                    .managed
                    .as_ref()
                    .is_some_and(|run| run.has_leg(*selector))
                {
                    return Err("Continuation references an unknown order".into());
                }
            }
            match receive(&mut runner, &c, context.step, result, now) {
                Ok(request) => request,
                Err(reason) => {
                    if !runner.has_open_authority() {
                        runner.managed = None;
                    }
                    if let Some((_, crossing)) = runner.watched.as_mut() {
                        crossing.clear_quote();
                    }
                    runner.note = format!("Blocked · {reason}.");
                    None
                }
            }
        }
        _ => return Err("Unsupported First Sweep runner action".into()),
    };
    let zip_context = request.as_ref().map(|(step, request)| Pending {
        generation: generation.unwrap().to_string(),
        revision: c.assignment_revision,
        request_id: text(&request["id"]).unwrap(),
        step: step.clone(),
    });
    if matches!(action, START | CYCLE | RESULT | "stop") {
        runner.pending_id = zip_context
            .as_ref()
            .map(|pending| pending.request_id.clone());
    }
    let view = runner.status(&c.engine.settings.symbol, active, c.engine.account.as_ref());
    c.first_sweep = Some(runner);
    let state = to_raw_value(&c).map_err(|_| "Cannot save First Sweep checkpoint")?;
    let context = to_raw_value(&zip_context).map_err(|_| "Cannot save First Sweep continuation")?;
    if state.get().len() > 32 * 1024 || context.get().len() > 16 * 1024 {
        return Err("First Sweep checkpoint exceeds its workspace bound".into());
    }
    Ok(PackageOutput {
        state,
        context,
        view,
        requests: request.map(|(_, req)| req).into_iter().collect(),
    })
}

pub(super) fn detach(c: &mut Checkpoint) {
    if let Some(runner) = c.first_sweep.take() {
        if runner.has_open_authority() {
            c.blocked_symbols.insert(c.engine.settings.symbol.clone());
        }
    }
}
