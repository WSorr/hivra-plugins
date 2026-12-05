//! First Sweep trading runner. The same workspace ABI and persistence
//! boundary apply to every generated exchange request.
use super::first_sweep::{Crossing, Ladder, Leg, Managed, Quote, Status};
use super::{
    access, hash, number, runner_generation, service_response, text, uri, Checkpoint, Invocation,
    PackageOutput, CONTRACT, ENTRY_BOOK, OPEN, ORDER, POSITIONS, R,
};
use crate::paper::{
    CandlePage, Configuration, EntryZone, Review, LADDER_TARGET_FRAMES, VENUE_CLOCK_URL,
};
use crate::{EntryMode, Settings};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::to_raw_value, Value};
use std::collections::{BTreeMap, BTreeSet};

const MOCK: bool = cfg!(feature = "live-first-sweep-mock");
pub(super) const START_LABEL: &str = if MOCK {
    "Start Jack mock"
} else {
    "Start Jack LIVE"
};
pub(super) const START: &str = "start_first_sweep";
const CHECK_MANUAL: &str = "check_manual_close";
const PREPARE_SWITCH: &str = "prepare_first_sweep_instrument";
const START_SWITCH_PREFIX: &str = "switch_first_sweep_";
const CANCEL_SWITCH: &str = "cancel_first_sweep_instrument";
const CYCLE: &str = "first_sweep_cycle";
const RESULT: &str = "first_sweep_result";
const BATCH: &str = "/openApi/swap/v2/trade/batchOrders";
const CONTEXT_RETRY_MS: i64 = 60_000;
const MANUAL_CHECK_MS: i64 = 15_000;
const MANUAL_MANAGEMENT: &str =
    "Earlier orders, position, and SL/TP remain under manual management. New entries are blocked.";

#[derive(Serialize, Deserialize)]
pub(super) struct Runner {
    review: Review,
    generation: Option<String>,
    watched: Option<(EntryZone, Crossing)>,
    consumed: BTreeSet<(i64, bool)>,
    managed: Option<Managed>,
    note: String,
    last_closed: Option<String>,
    context_errors: BTreeMap<String, String>,
    #[serde(default)]
    context_retry_at: BTreeMap<String, i64>,
    #[serde(default)]
    pending_id: Option<String>,
    #[serde(default)]
    history_read: Option<HistoryRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_assignment: Option<AssignmentDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    switch_request_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct ManualHandoff {
    account_id: String,
    unresolved: Vec<UnresolvedOrder>,
}

#[derive(Serialize, Deserialize)]
struct UnresolvedOrder {
    leg: Leg,
    kind: String,
    side: String,
}

#[derive(Serialize, Deserialize)]
struct AssignmentDraft {
    settings: Settings,
    account: crate::AccountSnapshot,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum ManualCheck {
    Account,
    Exact(usize),
    Orders,
    Positions,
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
enum HistoryRead {
    Listing(i64),
    Page(i64, CandlePage),
}

impl HistoryRead {
    fn request(&self, symbol: &str, now: i64) -> Value {
        let mut fields = vec![("symbol", symbol.into())];
        let path = match self {
            Self::Listing(_) => CONTRACT,
            Self::Page(_, page) => {
                fields.extend([
                    ("interval", page.timeframe.clone()),
                    ("startTime", page.start_ms.to_string()),
                    ("endTime", page.end_ms.to_string()),
                    ("limit", page.limit.to_string()),
                ]);
                super::CANDLES
            }
        };
        let mut request = io(path, "GET", &fields, false, now);
        request["background"] = json!(true);
        request
    }
}

#[derive(Clone, Serialize, Deserialize)]
enum Step {
    Clock,
    Book(i64),
    ManagedBook,
    History(i64),
    CheckPosition(Candidate),
    CheckOrders(Candidate),
    CheckMode(Candidate),
    AccountUid(Candidate),
    Balance(Candidate),
    Leverage(Candidate, f64),
    Recheck(Candidate, crate::AccountSnapshot),
    Batch,
    SingleEntry,
    Exact(Selector),
    Position,
    Protect(Selector),
    ConfirmProtection(Selector),
    Cancel(Selector),
    VerifyManual(i64, ManualCheck),
    PrepareInstrument(Settings),
    StartInstrument(Settings),
}

#[derive(Serialize, Deserialize)]
struct Pending {
    generation: String,
    revision: u64,
    request_id: String,
    step: Step,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_book_at: Option<i64>,
}

pub(super) fn schedule() -> Value {
    json!({"version":2,"action":CYCLE,"interval_seconds":5,"cadence":"fixed","access":access(true),
    "description":if MOCK {
        "Jack uses the selected confirmed zone timeframe and submits orders to the offline exchange mock."
    } else {
        "Jack uses the selected confirmed zone timeframe and manages orders on the connected BingX Futures account."
    }})
}

fn io(path: &str, method: &str, fields: &[(&str, String)], signed: bool, now: i64) -> Value {
    let mut query: BTreeMap<String, String> = fields
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    if signed {
        query.insert("timestamp".into(), now.to_string());
    }
    let url = uri(super::ORIGIN, path, &query);
    let mut request = json!({"kind":"http.request","method":method,"url":url,"max_response_bytes":16*1024,
        "id":format!("fs-{}", &hash(&json!([url,method,now]))[..24]),"continuation":RESULT});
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
        return Err("BingX rejected the request".into());
    }
    Ok(p["data"].clone())
}

fn key(zone: &EntryZone) -> (i64, bool) {
    (zone.origin_ms, zone.buy)
}

fn timeframe_label(frame: &str) -> String {
    if frame.ends_with('m') {
        frame.into()
    } else {
        frame.to_ascii_uppercase()
    }
}

fn mode_label(mode: EntryMode) -> &'static str {
    match mode {
        EntryMode::OneLimit => "One limit",
        EntryMode::FirstSweep => "First Sweep (3 limits)",
    }
}

pub(super) fn entry_fields(settings: &Settings, draft: bool) -> [Value; 2] {
    [
        json!({"id":"entry_mode", "label":if draft {"Draft entry mode"} else {"Entry mode"},
            "type":"choice", "value":mode_label(settings.entry_mode), "source":{"action":"entry_modes"}}),
        json!({"id":"zone_timeframe", "label":if draft {"Draft zone timeframe"} else {"Zone timeframe"},
            "type":"choice", "value":settings.zone_timeframe, "source":{"action":"zone_timeframes"}}),
    ]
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
        review.enable_ladder_frame(&c.engine.settings.zone_timeframe);
        let frame = timeframe_label(&c.engine.settings.zone_timeframe);
        let note = match c.engine.settings.entry_mode {
            EntryMode::OneLimit => {
                format!("Waiting for confirmed {frame} history and a zone for a resting limit.")
            }
            EntryMode::FirstSweep => {
                format!("Waiting for confirmed {frame} history and a fresh outside quote.")
            }
        };
        Ok(Self {
            review,
            generation: generation.map(str::to_owned),
            watched: None,
            consumed: BTreeSet::new(),
            managed: None,
            note,
            last_closed: None,
            context_errors: BTreeMap::new(),
            context_retry_at: BTreeMap::new(),
            pending_id: None,
            history_read: None,
            next_assignment: None,
            switch_request_id: None,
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

    fn history(&mut self, clock: i64, settings: &Settings, now: i64) -> R<Option<(Step, Value)>> {
        if self.history_read.is_none() {
            if self.review.needs_listing() {
                self.history_read = Some(HistoryRead::Listing(clock));
            } else {
                let entry_frame = [settings.zone_timeframe.as_str()];
                let entry_current = self.review.frame_is_current(entry_frame[0], clock);
                let frames = if entry_current {
                    LADDER_TARGET_FRAMES.as_slice()
                } else {
                    &entry_frame
                };
                for &frame in frames {
                    if self.review.frame_is_current(frame, clock)
                        || self
                            .context_retry_at
                            .get(frame)
                            .is_some_and(|&retry| clock < retry)
                    {
                        continue;
                    }
                    if let Some(page) = self.review.lane(frame)?.workspace_page(clock)? {
                        if !(page.end_ms..page.end_ms + 15_000).contains(&clock) {
                            self.history_read = Some(HistoryRead::Page(clock, page));
                            break;
                        }
                    }
                }
            }
        }
        Ok(self
            .history_read
            .as_ref()
            .map(|read| (Step::History(clock), read.request(&settings.symbol, now))))
    }

    fn receive_history(&mut self, result: &Value, clock: i64, entry_frame: &str) -> R<()> {
        match self
            .history_read
            .take()
            .ok_or("Missing background history request")?
        {
            HistoryRead::Listing(request_clock) => {
                if self
                    .review
                    .assess_listing(&service_response(result)?, request_clock)?
                {
                    self.watched = None;
                    self.consumed.clear();
                    self.context_errors.clear();
                    self.context_retry_at.clear();
                }
            }
            HistoryRead::Page(request_clock, page) => {
                let staged = (|| {
                    let mut lane = self.review.lane(&page.timeframe)?;
                    lane.stage_workspace_page(request_clock, &page, &service_response(result)?)?;
                    lane.compact_ladder_observations();
                    self.review.merge_lane(lane, request_clock)?;
                    Ok(())
                })();
                if page.timeframe == entry_frame {
                    staged?;
                } else if let Err(reason) = staged {
                    self.context_retry_at
                        .insert(page.timeframe.clone(), clock + CONTEXT_RETRY_MS);
                    self.context_errors.insert(page.timeframe, reason);
                } else {
                    self.context_retry_at.remove(&page.timeframe);
                    self.context_errors.remove(&page.timeframe);
                }
            }
        }
        Ok(())
    }

    fn selected(&mut self, quote: Quote, clock: i64, settings: &Settings) -> R<Option<EntryZone>> {
        quote.validate(clock)?;
        let frame = timeframe_label(&settings.zone_timeframe);
        let single = settings.entry_mode == EntryMode::OneLimit;
        if !self
            .review
            .frame_is_current(&settings.zone_timeframe, clock)
        {
            self.watched = None;
            self.note = format!("Blocked · confirmed {frame} history is not ready.");
            return Ok(None);
        }
        let zones = self.review.entry_zones_for(&settings.zone_timeframe, clock);
        if self
            .watched
            .as_ref()
            .is_some_and(|(zone, _)| !zones.contains(zone) || (single && !quote.outside(zone)))
        {
            self.watched = None;
        }
        if self.watched.is_none() {
            let reference = (quote.bid + quote.ask) / 2.0;
            self.watched = zones
                .into_iter()
                .filter(|zone| !self.consumed.contains(&key(zone)) && quote.outside(zone))
                .min_by(|a, b| {
                    (a.line - reference)
                        .abs()
                        .total_cmp(&(b.line - reference).abs())
                })
                .map(|zone| (zone, Crossing::default()));
        }
        let Some((zone, crossing)) = self.watched.as_mut() else {
            self.note = format!("Waiting for an unused {frame} zone beyond the current quote.");
            return Ok(None);
        };
        if single {
            if self
                .review
                .ladder_target(zone.buy, (quote.bid + quote.ask) / 2.0, clock)
                .is_none()
            {
                self.note =
                    "Blocked · no eligible target in the ready 15m, 30m, 1H, 4H or 1D snapshots."
                        .into();
                return Ok(None);
            }
        } else if !crossing.observe(zone, quote, clock)? {
            self.note = if let Some(target) =
                self.review
                    .ladder_target(zone.buy, (quote.bid + quote.ask) / 2.0, clock)
            {
                format!(
                    "Waiting for the first fresh crossing from outside the {frame} line. {} target ready at {:.8}.",
                    target.timeframe, target.price
                )
            } else {
                format!("Waiting for the first fresh crossing from outside the {frame} line. No eligible opposite target in the ready snapshots; see market history status.")
            };
            return Ok(None);
        }
        let (zone, _) = self.watched.take().unwrap();
        self.consumed.insert(key(&zone));
        Ok(Some(zone))
    }

    fn status(
        &self,
        settings: &Settings,
        running: bool,
        limits: Option<&crate::AccountSnapshot>,
        manual_management: bool,
        accepting_entries: bool,
        now: i64,
    ) -> Value {
        let message = if manual_management {
            MANUAL_MANAGEMENT
        } else {
            &self.note
        };
        let price_dp = limits.map_or(8, |account| account.price_precision as usize);
        let qty_dp = limits.map_or(8, |account| account.quantity_precision as usize);
        let frame = timeframe_label(&settings.zone_timeframe);
        let mut view = json!({"title":"Jack Ventura","summary":format!("{} · {frame} {} · {}", settings.symbol, mode_label(settings.entry_mode), if MOCK { "Offline exchange mock" } else { "BingX LIVE" }),
            "message":message,"details":"","details_title":"Orders and protection","fields":[],"actions":[],
            "rows":[],"columns":["Client order ID","Price","Quantity","Filled","Status"],"schedule":schedule()});
        if manual_management {
            view["access"] = access(false);
            view["actions"] = json!([{"id":CHECK_MANUAL,"label":"Check manual close","host":"workspace.authorize","settings":false}]);
            if self.note.starts_with("Manual check:") {
                view["message"] = json!(format!("{MANUAL_MANAGEMENT} {}", self.note));
            }
            return view;
        }
        view["actions"] = if running && (accepting_entries || self.managed.is_some()) {
            json!([{"id":"stop","label":"Stop new entries","settings":false}])
        } else {
            view["fields"] = json!(assignment_fields(settings));
            json!([{"id":START,"label":START_LABEL,"host":"workspace.start"}])
        };
        if let Some(last) = &self.last_closed {
            view["details"] = json!(last);
        }
        if self.managed.is_none() {
            let age = self.review.ladder_snapshot_age_ms(now);
            let snapshot = match (running, age) {
                (false, Some(age)) => format!(
                    "Retained snapshot; no active cycle. Last venue check {} minute(s) ago.",
                    age / 60_000
                ),
                (false, None) => "No active cycle or confirmed venue snapshot.".into(),
                (true, Some(age)) if age > 60_000 => format!(
                    "Venue snapshot is {} minute(s) old; freshness is not confirmed.",
                    age / 60_000
                ),
                (true, Some(_)) => "Snapshot checked against the recent venue clock.".into(),
                (true, None) => "Venue clock has not been confirmed yet.".into(),
            };
            let mut frames = vec![settings.zone_timeframe.as_str()];
            frames.extend(
                LADDER_TARGET_FRAMES
                    .iter()
                    .copied()
                    .filter(|timeframe| *timeframe != settings.zone_timeframe),
            );
            let progress = frames
                .into_iter()
                .map(|timeframe| {
                    let state = self.review.ladder_frame_progress(timeframe, now);
                    let activity = match &self.history_read {
                        Some(HistoryRead::Page(_, page)) if page.timeframe == timeframe => {
                            " · fetching a page"
                        }
                        _ => "",
                    };
                    let error = self
                        .context_errors
                        .get(timeframe)
                        .map_or(String::new(), |reason| format!(" · unavailable: {reason}"));
                    format!("{}: {state}{activity}{error}", timeframe_label(timeframe))
                })
                .collect::<Vec<_>>()
                .join("\n");
            view["details_title"] = json!("Market history and decision");
            let last_closed = self
                .last_closed
                .as_deref()
                .map_or(String::new(), |last| format!("\n\n{last}"));
            view["details"] = json!(format!(
                "{snapshot}\n{progress}\n\n{}{last_closed}",
                self.note
            ));
        }
        if let Some(run) = &self.managed {
            let (stop, target) = run.confirmed_coverage();
            view["details"] = json!(format!(
                "{frame} line {:.8}, stop {:.8}, {} TP {:.8}. Confirmed stop coverage {} and TP coverage {}.",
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

    fn switch_action(&self) -> Option<String> {
        let next = self.next_assignment.as_ref()?;
        let confirmation = hash(&json!([
            self.generation,
            next.settings,
            next.account.account_id
        ]));
        Some(format!("{START_SWITCH_PREFIX}{}", &confirmation[..24]))
    }

    fn assignment_controls(&self, view: &mut Value, active: &Settings) {
        let next = self.next_assignment.as_ref();
        let displayed = next.map_or(active, |next| &next.settings);
        view["fields"] = json!(assignment_fields(displayed));
        view["access"] = access(false);
        let actions = view["actions"].as_array_mut().unwrap();
        actions.push(json!({"id":PREPARE_SWITCH,"label":"Restart…","host":"workspace.authorize"}));
        if let (Some(next), Some(switch_action)) = (next, self.switch_action()) {
            actions.retain(|action| action["id"] != START);
            actions.insert(
                0,
                json!({
                    "id":switch_action, "label":format!("Confirm Restart: {}", next.settings.symbol),
                    "host":"workspace.start", "settings":false
                }),
            );
            actions.push(json!({"id":CANCEL_SWITCH,"label":"Cancel Restart","host":"workspace.authorize","settings":false}));
            view["message"] = json!(format!(
                "{}\nNext assignment: {} · {} · {}. Confirming Restart ends Jack's current assignment for {}. Earlier limits, positions and exchange SL/TP remain under manual management.",
                view["message"].as_str().unwrap(), next.settings.symbol, timeframe_label(&next.settings.zone_timeframe),
                mode_label(next.settings.entry_mode), active.symbol,
            ));
        }
    }
}

fn assignment_fields(settings: &Settings) -> Vec<Value> {
    let mut fields = vec![json!({
        "id":"symbol", "label":"Draft instrument", "type":"choice",
        "value":settings.symbol,
        "source":{"action":"instruments", "access":super::market_access()}
    })];
    fields.extend(entry_fields(settings, true));
    fields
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
        (0..self.ladder.legs.len())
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
            let leg = self.leg(s);
            leg.status != Status::Planned
                && !(leg.status.terminal() && leg.terminal_confirmed)
                && (matches!(s, Selector::Entry(_)) || leg.exchange_id.is_some())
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
        let kind = Self::order_kind(selector);
        let side = self.side(selector);
        observe_order(self.leg_mut(selector), symbol, kind, side, raw)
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
            if MOCK {
                fields.push(("clientOrderId", leg.id.clone()));
            }
        }
        Ok(fields)
    }

    fn prepare_entries(&mut self, c: &Checkpoint, symbol: &str, now: i64) -> R<(Step, Value)> {
        if self.ladder.legs.len() == 1 {
            let fields = self.order_fields(Selector::Entry(0), symbol, c)?;
            self.ladder.legs[0].begin_dispatch()?;
            return Ok((Step::SingleEntry, io(ORDER, "POST", &fields, true, now)));
        }
        let mut orders = Vec::new();
        for i in 0..self.ladder.legs.len() {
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
        for i in 0..self.ladder.legs.len() {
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
                        row["clientOrderId"] == id
                            && row["code"]
                                .as_i64()
                                .is_some_and(|x| !matches!(x, 0 | 101481))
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

fn receipt_identity(leg: &Leg, symbol: &str, kind: &str, side: &str, row: &Value) -> R<String> {
    let entry = kind == "LIMIT";
    let exchange_id = text(row.get("orderID").unwrap_or(&row["orderId"]))?;
    let contradicts_reduce_only = row
        .get("reduceOnly")
        .is_some_and(|flag| flag != true && flag != "true");
    let contradicts_trigger_source = row
        .get("workingType")
        .is_some_and(|source| source != "CONTRACT_PRICE");
    if exchange_id.len() > 30
        || !exchange_id.bytes().all(|b| b.is_ascii_digit())
        || leg
            .exchange_id
            .as_ref()
            .is_some_and(|id| id != &exchange_id)
        || row["symbol"] != symbol
        || row["type"] != kind
        || row["positionSide"] != "BOTH"
        || row["side"] != side
        || ((entry || (MOCK && leg.exchange_id.is_none())) && row["clientOrderId"] != leg.id)
        || !crate::same_price(number(&row["origQty"])?, leg.quantity)
        || !crate::same_price(
            number(&row[if entry { "price" } else { "stopPrice" }])?,
            leg.price,
        )
        || (!entry && (contradicts_reduce_only || contradicts_trigger_source))
    {
        return Err("The order receipt does not match the owned order and scope".into());
    }
    Ok(exchange_id)
}

fn observe_order(leg: &mut Leg, symbol: &str, kind: &str, side: &str, raw: &Value) -> R<()> {
    let row = raw.get("order").unwrap_or(raw);
    let exchange_id = receipt_identity(leg, symbol, kind, side, row)?;
    let status = match row["status"].as_str() {
        Some("NEW" | "PENDING") => Status::Open,
        Some("PARTIALLYFILLED" | "PARTIALLY_FILLED") => Status::Partial,
        Some("FILLED") => Status::Filled,
        Some("CANCELLED" | "CANCELED" | "EXPIRED") => Status::Cancelled,
        Some("FAILED" | "REJECTED") => Status::Rejected,
        _ => return Err("The exchange order status is unknown".into()),
    };
    leg.observe(status, number(&row["executedQty"])?)?;
    leg.exchange_id = Some(exchange_id);
    Ok(())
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
    let positions = scoped_positions(raw, symbol)?;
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
            runner.note = if !MOCK
                && run.orders().any(|selector| {
                    !matches!(selector, Selector::Entry(_))
                        && run.leg(selector).status == Status::DeliveryUnknown
                        && run.leg(selector).exchange_id.is_none()
                }) {
                "Blocked · protection delivery is unconfirmed. Verify SL/TP on BingX."
            } else {
                "Blocked · order delivery or executable position needs reconciliation."
            }
            .into();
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

fn manual_request(
    symbol: &str,
    handoff: &ManualHandoff,
    started: i64,
    index: usize,
    now: i64,
) -> (Step, Value) {
    let mut fields = vec![("symbol", symbol.into())];
    let (step, path) = match handoff.unresolved.get(index) {
        Some(unresolved) => {
            let leg = &unresolved.leg;
            fields.push(match &leg.exchange_id {
                Some(exchange_id) => ("orderId", exchange_id.clone()),
                None => ("clientOrderId", leg.id.clone()),
            });
            (ManualCheck::Exact(index), ORDER)
        }
        None => (ManualCheck::Orders, OPEN),
    };
    (
        Step::VerifyManual(started, step),
        io(path, "GET", &fields, true, now),
    )
}

fn verify_manual(
    runner: &mut Runner,
    c: &mut Checkpoint,
    started: i64,
    step: ManualCheck,
    result: &Value,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let symbol = c.engine.settings.symbol.as_str();
    let handoff = c
        .first_sweep_manual
        .get(symbol)
        .ok_or("Missing previous assignment evidence")?;
    let raw = service_response(result)?;
    if !(started..=started + MANUAL_CHECK_MS).contains(&now)
        || (MOCK
            && !raw["observedAt"]
                .as_i64()
                .is_some_and(|at| (started..=now).contains(&at)))
    {
        return Err("The account verification window expired".into());
    }
    if raw["code"] != 0 {
        return Err(match step {
            ManualCheck::Exact(_) => "The earlier order's exact delivery remains unverified",
            _ => "BingX rejected the account check",
        }
        .into());
    }
    let data = &raw["data"];
    match step {
        ManualCheck::Account => {
            let account = c
                .engine
                .account
                .as_ref()
                .ok_or("Missing authorized account")?;
            if account.symbol != symbol
                || account.account_id != handoff.account_id
                || super::account_id(&text(&data["uid"])?) != handoff.account_id
            {
                return Err("Connect the account that held the previous assignment".into());
            }
            if !MOCK
                && handoff
                    .unresolved
                    .iter()
                    .any(|order| order.kind != "LIMIT" && order.leg.exchange_id.is_none())
            {
                return Err(
                    "The earlier protection request has no verified exchange order ID".into(),
                );
            }
            Ok(Some(manual_request(symbol, handoff, started, 0, now)))
        }
        ManualCheck::Exact(index) => {
            let order = handoff
                .unresolved
                .get(index)
                .ok_or("Missing exact delivery identity")?;
            let mut observed = order.leg.clone();
            observe_order(&mut observed, symbol, &order.kind, &order.side, data)?;
            if !observed.status.terminal() {
                return Err("An earlier order still requires manual management".into());
            }
            Ok(Some(manual_request(
                symbol,
                handoff,
                started,
                index + 1,
                now,
            )))
        }
        ManualCheck::Orders => {
            let orders = scoped_open_orders(data, symbol)?;
            if MOCK
                && (raw["complete"] != true
                    || raw["symbol"] != symbol
                    || data["includesConditional"] != true)
            {
                return Err(
                    "The open-order list does not cover all regular and conditional orders".into(),
                );
            }
            if !orders.is_empty() {
                return Err(
                    "Orders remain open on this contract, including conditional orders".into(),
                );
            }
            Ok(Some((
                Step::VerifyManual(started, ManualCheck::Positions),
                io(POSITIONS, "GET", &[("symbol", symbol.into())], true, now),
            )))
        }
        ManualCheck::Positions => {
            if MOCK && (raw["complete"] != true || raw["symbol"] != symbol) {
                return Err("Incomplete position list for this contract".into());
            }
            if !scoped_positions(data, symbol)?
                .as_array()
                .unwrap()
                .is_empty()
            {
                return Err("A position remains open on this contract".into());
            }
            c.first_sweep_manual.remove(symbol);
            c.blocked_symbols.remove(symbol);
            c.new_entries = false;
            runner.watched = None;
            runner.note =
                "Position is flat and all orders are closed. Start to arm a new ladder.".into();
            Ok(None)
        }
    }
}

fn scoped_open_orders<'a>(data: &'a Value, symbol: &str) -> R<&'a [Value]> {
    let rows = data
        .get("orders")
        .unwrap_or(data)
        .as_array()
        .ok_or("Invalid open orders")?;
    if rows.len() > 64 || rows.iter().any(|row| row["symbol"] != symbol) {
        return Err("Invalid open-order scope for this contract".into());
    }
    Ok(rows)
}

fn scoped_positions(data: &Value, symbol: &str) -> R<Value> {
    if !data
        .as_array()
        .is_some_and(|rows| rows.iter().all(|row| row["symbol"] == symbol))
    {
        return Err("Invalid position scope for this contract".into());
    }
    super::positions(data, &json!(symbol))
}

fn receive(
    runner: &mut Runner,
    c: &mut Checkpoint,
    step: Step,
    result: &Value,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let symbol = c.engine.settings.symbol.as_str();
    let symbol_field = [("symbol", symbol.to_string())];
    let read = |step, path| Some((step, io(path, "GET", &symbol_field, true, now)));
    match step {
        Step::VerifyManual(started, step) => verify_manual(runner, c, started, step, result, now),
        Step::PrepareInstrument(settings) => {
            let raw = response(result)?;
            let row = super::contract_row(&raw, &settings.symbol)?;
            let mut account = c
                .engine
                .account
                .clone()
                .ok_or("The account is no longer connected")?;
            account.symbol.clone_from(&settings.symbol);
            account.price_precision = super::contract_precision(&row["pricePrecision"])?;
            account.quantity_precision = super::contract_precision(&row["quantityPrecision"])?;
            account.min_quantity = number(&row["tradeMinQuantity"])?;
            account.min_notional = number(&row["tradeMinUSDT"])?;
            // Balance, leverage and account identity are re-read for this
            // contract before a new crossing can submit orders.
            account.validate()?;
            runner.next_assignment = Some(AssignmentDraft { settings, account });
            Ok(None)
        }
        Step::StartInstrument(settings) => {
            let raw = response(result)?;
            let row = super::contract_row(&raw, &settings.symbol)?;
            let mut account = c
                .engine
                .account
                .clone()
                .ok_or("The account is no longer connected")?;
            account.symbol.clone_from(&settings.symbol);
            account.price_precision = super::contract_precision(&row["pricePrecision"])?;
            account.quantity_precision = super::contract_precision(&row["quantityPrecision"])?;
            account.min_quantity = number(&row["tradeMinQuantity"])?;
            account.min_notional = number(&row["tradeMinUSDT"])?;
            account.observed_at_ms = now;
            account.validate()?;
            c.engine.settings = settings;
            c.engine.account = Some(account);
            c.new_entries = !c.blocked_symbols.contains(&c.engine.settings.symbol);
            runner.note = format!(
                "Contract details confirmed for {}. Waiting for fresh market data.",
                c.engine.settings.symbol
            );
            Ok(None)
        }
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
                return Ok(None);
            }
            if let Some(zone) = runner.selected(quote, now.max(clock), &c.engine.settings)? {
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
            // The host schedules or polls this request without awaiting the
            // transport. Only this serial cycle may apply a completed page.
            runner.history(clock, &c.engine.settings, now)
        }
        Step::ManagedBook => {
            // Protection reconciliation still runs if the public quote fails.
            let run = runner
                .managed
                .as_ref()
                .ok_or("Missing managed order ledger")?;
            Ok(Some(run.read_exact(None, symbol, now)))
        }
        Step::History(clock) => {
            if result["outcome"] == "pending" {
                return Ok(None);
            }
            runner.receive_history(result, clock, &c.engine.settings.zone_timeframe)?;
            // One completed page frees the slot. Start the next read now and
            // yield again so the next quote never waits for candle transport.
            runner.history(clock, &c.engine.settings, now)
        }
        Step::CheckPosition(quote) => {
            let positions = scoped_positions(&response(result)?, symbol)?;
            if !positions.as_array().unwrap().is_empty() {
                return Err(
                    "An existing position on this contract remains under manual management".into(),
                );
            }
            Ok(read(Step::CheckOrders(quote), OPEN))
        }
        Step::CheckOrders(quote) => {
            let raw = response(result)?;
            let orders = scoped_open_orders(&raw, symbol)?;
            if !orders.is_empty() {
                return Err(
                    "An existing order on this contract remains under manual management".into(),
                );
            }
            Ok(read(Step::CheckMode(quote), super::MODE))
        }
        Step::CheckMode(candidate) => {
            let mode = response(result)?;
            if mode["dualSidePosition"] != false && mode["dualSidePosition"] != "false" {
                return Err(
                    "First Sweep requires one-way mode for quantity-scoped reduce-only protection"
                        .into(),
                );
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
            runner.note = if run.ladder.legs.len() == 1 {
                "One resting GTC limit dispatched · waiting for the exchange receipt."
            } else {
                "Three GTC limits dispatched · waiting for each exchange receipt."
            }
            .into();
            run.prepare_entries(c, symbol, now).map(Some)
        }
        Step::SingleEntry => {
            let run = runner.managed.as_mut().ok_or("Missing dispatched limit")?;
            let selector = Selector::Entry(0);
            if !run.has_leg(selector) || run.ladder.legs.len() != 1 {
                return Err("The receipt does not match a single entry".into());
            }
            if result["outcome"] == "not_dispatched" {
                run.leg_mut(selector).observe(Status::Rejected, 0.0)?;
            } else if let Ok(raw) = response(result) {
                let row = raw.get("order").unwrap_or(&raw);
                // A failed receipt is reconciled by the exact client ID.
                let _ = run.observe_exact(selector, symbol, row);
            }
            Ok(Some(run.read_exact(None, symbol, now)))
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
                let leg = run.leg_mut(selector);
                // Only an exact read seals terminal evidence. A batch or
                // cancellation receipt can still race a late execution.
                leg.terminal_confirmed = leg.status.terminal();
            } else if !run.leg(selector).status.terminal() {
                runner.note = "Blocked · exact order evidence is unavailable.".into();
            }
            Ok(Some(run.read_exact(Some(selector), symbol, now)))
        }
        Step::Position => next_for_position(runner, c, symbol, &response(result)?, now),
        Step::Protect(selector) if !MOCK => {
            let run = runner
                .managed
                .as_mut()
                .ok_or("Missing managed protection")?;
            let Ok(raw) = response(result) else {
                runner.note =
                    "Blocked · protection delivery is unconfirmed. Verify SL/TP on BingX.".into();
                return Ok(None);
            };
            // Conditional orders have no caller-assigned ID. Only the response
            // to our admitted POST may bind its exchange ID. A later list or
            // matching price/quantity cannot establish order ownership.
            let row = raw.get("order").unwrap_or(&raw);
            let id = receipt_identity(
                run.leg(selector),
                symbol,
                Managed::order_kind(selector),
                run.side(selector),
                row,
            )?;
            run.leg_mut(selector).exchange_id = Some(id.clone());
            Ok(Some((
                Step::ConfirmProtection(selector),
                io(
                    ORDER,
                    "GET",
                    &[("symbol", symbol.into()), ("orderId", id)],
                    true,
                    now,
                ),
            )))
        }
        Step::Protect(selector) | Step::ConfirmProtection(selector) => {
            let run = runner
                .managed
                .as_mut()
                .ok_or("Missing managed protection")?;
            let Ok(raw) = response(result) else {
                runner.note = "Blocked · protection order is not yet confirmed on BingX.".into();
                return Ok(None);
            };
            run.observe_exact(selector, symbol, &raw)?;
            if matches!(step, Step::ConfirmProtection(_)) {
                let leg = run.leg_mut(selector);
                leg.terminal_confirmed = leg.status.terminal();
            }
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
        || action.starts_with(START_SWITCH_PREFIX)
        || (c.first_sweep.is_some()
            && matches!(
                action,
                "open" | "stop" | CYCLE | RESULT | CHECK_MANUAL | PREPARE_SWITCH | CANCEL_SWITCH
            ))
}

pub(super) fn workspace(input: &Invocation, mut c: Checkpoint) -> R<PackageOutput> {
    let execution = input.execution.as_ref().unwrap_or(&Value::Null);
    let generation = runner_generation(execution);
    let active = execution["running"] == true
        && execution["scope"]["action"] == CYCLE
        && execution["scope"]["access"] == access(true);
    let action = input.action.as_str();
    let switching = action.starts_with(START_SWITCH_PREFIX);
    let now = input.observed_at_ms;
    let mut start_instrument = None;
    if action == START || switching {
        if execution["preparing_start"] != true {
            return Err("Owner-authorized Start for First Sweep is required".into());
        }
        let account = c
            .engine
            .account
            .as_ref()
            .ok_or("Connect the Futures account first")?;
        if account.symbol != c.engine.settings.symbol {
            return Err("Refresh the account limits for the selected contract".into());
        }
        if action == START
            && c.first_sweep
                .as_ref()
                .is_some_and(Runner::has_open_authority)
        {
            return Err("Check manual close before starting a new assignment".into());
        }
        let previous_settings = c.engine.settings.clone();
        let mut next = previous_settings.clone();
        let target_account = if switching {
            let target = c
                .first_sweep
                .as_ref()
                .filter(|runner| runner.switch_action().as_deref() == Some(action))
                .and_then(|runner| runner.next_assignment.as_ref())
                .filter(|target| {
                    target.settings.symbol == target.account.symbol
                        && target.account.account_id == account.account_id
                })
                .ok_or("Review the next assignment before restarting Jack")?;
            next = target.settings.clone();
            Some(target.account.clone())
        } else if let Some(configured) = &input.settings {
            let changes = configured
                .as_object()
                .ok_or("Invalid First Sweep settings")?;
            let mut merged = json!(next);
            merged.as_object_mut().unwrap().extend(changes.clone());
            next = serde_json::from_value(merged).map_err(|_| "Invalid First Sweep settings")?;
            if c.blocked_symbols.contains(&next.symbol) {
                return Err("Check manual close before starting this contract".into());
            }
            if next.symbol != account.symbol {
                start_instrument = Some(next.clone());
            }
            None
        } else {
            None
        };
        next.validate()?;
        if action == START && c.blocked_symbols.contains(&next.symbol) {
            return Err("Check manual close before starting this contract".into());
        }
        let review = (previous_settings.symbol == next.symbol
            && previous_settings.margin == next.margin
            && previous_settings.detection_length == next.detection_length)
            .then(|| {
                c.first_sweep
                    .as_ref()
                    .map(|previous| previous.review.clone())
            })
            .flatten();
        c.retire_assignment()?;
        if let Some(account) = target_account {
            c.engine = crate::State::new(next);
            c.engine.account = Some(account);
        } else {
            c.engine.settings = next;
        }
        c.observation = None;
        c.sweep_assignment = false;
        let mut runner = Runner::new(&c, generation)?;
        if let Some(review) = review {
            runner.review = review;
            runner
                .review
                .enable_ladder_frame(&c.engine.settings.zone_timeframe);
        }
        c.first_sweep = Some(runner);
        c.new_entries =
            start_instrument.is_none() && !c.blocked_symbols.contains(&c.engine.settings.symbol);
    }
    let mut runner = c
        .first_sweep
        .take()
        .ok_or("First Sweep has not been started")?;
    let expected_legs = if c.engine.settings.entry_mode == EntryMode::OneLimit {
        1
    } else {
        3
    };
    if runner
        .managed
        .as_ref()
        .is_some_and(|run| run.ladder.legs.len() != expected_legs)
    {
        return Err("The saved order count differs from the active entry mode".into());
    }
    let mut managed_book_at = None;
    let mut settling_switch = false;
    let can_prepare = (active || execution["enabled"] == true)
        && generation.is_some()
        && runner.generation.as_deref() == generation;
    let request = match action {
        START if start_instrument.is_some() => {
            let settings = start_instrument.as_ref().unwrap();
            Some((
                Step::StartInstrument(settings.clone()),
                io(
                    CONTRACT,
                    "GET",
                    &[("symbol", settings.symbol.clone())],
                    false,
                    now,
                ),
            ))
        }
        START | "open" => None,
        _ if switching => None,
        PREPARE_SWITCH => {
            if !can_prepare {
                return Err("Wait for the current runner to reconnect before Restart".into());
            }
            let updates = input
                .settings
                .as_ref()
                .ok_or("Choose the next assignment first")?;
            let mut configured = json!(c.engine.settings);
            for key in ["symbol", "entry_mode", "zone_timeframe"] {
                if let Some(value) = updates.get(key) {
                    configured[key] = value.clone();
                }
            }
            let next: Settings = serde_json::from_value(configured)
                .map_err(|_| "Invalid instrument, mode or zone timeframe")?;
            next.validate()?;
            let contract = [("symbol", next.symbol.clone())];
            runner.next_assignment = None;
            Some((
                Step::PrepareInstrument(next),
                io(CONTRACT, "GET", &contract, false, now),
            ))
        }
        CANCEL_SWITCH => {
            runner.next_assignment = None;
            runner.switch_request_id = None;
            None
        }
        "stop" => {
            c.new_entries = false;
            runner.note =
                "New entries disabled · previously accepted orders still require reconciliation."
                    .into();
            None
        }
        CHECK_MANUAL => {
            let generation = generation.ok_or("The runner identity is unavailable")?;
            if execution["enabled"] != true {
                return Err("Allow read-only account verification first".into());
            }
            bind_generation(&mut c, &mut runner, generation)?;
            if !c.blocked_symbols.contains(&c.engine.settings.symbol) {
                return Err("This contract is not waiting for manual close".into());
            }
            if !c.first_sweep_manual.contains_key(&c.engine.settings.symbol) {
                runner.note =
                    "Manual check: the previous assignment did not retain delivery evidence."
                        .into();
                None
            } else {
                runner.note = MANUAL_MANAGEMENT.into();
                Some((
                    Step::VerifyManual(now, ManualCheck::Account),
                    io(super::UID, "GET", &[], true, now),
                ))
            }
        }
        CYCLE if !active || generation.is_none() => {
            runner.watched = None;
            runner.note = "Blocked · runner authority is unavailable.".into();
            None
        }
        CYCLE => {
            if bind_generation(&mut c, &mut runner, generation.unwrap())?
                || (!c.new_entries && runner.managed.is_none())
            {
                None
            } else if runner.managed.is_some() {
                Some((
                    Step::ManagedBook,
                    io(
                        ENTRY_BOOK,
                        "GET",
                        &[("symbol", c.engine.settings.symbol.clone())],
                        false,
                        now,
                    ),
                ))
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
            let checking_manual = matches!(context.step, Step::VerifyManual(..));
            settling_switch = matches!(context.step, Step::PrepareInstrument(_));
            let starting_instrument = matches!(context.step, Step::StartInstrument(_));
            if if settling_switch {
                !can_prepare
            } else if starting_instrument {
                execution["enabled"] != true && !active
            } else if checking_manual {
                execution["enabled"] != true
            } else {
                !active
            } {
                return Err("The runner does not have authority for this receipt".into());
            }
            if Some(context.generation.as_str()) != generation
                || context.revision != c.assignment_revision
                || runner.generation.as_deref() != generation
                || result["id"] != context.request_id
                || (if settling_switch {
                    &runner.switch_request_id
                } else {
                    &runner.pending_id
                })
                .as_deref()
                    != Some(context.request_id.as_str())
            {
                return Err("The receipt belongs to a previous or unauthorized runner".into());
            }
            if let Step::Exact(selector)
            | Step::Protect(selector)
            | Step::ConfirmProtection(selector)
            | Step::Cancel(selector) = &context.step
            {
                if !runner
                    .managed
                    .as_ref()
                    .is_some_and(|run| run.has_leg(*selector))
                {
                    return Err("Continuation references an unknown order".into());
                }
            }
            managed_book_at = match context.step {
                Step::ManagedBook => service_response(result)
                    .ok()
                    .and_then(|raw| {
                        crate::paper::quote_observed_at(&raw, &c.engine.settings.symbol)
                    })
                    .filter(|&at| (at..=at + 15_000).contains(&now)),
                _ => context.managed_book_at,
            };
            match receive(&mut runner, &mut c, context.step, result, now) {
                Ok(None) if managed_book_at.is_some() => {
                    let clock = managed_book_at.take().unwrap();
                    // Apply or start background reads only after order checks.
                    runner.history(clock, &c.engine.settings, now)?
                }
                Ok(request) => request,
                Err(reason) if settling_switch => return Err(reason),
                Err(reason) if checking_manual => {
                    runner.note = format!("Manual check: {reason}.");
                    None
                }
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
        managed_book_at,
    });
    if action == PREPARE_SWITCH || settling_switch {
        runner.switch_request_id = zip_context
            .as_ref()
            .map(|pending| pending.request_id.clone());
    } else if switching || matches!(action, START | CYCLE | RESULT | "stop" | CHECK_MANUAL) {
        runner.pending_id = zip_context
            .as_ref()
            .map(|pending| pending.request_id.clone());
    }
    let symbol = &c.engine.settings.symbol;
    // Open projects the same ownership boundary as the scheduled cycle.
    // Leave the checkpoint and handoff transition to that cycle.
    let previous_runner = generation
        .zip(runner.generation.as_deref())
        .is_some_and(|(current, previous)| current != previous);
    let manual_management = c.blocked_symbols.contains(symbol)
        || (action == "open" && previous_runner && runner.has_open_authority());
    let mut view = runner.status(
        &c.engine.settings,
        active,
        c.engine.account.as_ref(),
        manual_management,
        c.new_entries,
        now,
    );
    if can_prepare {
        runner.assignment_controls(&mut view, &c.engine.settings);
    }
    if !c.first_sweep_manual.is_empty()
        && c.first_sweep_manual
            .keys()
            .any(|previous| previous != symbol)
    {
        view["message"] = json!(format!(
            "{}\nEarlier assignments remain under manual management: {}.",
            view["message"].as_str().unwrap(),
            c.first_sweep_manual
                .keys()
                .filter(|previous| previous.as_str() != symbol)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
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

fn remember_manual_handoff(c: &mut Checkpoint, runner: &Runner) {
    if !runner.has_open_authority() {
        return;
    }
    let symbol = &c.engine.settings.symbol;
    c.blocked_symbols.insert(symbol.clone());
    if let (Some(account), Some(managed)) = (&c.engine.account, &runner.managed) {
        let unresolved = managed
            .orders()
            .filter_map(|selector| {
                let leg = managed.leg(selector);
                (leg.status == Status::DeliveryUnknown).then(|| UnresolvedOrder {
                    leg: leg.clone(),
                    kind: Managed::order_kind(selector).into(),
                    side: managed.side(selector).into(),
                })
            })
            .collect();
        c.first_sweep_manual
            .entry(symbol.clone())
            .or_insert_with(|| ManualHandoff {
                account_id: account.account_id.clone(),
                unresolved,
            });
    }
}

fn bind_generation(c: &mut Checkpoint, runner: &mut Runner, generation: &str) -> R<bool> {
    let previous = runner.generation.replace(generation.into());
    if previous.as_deref().is_none_or(|value| value == generation) {
        return Ok(false);
    }
    remember_manual_handoff(c, runner);
    if runner.has_open_authority() {
        runner.note = MANUAL_MANAGEMENT.into();
    }
    runner.managed = None;
    runner.watched = None;
    runner.history_read = None;
    runner.next_assignment = None;
    runner.switch_request_id = None;
    c.assignment_revision = c
        .assignment_revision
        .checked_add(1)
        .ok_or("Runner revision exhausted")?;
    Ok(true)
}

pub(super) fn detach(c: &mut Checkpoint) {
    if let Some(runner) = c.first_sweep.take() {
        remember_manual_handoff(c, &runner);
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn status_separates_frame_progress_from_entry_decision() {
        let checkpoint = Checkpoint::default();
        let mut runner = Runner::new(&checkpoint, Some(&"a".repeat(64))).unwrap();
        runner.note = "Waiting for a new outside-to-inside crossing. No eligible opposite target in the ready snapshots.".into();
        let view = runner.status(
            &checkpoint.engine.settings,
            true,
            None,
            false,
            true,
            1_000_000,
        );
        let details = view["details"].as_str().unwrap();
        for frame in ["15m", "30m", "1H", "4H", "1D"] {
            assert!(details.contains(frame), "missing {frame} progress");
        }
        assert!(details.contains("Listing boundary not confirmed"));
        assert!(details.contains("No eligible opposite target"));
        assert!(view["message"].as_str().unwrap().contains("crossing"));
        assert!(!details.contains("Warming target history"));
        let stopped = runner.status(
            &checkpoint.engine.settings,
            false,
            None,
            false,
            false,
            1_000_000,
        );
        assert!(stopped["details"]
            .as_str()
            .unwrap()
            .contains("No active cycle"));
    }
}
