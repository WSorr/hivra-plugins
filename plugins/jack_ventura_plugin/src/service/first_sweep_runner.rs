//! First Sweep trading runner. The same workspace ABI and persistence
//! boundary apply to every generated exchange request.
#[cfg(feature = "live-first-sweep-v2-entry-only")]
use super::first_sweep::hybrid::HybridEntry;
#[cfg(feature = "jack-product")]
use super::first_sweep::round_entry_price;
#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
use super::first_sweep::StageOnePlan;
use super::first_sweep::{Crossing, Ladder, Leg, Managed, PositionSide, Quote, Status};
use super::{
    access, hash, number, service_response, text, uri, Checkpoint, Invocation, PackageOutput,
    CONTRACT, ENTRY_BOOK, OPEN, ORDER, POSITIONS, R,
};
#[cfg(feature = "jack-product")]
use crate::paper::early_depth::{zone_stop_trigger, EntryProfile};
#[cfg(feature = "jack-product")]
use crate::paper::PaperTarget;
use crate::paper::{
    CandlePage, Configuration, EntryZone, Review, DUET_TARGET_FRAMES, LADDER_TARGET_FRAMES,
    VENUE_CLOCK_URL,
};
use crate::{EntryMode, Settings, DUET, PRODUCT_NAME, TWO_SIDES};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::to_raw_value, Value};
use std::collections::{BTreeMap, BTreeSet};

mod entry_journal;
use entry_journal::{EntryJournal, Market};
#[cfg(feature = "jack-product")]
mod dual_side;
#[cfg(feature = "jack-product")]
pub(super) mod zone_stop;
#[cfg(feature = "jack-product")]
use zone_stop::{CloseOrder, CloseTrigger};

const MOCK: bool = cfg!(feature = "live-first-sweep-mock");
const SANDBOX: bool = cfg!(feature = "live-first-sweep-v2-sandbox");
const ENTRY_ONLY: bool = cfg!(feature = "live-first-sweep-v2-entry-only");
const STAGED_ENTRY: bool = cfg!(any(
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2"
));
pub(super) const PRODUCT: bool = cfg!(feature = "jack-product");
pub(super) const START_LABEL: &str = if MOCK {
    "Start Jack mock"
} else if SANDBOX {
    "Start Jack sandbox"
} else {
    "Start Jack LIVE"
};
pub(super) const START: &str = if DUET {
    "start_ventura_duet"
} else if TWO_SIDES {
    "start_saint_julia"
} else if PRODUCT {
    "start_jack"
} else {
    "start_first_sweep"
};
const CHECK_MANUAL: &str = "check_manual_close";
const PREPARE_SWITCH: &str = "prepare_first_sweep_instrument";
const START_SWITCH_PREFIX: &str = "switch_first_sweep_";
const CANCEL_SWITCH: &str = "cancel_first_sweep_instrument";
const CYCLE: &str = if DUET {
    "ventura_duet_limit_cycle"
} else if TWO_SIDES {
    "saint_julia_limit_cycle"
} else if PRODUCT {
    "jack_limit_cycle"
} else {
    "first_sweep_cycle"
};
const RESULT: &str = if PRODUCT {
    "jack_limit_result"
} else {
    "first_sweep_result"
};
const BATCH: &str = "/openApi/swap/v2/trade/batchOrders";
const CONTEXT_RETRY_MS: i64 = 60_000;
const MANUAL_CHECK_MS: i64 = 15_000;
#[cfg(feature = "jack-product")]
const PROFILE_PREFLIGHT_MS: i64 = 5_000;
#[cfg(feature = "jack-product")]
const TRADE_TICKER: &str = "/openApi/swap/v2/quote/ticker";
const ASSIGNMENT_FIELDS: [&str; 6] = [
    "symbol",
    "entry_mode",
    "zone_timeframe",
    "entry_margin",
    "detection_length",
    "margin",
];
const MANUAL_MANAGEMENT: &str =
    "Earlier orders, position, and SL/TP remain under manual management. New entries are blocked.";
const PRODUCT_MANUAL: &str = "Earlier orders and positions remain manual. You can start another instrument now. On this instrument, a new Start checks for a flat position and no working orders before any entry.";

#[derive(Serialize, Deserialize)]
pub(super) struct Runner {
    review: Review,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order_seed: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "live-first-sweep-v2-entry-only",
        serde(with = "super::first_sweep::watch_checkpoint")
    )]
    zone_watches: Vec<(EntryZone, Crossing)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_quote: Option<Quote>,
    #[serde(default, skip_serializing_if = "EntryJournal::is_empty")]
    entry_journal: EntryJournal,
    consumed: BTreeSet<(i64, bool)>,
    managed: Option<Managed>,
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stage_one: Option<StageOnePlan>,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dual_side: Option<dual_side::OppositeSide>,
    note: String,
    last_closed: Option<String>,
    context_errors: BTreeMap<String, String>,
    #[serde(default)]
    context_retry_at: BTreeMap<String, i64>,
    #[serde(default)]
    pending_id: Option<String>,
    #[serde(default)]
    history_read: Option<HistoryRead>,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pre_entry_profile: Option<PreEntryProfile>,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    add_on_preflight_quote: Option<Quote>,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_sweep_read: Option<CandlePage>,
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
    #[serde(default, skip_serializing_if = "PositionSide::is_both")]
    position_side: PositionSide,
    #[cfg(feature = "jack-product")]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    close_position: bool,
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
    target: Option<crate::paper::PaperTarget>,
    quote: Quote,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outside: Option<Quote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    add_ons_checked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flat_checked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "PositionSide::is_both")]
    position_side: PositionSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified_account_id: Option<String>,
}

#[cfg(feature = "jack-product")]
#[derive(Serialize, Deserialize)]
struct PreEntryProfile {
    zone: EntryZone,
    result: R<EntryProfile>,
}

#[cfg(feature = "jack-product")]
#[derive(Clone, Serialize, Deserialize)]
struct ProfileRead {
    candidate: Candidate,
    profile: EntryProfile,
    page: CandlePage,
    started_at: i64,
}

#[cfg(feature = "jack-product")]
#[derive(Clone, Serialize, Deserialize)]
struct AddOnRecheck {
    quote: Quote,
    account: Option<crate::AccountSnapshot>,
    position_at: i64,
    #[serde(default)]
    protection_checked: bool,
}

#[cfg(feature = "jack-product")]
#[derive(Clone, Serialize, Deserialize)]
struct TakeProfitCheck {
    target: PaperTarget,
    market_at: i64,
    quantity: f64,
}

#[cfg(feature = "jack-product")]
impl AddOnRecheck {
    fn request(
        symbol: &str,
        quote: Quote,
        account: Option<crate::AccountSnapshot>,
        now: i64,
    ) -> (Step, Value) {
        (
            Step::AddOnPosition(Self {
                quote,
                account,
                position_at: now,
                protection_checked: false,
            }),
            io(POSITIONS, "GET", &[("symbol", symbol.into())], true, now),
        )
    }
}

#[cfg(feature = "jack-product")]
impl ProfileRead {
    fn request(self, symbol: &str, now: i64) -> (Step, Value) {
        let request = candle_request(&self.page, symbol, now);
        (Step::PreEntryProfile(self), request)
    }
}

#[derive(Clone, Serialize, Deserialize)]
enum HistoryRead {
    Listing(i64),
    Page(i64, CandlePage),
}

impl HistoryRead {
    fn request(&self, symbol: &str, now: i64) -> Value {
        let mut request = match self {
            Self::Listing(_) => io(CONTRACT, "GET", &[("symbol", symbol.into())], false, now),
            Self::Page(_, page) => candle_request(page, symbol, now),
        };
        request["background"] = json!(true);
        request
    }
}

fn candle_request(page: &CandlePage, symbol: &str, now: i64) -> Value {
    let fields = [
        ("symbol", symbol.into()),
        ("interval", page.timeframe.clone()),
        ("startTime", page.start_ms.to_string()),
        ("endTime", page.end_ms.to_string()),
        ("limit", page.limit.to_string()),
    ];
    let mut request = io(super::CANDLES, "GET", &fields, false, now);
    if page.limit > 96 {
        request["max_response_bytes"] = json!(24 * 1024);
    }
    request
}

#[cfg(feature = "jack-product")]
fn background_candle_request(page: &CandlePage, symbol: &str, now: i64) -> Value {
    let mut request = candle_request(page, symbol, now);
    request["background"] = json!(true);
    request
}

#[derive(Clone, Serialize, Deserialize)]
enum Step {
    Clock,
    #[cfg(feature = "jack-product")]
    PendingLimitClock,
    #[cfg(feature = "jack-product")]
    PositionBook,
    Book(i64),
    ManagedBook,
    History(i64),
    CheckPosition(Candidate),
    #[cfg(feature = "jack-product")]
    PreEntryProfile(ProfileRead),
    #[cfg(feature = "jack-product")]
    ZoneStopPosted,
    #[cfg(feature = "jack-product")]
    ZoneStopExact,
    #[cfg(feature = "jack-product")]
    StopInventory(i64),
    #[cfg(feature = "jack-product")]
    ReplacementStop(i64, CloseOrder),
    #[cfg(feature = "jack-product")]
    TakeProfitQuote {
        position_at: i64,
        quantity: f64,
    },
    #[cfg(feature = "jack-product")]
    TakeProfitInventory(TakeProfitCheck),
    #[cfg(feature = "jack-product")]
    TakeProfitPosition(TakeProfitCheck),
    #[cfg(feature = "jack-product")]
    TakeProfitStop(TakeProfitCheck),
    #[cfg(feature = "jack-product")]
    TakeProfitPosted,
    #[cfg(feature = "jack-product")]
    TakeProfitExact,
    #[cfg(feature = "jack-product")]
    AddOnPosition(AddOnRecheck),
    #[cfg(feature = "jack-product")]
    AddOnTakeProfit(AddOnRecheck),
    #[cfg(feature = "jack-product")]
    AddOnStop(AddOnRecheck),
    #[cfg(feature = "jack-product")]
    SweepDepth(i64),
    #[cfg(feature = "jack-product")]
    DrainSweep,
    CheckOrders(Candidate),
    CheckMode(Candidate),
    AccountUid(Candidate),
    Balance(Candidate),
    Leverage(Candidate, f64),
    EntryContract(Candidate, crate::AccountSnapshot),
    Recheck(Candidate, crate::AccountSnapshot),
    Batch,
    SingleEntry,
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOnePosted(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneExact(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOnePosition,
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    EntryOnlyPosition(i64),
    #[cfg(feature = "jack-product")]
    PositionAfterLookupFailure(i64),
    #[cfg(feature = "jack-product")]
    ExitOpen {
        checked_at: i64,
        flat: bool,
    },
    #[cfg(feature = "jack-product")]
    ExitCancelCheck {
        checked_at: i64,
        target: ExitOrder,
    },
    #[cfg(feature = "jack-product")]
    ExitCancelled,
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    EntryOnlyAddQuote(i64),
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    EntryOnlyOpen(i64),
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    EntryOnlyFlat(i64),
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    HybridBook,
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    HybridVolume,
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneStopPosted(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneStopExact(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneTakePosted(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneTakeExact(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneExitExact(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneCancel(usize),
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    StageOneOpen,
    Exact(Selector),
    Position,
    Protect(Selector),
    ConfirmProtection(Selector),
    Cancel(Selector),
    VerifyManual(i64, ManualCheck),
    PrepareInstrument(Settings),
    ConfirmContract,
}

impl Step {
    fn entry_preflight_stage(&self) -> Option<&'static str> {
        match self {
            Self::CheckPosition(_) => Some("Position check"),
            Self::CheckOrders(_) => Some("Open order check"),
            Self::CheckMode(_) => Some("Position mode check"),
            Self::AccountUid(_) => Some("Account identity check"),
            Self::Balance(_) => Some("Balance check"),
            Self::Leverage(..) => Some("Leverage check"),
            Self::EntryContract(..) => Some("Contract limits check"),
            Self::Recheck(..) => Some("Final quote and order sizing check"),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Pending {
    invocation: String,
    revision: u64,
    request_id: String,
    step: Step,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_book_at: Option<i64>,
}

#[cfg(feature = "jack-product")]
#[derive(Clone, Serialize, Deserialize)]
struct ExitOrder {
    id: String,
    entry: bool,
}

pub(super) fn schedule() -> Value {
    json!({"version":2,"action":CYCLE,"interval_seconds":5,"cadence":"fixed","access":access(true),
    "description":if DUET {
        "Ventura Duet uses BingX Hedge Mode and splits total margin equally. A closed JackV reclaim and JV Visits return at the same band arm a passive retest. LONG and SHORT are managed separately. Each side can place two add-ons, a stop and an opposite liquidity target. Stop leaves accepted orders on BingX."
    } else if TWO_SIDES {
        "Saint Julia uses BingX Hedge Mode. The entry margin is split between independent long and short setups. Each side has its own entry, add-ons, stop and take profit. After an exit, Saint Julia can cancel the remaining orders from this run on that side. Stop leaves accepted orders on BingX."
    } else if PRODUCT {
        "Jack can place a passive entry, then a stop, up to two add-ons and a whole-position take profit at the nearest confirmed untouched opposite liquidity line. After an exit, Jack can cancel remaining orders from this run. Stop leaves accepted orders on BingX."
    } else if MOCK || SANDBOX {
        "Jack uses the selected confirmed zone timeframe and submits orders to the offline exchange mock."
    } else if ENTRY_ONLY {
        "Jack opens positions on the connected BingX Futures account. Manage exits and any unfilled limits manually."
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
    // Account-wide inventory must fit a complete parse within the WASM fuel budget.
    // Never truncate the inventory to fit or treat a failed read as an empty list.
    let response_limit = if path == OPEN { 48 * 1024 } else { 16 * 1024 };
    let mut request = json!({"kind":"http.request","method":method,"url":url,"max_response_bytes":response_limit,
        "id":format!("fs-{}", &hash(&json!([url,method,now]))[..24]),"continuation":RESULT});
    if signed {
        request["credential"] = json!("default");
        request["auth"] = json!({"headers":{"X-BX-APIKEY":{"field":"api_key"}},
            "hmac_query":{"parameter":"signature","field":"secret_key"}});
    }
    request
}

fn open_orders_request(symbol: &str, now: i64) -> Value {
    if ENTRY_ONLY {
        // BingX can return other contracts even when a symbol is supplied.
        // Request the full inventory before selecting this contract locally.
        io(OPEN, "GET", &[], true, now)
    } else {
        io(OPEN, "GET", &[("symbol", symbol.into())], true, now)
    }
}

fn venue_clock_request(step: Step, now: i64) -> R<(Step, Value)> {
    let path = VENUE_CLOCK_URL
        .split_once(".com")
        .map(|(_, path)| path)
        .ok_or("Venue clock path is unavailable")?;
    Ok((step, io(path, "GET", &[], false, now)))
}

fn response(result: &Value) -> R<Value> {
    let mut p = service_response(result)?;
    if p["code"] != 0 {
        return Err("BingX rejected the request".into());
    }
    Ok(p["data"].take())
}

fn book_quote(result: &Value, symbol: &str) -> R<Quote> {
    let raw = service_response(result)?;
    let at = crate::paper::quote_observed_at(&raw, symbol)
        .ok_or("Fresh BingX bid and ask are unavailable")?;
    let book = &raw["data"]["book_ticker"];
    Ok(Quote {
        at,
        bid: number(&book["bid_price"])?,
        ask: number(&book["ask_price"])?,
    })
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

pub(super) fn entry_fields(settings: &Settings, draft: bool) -> [Value; 2] {
    [
        json!({"id":"entry_mode", "label":if draft {"Draft entry mode"} else {"Entry mode"},
            "type":"choice", "value":settings.entry_mode.label(), "source":{"action":"entry_modes"}}),
        json!({"id":"zone_timeframe", "label":if draft {"Draft zone timeframe"} else {"Zone timeframe"},
            "type":"choice", "value":settings.zone_timeframe, "source":{"action":"zone_timeframes"}}),
    ]
}

impl Runner {
    fn new(c: &Checkpoint, seed: Option<&str>) -> R<Self> {
        let settings = &c.engine.settings;
        let mut review = if ENTRY_ONLY {
            Review::for_entry(settings)?
        } else {
            let mut review = Review::new(Configuration {
                symbol: settings.symbol.clone(),
                detection_length: settings.detection_length,
                margin: settings.margin,
                ..Configuration::default()
            })?;
            review.enable_ladder_target_frames();
            review.enable_ladder_frame(&settings.zone_timeframe);
            review
        };
        if DUET {
            for tf in DUET_TARGET_FRAMES {
                review.enable_ladder_frame(tf);
            }
        }
        let frame = timeframe_label(&settings.zone_timeframe);
        let note = if settings.entry_mode.rests_in_zone() {
            format!("Waiting for confirmed {frame} history and a zone for a resting limit.")
        } else if ENTRY_ONLY {
            format!("Waiting for confirmed {frame} history and a live approach to the line.")
        } else {
            format!("Waiting for confirmed {frame} history and a fresh outside quote.")
        };
        Ok(Self {
            review,
            order_seed: seed.map(str::to_owned),
            zone_watches: Vec::new(),
            last_quote: None,
            entry_journal: EntryJournal::default(),
            consumed: BTreeSet::new(),
            managed: None,
            #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
            stage_one: None,
            #[cfg(feature = "jack-product")]
            dual_side: TWO_SIDES.then(|| dual_side::OppositeSide::new(note.clone())),
            note,
            last_closed: None,
            context_errors: BTreeMap::new(),
            context_retry_at: BTreeMap::new(),
            pending_id: None,
            history_read: None,
            #[cfg(feature = "jack-product")]
            pre_entry_profile: None,
            #[cfg(feature = "jack-product")]
            add_on_preflight_quote: None,
            #[cfg(feature = "jack-product")]
            finished_sweep_read: None,
            next_assignment: None,
            switch_request_id: None,
        })
    }

    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    fn stages(&self) -> impl Iterator<Item = &StageOnePlan> {
        let plans = self.stage_one.iter();
        #[cfg(feature = "jack-product")]
        let plans = plans.chain(self.dual_side.iter().filter_map(|side| side.plan.as_ref()));
        plans
    }

    pub(super) fn has_open_authority(&self) -> bool {
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        if self
            .stages()
            .any(|plan| plan.orders.iter().any(|o| o.leg.status != Status::Planned))
        {
            return true;
        }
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
                let frames = if DUET && entry_current {
                    DUET_TARGET_FRAMES.as_slice()
                } else if entry_current && !self.review.entry_history_for(entry_frame[0]) {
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

    fn refresh_listing(&mut self, raw: &Value, clock: i64) -> R<bool> {
        let changed = self.review.assess_listing(raw, clock)?;
        if changed {
            self.zone_watches.clear();
            self.last_quote = None;
            self.consumed.clear();
            self.context_errors.clear();
            self.context_retry_at.clear();
            #[cfg(feature = "jack-product")]
            {
                self.pre_entry_profile = None;
                self.add_on_preflight_quote = None;
            }
        }
        Ok(changed)
    }

    #[cfg(feature = "jack-product")]
    fn pre_entry(&mut self, candidate: Candidate, settings: &Settings, now: i64) -> (Step, Value) {
        if !self
            .pre_entry_profile
            .as_ref()
            .is_some_and(|saved| saved.zone == candidate.zone)
        {
            let frame = &settings.zone_timeframe;
            if let Some((profile, page)) =
                EntryProfile::new(&candidate.zone, frame).and_then(|profile| {
                    let page = profile.next_page(&candidate.zone, frame)?;
                    Some((profile, page))
                })
            {
                self.note =
                    "Freezing add-on prices from closed candles before placing the first limit."
                        .into();
                return ProfileRead {
                    candidate,
                    profile,
                    page,
                    started_at: now,
                }
                .request(&settings.symbol, now);
            }
            self.pre_entry_profile = Some(PreEntryProfile {
                zone: candidate.zone.clone(),
                result: Err("No bounded closed profile is available for this zone".into()),
            });
        }
        (
            Step::CheckPosition(candidate),
            io(
                POSITIONS,
                "GET",
                &[("symbol", settings.symbol.clone())],
                true,
                now,
            ),
        )
    }

    fn receive_history(&mut self, result: &Value, clock: i64, entry_frame: &str) -> R<()> {
        match self
            .history_read
            .take()
            .ok_or("Missing background history request")?
        {
            HistoryRead::Listing(request_clock) => {
                self.refresh_listing(&service_response(result)?, request_clock)?;
            }
            HistoryRead::Page(request_clock, page) => {
                let staged = (|| {
                    let mut lane = self.review.lane(&page.timeframe)?;
                    lane.stage_workspace_page(request_clock, &page, &service_response(result)?)?;
                    lane.compact_ladder_observations();
                    self.review.merge_lane(lane, request_clock)?;
                    Ok(())
                })();
                if let Err(reason) = staged {
                    self.review.interrupt_frame(&page.timeframe)?;
                    if page.timeframe == entry_frame {
                        self.interrupt_observation();
                        return Err(reason);
                    }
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

    fn interrupt_observation(&mut self) {
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        for (_, watch) in &mut self.zone_watches {
            *watch = Crossing::wait_for_outside();
        }
        #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
        self.zone_watches.clear();
    }

    fn selected(
        &mut self,
        quote: Quote,
        clock: i64,
        now: i64,
        engine: &crate::State,
        revision: u64,
    ) -> R<Option<(EntryZone, Option<Quote>)>> {
        let settings = &engine.settings;
        let now = now.max(clock);
        quote.validate(now)?;
        if self.last_quote.is_some_and(|last| quote.at <= last.at) {
            return Ok(None);
        }
        let previous = self.last_quote.replace(quote);
        if ENTRY_ONLY && settings.entry_mode == EntryMode::FirstSweep {
            self.entry_journal.observe(revision, quote);
        }
        let frame = timeframe_label(&settings.zone_timeframe);
        if !self
            .review
            .entry_snapshot_ready(&settings.zone_timeframe, clock)
        {
            self.interrupt_observation();
            self.note = if PRODUCT {
                format!(
                    "Loading confirmed {frame} candles for {}. Waiting for the zone snapshot.",
                    settings.symbol
                )
            } else {
                format!("Blocked · no usable confirmed {frame} zone snapshot is available.")
            };
            return Ok(None);
        }
        let book = if DUET {
            self.review.duet_entries(&settings.zone_timeframe, clock)
        } else {
            self.review.entry_zones_for(&settings.zone_timeframe, clock)
        };
        let zones = book
            .into_iter()
            .filter(|zone| !self.consumed.contains(&key(zone)) && quote.at >= zone.known_ms);
        #[cfg(feature = "jack-product")]
        let zones = zones.filter(|zone| {
            self.dual_side
                .as_ref()
                .is_none_or(|side| side.buy == zone.buy)
        });
        if settings.entry_mode.rests_in_zone() {
            let candidates = zones.filter(|zone| quote.can_rest(zone, settings.entry_mode));
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            let mut off_grid = 0;
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            let candidates = candidates.filter(|zone| {
                let fits = engine.account.as_ref().is_none_or(|account| {
                    super::first_sweep::passive_price(
                        zone,
                        settings.entry_mode,
                        account.price_precision,
                    )
                    .is_some()
                });
                if !fits {
                    off_grid += 1;
                }
                fits
            });
            let nearest = candidates.min_by(|a, b| {
                (a.line - quote.price(a.buy))
                    .abs()
                    .total_cmp(&(b.line - quote.price(b.buy)).abs())
                    .then_with(|| key(a).cmp(&key(b)))
            });
            if nearest.is_none() {
                self.note = if DUET {
                    format!("Waiting for {frame} JackV + JV Visits confirmation and a passive retest price.")
                } else if PRODUCT {
                    format!("Waiting for an unused {frame} line where a passive limit can rest.")
                } else {
                    format!("Waiting for an unused {frame} zone with a fresh approach quote.")
                };
                #[cfg(feature = "live-first-sweep-v2-entry-only")]
                if off_grid > 0 {
                    self.note = format!("Waiting: none of {off_grid} eligible {frame} zones contains a tradable entry tick.");
                }
            }
            return Ok(nearest.map(|zone| (zone, None)));
        }

        let old_watches = std::mem::take(&mut self.zone_watches);
        let mut crossed = Vec::new();
        let mut unarmed: Option<(EntryZone, &str)> = None;
        for zone in zones {
            // A line only inherits a sample if we observed this exact geometry.
            let mut watch = old_watches
                .iter()
                .find(|(old, _)| old == &zone)
                .map(|(_, watch)| watch.clone())
                .unwrap_or_else(|| {
                    #[cfg(feature = "live-first-sweep-v2-entry-only")]
                    if old_watches.iter().any(|(old, _)| key(old) == key(&zone)) {
                        return Crossing::wait_for_outside();
                    }
                    Crossing::default()
                });
            let anchor = watch.arm_quote(&zone, now);
            let before = watch.previous_quote();
            if ENTRY_ONLY
                && anchor.is_none()
                && quote.inside(&zone)
                && !before.is_some_and(|earlier| earlier.inside(&zone))
                && !self.entry_journal.visit_logged(revision, &zone)
                && unarmed.as_ref().is_none_or(|(other, _)| {
                    (zone.line - quote.price(zone.buy)).abs()
                        < (other.line - quote.price(other.buy)).abs()
                })
            {
                let reason = match before {
                    None => "The first observed quote for this line was already inside",
                    Some(earlier) if earlier.outside(&zone) => "The outside quote had expired",
                    Some(_) if cfg!(feature = "live-first-sweep-v2-entry-only") => {
                        "A new outside quote is required after an inside visit or observation gap"
                    }
                    Some(_) => "No fresh outside quote preceded this inside quote",
                };
                unarmed = Some((zone.clone(), reason));
            }
            if watch.observe(&zone, quote, now)? {
                if let Some(anchor) = anchor {
                    crossed.push((zone.clone(), anchor));
                }
            }
            self.zone_watches.push((zone, watch));
        }
        // Compare how far into the last quote move each line was crossed.
        // Equal-price lines are ordered by origin, then by stable side identity.
        let progress = |zone: &EntryZone, outside: Quote| {
            let from = previous.unwrap_or(outside).price(zone.buy);
            (zone.line - from) / (quote.price(zone.buy) - from)
        };
        let first = crossed
            .into_iter()
            .min_by(|(a, a_outside), (b, b_outside)| {
                progress(a, *a_outside)
                    .total_cmp(&progress(b, *b_outside))
                    .then_with(|| key(a).cmp(&key(b)))
            });
        if ENTRY_ONLY {
            if let Some((zone, outside)) = &first {
                self.entry_journal.record(
                    settings,
                    revision,
                    zone.clone(),
                    Some(*outside),
                    quote,
                    Market::Checking,
                );
            } else if let Some((zone, reason)) = unarmed {
                self.entry_journal.record(
                    settings,
                    revision,
                    zone,
                    None,
                    quote,
                    Market::NotSent {
                        reason: reason.into(),
                    },
                );
            }
        }
        if first.is_none() {
            self.note = if self.zone_watches.is_empty() {
                format!("Waiting for an unused {frame} zone.")
            } else if let Some(zone) = self.armed_line(quote, now, None) {
                if !STAGED_ENTRY {
                    if let Some(target) =
                        self.review
                            .ladder_target(zone.buy, (quote.bid + quote.ask) / 2.0, clock)
                    {
                        self.note = format!(
                            "Waiting for the first fresh crossing from outside the {frame} line. {} target ready at {:.8}.",
                            target.timeframe, target.price
                        );
                        return Ok(None);
                    }
                }
                format!("Waiting for the first fresh crossing of an armed {frame} line.")
            } else if cfg!(feature = "live-first-sweep-v2-entry-only") {
                format!("Waiting for a fresh approach to a {frame} line; an inside visit requires a new outside quote.")
            } else {
                format!("Waiting for a fresh outside quote on a {frame} line.")
            };
        }
        Ok(first.map(|(zone, outside)| (zone, Some(outside))))
    }

    fn armed_line(&self, quote: Quote, now: i64, buy: Option<bool>) -> Option<&EntryZone> {
        self.zone_watches
            .iter()
            .filter(|(zone, watch)| {
                buy.is_none_or(|side| side == zone.buy) && watch.arm_quote(zone, now).is_some()
            })
            .map(|(zone, _)| zone)
            .min_by(|a, b| {
                (a.line - quote.price(a.buy))
                    .abs()
                    .total_cmp(&(b.line - quote.price(b.buy)).abs())
                    .then_with(|| key(a).cmp(&key(b)))
            })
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
        let manual_message = if PRODUCT {
            PRODUCT_MANUAL
        } else {
            MANUAL_MANAGEMENT
        };
        let message = if manual_management {
            manual_message
        } else {
            &self.note
        };
        let price_dp = limits.map_or(8, |account| account.price_precision as usize);
        let qty_dp = limits.map_or(8, |account| account.quantity_precision as usize);
        let frame = timeframe_label(&settings.zone_timeframe);
        let strategy = if DUET {
            "JackV + JV Visits · confirmed return and retest"
        } else if TWO_SIDES {
            "Long and short line limits + volume add-ons"
        } else if PRODUCT {
            "Line limit + volume add-ons"
        } else {
            settings.entry_mode.label()
        };
        let mut view = json!({"title":PRODUCT_NAME,"summary":format!(
            "{} · {frame} {} · {}\nDetection length {} · Cluster margin {}",
            settings.symbol, strategy,
            if MOCK || SANDBOX { "Offline exchange mock" } else { "BingX LIVE" },
            settings.detection_length, settings.margin),
            "message":message,"details":"","details_title":if ENTRY_ONLY { "Entry orders" } else { "Orders and protection" },"fields":[],"actions":[],
            "rows":[],"columns":["Client order ID","Price","Quantity","Filled","Status"],"schedule":schedule()});
        if DUET {
            view["summary"] = json!(format!(
                "{} · {frame} · BingX LIVE · LONG + SHORT\nJackV + JV Visits · 3 visits · confirmed return · passive retest\nTP: nearest intact zone · entry TF + 5m–1D\nShared lookback {} · JackV margin {} · Visits 0.35 ATR / 1 ATR / 2 bars",
                settings.symbol, settings.detection_length, settings.margin
            ));
        }
        if PRODUCT {
            #[cfg(feature = "jack-product")]
            if running {
                let margin = settings.entry_margin;
                let allocation = if TWO_SIDES {
                    let per_side = margin / 2.0;
                    format!("Total entry margin {margin} USDT\nLONG {per_side} USDT · SHORT {per_side} USDT")
                } else {
                    format!("Entry margin {margin} USDT")
                };
                view["summary"] = json!(format!(
                    "{}\n{allocation}\nStop loss beyond zone {}%",
                    view["summary"].as_str().unwrap_or_default(),
                    settings.zone_stop_percent
                ));
            }
            let mut fields = assignment_fields(settings);
            if running || manual_management || self.has_open_authority() {
                fields[0]["change_notice"] = json!(format!(
                    "Existing {} orders and positions stay under manual management.",
                    settings.symbol
                ));
            }
            view["fields"] = json!(fields);
            view["actions"] = json!([{
                "id":START, "label":if TWO_SIDES {
                    if running { format!("Restart {PRODUCT_NAME}") } else { format!("Start {PRODUCT_NAME}") }
                } else if running { "Restart Jack".to_owned() } else { "Start Jack".to_owned() }, "host":"workspace.start"
            }]);
            if running {
                view["actions"].as_array_mut().unwrap().push(json!({
                    "id":"stop_automation", "label":"Stop automation", "host":"workspace.stop", "settings":false
                }));
            }
        }
        if manual_management {
            if !PRODUCT {
                view["access"] = access(false);
                view["actions"] = json!([{"id":CHECK_MANUAL,"label":"Check manual close","host":"workspace.authorize","settings":false}]);
            }
            if self.note.starts_with("Manual check:") {
                view["message"] = json!(format!("{manual_message}\n{}", self.note));
            }
            if !PRODUCT {
                self.entry_journal.append_to_view(&mut view);
                return view;
            }
        }
        if !PRODUCT {
            view["actions"] = if running
                && (accepting_entries || self.managed.is_some() || {
                    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
                    {
                        self.stage_one.is_some()
                    }
                    #[cfg(not(any(
                        feature = "live-first-sweep-mock",
                        feature = "live-first-sweep-v2"
                    )))]
                    {
                        false
                    }
                }) {
                json!([{"id":"stop","label":"Stop new entries","settings":false}])
            } else {
                view["fields"] = json!(assignment_fields(settings));
                json!([{"id":START,"label":START_LABEL,"host":"workspace.start"}])
            };
        }
        if let Some(last) = &self.last_closed {
            view["details"] = json!(last);
        }
        if self.managed.is_none() {
            let elapsed = |age: i64| {
                if age < 0 {
                    "exchange time ahead".to_owned()
                } else if age < 60_000 {
                    format!("{}s ago", age / 1000)
                } else {
                    crate::age(now, now.saturating_sub(age))
                }
            };
            let mut snapshot = self.review.ladder_snapshot_age_ms(now).map_or_else(
                || "Candle history: exchange time unavailable".to_string(),
                |age| format!("Candle history checked {}", elapsed(age)),
            );
            if !running {
                snapshot.insert_str(0, "No active cycle. ");
            }
            let mut frames = vec![settings.zone_timeframe.as_str()];
            if DUET {
                frames.extend(
                    DUET_TARGET_FRAMES
                        .into_iter()
                        .filter(|tf| *tf != settings.zone_timeframe),
                );
            } else if !self.review.entry_history_for(&settings.zone_timeframe) {
                frames.extend(
                    LADDER_TARGET_FRAMES
                        .iter()
                        .copied()
                        .filter(|timeframe| *timeframe != settings.zone_timeframe),
                );
            }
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
            let quote_status = self.last_quote.map_or_else(String::new, |quote| {
                let label = if !running {
                    "Last quote · stopped"
                } else if quote.validate(now).is_err() {
                    "Stale quote"
                } else {
                    "Quote"
                };
                let mut lines = vec![format!(
                    "{label} · {}\nBid {:.8} · Ask {:.8}",
                    elapsed(now.saturating_sub(quote.at)),
                    quote.bid,
                    quote.ask
                )];
                for buy in [true, false] {
                    if let Some((zone, _)) = self
                        .zone_watches
                        .iter()
                        .filter(|(zone, watch)| {
                            zone.buy == buy && watch.arm_quote(zone, now).is_some()
                        })
                        .min_by(|(a, _), (b, _)| {
                            (a.line - quote.price(buy))
                                .abs()
                                .total_cmp(&(b.line - quote.price(buy)).abs())
                        })
                    {
                        lines.push(format!(
                            "{} armed at {:.8}",
                            if buy { "BUY (ask)" } else { "SELL (bid)" },
                            zone.line
                        ));
                    }
                }
                format!("\n{}", lines.join("\n"))
            });
            view["details"] = json!(if TWO_SIDES {
                format!("{snapshot}\n{progress}{quote_status}")
            } else {
                format!(
                    "{snapshot}\n{progress}\n\n{}{quote_status}{last_closed}",
                    self.note
                )
            });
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
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        if let Some(plan) = self.stage_one.as_ref().filter(|_| !TWO_SIDES) {
            #[cfg(feature = "jack-product")]
            let protected_entry = plan.zone_stop.is_some();
            #[cfg(not(feature = "jack-product"))]
            let protected_entry = false;
            view["details_title"] = json!(if cfg!(feature = "live-first-sweep-v2-entry-only") {
                if protected_entry {
                    "Entry orders, SL and TP"
                } else {
                    "Entry orders · manual protection"
                }
            } else {
                "Entry and protection"
            });
            let target = plan.target.as_ref().map_or_else(
                || "TP awaiting a post-entry opposite zone".to_string(),
                |target| format!("Fixed {} TP {:.8}", target.timeframe, target.price),
            );
            view["details"] = json!(if ENTRY_ONLY {
                let mut details = format!(
                    "{frame} {} line {:.8} · far boundary {:.8}.",
                    if plan.zone.buy { "sellside" } else { "buyside" },
                    plan.zone.line,
                    plan.zone.far,
                );
                #[cfg(feature = "jack-product")]
                if let Some(stop) = &plan.zone_stop {
                    details.push_str(&format!("\n{}", stop.note(plan.stop_reference)));
                    if plan.add_ons_closed {
                        details.push_str(
                            "\nProfit stop confirmed · further add-ons disabled for this position.",
                        );
                    }
                    details.push_str(&format!("\n{}", take_profit_note(plan)));
                }
                if !protected_entry {
                    details.push_str(" Manage exits and any unfilled orders manually.");
                }
                if !plan.position_side.is_both() {
                    details.push_str(&format!(
                        "\nHedge position side {}.",
                        plan.position_side.as_str()
                    ));
                }
                if let Some((outside, inside)) = plan.crossing {
                    details.push_str(&format!(
                        "\n{} crossed from {:.8} at {} ms UTC to {:.8} at {} ms UTC.",
                        if plan.zone.buy { "Ask" } else { "Bid" },
                        outside.price(plan.zone.buy),
                        outside.at,
                        inside.price(plan.zone.buy),
                        inside.at
                    ));
                }
                #[cfg(feature = "live-first-sweep-v2-entry-only")]
                if let Some(hybrid) = &plan.hybrid {
                    details.push('\n');
                    details.push_str(&hybrid.description(&plan.zone));
                }
                for order in &plan.orders {
                    if let Some(exchange) = &order.leg.exchange_id {
                        details.push_str(&format!(
                            "\n{} · client {} · exchange {}",
                            order.kind, order.leg.id, exchange
                        ));
                        if let Some(price) = order.average_fill {
                            details.push_str(&format!(
                                " · {} filled at average {price}",
                                order.leg.filled
                            ));
                        }
                    }
                    if let Some(note) = &order.note {
                        details.push_str(&format!(
                            "\n{} at {:.8} · {note}",
                            order.kind, order.leg.price
                        ));
                    }
                }
                #[cfg(feature = "jack-product")]
                if let Some(last) = &self.last_closed {
                    details.push_str("\n\nPrevious setup · ");
                    details.push_str(last);
                }
                details
            } else {
                format!(
                    "{} line {:.8}; stop {:.8}; {}. MARKET and two limits share one budget.",
                    frame, plan.zone.line, plan.stop_reference, target
                )
            });
            let mut rows = plan
                .orders
                .iter()
                .map(|order| {
                    json!([
                        order.leg.id,
                        format!("{} {:.8}", order.kind, order.leg.price),
                        format!("{:.*}", qty_dp, order.leg.quantity),
                        format!("{:.*}", qty_dp, order.leg.filled),
                        if order.leg.exchange_id.is_none()
                            && order
                                .note
                                .as_ref()
                                .is_some_and(|note| note.starts_with("Not sent"))
                        {
                            "Not sent".to_string()
                        } else {
                            format!("{:?}", order.leg.status)
                        },
                    ])
                })
                .collect::<Vec<_>>();
            for (kind, legs) in [("SL", &plan.stops), ("TP", &plan.takes)] {
                rows.extend(legs.iter().map(|leg| {
                    json!([
                        leg.id,
                        format!("{} {:.8}", kind, leg.price),
                        format!("{:.*}", qty_dp, leg.quantity),
                        format!("{:.*}", qty_dp, leg.filled),
                        format!("{:?}", leg.status),
                    ])
                }));
            }
            view["rows"] = json!(rows);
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
        #[cfg(feature = "jack-product")]
        if let Some(side) = &self.dual_side {
            side.present(self, &mut view, qty_dp, price_dp, manual_management);
        }
        self.entry_journal.append_to_view(&mut view);
        view
    }

    fn switch_action(&self) -> Option<String> {
        let next = self.next_assignment.as_ref()?;
        let confirmation = hash(&json!([
            self.order_seed,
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
                    "host":"workspace.start", "settings":ENTRY_ONLY
                }),
            );
            actions.push(json!({"id":CANCEL_SWITCH,"label":"Cancel Restart","host":"workspace.authorize","settings":false}));
            view["message"] = json!(format!(
                "{}\nNext assignment: {} · {} · {} · Detection length {} · Cluster margin {}. Confirming Restart ends Jack's current assignment for {}. Earlier limits, positions and exchange SL/TP remain under manual management.",
                view["message"].as_str().unwrap(), next.settings.symbol, timeframe_label(&next.settings.zone_timeframe),
                next.settings.entry_mode.label(), next.settings.detection_length, next.settings.margin, active.symbol,
            ));
        }
    }
}

fn assignment_fields(settings: &Settings) -> Vec<Value> {
    let mut fields = vec![json!({
        "id":"symbol", "label":if PRODUCT { "Instrument" } else { "Draft instrument" }, "type":"choice",
        "value":settings.symbol,
        "source":{"action":"instruments", "access":super::market_access()}
    })];
    if PRODUCT {
        fields.push(
            json!({"id":"zone_timeframe", "label":"Zone timeframe", "type":"choice",
            "value":settings.zone_timeframe, "source":{"action":"zone_timeframes"}}),
        );
    } else {
        fields.extend(entry_fields(settings, true));
    }
    fields.push(json!({"id":"entry_margin", "label":if TWO_SIDES {
        "Total entry margin (USDT)"
    } else {
        "Entry margin (USDT)"
    },
        "type":"number", "value":settings.entry_margin}));
    #[cfg(feature = "jack-product")]
    fields.push(json!({
        "id":"zone_stop_percent", "label":"Stop loss beyond zone (%)",
        "type":"number", "value":settings.zone_stop_percent
    }));
    fields.extend(settings.zone_fields(PRODUCT));
    if !cfg!(feature = "live-first-sweep-v2-entry-only") {
        fields.push(
            json!({"id":"stop_percent", "label":"Stop budget (% of margin)",
            "type":"number", "value":settings.stop_percent}),
        );
    }
    fields
}

fn next_assignment_settings(current: &Settings, updates: &Value) -> R<Settings> {
    let changes = updates
        .as_object()
        .ok_or("Invalid next assignment settings")?;
    let mut configured = json!(current);
    for key in ASSIGNMENT_FIELDS.into_iter().chain([
        "stop_percent",
        #[cfg(feature = "jack-product")]
        "zone_stop_percent",
    ]) {
        if let Some(value) = changes.get(key) {
            configured[key] = value.clone();
        }
    }
    let next: Settings =
        serde_json::from_value(configured).map_err(|_| "Invalid next assignment settings")?;
    next.validate()?;
    Ok(next)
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
        observe_order(
            self.leg_mut(selector),
            symbol,
            kind,
            side,
            PositionSide::Both,
            raw,
        )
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

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_send(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    index: usize,
    now: i64,
) -> R<(Step, Value)> {
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    let order = plan
        .orders
        .get_mut(index)
        .ok_or("Unknown staged entry leg")?;
    if order.leg.status != Status::Planned {
        return Err("Staged entry leg was already dispatched".into());
    }
    let account = c
        .engine
        .account
        .as_ref()
        .ok_or("Account limits unavailable")?;
    let mut fields = vec![
        ("symbol", symbol.to_owned()),
        ("side", if plan.zone.buy { "BUY" } else { "SELL" }.into()),
        ("positionSide", plan.position_side.as_str().into()),
        ("type", order.kind.clone()),
        (
            "quantity",
            format!(
                "{:.*}",
                account.quantity_precision as usize, order.leg.quantity
            ),
        ),
        ("clientOrderId", order.leg.id.clone()),
    ];
    if order.kind == "LIMIT" {
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        let time_in_force = if plan.hybrid.is_some() {
            "PostOnly"
        } else {
            "GTC"
        };
        #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
        let time_in_force = "GTC";
        fields.extend([
            (
                "price",
                format!("{:.*}", account.price_precision as usize, order.leg.price),
            ),
            ("timeInForce", time_in_force.into()),
        ]);
    }
    order.leg.begin_dispatch()?;
    Ok((
        Step::StageOnePosted(index),
        io(ORDER, "POST", &fields, true, now),
    ))
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_read(runner: &Runner, symbol: &str, index: usize, now: i64) -> R<(Step, Value)> {
    let order = runner
        .stage_one
        .as_ref()
        .and_then(|p| p.orders.get(index))
        .ok_or("Unknown staged entry leg")?;
    let identity = order.leg.exchange_id.as_ref().map_or_else(
        || ("clientOrderId", order.leg.id.clone()),
        |id| ("orderId", id.clone()),
    );
    Ok((
        Step::StageOneExact(index),
        io(
            ORDER,
            "GET",
            &[("symbol", symbol.into()), identity],
            true,
            now,
        ),
    ))
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn entry_only_reconcile(runner: &Runner, symbol: &str, now: i64) -> R<(Step, Value)> {
    let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
    let count = plan.orders.len();
    let next = (0..count)
        .map(|offset| (plan.reconcile_cursor + offset) % count)
        .find(|&index| {
            let leg = &plan.orders[index].leg;
            leg.status != Status::Planned && (!leg.terminal_confirmed || !leg.status.terminal())
        });
    match next {
        Some(index) => stage_one_read(runner, symbol, index, now),
        None => Ok(entry_only_position_read(plan, symbol, now)),
    }
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn entry_only_position_read(_plan: &StageOnePlan, symbol: &str, now: i64) -> (Step, Value) {
    #[cfg(feature = "jack-product")]
    if let Some(read) = zone_stop::read(_plan, symbol, now).or_else(|| {
        _plan
            .zone_take
            .as_ref()?
            .read(symbol, now, Step::TakeProfitExact)
    }) {
        return read;
    }
    (
        Step::EntryOnlyPosition(now),
        io(POSITIONS, "GET", &[("symbol", symbol.into())], true, now),
    )
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn add_on_candidate(plan: &StageOnePlan, quote: Quote, position_checked_at: i64) -> Candidate {
    Candidate {
        zone: plan.zone.clone(),
        target: None,
        quote,
        outside: None,
        add_ons_checked_at: Some(position_checked_at),
        flat_checked_at: None,
        position_side: plan.position_side,
        verified_account_id: None,
    }
}

#[cfg(feature = "jack-product")]
fn take_profit_note(plan: &StageOnePlan) -> String {
    let (Some(target), Some(order)) = (&plan.target, &plan.zone_take) else {
        return "TP waits for L1 to settle and a confirmed untouched opposite zone.".into();
    };
    let price = order.observed_trigger.unwrap_or(target.price);
    let frame = &target.timeframe;
    if order.working() && !crate::same_price(price, target.price) {
        return format!(
            "TP working at {price:.8} · adjusted on BingX · order {}",
            order.exchange_id.as_deref().unwrap()
        );
    }
    if order.working() {
        format!(
            "TP working at {price:.8} · {frame} opposite zone · order {}",
            order.exchange_id.as_deref().unwrap()
        )
    } else if order.executed > 0.0 {
        format!(
            "TP executed quantity {} at trigger {price:.8}.",
            order.executed
        )
    } else if order.status.terminal() {
        format!("TP at {price:.8} is no longer working. Check remaining exposure on BingX.")
    } else {
        format!(
            "TP delivery at {price:.8} is unverified. Check BingX; {PRODUCT_NAME} will not send a duplicate."
        )
    }
}

#[cfg(feature = "jack-product")]
fn take_allows_add_ons(plan: &StageOnePlan) -> bool {
    if plan.add_ons_closed {
        return false;
    }
    plan.zone_take
        .as_ref()
        .is_none_or(|order| order.working() || (order.status.terminal() && order.executed == 0.0))
}

#[cfg(feature = "jack-product")]
fn product_add_on_preflight(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    position_checked_at: i64,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
    let first = &plan.orders[0].leg;
    let has_planned = plan.orders.iter().any(|o| o.leg.status == Status::Planned);
    if !c.new_entries
        || !(position_checked_at..=position_checked_at.saturating_add(15_000)).contains(&now)
        || !plan.position_confirmed
        || plan.exiting
        || !take_allows_add_ons(plan)
        || !plan.zone_stop.as_ref().is_some_and(|stop| stop.working())
        || first.status != Status::Filled
        || !first.terminal_confirmed
        || !plan.hybrid.as_ref().is_some_and(|h| h.may_add(has_planned))
        || plan
            .orders
            .iter()
            .any(|o| o.leg.status == Status::DeliveryUnknown)
    {
        return Ok(None);
    }
    if let Some(quote) = runner
        .add_on_preflight_quote
        .take()
        .filter(|q| q.validate(now).is_ok())
    {
        return Ok(Some(AddOnRecheck::request(symbol, quote, None, now)));
    }
    let quote = runner.last_quote.ok_or("Missing first-limit quote")?;
    Ok(Some((
        Step::CheckOrders(add_on_candidate(plan, quote, position_checked_at)),
        open_orders_request(symbol, now),
    )))
}

#[cfg(feature = "jack-product")]
fn product_position(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    quantity: f64,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    let Some(stop) = &plan.zone_stop else {
        return Ok(None);
    };
    if stop.order.is_none() {
        let account = c
            .engine
            .account
            .as_ref()
            .ok_or("Account limits unavailable")?;
        runner.note = "First fill confirmed · submitting the position stop.".into();
        return zone_stop::dispatch(plan, account, symbol, quantity, now).map(Some);
    }
    runner.note = stop.note(plan.stop_reference);
    if !TWO_SIDES
        && !plan.exiting
        && stop.verification_error.is_none()
        && stop.order.as_ref().is_some_and(|o| {
            o.status == Status::Cancelled && o.executed == 0.0 && o.exchange_id.is_some()
        })
    {
        runner.note = "Previous SL cancelled · checking for a replacement on BingX.".into();
        return Ok(Some((
            Step::StopInventory(now),
            open_orders_request(symbol, now),
        )));
    }
    if !stop.working() || plan.exiting {
        return Ok(None);
    }
    if !TWO_SIDES && !plan.add_ons_closed && stop.locks_profit(plan) {
        // A late fill can change the average again. Retire the slots for
        // this position once, even across a restart or another SL edit.
        plan.add_ons_closed = true;
        retire_add_ons(runner, "Profit stop confirmed · further add-ons disabled")?;
    }
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    if plan.add_ons_closed {
        if plan
            .orders
            .iter()
            .skip(1)
            .any(|order| !order.leg.terminal_confirmed && order.leg.status != Status::Planned)
        {
            runner.note = "Profit stop working · clearing remaining add-ons.".into();
            return Ok(Some((
                Step::ExitOpen {
                    checked_at: now,
                    flat: false,
                },
                open_orders_request(symbol, now),
            )));
        }
        return product_take_profit_read(runner, c, symbol, now, now);
    }
    let first = &plan.orders[0].leg;
    if first.status != Status::Filled {
        if first.terminal_confirmed {
            skip_hybrid_add_ons(plan, "The first limit ended without a full fill");
        } else {
            runner.note = "First limit partially filled · add-ons wait for its full fill.".into();
        }
    }
    if let Some(fill_at) = plan.zone_stop.as_ref().and_then(|stop| stop.fill_at) {
        if let Some(depth) = plan
            .hybrid
            .as_mut()
            .and_then(|h| h.sweep_depth(&plan.zone, fill_at))
            .filter(|depth| !depth.has_unsized_limit())
        {
            // A scheduled workspace has one public background slot.
            if let Some(read) = &runner.history_read {
                let clock = match read {
                    HistoryRead::Listing(clock) | HistoryRead::Page(clock, _) => *clock,
                };
                return runner.history(clock, &c.engine.settings, now);
            }
            if let Some(page) = depth.page(&plan.zone, now) {
                return Ok(Some((
                    Step::SweepDepth(now),
                    if TWO_SIDES {
                        candle_request(&page, symbol, now)
                    } else {
                        background_candle_request(&page, symbol, now)
                    },
                )));
            }
        }
    }
    if let Some(request) = product_add_on_preflight(runner, c, symbol, now, now)? {
        return Ok(Some(request));
    }
    product_take_profit_read(runner, c, symbol, now, now)
}

#[cfg(feature = "jack-product")]
fn product_take_profit_read(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    position_at: i64,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
    let first = &plan.orders[0].leg;
    if !c.new_entries
        || !first.terminal_confirmed
        || !first.status.terminal()
        || first.filled <= 0.0
        || plan.exiting
        || plan.zone_take.is_some()
        || !plan.zone_stop.as_ref().is_some_and(|stop| stop.working())
        || !(position_at..=position_at.saturating_add(15_000)).contains(&now)
    {
        return Ok(None);
    }
    let settings = &c.engine.settings;
    if !runner
        .review
        .entry_snapshot_ready(&settings.zone_timeframe, now)
    {
        runner.note = "TP waiting for current opposite-zone candles.".into();
        if let Some(read) = &runner.history_read {
            let clock = match read {
                HistoryRead::Listing(clock) | HistoryRead::Page(clock, _) => *clock,
            };
            return runner.history(clock, settings, now);
        }
        if matches!(&plan.hybrid, Some(HybridEntry::SweepDepth(depth)) if depth.outstanding_page().is_some())
        {
            return Ok(None);
        }
        return venue_clock_request(Step::PendingLimitClock, now).map(Some);
    }
    let quantity = plan.orders.iter().map(|order| order.leg.filled).sum();
    Ok(Some((
        Step::TakeProfitQuote {
            position_at,
            quantity,
        },
        io(
            TRADE_TICKER,
            "GET",
            &[("symbol", symbol.into())],
            false,
            now,
        ),
    )))
}

#[cfg(feature = "jack-product")]
fn product_take_profit_preflight(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    result: &Value,
    position_at: i64,
    quantity: f64,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
    if !c.new_entries
        || !plan.position_confirmed
        || plan.exiting
        || plan.zone_take.is_some()
        || !plan.zone_stop.as_ref().is_some_and(|stop| stop.working())
        || !(position_at..=position_at.saturating_add(15_000)).contains(&now)
    {
        return Ok(None);
    }
    let data = response(result)?;
    let ticker = match data.as_array().map(Vec::as_slice) {
        Some([row]) => row,
        None => &data,
        _ => return Err("Expected one BingX ticker for the take profit".into()),
    };
    if ticker["symbol"] != symbol {
        return Err("The BingX ticker belongs to another contract".into());
    }
    let quote = Quote {
        at: ticker["closeTime"]
            .as_i64()
            .ok_or("Missing BingX ticker time")?,
        bid: number(&ticker["bidPrice"])?,
        ask: number(&ticker["askPrice"])?,
    };
    quote.validate(now)?;
    let last = number(&ticker["lastPrice"])?;
    if last <= 0.0 {
        return Err("Missing last trade price for the take-profit trigger".into());
    }
    let filled_value = plan
        .orders
        .iter()
        .filter(|order| order.leg.filled > 0.0)
        .try_fold(0.0, |sum, order| {
            Some(sum + order.average_fill? * order.leg.filled)
        });
    let average = filled_value
        .map(|value| value / quantity)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or("The confirmed position has no usable average entry price")?;
    let buy = plan.zone.buy;
    let reference = if buy {
        quote.ask.max(average).max(last)
    } else {
        quote.bid.min(average).min(last)
    };
    let timeframe = &c.engine.settings.zone_timeframe;
    let account = c
        .engine
        .account
        .as_ref()
        .ok_or("Account limits unavailable")?;
    let target = if DUET {
        runner.review.duet_target(buy, reference, now, |price| {
            round_entry_price(price, buy, account.price_precision)
        })
    } else {
        runner
            .review
            .take_profit_target(timeframe, buy, reference, now)
    };
    let Some(mut target) = target else {
        if DUET {
            runner.note =
                "SL working · scanning fresh opposite liquidity on entry TF and 5m–1D.".into();
            if let Some(read) = &runner.history_read {
                let clock = match read {
                    HistoryRead::Listing(clock) | HistoryRead::Page(clock, _) => *clock,
                };
                return runner.history(clock, &c.engine.settings, now);
            }
            if DUET_TARGET_FRAMES.iter().any(|tf| {
                !runner.review.frame_is_current(tf, now)
                    && runner
                        .context_retry_at
                        .get(*tf)
                        .is_none_or(|retry| now >= *retry)
            }) {
                return venue_clock_request(Step::PendingLimitClock, now).map(Some);
            }
        } else {
            runner.note =
                format!("SL working · TP waiting for an untouched {timeframe} opposite zone.");
        }
        return Ok(None);
    };
    let price = round_entry_price(target.price, buy, account.price_precision);
    let fits = if buy {
        price >= target.near_boundary && price > reference
    } else {
        price <= target.near_boundary && price < reference
    };
    if !fits || !price.is_finite() || price <= 0.0 {
        runner.note =
            "The opposite zone has no usable TP trigger at the contract price precision.".into();
        return Ok(None);
    }
    target.price = price;
    let check = TakeProfitCheck {
        target,
        market_at: quote.at,
        quantity,
    };
    if !TWO_SIDES {
        return Ok(Some((
            Step::TakeProfitInventory(check),
            open_orders_request(symbol, now),
        )));
    }
    Ok(Some((
        Step::TakeProfitPosition(check),
        io(POSITIONS, "GET", &[("symbol", symbol.into())], true, now),
    )))
}

#[cfg(feature = "jack-product")]
fn product_take_profit_submit(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    check: TakeProfitCheck,
    now: i64,
) -> R<Option<(Step, Value)>> {
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    if !c.new_entries
        || !plan.position_confirmed
        || plan.exiting
        || plan.zone_take.is_some()
        || !plan.zone_stop.as_ref().is_some_and(|stop| stop.working())
    {
        return Ok(None);
    }
    let timeframe = if DUET {
        check.target.timeframe.clone()
    } else {
        c.engine.settings.zone_timeframe.clone()
    };
    let current = if DUET {
        runner.review.frame_is_current(&timeframe, now)
    } else {
        runner.review.entry_snapshot_ready(&timeframe, now)
    };
    if !(check.market_at..=check.market_at.saturating_add(15_000)).contains(&now) || !current {
        runner.note = "TP waiting for fresh market data.".into();
        return Ok(None);
    }
    let account = c
        .engine
        .account
        .as_ref()
        .ok_or("Account limits unavailable")?;
    let price = check.target.price;
    let trigger = CloseTrigger::new(plan, symbol, "TAKE_PROFIT_MARKET", price);
    let (order, request) = trigger.dispatch(account, check.quantity, now)?;
    plan.target = Some(check.target);
    plan.zone_take = Some(order);
    runner.note = format!("Submitting TP at {price:.8} in the {timeframe} opposite zone.");
    Ok(Some((Step::TakeProfitPosted, request)))
}

#[cfg(feature = "jack-product")]
fn product_position_exit(runner: &mut Runner, reason: &str) -> R<()> {
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    plan.exiting = true;
    retire_add_ons(runner, reason)
}

#[cfg(feature = "jack-product")]
fn retire_add_ons(runner: &mut Runner, reason: &str) -> R<()> {
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    runner.add_on_preflight_quote = None;
    if !TWO_SIDES {
        if let Some(HybridEntry::SweepDepth(depth)) = &plan.hybrid {
            runner.finished_sweep_read = depth.outstanding_page();
        }
    }
    skip_hybrid_add_ons(plan, reason);
    Ok(())
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn entry_position(
    plan: &StageOnePlan,
    symbol: &str,
    raw: &Value,
) -> R<Option<crate::PositionObservation>> {
    let expected_side = (!plan.position_side.is_both()).then(|| plan.position_side.as_str());
    #[cfg(feature = "jack-product")]
    let positions = if TWO_SIDES {
        dual_side::positions_for(raw, symbol, plan.position_side)?
    } else {
        scoped_positions(raw, symbol, expected_side)?
    };
    #[cfg(not(feature = "jack-product"))]
    let positions = scoped_positions(raw, symbol, expected_side)?;
    let direction = if plan.zone.buy { "long" } else { "short" };
    match positions.as_array().unwrap().as_slice() {
        [] => Ok(None),
        [row] if row["side"] == direction => {
            let position: crate::PositionObservation = serde_json::from_value(row.clone())
                .map_err(|_| "Invalid current position evidence")?;
            position.validate()?;
            Ok(Some(position))
        }
        _ => Err("Conflicting position on this contract".into()),
    }
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn exit_position_is_flat(runner: &Runner, symbol: &str, raw: &Value) -> R<bool> {
    if TWO_SIDES {
        let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
        return Ok(entry_position(plan, symbol, raw)?.is_none());
    }
    Ok(scoped_positions(raw, symbol, None)?
        .as_array()
        .unwrap()
        .is_empty())
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn entry_only_position(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    raw: &Value,
    requested_at: i64,
    now: i64,
    lookup_failed: bool,
) -> R<Option<(Step, Value)>> {
    if !(requested_at..=requested_at + 15_000).contains(&now) {
        return Err("Position evidence is stale".into());
    }
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    let position = entry_position(plan, symbol, raw)?;
    let filled: f64 = plan.orders.iter().map(|order| order.leg.filled).sum();
    #[cfg(feature = "jack-product")]
    if plan.position_confirmed {
        let flat = position.is_none();
        let position_reduced_or_replaced = position.as_ref().is_some_and(|current| {
            let previous_quantity = match &plan.confirmed_position {
                Some(previous) if current.position_id != previous.position_id => return true,
                Some(previous) => previous.quantity,
                // Earlier Julia checkpoints confirmed the fills without saving a position ID.
                None if TWO_SIDES => filled,
                None => return false,
            };
            current.quantity < previous_quantity
                && !crate::same_price(current.quantity, previous_quantity)
        });
        if flat || position_reduced_or_replaced || plan.exiting {
            product_position_exit(runner, "The position closed or was reduced")?;
            runner.note = match position {
                Some(ref remaining) => format!(
                    "Exit in progress · position {} remains. Checking outstanding entries.",
                    remaining.quantity
                ),
                None => "Position closed · checking remaining orders.".into(),
            };
            return Ok(Some((
                Step::ExitOpen {
                    checked_at: requested_at,
                    flat,
                },
                open_orders_request(symbol, now),
            )));
        }
    }
    if lookup_failed {
        #[cfg(feature = "jack-product")]
        if plan.position_confirmed {
            if let Some(position) =
                position.filter(|position| crate::same_price(position.quantity, filled))
            {
                plan.confirmed_position = Some(position);
            }
        }
        return Ok(None);
    }
    if let Some(position) = position {
        let quantity = position.quantity;
        if filled <= 0.0 || !crate::same_price(quantity, filled) {
            runner.note = "Blocked · position does not match the confirmed quantity of this entry. Checking exact orders again.".into();
            return Ok(None);
        }
        if plan.can_reconcile_unconfirmed_add_ons()
            && plan
                .orders
                .iter()
                .skip(1)
                .any(|order| order.leg.status == Status::DeliveryUnknown)
        {
            runner.note = "Add-on delivery unconfirmed · checking the existing position.".into();
            return Ok(None);
        }
        plan.position_confirmed = true;
        #[cfg(feature = "jack-product")]
        {
            plan.confirmed_position = Some(position);
        }
        runner.note = format!("Entry confirmed · position {quantity}. Manage exits manually.");
        if !c.new_entries {
            return Ok(None);
        }
        #[cfg(feature = "jack-product")]
        return product_position(runner, c, symbol, quantity, now);
        #[cfg(not(feature = "jack-product"))]
        {
            let volume_page = runner
                .last_quote
                .filter(|quote| quote.validate(now).is_ok())
                .and_then(|quote| plan.hybrid.as_mut()?.begin_volume_read(quote.at, now));
            if let Some(page) = volume_page {
                return Ok(Some((
                    Step::HybridVolume,
                    candle_request(&page, symbol, now),
                )));
            }
            let has_planned = plan
                .orders
                .iter()
                .any(|order| order.leg.status == Status::Planned);
            if plan
                .hybrid
                .as_ref()
                .map_or(has_planned, |hybrid| hybrid.may_add(has_planned))
                && !plan
                    .orders
                    .iter()
                    .any(|order| order.leg.status == Status::DeliveryUnknown)
            {
                return Ok(Some((
                    Step::EntryOnlyAddQuote(now),
                    io(ENTRY_BOOK, "GET", &[("symbol", symbol.into())], false, now),
                )));
            }
            return Ok(None);
        }
    }
    if filled > 0.0 && !plan.position_confirmed {
        runner.note = "Exchange fill confirmed · waiting for matching position evidence.".into();
        return Ok(None);
    }
    if plan.position_confirmed {
        if plan.orders.len() == 1 {
            skip_hybrid_add_ons(plan, "The confirmed position is now flat");
        }
        for order in &mut plan.orders {
            if order.leg.status == Status::Planned {
                skip_add_on(order, "The confirmed position is now flat");
            }
        }
    }
    if plan.orders.iter().any(|order| {
        order.leg.status != Status::Planned
            && !(order.leg.terminal_confirmed && order.leg.status.terminal())
    }) {
        runner.note = if plan.position_confirmed {
            "Position flat · manage remaining entry orders manually before the next setup."
        } else {
            if PRODUCT && plan.orders[0].leg.exchange_id.is_some() {
                "Limit accepted by BingX · waiting for a fill."
            } else {
                "Entry submitted · waiting for an exchange fill."
            }
        }
        .into();
        #[cfg(feature = "jack-product")]
        if c.new_entries
            && plan.orders.len() == 1
            && plan.orders[0].leg.status == Status::Open
            && plan.orders[0].leg.exchange_id.is_some()
        {
            // Reconcile the limit and position first. Market reads below cannot
            // select another entry or delay the add-ons on a confirmed fill.
            let settings = &c.engine.settings;
            if let Some(read) = &runner.history_read {
                let clock = match read {
                    HistoryRead::Listing(clock) | HistoryRead::Page(clock, _) => *clock,
                };
                return runner.history(clock, settings, now);
            }
            if !runner
                .review
                .entry_snapshot_ready(&settings.zone_timeframe, now)
            {
                return venue_clock_request(Step::PendingLimitClock, now).map(Some);
            }
        }
        return Ok(None);
    }
    Ok(Some((
        Step::EntryOnlyOpen(now),
        open_orders_request(symbol, now),
    )))
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
const ADD_ON_PASSIVE_WAIT: &str = "Waiting for a passive quote at the frozen add-on price.";

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn skip_add_on(order: &mut super::first_sweep::StageOneOrder, reason: &str) {
    order.leg.status = Status::Rejected;
    order.leg.terminal_confirmed = true;
    let awaiting_quote = order
        .note
        .as_deref()
        .is_some_and(|note| note.starts_with("Waiting for a passive quote"));
    order.note = Some(if awaiting_quote {
        format!("Not sent · was waiting for a passive quote. {reason}.")
    } else {
        format!("Not sent · {reason}.")
    });
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn skip_hybrid_add_ons(plan: &mut StageOnePlan, reason: &str) {
    if let Some(hybrid) = &mut plan.hybrid {
        if plan.orders.len() == 1 {
            hybrid.skip_without_order(reason);
        }
        for order in plan
            .orders
            .iter_mut()
            .filter(|order| order.leg.status == Status::Planned)
        {
            skip_add_on(order, reason);
        }
    }
}

#[cfg(feature = "live-first-sweep-v2-entry-only")]
fn entry_only_add_on(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    quote: Quote,
    position_checked_at: i64,
    refreshed: Option<&crate::AccountSnapshot>,
    now: i64,
) -> R<Option<(Step, Value)>> {
    if !c.new_entries {
        return Ok(None);
    }
    if !(position_checked_at..=position_checked_at + 15_000).contains(&now) {
        return Err("Position evidence expired before the add-on quote".into());
    }
    quote.validate(now)?;
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    if !plan.position_confirmed || plan.orders[0].leg.filled <= 0.0 {
        return Err("A confirmed entry fill and position are required before add-ons".into());
    }
    #[cfg(feature = "jack-product")]
    if plan.orders[0].leg.status != Status::Filled
        || !plan.orders[0].leg.terminal_confirmed
        || !matches!(
            plan.hybrid,
            Some(HybridEntry::FrozenDepth { .. } | HybridEntry::SweepDepth(_))
        )
        || plan.exiting
        || !take_allows_add_ons(plan)
        || !plan.zone_stop.as_ref().is_some_and(|stop| stop.working())
    {
        return Err(
            "Add-ons require the full first fill and confirmed volume and protection".into(),
        );
    }
    let account = c
        .engine
        .account
        .as_ref()
        .ok_or("Account limits unavailable")?;
    let cap = plan
        .entry_cap
        .ok_or("The entry attempt has no saved margin cap")?;
    let market = quote.price(plan.zone.buy);
    // Reserve exchange fills at their actual average and the unfilled portion
    // of each accepted order at its limit (or the current MARKET estimate).
    let mut reserved = 0.0;
    for order in &plan.orders {
        let leg = &order.leg;
        if leg.filled > 0.0 {
            reserved += leg.filled
                * order
                    .average_fill
                    .ok_or("Missing exact average fill price")?;
        }
        if matches!(leg.status, Status::Open | Status::Partial) {
            let price = if order.kind == "MARKET" {
                market.max(leg.price).max(order.average_fill.unwrap_or(0.0))
            } else {
                leg.price
            };
            reserved += (leg.quantity - leg.filled) * price;
        }
    }
    let mut available = (cap - reserved).max(0.0);
    if let Some(current) = refreshed {
        let leverage = if plan.zone.buy {
            account.long_leverage
        } else {
            account.short_leverage
        };
        let current_leverage = if plan.zone.buy {
            current.long_leverage
        } else {
            current.short_leverage
        };
        if current_leverage != leverage
            || current.price_precision != account.price_precision
            || current.quantity_precision != account.quantity_precision
        {
            skip_hybrid_add_ons(
                plan,
                "Contract precision or leverage changed after the first limit",
            );
            return Ok(None);
        }
        available = available.min(current.available_margin * f64::from(leverage));
        plan.plan_hybrid_add_ons(current, available);
        #[cfg(feature = "jack-product")]
        {
            // Share the checked budget and quote with the sibling only in this cycle.
            runner.add_on_preflight_quote = Some(quote);
        }
    }
    let account = refreshed.unwrap_or(account);
    let initial_price = plan.orders[0].leg.price;
    let is_passive = |price| {
        if plan.zone.buy {
            price < market.min(initial_price)
        } else {
            price > market.max(initial_price)
        }
    };
    for order in plan
        .orders
        .iter_mut()
        .filter(|order| order.leg.status == Status::Planned)
    {
        if !is_passive(order.leg.price) {
            if PRODUCT {
                order.note = Some(ADD_ON_PASSIVE_WAIT.into());
            } else {
                skip_add_on(
                    order,
                    "The price reached the passive limit before it could be placed",
                );
            }
        }
    }
    let scale = 10_f64.powi(account.quantity_precision as i32);
    for index in 1..plan.orders.len() {
        let pending: f64 = plan.orders[index..]
            .iter()
            .filter(|order| order.leg.status == Status::Planned)
            .map(|order| order.leg.quantity * order.leg.price)
            .sum();
        let order = &mut plan.orders[index];
        if order.leg.status != Status::Planned || !is_passive(order.leg.price) {
            continue;
        }
        if PRODUCT {
            order.note = None;
        }
        let leg = &mut order.leg;
        let quantity = if pending <= available {
            leg.quantity
        } else {
            (leg.quantity * (available / pending) * scale).floor() / scale
        };
        if quantity <= 0.0
            || quantity < account.min_quantity
            || quantity * leg.price < account.min_notional
            || quantity * leg.price > available
        {
            skip_add_on(
                order,
                "The remaining margin cannot satisfy this exchange minimum",
            );
            continue;
        }
        if quantity < leg.quantity {
            order.note = Some(format!(
                "Sized {quantity} from {} using the remaining margin after the fill.",
                leg.quantity
            ));
            leg.quantity = quantity;
        }
        return stage_one_send(runner, c, symbol, index, now).map(Some);
    }
    Ok(None)
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_stop_send(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    quantity: f64,
    now: i64,
) -> R<(Step, Value)> {
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    if plan.stops.len() >= 16
        || plan
            .stops
            .iter()
            .any(|leg| leg.status == Status::DeliveryUnknown)
    {
        return Err("Resolve prior stop delivery before adding coverage".into());
    }
    let account = c
        .engine
        .account
        .as_ref()
        .ok_or("Account limits unavailable")?;
    let index = plan.stops.len();
    let mut leg = Leg {
        id: hash(&json!(["entry_v2_stop", plan.orders[0].leg.id, index]))[..40].to_owned(),
        exchange_id: None,
        terminal_confirmed: false,
        price: plan.stop_reference,
        quantity,
        filled: 0.0,
        status: Status::Planned,
    };
    leg.begin_dispatch()?;
    let mut fields = vec![
        ("symbol", symbol.into()),
        ("side", if plan.zone.buy { "SELL" } else { "BUY" }.into()),
        ("positionSide", "BOTH".into()),
        ("type", "STOP_MARKET".into()),
        (
            "quantity",
            format!("{:.*}", account.quantity_precision as usize, quantity),
        ),
        (
            "stopPrice",
            format!("{:.*}", account.price_precision as usize, leg.price),
        ),
        ("reduceOnly", "true".into()),
        ("workingType", "CONTRACT_PRICE".into()),
    ];
    // BingX documents caller IDs only for MARKET and LIMIT orders.
    if MOCK {
        fields.push(("clientOrderId", leg.id.clone()));
    }
    plan.stops.push(leg);
    Ok((
        Step::StageOneStopPosted(index),
        io(ORDER, "POST", &fields, true, now),
    ))
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_stop_read(runner: &Runner, symbol: &str, index: usize, now: i64) -> R<(Step, Value)> {
    let leg = runner
        .stage_one
        .as_ref()
        .and_then(|p| p.stops.get(index))
        .ok_or("Unknown staged stop")?;
    let identity = match &leg.exchange_id {
        Some(id) => ("orderId", id.clone()),
        None if MOCK => ("clientOrderId", leg.id.clone()),
        None => {
            return Err(
                "Stop delivery has no verified exchange ID; manage the position manually".into(),
            )
        }
    };
    Ok((
        Step::StageOneStopExact(index),
        io(
            ORDER,
            "GET",
            &[("symbol", symbol.into()), identity],
            true,
            now,
        ),
    ))
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_take_send(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    quantity: f64,
    now: i64,
) -> R<(Step, Value)> {
    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
    if plan.takes.len() >= 16
        || plan
            .takes
            .iter()
            .any(|leg| leg.status == Status::DeliveryUnknown)
    {
        return Err("Resolve prior take-profit delivery before adding coverage".into());
    }
    let target = plan
        .target
        .as_ref()
        .ok_or("No post-entry target is ready")?;
    let account = c
        .engine
        .account
        .as_ref()
        .ok_or("Account limits unavailable")?;
    let index = plan.takes.len();
    let mut leg = Leg {
        id: hash(&json!(["entry_v2_take", plan.orders[0].leg.id, index]))[..40].to_owned(),
        exchange_id: None,
        terminal_confirmed: false,
        price: target.price,
        quantity,
        filled: 0.0,
        status: Status::Planned,
    };
    leg.begin_dispatch()?;
    let mut fields = vec![
        ("symbol", symbol.into()),
        ("side", if plan.zone.buy { "SELL" } else { "BUY" }.into()),
        ("positionSide", "BOTH".into()),
        ("type", "TAKE_PROFIT_MARKET".into()),
        (
            "quantity",
            format!("{:.*}", account.quantity_precision as usize, quantity),
        ),
        (
            "stopPrice",
            format!("{:.*}", account.price_precision as usize, leg.price),
        ),
        ("reduceOnly", "true".into()),
        ("workingType", "CONTRACT_PRICE".into()),
    ];
    if MOCK {
        fields.push(("clientOrderId", leg.id.clone()));
    }
    plan.takes.push(leg);
    Ok((
        Step::StageOneTakePosted(index),
        io(ORDER, "POST", &fields, true, now),
    ))
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_take_read(runner: &Runner, symbol: &str, index: usize, now: i64) -> R<(Step, Value)> {
    let leg = runner
        .stage_one
        .as_ref()
        .and_then(|p| p.takes.get(index))
        .ok_or("Unknown staged take-profit")?;
    let identity =
        match &leg.exchange_id {
            Some(id) => ("orderId", id.clone()),
            None if MOCK => ("clientOrderId", leg.id.clone()),
            None => return Err(
                "Take-profit delivery has no verified exchange ID; manage the position manually"
                    .into(),
            ),
        };
    Ok((
        Step::StageOneTakeExact(index),
        io(
            ORDER,
            "GET",
            &[("symbol", symbol.into()), identity],
            true,
            now,
        ),
    ))
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_owned(plan: &StageOnePlan, index: usize) -> Option<(&Leg, &str, &str)> {
    let entry = if plan.zone.buy { "BUY" } else { "SELL" };
    let exit = if plan.zone.buy { "SELL" } else { "BUY" };
    if index < 3 {
        let order = &plan.orders[index];
        Some((&order.leg, &order.kind, entry))
    } else if index < 3 + plan.stops.len() {
        Some((&plan.stops[index - 3], "STOP_MARKET", exit))
    } else {
        plan.takes
            .get(index - 3 - plan.stops.len())
            .map(|leg| (leg, "TAKE_PROFIT_MARKET", exit))
    }
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_owned_mut(
    plan: &mut StageOnePlan,
    index: usize,
) -> Option<(&mut Leg, String, String)> {
    let entry = if plan.zone.buy { "BUY" } else { "SELL" };
    let exit = if plan.zone.buy { "SELL" } else { "BUY" };
    if index < 3 {
        let order = &mut plan.orders[index];
        Some((&mut order.leg, order.kind.clone(), entry.into()))
    } else if index < 3 + plan.stops.len() {
        Some((
            &mut plan.stops[index - 3],
            "STOP_MARKET".into(),
            exit.into(),
        ))
    } else {
        let offset = index - 3 - plan.stops.len();
        plan.takes
            .get_mut(offset)
            .map(|leg| (leg, "TAKE_PROFIT_MARKET".into(), exit.into()))
    }
}

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn stage_one_exit_read(runner: &Runner, symbol: &str, index: usize, now: i64) -> R<(Step, Value)> {
    let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
    let (leg, kind, _) = stage_one_owned(plan, index).ok_or("Unknown staged order")?;
    if !MOCK && kind != "MARKET" && kind != "LIMIT" && leg.exchange_id.is_none() {
        return Err(
            "Conditional order delivery has no verified exchange ID; manage the position manually"
                .into(),
        );
    }
    let identity = leg.exchange_id.as_ref().map_or_else(
        || ("clientOrderId", leg.id.clone()),
        |id| ("orderId", id.clone()),
    );
    Ok((
        Step::StageOneExitExact(index),
        io(
            ORDER,
            "GET",
            &[("symbol", symbol.into()), identity],
            true,
            now,
        ),
    ))
}

fn receipt_identity(
    leg: &Leg,
    symbol: &str,
    kind: &str,
    side: &str,
    position_side: PositionSide,
    row: &Value,
) -> R<String> {
    let entry = matches!(kind, "LIMIT" | "MARKET");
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
        || row["positionSide"] != position_side.as_str()
        || row["side"] != side
        || ((entry || (MOCK && leg.exchange_id.is_none())) && row["clientOrderId"] != leg.id)
        || !crate::same_price(number(&row["origQty"])?, leg.quantity)
        || (kind != "MARKET"
            && !crate::same_price(
                number(&row[if entry { "price" } else { "stopPrice" }])?,
                leg.price,
            ))
        || (!entry && (contradicts_reduce_only || contradicts_trigger_source))
    {
        return Err("The order receipt does not match the owned order and scope".into());
    }
    Ok(exchange_id)
}

fn observe_order(
    leg: &mut Leg,
    symbol: &str,
    kind: &str,
    side: &str,
    position_side: PositionSide,
    raw: &Value,
) -> R<()> {
    let row = raw.get("order").unwrap_or(raw);
    let exchange_id = receipt_identity(leg, symbol, kind, side, position_side, row)?;
    leg.observe(order_status(row)?, number(&row["executedQty"])?)?;
    leg.exchange_id = Some(exchange_id);
    Ok(())
}

fn order_status(row: &Value) -> R<Status> {
    Ok(match row["status"].as_str() {
        Some("NEW" | "PENDING") => Status::Open,
        Some("PARTIALLYFILLED" | "PARTIALLY_FILLED") => Status::Partial,
        Some("FILLED") => Status::Filled,
        Some("CANCELLED" | "CANCELED" | "EXPIRED") => Status::Cancelled,
        Some("FAILED" | "REJECTED") => Status::Rejected,
        _ => return Err("The exchange order status is unknown".into()),
    })
}

fn next_for_position(
    runner: &mut Runner,
    c: &Checkpoint,
    symbol: &str,
    raw: &Value,
    now: i64,
) -> R<Option<(Step, Value)>> {
    use super::first_sweep::Decision;
    if ENTRY_ONLY {
        runner.note = "Orders from the previous package require manual management.".into();
        return Ok(None);
    }
    let run = runner.managed.as_mut().ok_or("Missing managed ladder")?;
    let positions = scoped_positions(raw, symbol, None)?;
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
    let Some(unresolved) = handoff.unresolved.get(index) else {
        return (
            Step::VerifyManual(started, ManualCheck::Orders),
            open_orders_request(symbol, now),
        );
    };
    let leg = &unresolved.leg;
    let identity = match &leg.exchange_id {
        Some(exchange_id) => ("orderId", exchange_id.clone()),
        None => ("clientOrderId", leg.id.clone()),
    };
    (
        Step::VerifyManual(started, ManualCheck::Exact(index)),
        io(
            ORDER,
            "GET",
            &[("symbol", symbol.into()), identity],
            true,
            now,
        ),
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
            let read = || {
                let mut observed = order.leg.clone();
                observe_order(
                    &mut observed,
                    symbol,
                    &order.kind,
                    &order.side,
                    order.position_side,
                    data,
                )?;
                Ok::<_, String>(observed.status)
            };
            #[cfg(feature = "jack-product")]
            let status = if order.close_position {
                let mut close = CloseOrder::from_leg(&order.leg);
                let trigger = CloseTrigger {
                    symbol,
                    kind: &order.kind,
                    side: &order.side,
                    position_side: order.position_side,
                    price: order.leg.price,
                };
                close.observe(&trigger, data)?;
                close.status
            } else {
                read()?
            };
            #[cfg(not(feature = "jack-product"))]
            let status = read()?;
            if !status.terminal() {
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
            if !scoped_positions(data, symbol, None)?
                .as_array()
                .unwrap()
                .is_empty()
            {
                return Err("A position remains open on this contract".into());
            }
            c.first_sweep_manual.remove(symbol);
            c.blocked_symbols.remove(symbol);
            if !c.new_entries && runner.has_open_authority() {
                // A manual close is final only after both orders and positions are clear.
                *runner = Runner::new(c, None)?;
            }
            c.new_entries = PRODUCT;
            runner.zone_watches.clear();
            runner.note = if PRODUCT {
                "Previous position and orders are clear. Waiting for a new liquidity line."
            } else {
                "Position is flat and all orders are closed. Start to arm a new ladder."
            }
            .into();
            Ok(None)
        }
    }
}

fn scoped_open_orders<'a>(data: &'a Value, symbol: &str) -> R<Vec<&'a Value>> {
    if data["includesConditional"] == false {
        return Err("The open-order response did not include conditional orders".into());
    }
    let rows = data
        .get("orders")
        .unwrap_or(data)
        .as_array()
        .ok_or("Invalid open orders")?;
    if ENTRY_ONLY
        && (data["hasMore"] == true
            || data
                .get("total")
                .is_some_and(|total| total.as_u64() != Some(rows.len() as u64)))
    {
        return Err("Incomplete open-order inventory".into());
    }
    let mut scoped = Vec::new();
    for row in rows {
        if row["symbol"] == symbol {
            scoped.push(row);
        } else if !ENTRY_ONLY
            || !row["symbol"]
                .as_str()
                .is_some_and(crate::is_exchange_symbol)
            || text(row.get("orderId").unwrap_or(&row["orderID"])).is_err()
        {
            return Err("Invalid open-order scope for this contract".into());
        }
    }
    if scoped.len() > 64 {
        return Err("Invalid open-order scope for this contract".into());
    }
    Ok(scoped)
}

#[cfg(feature = "jack-product")]
fn record_exact_status(
    open_orders: &mut BTreeMap<String, i64>,
    id: Option<&str>,
    status: Status,
    now: i64,
) {
    if let Some(id) = id {
        if matches!(status, Status::Open | Status::Partial) {
            open_orders.insert(id.to_owned(), now);
        } else if status.terminal() {
            open_orders.remove(id);
        }
    }
}

#[cfg(feature = "jack-product")]
fn recognize_protection(
    open_orders: &mut BTreeMap<String, i64>,
    order: &CloseOrder,
    trigger: &CloseTrigger<'_>,
    raw: &Value,
    now: i64,
) -> bool {
    let row = raw.get("order").unwrap_or(raw);
    let Some(id) = order.known_identity(trigger, row) else {
        return false;
    };
    if let Ok(status @ (Status::Open | Status::Partial)) = order_status(row) {
        record_exact_status(open_orders, Some(&id), status, now);
    }
    true
}

#[cfg(feature = "jack-product")]
fn exit_cancel_target(
    plan: &StageOnePlan,
    symbol: &str,
    orders: &[&Value],
    flat: bool,
) -> Option<ExitOrder> {
    let entry_side = if plan.zone.buy { "BUY" } else { "SELL" };
    let stop = zone_stop::known_stop(plan).map(|order| (order, CloseTrigger::stop(plan, symbol)));
    let take = plan
        .zone_take
        .as_ref()
        .zip(CloseTrigger::take(plan, symbol));
    let mut protection = None;
    let mut foreign_order = false;
    for row in orders {
        if !matches!(order_status(row), Ok(Status::Open | Status::Partial)) {
            foreign_order = true;
            continue;
        }
        // A profit stop retires only add-ons. Exit reconciliation also clears L1.
        let entry = plan
            .orders
            .iter()
            .skip(usize::from(!plan.exiting && !flat))
            .find_map(|order| {
                if order.leg.status == Status::Planned || order.leg.terminal_confirmed {
                    return None;
                }
                receipt_identity(
                    &order.leg,
                    symbol,
                    &order.kind,
                    entry_side,
                    plan.position_side,
                    row,
                )
                .ok()
            });
        if let Some(id) = entry {
            return Some(ExitOrder { id, entry: true });
        }
        let closing = stop.iter().chain(&take).find_map(|(order, trigger)| {
            (!order.external && !order.status.terminal())
                .then(|| order.known_identity(trigger, row))
                .flatten()
        });
        if let Some(id) = closing {
            protection.get_or_insert(id);
        } else {
            foreign_order = true;
        }
    }
    // Keep protection while any position or a possible independent entry remains.
    protection
        .filter(|_| flat && !foreign_order)
        .map(|id| ExitOrder { id, entry: false })
}

fn scoped_positions(data: &Value, symbol: &str, expected_position_side: Option<&str>) -> R<Value> {
    if !data
        .as_array()
        .is_some_and(|rows| rows.iter().all(|row| row["symbol"] == symbol))
    {
        return Err("Invalid position scope for this contract".into());
    }
    super::positions(data, &json!(symbol), expected_position_side)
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
    let read = |step, path| {
        let request = if path == OPEN {
            open_orders_request(symbol, now)
        } else {
            io(path, "GET", &symbol_field, true, now)
        };
        Some((step, request))
    };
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
        Step::ConfirmContract => {
            let raw = response(result)?;
            let row = super::contract_row(&raw, symbol)?;
            let mut account = c
                .engine
                .account
                .clone()
                .ok_or("The account is no longer connected")?;
            account.symbol = symbol.into();
            account.price_precision = super::contract_precision(&row["pricePrecision"])?;
            account.quantity_precision = super::contract_precision(&row["quantityPrecision"])?;
            account.min_quantity = number(&row["tradeMinQuantity"])?;
            account.min_notional = number(&row["tradeMinUSDT"])?;
            account.validate()?;
            c.engine.account = Some(account);
            runner.note =
                format!("Contract details confirmed for {symbol}. Waiting for fresh market data.");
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
        #[cfg(feature = "jack-product")]
        Step::PositionBook => {
            // A monitoring read never selects an entry or drives an order.
            // Keep the last valid venue timestamp when the feed fails or regresses.
            if let Ok(quote) = book_quote(result, symbol) {
                if quote.validate(now).is_ok()
                    && runner.last_quote.is_none_or(|last| quote.at > last.at)
                {
                    runner.last_quote = Some(quote);
                }
            }
            Ok(None)
        }
        #[cfg(feature = "jack-product")]
        Step::PendingLimitClock => {
            let clock = crate::paper::venue_time(&service_response(result)?)?;
            runner.history(clock, &c.engine.settings, now)
        }
        Step::Book(clock) => {
            let quote = book_quote(result, symbol)?;
            if !c.new_entries || c.blocked_symbols.contains(symbol) {
                runner.interrupt_observation();
                return Ok(None);
            }
            if let Some((zone, outside)) =
                runner.selected(quote, clock, now, &c.engine, c.assignment_revision)?
            {
                let target = (!ENTRY_ONLY)
                    .then(|| {
                        runner
                            .review
                            .ladder_target(zone.buy, (quote.bid + quote.ask) / 2.0, clock)
                    })
                    .flatten();
                if target.is_none() && !(ENTRY_ONLY || (STAGED_ENTRY && outside.is_some())) {
                    runner.note = "Blocked · no eligible target in the ready 15m, 30m, 1H, 4H or 1D snapshots.".into();
                } else {
                    let candidate = Candidate {
                        zone,
                        target,
                        quote,
                        outside,
                        add_ons_checked_at: None,
                        flat_checked_at: None,
                        position_side: PositionSide::Both,
                        verified_account_id: None,
                    };
                    #[cfg(feature = "jack-product")]
                    return Ok(Some(runner.pre_entry(candidate, &c.engine.settings, now)));
                    #[cfg(not(feature = "jack-product"))]
                    return Ok(read(Step::CheckPosition(candidate), POSITIONS));
                }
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
            #[cfg(feature = "jack-product")]
            if runner
                .stage_one
                .as_ref()
                .is_some_and(|plan| plan.position_confirmed)
            {
                return Ok(None);
            }
            // One completed page frees the slot. Start the next read now and
            // yield again so the next quote never waits for candle transport.
            runner.history(clock, &c.engine.settings, now)
        }
        #[cfg(feature = "jack-product")]
        Step::PreEntryProfile(mut profile_read) => {
            if !c.new_entries || c.blocked_symbols.contains(symbol) {
                return Ok(None);
            }
            let candidate = &profile_read.candidate;
            let timeframe = &c.engine.settings.zone_timeframe;
            let report = if !(profile_read.started_at
                ..=profile_read.started_at.saturating_add(PROFILE_PREFLIGHT_MS))
                .contains(&now)
            {
                Err("Pre-entry volume read exceeded its time budget".into())
            } else {
                service_response(result)
                    .and_then(|raw| {
                        profile_read.profile.ingest(
                            &candidate.zone,
                            timeframe,
                            &profile_read.page,
                            &raw,
                        )
                    })
                    .map_err(|reason| format!("Pre-entry volume unavailable: {reason}"))
            };
            if report.is_ok() {
                if let Some(page) = profile_read.profile.next_page(&candidate.zone, timeframe) {
                    profile_read.page = page;
                    return Ok(Some(profile_read.request(symbol, now)));
                }
            }
            runner.pre_entry_profile = Some(PreEntryProfile {
                zone: candidate.zone.clone(),
                result: report.map(|()| profile_read.profile),
            });
            Ok(read(Step::CheckPosition(profile_read.candidate), POSITIONS))
        }
        Step::CheckPosition(mut candidate) => {
            let raw = response(result)?;
            #[cfg(feature = "jack-product")]
            let flat = runner.side_entry_is_flat(&raw, symbol)?;
            #[cfg(not(feature = "jack-product"))]
            let flat = scoped_positions(&raw, symbol, None)?
                .as_array()
                .unwrap()
                .is_empty();
            if !flat {
                return Err(
                    "An existing position on this contract remains under manual management".into(),
                );
            }
            candidate.flat_checked_at = Some(now);
            Ok(read(Step::CheckOrders(candidate), OPEN))
        }
        Step::CheckOrders(quote) => {
            let raw = response(result)?;
            let orders = scoped_open_orders(&raw, symbol)?;
            #[cfg(feature = "jack-product")]
            let orders = runner.side_open_orders(orders, symbol);
            #[cfg(feature = "jack-product")]
            let is_working_stop = |row: &Value| {
                runner.stage_one.as_ref().is_some_and(|plan| {
                    zone_stop::known_stop(plan).is_some_and(|stop| {
                        stop.working()
                            && stop
                                .identifies(&CloseTrigger::stop(plan, symbol), row)
                                .is_ok()
                    }) && order_status(row).is_ok_and(|status| status == Status::Open)
                })
            };
            #[cfg(feature = "jack-product")]
            if quote.add_ons_checked_at.is_some() && !orders.iter().any(|row| is_working_stop(row))
            {
                runner.note =
                    "The owned SL is not working in the order list · reconciling before add-ons."
                        .into();
                return Ok(None);
            }
            let verified = orders.is_empty();
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            let verified = verified
                || (quote.add_ons_checked_at.is_some()
                    && runner.stage_one.as_ref().is_some_and(|plan| {
                        orders.iter().all(|row| {
                            let Ok(id) = text(row.get("orderID").unwrap_or(&row["orderId"])) else {
                                return false;
                            };
                            #[cfg(feature = "jack-product")]
                            if is_working_stop(row)
                                || plan.zone_take.as_ref().is_some_and(|take| {
                                    take.working()
                                        && order_status(row)
                                            .is_ok_and(|status| status == Status::Open)
                                        && CloseTrigger::take(plan, symbol).is_some_and(|trigger| {
                                            take.identifies(&trigger, row).is_ok()
                                        })
                                })
                            {
                                return true;
                            }
                            plan.orders.iter().any(|order| {
                                order.leg.exchange_id.as_ref() == Some(&id)
                                    && row["clientOrderId"] == order.leg.id
                                    && (plan.position_side.is_both()
                                        || row["positionSide"] == plan.position_side.as_str())
                            })
                        })
                    }));
            if !verified {
                return Err(
                    "An existing order on this contract remains under manual management".into(),
                );
            }
            Ok(read(Step::CheckMode(quote), super::MODE))
        }
        Step::CheckMode(mut candidate) => {
            let mode = response(result)?;
            candidate.position_side = match &mode["dualSidePosition"] {
                flag if TWO_SIDES && (flag == false || flag == "false") => {
                    return Err(format!("{PRODUCT_NAME} requires BingX Hedge Mode for independent long and short setups"));
                }
                flag if flag == false || flag == "false" => PositionSide::Both,
                #[cfg(feature = "live-first-sweep-v2-entry-only")]
                flag if (flag == true || flag == "true")
                    && c.engine.settings.entry_mode == EntryMode::Hybrid =>
                {
                    PositionSide::hedge_entry(candidate.zone.buy)
                }
                flag if flag == true || flag == "true" => {
                    return Err("Use BingX one-way position mode for this entry assignment".into());
                }
                _ => return Err("BingX did not confirm the position mode".into()),
            };
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            if candidate.add_ons_checked_at.is_some()
                && !runner
                    .stage_one
                    .as_ref()
                    .is_some_and(|plan| plan.position_side == candidate.position_side)
            {
                return Err("BingX position mode changed after the first Hybrid limit".into());
            }
            Ok(Some((
                Step::AccountUid(candidate),
                io(super::UID, "GET", &[], true, now),
            )))
        }
        Step::AccountUid(mut candidate) => {
            let raw = response(result)?;
            let account_id = super::account_id(&text(&raw["uid"])?);
            if c.engine
                .account
                .as_ref()
                .is_some_and(|account| account.account_id != account_id)
            {
                return Err("The connected account differs from the authorized account".into());
            }
            if !PRODUCT && c.engine.account.is_none() {
                return Err("Account binding is unavailable".into());
            }
            candidate.verified_account_id = Some(account_id);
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
            let leverage = |key| -> R<u32> {
                let v = number(&raw[key])?;
                if !(1.0..=10000.0).contains(&v) || v.fract() != 0.0 {
                    return Err("Invalid account leverage".into());
                }
                Ok(v as u32)
            };
            let mut account = match c.engine.account.clone() {
                Some(account) => account,
                None if PRODUCT => crate::AccountSnapshot {
                    symbol: symbol.into(),
                    endpoint: crate::ENVIRONMENT.into(),
                    account_id: candidate
                        .verified_account_id
                        .clone()
                        .ok_or("Account identity was not verified")?,
                    account_label: "BingX Futures".into(),
                    available_margin: available,
                    long_leverage: leverage("longLeverage")?,
                    short_leverage: leverage("shortLeverage")?,
                    price_precision: 0,
                    quantity_precision: 0,
                    min_quantity: 0.0,
                    min_notional: 0.0,
                    observed_at_ms: now,
                },
                None => return Err("Account limits unavailable".into()),
            };
            account.available_margin = available;
            account.long_leverage = leverage("longLeverage")?;
            account.short_leverage = leverage("shortLeverage")?;
            account.observed_at_ms = now;
            if ENTRY_ONLY {
                return Ok(Some((
                    Step::EntryContract(candidate, account),
                    io(CONTRACT, "GET", &symbol_field, false, now),
                )));
            }
            Ok(Some((
                Step::Recheck(candidate, account),
                io(ENTRY_BOOK, "GET", &symbol_field, false, now),
            )))
        }
        Step::EntryContract(candidate, mut account) => {
            let raw = service_response(result)?;
            let clock = if PRODUCT && candidate.add_ons_checked_at.is_some() {
                now
            } else {
                candidate.quote.at
            };
            if runner.refresh_listing(&raw, clock)? {
                #[cfg(feature = "live-first-sweep-v2-entry-only")]
                if let Some(plan) = runner.stage_one.as_mut() {
                    skip_hybrid_add_ons(plan, "The contract listing changed after the first limit");
                }
                return Err(
                    "The contract listing changed; reload its confirmed history before entry"
                        .into(),
                );
            }
            let row = super::contract_row(&raw["data"], symbol)?;
            account.price_precision = super::contract_precision(&row["pricePrecision"])?;
            account.quantity_precision = super::contract_precision(&row["quantityPrecision"])?;
            account.min_quantity = number(&row["tradeMinQuantity"])?;
            account.min_notional = number(&row["tradeMinUSDT"])?;
            account.validate()?;
            Ok(Some((
                Step::Recheck(candidate, account),
                io(ENTRY_BOOK, "GET", &symbol_field, false, now),
            )))
        }
        Step::Recheck(candidate, account) => {
            if !c.new_entries || c.blocked_symbols.contains(symbol) {
                return Err("New entries were stopped".into());
            }
            let first_passive = ENTRY_ONLY
                && c.engine.settings.entry_mode.rests_in_zone()
                && candidate.add_ons_checked_at.is_none();
            if first_passive {
                // Resting entries require a fresh flat account and final book,
                // not an intrabar crossing that is still less than 15 seconds old.
                if !candidate.flat_checked_at.is_some_and(|at| {
                    (at..=at.saturating_add(super::first_sweep::ENTRY_ACCOUNT_MAX_AGE_MS))
                        .contains(&now)
                }) {
                    return Err("Passive entry requires a fresh flat-position check".into());
                }
            } else {
                let checked_at = if PRODUCT {
                    candidate.add_ons_checked_at.unwrap_or(candidate.quote.at)
                } else {
                    candidate.quote.at
                };
                if !(checked_at..=checked_at.saturating_add(15_000)).contains(&now) {
                    return Err("The entry evidence expired during preflight".into());
                }
            }
            let new_quote = book_quote(result, symbol)?;
            new_quote.validate(now)?;
            runner.entry_journal.recheck(new_quote);
            if new_quote.at < candidate.quote.at
                || (new_quote.at == candidate.quote.at && new_quote != candidate.quote)
            {
                return Err("Quote is stale after account preflight".into());
            }
            if first_passive
                && !runner
                    .review
                    .entry_snapshot_ready(&c.engine.settings.zone_timeframe, new_quote.at)
            {
                return Err("Refresh the confirmed zone snapshot before passive entry".into());
            }
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            if let Some(_position_checked_at) = candidate.add_ons_checked_at {
                #[cfg(feature = "jack-product")]
                return Ok(Some(AddOnRecheck::request(
                    symbol,
                    new_quote,
                    Some(account),
                    now,
                )));
                #[cfg(not(feature = "jack-product"))]
                return entry_only_add_on(
                    runner,
                    c,
                    symbol,
                    new_quote,
                    _position_checked_at,
                    Some(&account),
                    now,
                );
            }
            if (candidate.outside.is_some() && !new_quote.inside(&candidate.zone))
                || (c.engine.settings.entry_mode.rests_in_zone()
                    && !new_quote.can_rest(&candidate.zone, c.engine.settings.entry_mode))
            {
                return Err("The quote left the entry side during preflight".into());
            }
            let order_seed = runner
                .order_seed
                .as_deref()
                .ok_or("Missing order identity for this strategy")?;
            let mut sizing = crate::State::new(c.engine.settings.clone());
            #[cfg(feature = "jack-product")]
            if TWO_SIDES {
                if runner.stages().next().is_some()
                    && c.engine.account.as_ref().is_some_and(|saved| {
                        saved.long_leverage != account.long_leverage
                            || saved.short_leverage != account.short_leverage
                            || saved.price_precision != account.price_precision
                            || saved.quantity_precision != account.quantity_precision
                    })
                {
                    return Err(
                        "Contract precision or leverage changed while the opposite setup is active"
                            .into(),
                    );
                }
                sizing.settings.entry_margin /= 2.0;
            }
            sizing.account = Some(account);
            #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
            if ENTRY_ONLY || c.engine.settings.entry_mode == EntryMode::FirstSweep {
                let mut plan = StageOnePlan::new(
                    &sizing,
                    candidate.zone,
                    new_quote,
                    order_seed,
                    c.assignment_revision,
                    now,
                )?;
                plan.crossing = candidate.outside.map(|outside| (outside, candidate.quote));
                plan.position_side = candidate.position_side;
                #[cfg(feature = "jack-product")]
                {
                    let precision = sizing
                        .account
                        .as_ref()
                        .expect("preflight account")
                        .price_precision;
                    plan.stop_reference =
                        zone_stop_trigger(&plan.zone, precision, sizing.settings.zone_stop_percent)
                            .ok_or(
                                "Stop loss offset does not produce a valid price beyond the zone",
                            )?;
                    plan.zone_stop = Some(zone_stop::ZoneStop::default());
                    let profile = runner
                        .pre_entry_profile
                        .take()
                        .filter(|saved| saved.zone == plan.zone)
                        .and_then(|saved| saved.result.ok())
                        .filter(EntryProfile::has_volume);
                    plan.hybrid = Some(profile.map_or(
                        HybridEntry::WaitingForClosedSweep,
                        |profile| {
                            HybridEntry::frozen_depth(
                                &profile,
                                &plan.zone,
                                plan.orders[0].leg.price,
                                precision,
                            )
                        },
                    ));
                }
                let single = plan.orders.len() == 1;
                runner.stage_one = Some(plan);
                c.engine.account = sizing.account;
                #[cfg(feature = "live-first-sweep-v2-entry-only")]
                if c.engine.settings.entry_mode == EntryMode::Hybrid {
                    runner.last_quote = Some(new_quote);
                    runner.note =
                        "Submitting the first passive limit at the liquidity line.".into();
                    return stage_one_send(runner, c, symbol, 0, now).map(Some);
                }
                runner.note = if single {
                    "Sending one passive GTC limit · waiting for exchange confirmation."
                } else {
                    "Crossing confirmed · sending MARKET entry and checking its fill."
                }
                .into();
                return stage_one_send(runner, c, symbol, 0, now).map(Some);
            }
            let ladder = Ladder::plan(
                &sizing,
                candidate.zone,
                candidate
                    .target
                    .ok_or("A resting limit requires a ready target")?,
                new_quote,
                order_seed,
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
            if result["outcome"] != "not_dispatched" {
                if let Some(run) = runner.managed.as_ref() {
                    runner.consumed.insert(key(&run.ladder.zone));
                    runner.zone_watches.clear();
                }
            }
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
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOnePosted(index) => {
            if !ENTRY_ONLY && index == 0 && result["outcome"] != "not_dispatched" {
                if let Some(plan) = runner.stage_one.as_ref() {
                    runner.consumed.insert(key(&plan.zone));
                    runner.zone_watches.clear();
                }
            }
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let order = plan
                .orders
                .get_mut(index)
                .ok_or("Unknown staged entry leg")?;
            if result["outcome"] == "not_dispatched" {
                order.leg.observe(Status::Rejected, 0.0)?;
                #[cfg(feature = "live-first-sweep-v2-entry-only")]
                {
                    if order.kind == "MARKET" {
                        let reason = if result["error"] == "access_unavailable" {
                            "The host denied access before dispatch"
                        } else {
                            "The host confirmed non-dispatch"
                        };
                        runner.entry_journal.delivery(Market::NotSent {
                            reason: reason.into(),
                        });
                    }
                    order.leg.terminal_confirmed = true;
                    order.note = Some("Not sent · the host confirmed non-dispatch.".into());
                    return Ok(read(Step::EntryOnlyPosition(now), POSITIONS));
                }
                #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
                {
                    runner.note =
                        "Blocked · entry was not dispatched; no further legs sent.".into();
                    return Ok(None);
                }
            }
            if let Ok(raw) = response(result) {
                let row = raw.get("order").unwrap_or(&raw);
                let side = if plan.zone.buy { "BUY" } else { "SELL" };
                if ENTRY_ONLY {
                    // A placement receipt may bind the ID, but exact reads
                    // establish the status and fill used for subsequent orders.
                    if let Ok(id) = receipt_identity(
                        &order.leg,
                        symbol,
                        &order.kind,
                        side,
                        plan.position_side,
                        row,
                    ) {
                        order.leg.exchange_id = Some(id);
                    }
                } else {
                    let _ = observe_order(
                        &mut order.leg,
                        symbol,
                        &order.kind,
                        side,
                        plan.position_side,
                        row,
                    );
                }
            }
            if ENTRY_ONLY && order.kind == "MARKET" {
                let outcome = if order.leg.exchange_id.is_some() {
                    Market::ExchangeConfirmed
                } else {
                    Market::DeliveryUnconfirmed
                };
                runner.entry_journal.delivery(outcome);
            }
            stage_one_read(runner, symbol, index, now).map(Some)
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneExact(index) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let total = plan.orders.len() + plan.stops.len() + plan.takes.len();
            let order = plan.orders.get(index).ok_or("Unknown staged entry leg")?;
            let raw = match response(result) {
                Ok(raw) => raw,
                #[cfg(feature = "jack-product")]
                Err(_)
                    if index > 0
                        && order.leg.status == Status::DeliveryUnknown
                        && plan.can_reconcile_unconfirmed_add_ons() =>
                {
                    plan.reconcile_cursor = (index + 1) % total;
                    return Ok(Some(entry_only_position_read(plan, symbol, now)));
                }
                #[cfg(feature = "jack-product")]
                Err(_) if plan.position_confirmed => {
                    plan.reconcile_cursor = (index + 1) % total;
                    runner.note =
                        "Checking the position while an entry lookup is unavailable.".into();
                    return Ok(read(Step::PositionAfterLookupFailure(now), POSITIONS));
                }
                Err(error) => {
                    return Err(format!(
                        "Exact order evidence is unavailable for {} ({error})",
                        order.leg.id
                    ));
                }
            };
            let order = &mut plan.orders[index];
            let side = if plan.zone.buy { "BUY" } else { "SELL" };
            let mut observed = order.leg.clone();
            observe_order(
                &mut observed,
                symbol,
                &order.kind,
                side,
                plan.position_side,
                &raw,
            )?;
            if ENTRY_ONLY && observed.filled > 0.0 {
                let row = raw.get("order").unwrap_or(&raw);
                let price = number(&row["avgPrice"])?;
                if price <= 0.0 {
                    return Err("The exact fill does not include a positive average price".into());
                }
                order.average_fill = Some(price);
            }
            observed.terminal_confirmed = observed.status.terminal();
            #[cfg(feature = "jack-product")]
            record_exact_status(
                &mut plan.recent_open_orders,
                observed.exchange_id.as_deref(),
                observed.status,
                now,
            );
            order.leg = observed;
            plan.reconcile_cursor = (index + 1) % total;
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            {
                if order.kind == "MARKET" {
                    runner.entry_journal.delivery(Market::ExchangeConfirmed);
                }
                let accepted_first = index == 0
                    && (order.leg.filled > 0.0
                        || (order.kind == "LIMIT" && order.leg.status != Status::Rejected));
                #[cfg(feature = "jack-product")]
                if index == 0 && order.leg.filled > 0.0 {
                    if let Some(stop) = &mut plan.zone_stop {
                        let row = raw.get("order").unwrap_or(&raw);
                        let fill_observed = text(&row["updateTime"])
                            .ok()
                            .and_then(|time| time.parse().ok())
                            .filter(|time| (plan.activated_at..=now).contains(time))
                            .unwrap_or(now);
                        stop.fill_at.get_or_insert(fill_observed);
                    }
                }
                let request = entry_only_position_read(plan, symbol, now);
                if accepted_first {
                    runner.consumed.insert(key(&plan.zone));
                    runner.interrupt_observation();
                }
                return Ok(Some(request));
            }
            #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
            {
                if index == 0 && !order.leg.status.terminal() {
                    runner.note = "Waiting · MARKET entry receipt is not terminal.".into();
                    return Ok(None);
                }
                if order.leg.status == Status::Rejected {
                    runner.note = "Blocked · entry rejected; no further legs sent.".into();
                    return Ok(None);
                }
                if index < 2 && plan.orders[index + 1].leg.status == Status::Planned {
                    return stage_one_send(runner, c, symbol, index + 1, now).map(Some);
                }
                Ok(read(Step::StageOnePosition, POSITIONS))
            }
        }
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        Step::EntryOnlyPosition(requested_at) => {
            let next = entry_only_position(
                runner,
                c,
                symbol,
                &response(result)?,
                requested_at,
                now,
                false,
            )?;
            // Finish reconciliation, protection and any add-ons before reading
            // the public book. A resting limit can outlive many candle frames.
            #[cfg(feature = "jack-product")]
            if next.is_none() && runner.stage_one.as_ref().is_some_and(|plan| !plan.exiting) {
                return Ok(Some((
                    Step::PositionBook,
                    io(ENTRY_BOOK, "GET", &symbol_field, false, now),
                )));
            }
            Ok(next)
        }
        #[cfg(feature = "jack-product")]
        Step::PositionAfterLookupFailure(requested_at) => entry_only_position(
            runner,
            c,
            symbol,
            &response(result)?,
            requested_at,
            now,
            true,
        ),
        #[cfg(feature = "jack-product")]
        Step::ZoneStopPosted => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let trigger = CloseTrigger::stop(plan, symbol);
            let stop = plan.zone_stop.as_mut().ok_or("Missing zone stop")?;
            if result["outcome"] == "not_dispatched" {
                stop.order = None;
                runner.note = "SL was not sent · retrying after the next position check.".into();
                return Ok(None);
            }
            let order = stop.order.as_mut().ok_or("Missing dispatched zone stop")?;
            if let Ok(raw) = response(result) {
                let row = raw.get("order").unwrap_or(&raw);
                order.exchange_id = order.identifies(&trigger, row).ok();
            }
            runner.note = stop.note(plan.stop_reference);
            Ok(zone_stop::read(plan, symbol, now))
        }
        #[cfg(feature = "jack-product")]
        Step::TakeProfitQuote {
            position_at,
            quantity,
        } => product_take_profit_preflight(runner, c, symbol, result, position_at, quantity, now),
        #[cfg(feature = "jack-product")]
        Step::StopInventory(at) => {
            let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
            let data = response(result)?;
            let orders = scoped_open_orders(&data, symbol)?;
            // A cancellation can be visible before the open book catches up.
            let mut stops = orders.into_iter().filter(|row| {
                row["type"] == "STOP_MARKET"
                    && row["side"] == zone_stop::closing_side(plan.zone.buy)
                    && row["positionSide"] == plan.position_side.as_str()
            });
            let Some(row) = stops.next().filter(|_| stops.next().is_none()) else {
                runner.note = "SL cancelled · no unique replacement. Check protection on BingX. New entries paused.".into();
                return Ok(None);
            };
            let replacement = CloseOrder::replacement(plan, symbol, row)?;
            runner.note = "Checking the replacement stop on BingX.".into();
            Ok(replacement.read(symbol, now, Step::ReplacementStop(at, replacement.clone())))
        }
        #[cfg(feature = "jack-product")]
        Step::ReplacementStop(at, candidate) => {
            if !(at..=at + 15_000).contains(&now) {
                return Err("Replacement stop evidence expired".into());
            }
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let raw = response(result)?;
            let row = raw.get("order").unwrap_or(&raw);
            let verified = CloseOrder::replacement(plan, symbol, row)?;
            if verified.exchange_id != candidate.exchange_id
                || verified.observed_trigger != candidate.observed_trigger
            {
                return Err("The replacement stop changed during verification".into());
            }
            record_exact_status(
                &mut plan.recent_open_orders,
                verified.exchange_id.as_deref(),
                verified.status,
                now,
            );
            let stop = plan.zone_stop.as_mut().ok_or("Missing zone stop")?;
            stop.order = Some(verified);
            stop.verification_error = None;
            runner.note = stop.note(plan.stop_reference);
            Ok(read(Step::EntryOnlyPosition(now), POSITIONS))
        }
        #[cfg(feature = "jack-product")]
        Step::TakeProfitInventory(check) => {
            let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
            let data = response(result)?;
            let orders = scoped_open_orders(&data, symbol)?;
            // A separate owner order is evidence against posting a second TP.
            // It is never a cancellation target of this run.
            if let Some(row) = orders.iter().find(|row| {
                row["side"] == zone_stop::closing_side(plan.zone.buy)
                    && row["positionSide"] == plan.position_side.as_str()
                    && matches!(
                        row["type"].as_str(),
                        Some("TAKE_PROFIT_MARKET" | "TAKE_PROFIT" | "LIMIT")
                    )
            }) {
                runner.note = format!(
                    "Existing exit on BingX · no duplicate TP · order {}.",
                    text(row.get("orderID").unwrap_or(&row["orderId"]))?
                );
                return Ok(None);
            }
            Ok(read(Step::TakeProfitPosition(check), POSITIONS))
        }
        #[cfg(feature = "jack-product")]
        Step::TakeProfitPosition(check) => {
            let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
            let quantity = entry_position(plan, symbol, &response(result)?)?
                .map_or(0.0, |position| position.quantity);
            if quantity <= 0.0 || !crate::same_price(quantity, check.quantity) {
                runner.note = "The position changed during TP checks. Reconciling fills.".into();
                return Ok(None);
            }
            Ok(zone_stop::read_with(
                plan,
                symbol,
                now,
                Step::TakeProfitStop(check),
            ))
        }
        #[cfg(feature = "jack-product")]
        Step::TakeProfitPosted => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            if result["outcome"] == "not_dispatched" {
                plan.zone_take = None;
                plan.target = None;
                runner.note = "TP was not sent · retrying after the next position check.".into();
                return Ok(None);
            }
            let trigger = CloseTrigger::take(plan, symbol).ok_or("Missing take-profit target")?;
            let take = plan
                .zone_take
                .as_mut()
                .ok_or("Missing dispatched take profit")?;
            if let Ok(raw) = response(result) {
                let row = raw.get("order").unwrap_or(&raw);
                take.exchange_id = take.identifies(&trigger, row).ok();
            }
            let exact = take.read(symbol, now, Step::TakeProfitExact);
            runner.note = take_profit_note(plan);
            Ok(exact)
        }
        #[cfg(feature = "jack-product")]
        Step::AddOnPosition(mut check) => {
            if !(check.position_at..=check.position_at.saturating_add(15_000)).contains(&now) {
                return Err("Position evidence expired before add-on submission".into());
            }
            let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
            let quantity = entry_position(plan, symbol, &response(result)?)?
                .map_or(0.0, |position| position.quantity);
            let filled = plan.orders.iter().map(|order| order.leg.filled).sum();
            if quantity <= 0.0 || !crate::same_price(quantity, filled) {
                runner.note = "Position changed during add-on checks · no limit sent.".into();
                return Ok(None);
            }
            check.position_at = now;
            if check.protection_checked {
                let request = entry_only_add_on(
                    runner,
                    c,
                    symbol,
                    check.quote,
                    check.position_at,
                    check.account.as_ref(),
                    now,
                )?;
                if request.is_some() {
                    return Ok(request);
                }
                return product_take_profit_read(runner, c, symbol, check.position_at, now);
            }
            if let Some(take) = &plan.zone_take {
                if !take_allows_add_ons(plan) {
                    return Ok(None);
                }
                if !take.status.terminal() {
                    return Ok(take.read(symbol, now, Step::AddOnTakeProfit(check)));
                }
            }
            Ok(zone_stop::read_with(
                plan,
                symbol,
                now,
                Step::AddOnStop(check),
            ))
        }
        #[cfg(feature = "jack-product")]
        Step::TakeProfitExact | Step::AddOnTakeProfit(_) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let trigger = CloseTrigger::take(plan, symbol).ok_or("Missing take-profit target")?;
            let take = plan
                .zone_take
                .as_mut()
                .ok_or("Missing dispatched take profit")?;
            let raw = match response(result) {
                Ok(raw) => raw,
                Err(_) if matches!(step, Step::TakeProfitExact) => {
                    runner.note =
                        "Checking the position while the TP lookup is unavailable.".into();
                    return Ok(read(Step::PositionAfterLookupFailure(now), POSITIONS));
                }
                Err(error) => return Err(error),
            };
            if let Err(error) = take.reconcile(
                &trigger,
                &raw,
                !TWO_SIDES && matches!(step, Step::TakeProfitExact),
            ) {
                if matches!(step, Step::TakeProfitExact)
                    && recognize_protection(&mut plan.recent_open_orders, take, &trigger, &raw, now)
                {
                    runner.note = format!("TP verification blocked · {error}.");
                    return Ok(read(Step::PositionAfterLookupFailure(now), POSITIONS));
                }
                return Err(error);
            }
            record_exact_status(
                &mut plan.recent_open_orders,
                take.exchange_id.as_deref(),
                take.status,
                now,
            );
            let executed = take.executed > 0.0;
            runner.note = take_profit_note(plan);
            if executed {
                product_position_exit(runner, "The take profit executed")?;
                return Ok(read(Step::EntryOnlyPosition(now), POSITIONS));
            }
            if let Step::AddOnTakeProfit(check) = step {
                if take_allows_add_ons(plan) && !plan.exiting {
                    return Ok(zone_stop::read_with(
                        plan,
                        symbol,
                        now,
                        Step::AddOnStop(check),
                    ));
                }
            }
            Ok(read(Step::EntryOnlyPosition(now), POSITIONS))
        }
        #[cfg(feature = "jack-product")]
        Step::ZoneStopExact | Step::AddOnStop(_) | Step::TakeProfitStop(_) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let trigger = CloseTrigger::stop(plan, symbol);
            let stop = plan.zone_stop.as_mut().ok_or("Missing zone stop")?;
            let order = stop.order.as_mut().ok_or("Missing dispatched zone stop")?;
            let raw = response(result);
            let observation = raw.as_ref().map_err(Clone::clone).and_then(|raw| {
                order.reconcile(
                    &trigger,
                    raw,
                    !TWO_SIDES && matches!(step, Step::ZoneStopExact),
                )
            });
            stop.verification_error = observation.as_ref().err().cloned();
            if observation.is_err() && matches!(step, Step::ZoneStopExact) {
                if raw.as_ref().map_or(true, |raw| {
                    recognize_protection(&mut plan.recent_open_orders, order, &trigger, raw, now)
                }) {
                    runner.note = stop.note(plan.stop_reference);
                    return Ok(read(Step::PositionAfterLookupFailure(now), POSITIONS));
                }
            }
            observation?;
            record_exact_status(
                &mut plan.recent_open_orders,
                order.exchange_id.as_deref(),
                order.status,
                now,
            );
            let executed = order.executed > 0.0;
            let working = stop.working();
            if executed {
                product_position_exit(runner, "The position stop executed")?;
                let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
                return Ok(plan
                    .zone_take
                    .as_ref()
                    .and_then(|take| take.read(symbol, now, Step::TakeProfitExact))
                    .or_else(|| read(Step::EntryOnlyPosition(now), POSITIONS)));
            }
            if let Step::TakeProfitStop(check) = step {
                if !working {
                    runner.note = stop.note(plan.stop_reference);
                    return Ok(None);
                }
                return product_take_profit_submit(runner, c, symbol, check, now);
            }
            if let Step::AddOnStop(mut check) = step {
                if working && !plan.exiting {
                    // A trigger can execute while its exact order status is in flight.
                    check.protection_checked = true;
                    return Ok(read(Step::AddOnPosition(check), POSITIONS));
                }
            } else if let Some(exact) = plan
                .zone_take
                .as_ref()
                .and_then(|take| take.read(symbol, now, Step::TakeProfitExact))
            {
                return Ok(Some(exact));
            }
            Ok(read(Step::EntryOnlyPosition(now), POSITIONS))
        }
        #[cfg(feature = "jack-product")]
        Step::SweepDepth(position_checked_at) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let Some(HybridEntry::SweepDepth(depth)) = &mut plan.hybrid else {
                return Err("Missing sweep volume calculation".into());
            };
            let account = c
                .engine
                .account
                .as_ref()
                .ok_or("Account limits unavailable")?;
            depth.receive(
                &plan.zone,
                plan.orders[0].leg.price,
                account.price_precision,
                result,
                now,
            );
            let request = product_add_on_preflight(runner, c, symbol, position_checked_at, now)?;
            if request.is_some() {
                return Ok(request);
            }
            product_take_profit_read(runner, c, symbol, position_checked_at, now)
        }
        #[cfg(feature = "jack-product")]
        Step::DrainSweep => {
            if result["outcome"] == "pending" {
                return Ok(None);
            }
            runner.finished_sweep_read = None;
            Ok(Some(venue_clock_request(Step::Clock, now)?))
        }
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        Step::EntryOnlyAddQuote(position_checked_at) => {
            let quote = book_quote(result, symbol)?;
            quote.validate(now)?;
            if let Some(plan) = runner
                .stage_one
                .as_ref()
                .filter(|plan| plan.hybrid.is_some())
            {
                return Ok(read(
                    Step::CheckOrders(add_on_candidate(plan, quote, position_checked_at)),
                    OPEN,
                ));
            }
            #[cfg(feature = "jack-product")]
            return Ok(None);
            #[cfg(not(feature = "jack-product"))]
            {
                runner.entry_journal.observe(c.assignment_revision, quote);
                entry_only_add_on(runner, c, symbol, quote, position_checked_at, None, now)
            }
        }
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        Step::HybridBook => {
            if let Ok(quote) = book_quote(result, symbol) {
                if quote.validate(now).is_ok()
                    && runner.last_quote.is_none_or(|last| quote.at > last.at)
                {
                    let previous = runner.last_quote.replace(quote);
                    let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
                    let hybrid = plan.hybrid.as_mut().ok_or("Missing hybrid entry")?;
                    hybrid.observe(
                        &plan.zone,
                        &c.engine.settings.zone_timeframe,
                        previous,
                        quote,
                    )?;
                }
            }
            entry_only_reconcile(runner, symbol, now).map(Some)
        }
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        Step::HybridVolume => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let account = c
                .engine
                .account
                .as_ref()
                .ok_or("Account limits unavailable")?;
            plan.hybrid
                .as_mut()
                .ok_or("Missing hybrid entry")?
                .confirm_volume(
                    result,
                    &plan.zone,
                    plan.orders[0].leg.price,
                    account.price_precision,
                    now,
                )?;
            if plan
                .hybrid
                .as_ref()
                .is_some_and(|hybrid| hybrid.may_add(false))
            {
                entry_only_reconcile(runner, symbol, now).map(Some)
            } else {
                Ok(None)
            }
        }
        #[cfg(feature = "jack-product")]
        Step::ExitOpen { checked_at, flat } => {
            if !(checked_at..=checked_at + 15_000).contains(&now) {
                return Err("Open-order evidence is stale".into());
            }
            let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
            let data = response(result)?;
            let orders = runner.side_open_orders(scoped_open_orders(&data, symbol)?, symbol);
            if plan.recent_open_orders.iter().any(|(id, at)| {
                (*at..=at + 15_000).contains(&now)
                    && !orders.iter().any(|row| {
                        text(row.get("orderID").unwrap_or(&row["orderId"]))
                            .is_ok_and(|listed| listed == *id)
                    })
            }) {
                runner.note =
                    "Exact status and the open-order list disagree · checking BingX again.".into();
                return Ok(None);
            }
            if c.new_entries {
                if let Some(target) = exit_cancel_target(plan, symbol, &orders, flat) {
                    return Ok(read(
                        Step::ExitCancelCheck { checked_at, target },
                        POSITIONS,
                    ));
                }
            }
            if !flat {
                if plan.add_ons_closed && !plan.exiting {
                    return product_take_profit_read(runner, c, symbol, checked_at, now);
                }
                return Ok(None);
            }
            if !orders.is_empty() {
                runner.note =
                    "Position closed · waiting for remaining orders on BingX to clear.".into();
                return Ok(None);
            }
            Ok(read(Step::EntryOnlyFlat(checked_at), POSITIONS))
        }
        #[cfg(feature = "jack-product")]
        Step::ExitCancelCheck { checked_at, target } => {
            if !(checked_at..=checked_at + 15_000).contains(&now) {
                return Err("Cancellation evidence is stale".into());
            }
            let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
            if !plan.exiting
                && !(plan.add_ons_closed
                    && target.entry
                    && plan.orders.iter().skip(1).any(|order| {
                        !order.leg.terminal_confirmed
                            && order.leg.exchange_id.as_ref() == Some(&target.id)
                    }))
            {
                return Err("Cancellation is outside the working add-ons of this run".into());
            }
            let flat = exit_position_is_flat(runner, symbol, &response(result)?)?;
            if !target.entry && !flat {
                runner.note =
                    "A position appeared during exit reconciliation · keeping its protection."
                        .into();
                return Ok(None);
            }
            runner.note = format!(
                "Exit reconciliation · cancelling order {} from this run.",
                target.id
            );
            Ok(Some((
                Step::ExitCancelled,
                io(
                    ORDER,
                    "DELETE",
                    &[("symbol", symbol.into()), ("orderId", target.id)],
                    true,
                    now,
                ),
            )))
        }
        #[cfg(feature = "jack-product")]
        Step::ExitCancelled => {
            if response(result).is_err() {
                runner.note =
                    "Cancellation not confirmed · checking the order again on BingX.".into();
            }
            // Read fresh order and position evidence before the next cancellation or entry.
            Ok(None)
        }
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        Step::EntryOnlyOpen(requested_at) => {
            if !(requested_at..=requested_at + 15_000).contains(&now) {
                return Err("Open-order evidence is stale".into());
            }
            let raw = response(result)?;
            let orders = scoped_open_orders(&raw, symbol)?;
            #[cfg(feature = "jack-product")]
            let orders = runner.side_open_orders(orders, symbol);
            if !orders.is_empty() {
                runner.note = "Waiting for existing orders to be cleared manually.".into();
                return Ok(None);
            }
            Ok(read(Step::EntryOnlyFlat(requested_at), POSITIONS))
        }
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        Step::EntryOnlyFlat(requested_at) => {
            if !(requested_at..=requested_at + 15_000).contains(&now) {
                return Err("Final order and position evidence is stale".into());
            }
            let flat = exit_position_is_flat(runner, symbol, &response(result)?)?;
            if !flat {
                return Err("The position changed during final reconciliation".into());
            }
            let plan = runner.stage_one.take().ok_or("Missing staged entry")?;
            let first = &plan.orders[0].leg;
            #[cfg(feature = "jack-product")]
            let close = if plan
                .zone_take
                .as_ref()
                .is_some_and(|take| take.status == Status::Filled)
            {
                "Take profit filled"
            } else if zone_stop::known_stop(&plan).is_some_and(|stop| stop.status == Status::Filled)
            {
                "Stop loss filled"
            } else if plan
                .zone_take
                .as_ref()
                .is_some_and(|take| take.executed > 0.0)
            {
                "Position closed after a partial take profit"
            } else if zone_stop::known_stop(&plan).is_some_and(|stop| stop.executed > 0.0) {
                "Position closed after a partial stop loss"
            } else {
                "Position closed"
            };
            #[cfg(not(feature = "jack-product"))]
            let close = "Manually closed";
            let last_closed = if first.filled > 0.0 {
                format!(
                    "{close} · entry {} · position and open orders cleared.",
                    first.id
                )
            } else {
                format!(
                    "Entry ended with zero fill · {} · no residual position or orders.",
                    first.id
                )
            };
            #[cfg(feature = "jack-product")]
            let last_closed = if first.filled > 0.0 {
                last_closed + &plan.closed_add_ons()
            } else {
                last_closed
            };
            runner.last_closed = Some(last_closed);
            runner.interrupt_observation();
            runner.note = "Waiting for a new entry opportunity.".into();
            Ok(None)
        }
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        Step::StageOnePosition => {
            entry_only_position(runner, c, symbol, &response(result)?, now, now, false)
        }
        #[cfg(all(
            not(feature = "live-first-sweep-v2-entry-only"),
            any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2")
        ))]
        Step::StageOnePosition => {
            let positions = scoped_positions(&response(result)?, symbol, None)?;
            let rows = positions.as_array().unwrap();
            let buy = runner
                .stage_one
                .as_ref()
                .ok_or("Missing staged entry")?
                .zone
                .buy;
            let quantity = match rows.as_slice() {
                [] => 0.0,
                [row] if row["side"] == if buy { "long" } else { "short" } => {
                    number(&row["quantity"])?
                }
                _ => return Err("Conflicting position on the staged contract".into()),
            };
            if quantity > 0.0 {
                let plan = runner.stage_one.as_mut().unwrap();
                let entered: f64 = plan.orders.iter().map(|order| order.leg.filled).sum();
                let exited: f64 = plan
                    .stops
                    .iter()
                    .chain(&plan.takes)
                    .map(|leg| leg.filled)
                    .sum();
                if quantity < entered - exited && !crate::same_price(quantity, entered - exited) {
                    if !plan.exiting {
                        plan.exiting = true;
                        plan.exit_cursor = 0;
                    }
                }
                if plan.exiting {
                    let total = 3 + plan.stops.len() + plan.takes.len();
                    while plan.exit_cursor < total {
                        let index = plan.exit_cursor;
                        if stage_one_owned(plan, index)
                            .is_some_and(|(leg, _, _)| leg.status != Status::Planned)
                        {
                            runner.note =
                                "Reconciling a partial exit before changing protection.".into();
                            return stage_one_exit_read(runner, symbol, index, now).map(Some);
                        }
                        plan.exit_cursor += 1;
                    }
                }
            }
            let plan = runner.stage_one.as_ref().unwrap();
            if quantity == 0.0 && plan.orders.iter().any(|order| order.leg.filled > 0.0) {
                let plan = runner.stage_one.as_mut().unwrap();
                plan.exiting = true;
                let total = 3 + plan.stops.len() + plan.takes.len();
                while plan.exit_cursor < total {
                    let index = plan.exit_cursor;
                    if stage_one_owned(plan, index)
                        .is_some_and(|(leg, _, _)| leg.status != Status::Planned)
                    {
                        runner.note =
                            "Closing · reconciling every entry and protection order.".into();
                        return stage_one_exit_read(runner, symbol, index, now).map(Some);
                    }
                    plan.exit_cursor += 1;
                }
                if let Some(index) = (0..total).find(|&index| {
                    stage_one_owned(plan, index).is_some_and(|(leg, _, _)| {
                        matches!(leg.status, Status::Open | Status::Partial)
                    })
                }) {
                    let (leg, _, _) = stage_one_owned(plan, index).unwrap();
                    let id = leg
                        .exchange_id
                        .clone()
                        .ok_or("Cancellation requires an exact exchange ID")?;
                    runner.note =
                        "Closing · cancelling only remaining orders of this assignment.".into();
                    return Ok(Some((
                        Step::StageOneCancel(index),
                        io(
                            ORDER,
                            "DELETE",
                            &[("symbol", symbol.into()), ("orderId", id)],
                            true,
                            now,
                        ),
                    )));
                }
                runner.note = "Closing · confirming no residual orders remain.".into();
                return Ok(read(Step::StageOneOpen, OPEN));
            }
            if plan
                .stops
                .iter()
                .any(|leg| leg.status == Status::DeliveryUnknown)
            {
                runner.note = "Blocked · stop delivery needs exact reconciliation.".into();
                return stage_one_stop_read(
                    runner,
                    symbol,
                    plan.stops
                        .iter()
                        .position(|leg| leg.status == Status::DeliveryUnknown)
                        .unwrap(),
                    now,
                )
                .map(Some);
            }
            let covered: f64 = plan
                .stops
                .iter()
                .filter(|leg| matches!(leg.status, Status::Open | Status::Partial))
                .map(|leg| leg.quantity - leg.filled)
                .sum();
            if covered > quantity && !crate::same_price(covered, quantity) {
                let index = (0..plan.stops.len())
                    .rev()
                    .find(|&index| {
                        matches!(plan.stops[index].status, Status::Open | Status::Partial)
                    })
                    .ok_or("No excess stop to reconcile")?;
                let id = plan.stops[index]
                    .exchange_id
                    .clone()
                    .ok_or("Stop cancellation requires an exact exchange ID")?;
                runner.note = "Rebalancing stop after a partial exit.".into();
                return Ok(Some((
                    Step::StageOneCancel(3 + index),
                    io(
                        ORDER,
                        "DELETE",
                        &[("symbol", symbol.into()), ("orderId", id)],
                        true,
                        now,
                    ),
                )));
            }
            if quantity > covered && !crate::same_price(quantity, covered) {
                let delta = quantity - covered;
                let account = c
                    .engine
                    .account
                    .as_ref()
                    .ok_or("Account limits unavailable")?;
                if delta < account.min_quantity {
                    return Err("Filled quantity is below the exchange stop minimum".into());
                }
                runner.note =
                    format!("Position filled {quantity}; sending stop for uncovered {delta}.");
                return stage_one_stop_send(runner, c, symbol, delta, now).map(Some);
            }
            if quantity > 0.0 {
                if plan
                    .takes
                    .iter()
                    .any(|leg| leg.status == Status::DeliveryUnknown)
                {
                    let index = plan
                        .takes
                        .iter()
                        .position(|leg| leg.status == Status::DeliveryUnknown)
                        .unwrap();
                    runner.note =
                        "Blocked · take-profit delivery needs exact reconciliation.".into();
                    return stage_one_take_read(runner, symbol, index, now).map(Some);
                }
                if plan.target.is_none() {
                    let reference = plan.orders[0].leg.price;
                    let selected = runner.review.ladder_target(plan.zone.buy, reference, now);
                    if let Some(target) = selected {
                        runner.stage_one.as_mut().unwrap().target = Some(target);
                    }
                }
                let plan = runner.stage_one.as_ref().unwrap();
                if let Some(target) = &plan.target {
                    let take_coverage: f64 = plan
                        .takes
                        .iter()
                        .filter(|leg| matches!(leg.status, Status::Open | Status::Partial))
                        .map(|leg| leg.quantity - leg.filled)
                        .sum();
                    if take_coverage > quantity && !crate::same_price(take_coverage, quantity) {
                        let index = (0..plan.takes.len())
                            .rev()
                            .find(|&index| {
                                matches!(plan.takes[index].status, Status::Open | Status::Partial)
                            })
                            .ok_or("No excess take-profit to reconcile")?;
                        let id = plan.takes[index]
                            .exchange_id
                            .clone()
                            .ok_or("Take-profit cancellation requires an exact exchange ID")?;
                        runner.note = "Rebalancing take-profit after a partial exit.".into();
                        return Ok(Some((
                            Step::StageOneCancel(3 + plan.stops.len() + index),
                            io(
                                ORDER,
                                "DELETE",
                                &[("symbol", symbol.into()), ("orderId", id)],
                                true,
                                now,
                            ),
                        )));
                    }
                    if quantity > take_coverage && !crate::same_price(quantity, take_coverage) {
                        let delta = quantity - take_coverage;
                        runner.note = format!(
                            "Confirmed stop {covered}; sending {delta} TP at {:.8} from {}.",
                            target.price, target.timeframe
                        );
                        return stage_one_take_send(runner, c, symbol, delta, now).map(Some);
                    }
                    if plan.exiting {
                        if let Some(index) = (1..3).find(|&index| {
                            matches!(
                                plan.orders[index].leg.status,
                                Status::Open | Status::Partial
                            )
                        }) {
                            let id = plan.orders[index]
                                .leg
                                .exchange_id
                                .clone()
                                .ok_or("Entry cancellation requires an exact exchange ID")?;
                            runner.note =
                                "Partial exit · cancelling unfilled entry remainder.".into();
                            return Ok(Some((
                                Step::StageOneCancel(index),
                                io(
                                    ORDER,
                                    "DELETE",
                                    &[("symbol", symbol.into()), ("orderId", id)],
                                    true,
                                    now,
                                ),
                            )));
                        }
                    }
                    runner.note = format!("Position {quantity}; stop {covered}; fixed {} TP {:.8} covered {take_coverage}.", target.timeframe, target.price);
                    return Ok(None);
                }
            }
            runner.note = format!("Position {quantity}; confirmed stop coverage {covered}; waiting for a post-entry opposite target.");
            Ok(None)
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneStopPosted(index) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let leg = plan.stops.get_mut(index).ok_or("Unknown staged stop")?;
            if result["outcome"] == "not_dispatched" {
                leg.observe(Status::Rejected, 0.0)?;
                return Err("Stop was not dispatched; position remains unprotected".into());
            }
            if let Ok(raw) = response(result) {
                let row = raw.get("order").unwrap_or(&raw);
                let side = if plan.zone.buy { "SELL" } else { "BUY" };
                if let Ok(id) =
                    receipt_identity(leg, symbol, "STOP_MARKET", side, PositionSide::Both, row)
                {
                    leg.exchange_id = Some(id);
                }
                let _ = observe_order(leg, symbol, "STOP_MARKET", side, PositionSide::Both, row);
            }
            stage_one_stop_read(runner, symbol, index, now).map(Some)
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneStopExact(index) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let leg = plan.stops.get_mut(index).ok_or("Unknown staged stop")?;
            let side = if plan.zone.buy { "SELL" } else { "BUY" };
            observe_order(
                leg,
                symbol,
                "STOP_MARKET",
                side,
                PositionSide::Both,
                &response(result)?,
            )?;
            leg.terminal_confirmed = leg.status.terminal();
            if !matches!(leg.status, Status::Open | Status::Partial) && !leg.status.terminal() {
                return Err("Stop is not confirmed open for the filled position".into());
            }
            runner.note = format!(
                "Confirmed stop coverage {} for filled position.",
                leg.quantity - leg.filled
            );
            Ok(read(Step::StageOnePosition, POSITIONS))
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneTakePosted(index) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let leg = plan
                .takes
                .get_mut(index)
                .ok_or("Unknown staged take-profit")?;
            if result["outcome"] == "not_dispatched" {
                leg.observe(Status::Rejected, 0.0)?;
                return Err("Take-profit was not dispatched".into());
            }
            if let Ok(raw) = response(result) {
                let row = raw.get("order").unwrap_or(&raw);
                let side = if plan.zone.buy { "SELL" } else { "BUY" };
                if let Ok(id) = receipt_identity(
                    leg,
                    symbol,
                    "TAKE_PROFIT_MARKET",
                    side,
                    PositionSide::Both,
                    row,
                ) {
                    leg.exchange_id = Some(id);
                }
                let _ = observe_order(
                    leg,
                    symbol,
                    "TAKE_PROFIT_MARKET",
                    side,
                    PositionSide::Both,
                    row,
                );
            }
            stage_one_take_read(runner, symbol, index, now).map(Some)
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneTakeExact(index) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let leg = plan
                .takes
                .get_mut(index)
                .ok_or("Unknown staged take-profit")?;
            let side = if plan.zone.buy { "SELL" } else { "BUY" };
            observe_order(
                leg,
                symbol,
                "TAKE_PROFIT_MARKET",
                side,
                PositionSide::Both,
                &response(result)?,
            )?;
            leg.terminal_confirmed = leg.status.terminal();
            if !matches!(leg.status, Status::Open | Status::Partial) && !leg.status.terminal() {
                return Err("Take-profit is not confirmed open for the filled position".into());
            }
            runner.note = format!(
                "Confirmed take-profit coverage {} after actual entry.",
                leg.quantity - leg.filled
            );
            Ok(None)
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneExitExact(index) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let (leg, kind, side) =
                stage_one_owned_mut(plan, index).ok_or("Unknown staged order")?;
            observe_order(
                leg,
                symbol,
                &kind,
                &side,
                PositionSide::Both,
                &response(result)?,
            )?;
            leg.terminal_confirmed = leg.status.terminal();
            if plan.exiting && plan.exit_cursor == index {
                plan.exit_cursor = index + 1;
            } else {
                plan.reconcile_cursor = (index + 1) % (3 + plan.stops.len() + plan.takes.len());
            }
            Ok(read(Step::StageOnePosition, POSITIONS))
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneCancel(index) => {
            let plan = runner.stage_one.as_mut().ok_or("Missing staged entry")?;
            let (leg, kind, side) =
                stage_one_owned_mut(plan, index).ok_or("Unknown staged order")?;
            if let Ok(raw) = response(result) {
                observe_order(leg, symbol, &kind, &side, PositionSide::Both, &raw)?;
            }
            plan.exit_cursor = 0;
            Ok(read(Step::StageOnePosition, POSITIONS))
        }
        #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
        Step::StageOneOpen => {
            let raw = response(result)?;
            let rows = scoped_open_orders(&raw, symbol)?;
            if !rows.is_empty() {
                return Err("Residual orders remain after staged exit".into());
            }
            let plan = runner.stage_one.as_ref().ok_or("Missing staged entry")?;
            let reason = if plan.stops.iter().any(|leg| leg.filled > 0.0) {
                "SL"
            } else if plan.takes.iter().any(|leg| leg.filled > 0.0) {
                "TP"
            } else {
                "manual exit"
            };
            runner.last_closed = Some(format!(
                "Last staged trade closed · {reason} · residual orders absent."
            ));
            runner.stage_one = None;
            runner.zone_watches.clear();
            runner.note = "Waiting for a new outside-to-inside crossing.".into();
            Ok(None)
        }
        Step::Batch => {
            if result["outcome"] != "not_dispatched" {
                if let Some(run) = runner.managed.as_ref() {
                    runner.consumed.insert(key(&run.ladder.zone));
                    runner.zone_watches.clear();
                }
            }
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
                PositionSide::Both,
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
    if PRODUCT {
        return matches!(action, "open" | START | CYCLE | RESULT);
    }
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
    let invocation = super::workspace_identifier(&execution["invocation_id"])
        .ok_or("Missing workspace invocation")?;
    let granted_access = &execution["scope"]["access"];
    let current_access = granted_access == &access(true);
    let active = execution["continuing"] == true
        && execution["running"] == true
        && execution["scope"]["action"] == CYCLE
        && (current_access || (PRODUCT && granted_access == &super::trade_access(true, false)));
    let action = input.action.as_str();
    let switching = action.starts_with(START_SWITCH_PREFIX);
    let now = input.observed_at_ms;
    if PRODUCT && action == "open" && c.first_sweep.is_none() {
        let mut runner = Runner::new(&c, None)?;
        runner.note =
            format!("Choose an instrument, timeframe and margin, then Start {PRODUCT_NAME}.");
        c.first_sweep = Some(runner);
    }
    if action == START || switching {
        if execution["preparing_start"] != true {
            return Err("Owner-authorized Start is required".into());
        }
        let account = c.engine.account.as_ref();
        if !PRODUCT && account.is_none() {
            return Err("Connect the Futures account first".into());
        }
        if !PRODUCT
            && action == START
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
                        && account.is_some_and(|id| target.account.account_id == id.account_id)
                })
                .ok_or("Review the next assignment before restarting Jack")?;
            if ENTRY_ONLY {
                let confirmed = input
                    .settings
                    .as_ref()
                    .and_then(Value::as_object)
                    .filter(|fields| {
                        ASSIGNMENT_FIELDS
                            .iter()
                            .all(|key| fields.contains_key(*key))
                    })
                    .ok_or("Confirm the reviewed settings before restarting Jack")?;
                let mut merged = json!(target.settings);
                merged.as_object_mut().unwrap().extend(confirmed.clone());
                if serde_json::from_value::<Settings>(merged).ok().as_ref()
                    != Some(&target.settings)
                {
                    return Err("Restart settings differ from the reviewed settings".into());
                }
            }
            next = target.settings.clone();
            Some(target.account.clone())
        } else if let Some(configured) = &input.settings {
            let changes = configured
                .as_object()
                .ok_or("Invalid First Sweep settings")?;
            let mut merged = json!(next);
            merged.as_object_mut().unwrap().extend(changes.clone());
            next = serde_json::from_value(merged).map_err(|_| "Invalid First Sweep settings")?;
            None
        } else {
            None
        };
        #[cfg(feature = "jack-product")]
        {
            let confirmed = input
                .settings
                .as_ref()
                .and_then(Value::as_object)
                .ok_or("Choose the assignment settings before Start")?;
            if !ASSIGNMENT_FIELDS
                .iter()
                .filter(|&&key| key != "entry_mode")
                .all(|&key| confirmed.contains_key(key))
            {
                return Err("Confirm the instrument, timeframe, margin and zone settings".into());
            }
            next.entry_mode = EntryMode::Hybrid;
            if !next.symbol.ends_with("-USDT") {
                return Err("Choose a BingX USDT perpetual contract".into());
            }
        }
        next.validate()?;
        if !PRODUCT && action == START && c.blocked_symbols.contains(&next.symbol) {
            return Err("Check manual close before starting this contract".into());
        }
        let review = (!PRODUCT
            && previous_settings.symbol == next.symbol
            && previous_settings.margin == next.margin
            && previous_settings.detection_length == next.detection_length)
            .then(|| {
                c.first_sweep
                    .as_ref()
                    .map(|previous| previous.review.clone())
            })
            .flatten();
        let journal = c.first_sweep.as_mut().map(|previous| {
            previous.entry_journal.end_assignment();
            std::mem::take(&mut previous.entry_journal)
        });
        c.retire_assignment()?;
        if PRODUCT
            && c.manual_orders
                .iter()
                .any(|order| order.symbol == next.symbol && order.delivery_unknown)
        {
            return Err(format!("An older {} order has unknown delivery. Verify it at BingX or choose another instrument.", next.symbol));
        }
        if let Some(account) = target_account {
            c.engine = crate::State::new(next);
            c.engine.account = Some(account);
        } else {
            c.engine.settings = next;
        }
        c.observation = None;
        c.sweep_assignment = false;
        // Seed exchange client IDs once per strategy, independent of later invocations.
        let mut runner = Runner::new(&c, Some(invocation))?;
        runner.entry_journal = journal.unwrap_or_default();
        if let Some(review) = review.filter(|review| {
            // A Present/3 or different-timeframe snapshot cannot supply the
            // levels evicted before the new assignment started.
            !ENTRY_ONLY || review.entry_history_for(&c.engine.settings.zone_timeframe)
        }) {
            runner.review = review;
            if DUET {
                for tf in DUET_TARGET_FRAMES {
                    runner.review.enable_ladder_frame(tf);
                }
            }
            runner
                .review
                .enable_ladder_frame(&c.engine.settings.zone_timeframe);
        }
        c.first_sweep = Some(runner);
        c.new_entries = PRODUCT || !c.blocked_symbols.contains(&c.engine.settings.symbol);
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
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    if runner.stages().any(|plan| {
        #[cfg(feature = "live-first-sweep-v2-entry-only")]
        {
            if c.engine.settings.entry_mode == EntryMode::Hybrid {
                return plan.hybrid.is_none()
                    || !(1..=3).contains(&plan.orders.len())
                    || (!plan.position_side.is_both()
                        && plan.position_side != PositionSide::hedge_entry(plan.zone.buy));
            }
            if plan.hybrid.is_some() {
                return true;
            }
        }
        !plan.position_side.is_both() || plan.orders.len() != expected_legs
    }) {
        return Err("The saved entry count differs from the active entry mode".into());
    }
    #[cfg(feature = "jack-product")]
    {
        if TWO_SIDES != runner.dual_side.is_some() {
            return Err("The saved assignment uses a different trading strategy".into());
        }
        if let Some(side) = &runner.dual_side {
            side.validate(runner.stage_one.as_ref())?;
        }
    }
    let mut managed_book_at = None;
    let mut settling_switch = false;
    // The local host commits the assignment and grant together after Start.
    // Confirm limits for a different contract only in the authorized cycle.
    let contract_changed = c
        .engine
        .account
        .as_ref()
        .is_some_and(|account| account.symbol != c.engine.settings.symbol);
    if action == START && contract_changed {
        runner.note = format!(
            "Waiting to confirm contract details for {}.",
            c.engine.settings.symbol
        );
    }
    let request = match action {
        START | "open" => None,
        _ if switching => None,
        PREPARE_SWITCH => {
            if !active {
                return Err("Wait for the current runner to reconnect before Restart".into());
            }
            let updates = input
                .settings
                .as_ref()
                .ok_or("Choose the next assignment first")?;
            let next = next_assignment_settings(&c.engine.settings, updates)?;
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
            runner.zone_watches.clear();
            runner
                .entry_journal
                .not_sent("New entries were stopped during the checks before submission".into());
            runner.note =
                "New entries disabled · previously accepted orders can still fill.".into();
            None
        }
        CHECK_MANUAL => {
            if execution["enabled"] != true {
                return Err("Allow read-only account verification first".into());
            }
            if !active && !c.blocked_symbols.contains(&c.engine.settings.symbol) {
                remember_manual_handoff(&mut c, &runner);
            }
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
        CYCLE if !active || runner.order_seed.is_none() => {
            // Keep unresolved deliveries available for an owner-directed manual
            // check. An unconfirmed Start must never dispatch or forget a leg.
            remember_manual_handoff(&mut c, &runner);
            c.new_entries = false;
            runner.note = "Blocked · the saved Start could not be confirmed. Verify earlier orders before a new Start.".into();
            None
        }
        CYCLE => {
            #[cfg(feature = "jack-product")]
            {
                runner.rotate_side();
                runner.add_on_preflight_quote = None;
            }
            let interrupted = runner.pending_id.is_some();
            if interrupted {
                runner
                    .entry_journal
                    .not_sent("The next cycle started before the checks completed".into());
            }
            if execution["reconcile"] == true || interrupted {
                // Incomplete reads are disposable. Retain delivery evidence and
                // reconcile resting orders by exchange ID before another entry.
                runner.pending_id = None;
                runner.history_read = None;
                runner.last_quote = None;
                runner.interrupt_observation();
                #[cfg(feature = "jack-product")]
                {
                    runner.finished_sweep_read = None;
                }
            }
            if !c.new_entries && runner.managed.is_none() && {
                #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
                {
                    runner.stage_one.is_none()
                }
                #[cfg(not(any(
                    feature = "live-first-sweep-mock",
                    feature = "live-first-sweep-v2"
                )))]
                {
                    true
                }
            } {
                None
            } else if PRODUCT && c.blocked_symbols.contains(&c.engine.settings.symbol) {
                if c.first_sweep_manual.contains_key(&c.engine.settings.symbol) {
                    Some((
                        Step::VerifyManual(now, ManualCheck::Account),
                        io(super::UID, "GET", &[], true, now),
                    ))
                } else {
                    runner.note = "Manual check: exact evidence for the earlier assignment is unavailable. Select another instrument.".into();
                    None
                }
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
            } else if cfg!(any(
                feature = "live-first-sweep-mock",
                feature = "live-first-sweep-v2"
            )) && {
                #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
                {
                    runner.stage_one.is_some()
                }
                #[cfg(not(any(
                    feature = "live-first-sweep-mock",
                    feature = "live-first-sweep-v2"
                )))]
                {
                    false
                }
            } {
                #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
                {
                    let plan = runner.stage_one.as_ref().unwrap();
                    #[cfg(feature = "live-first-sweep-v2-entry-only")]
                    {
                        let symbol = &c.engine.settings.symbol;
                        if !PRODUCT
                            && c.new_entries
                            && plan.hybrid.as_ref().is_some_and(HybridEntry::needs_book)
                        {
                            Some((
                                Step::HybridBook,
                                io(ENTRY_BOOK, "GET", &[("symbol", symbol.clone())], false, now),
                            ))
                        } else {
                            Some(entry_only_reconcile(&runner, symbol, now)?)
                        }
                    }
                    #[cfg(not(feature = "live-first-sweep-v2-entry-only"))]
                    {
                        let unknown_conditional = !MOCK
                            && plan.stops.iter().chain(&plan.takes).any(|leg| {
                                leg.status == Status::DeliveryUnknown && leg.exchange_id.is_none()
                            });
                        if unknown_conditional {
                            runner.note = "Blocked · conditional order delivery is unverified. Check the exchange and manage the position manually.".into();
                            None
                        } else {
                            let total = 3 + plan.stops.len() + plan.takes.len();
                            let index = (0..total)
                                .map(|offset| (plan.reconcile_cursor + offset) % total)
                                .find(|&i| {
                                    stage_one_owned(plan, i).is_some_and(|(leg, _, _)| {
                                        leg.status != Status::Planned && !leg.status.terminal()
                                    })
                                });
                            index
                                .map(|i| {
                                    if i < 3 {
                                        stage_one_read(&runner, &c.engine.settings.symbol, i, now)
                                    } else {
                                        stage_one_exit_read(
                                            &runner,
                                            &c.engine.settings.symbol,
                                            i,
                                            now,
                                        )
                                    }
                                })
                                .transpose()?
                        }
                    }
                }
                #[cfg(not(any(
                    feature = "live-first-sweep-mock",
                    feature = "live-first-sweep-v2"
                )))]
                {
                    None
                }
            } else if contract_changed {
                Some((
                    Step::ConfirmContract,
                    io(
                        CONTRACT,
                        "GET",
                        &[("symbol", c.engine.settings.symbol.clone())],
                        false,
                        now,
                    ),
                ))
            } else {
                #[cfg(feature = "jack-product")]
                let drain = runner.finished_sweep_read.as_ref().map(|page| {
                    (
                        Step::DrainSweep,
                        background_candle_request(page, &c.engine.settings.symbol, now),
                    )
                });
                #[cfg(not(feature = "jack-product"))]
                let drain = None;
                match drain {
                    Some(request) => Some(request),
                    None => Some(venue_clock_request(Step::Clock, now)?),
                }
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
            if if settling_switch {
                !active
            } else if checking_manual {
                if PRODUCT {
                    !active
                } else {
                    execution["enabled"] != true
                }
            } else {
                !active
            } {
                return Err("The exchange receipt is outside the active workflow".into());
            }
            if context.invocation != invocation
                || context.revision != c.assignment_revision
                || result["id"] != context.request_id
                || (if settling_switch {
                    &runner.switch_request_id
                } else {
                    &runner.pending_id
                })
                .as_deref()
                    != Some(context.request_id.as_str())
            {
                return Err("The receipt belongs to a different invocation or strategy".into());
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
            let preflight_stage = context.step.entry_preflight_stage();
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
                    if let Some(stage) = preflight_stage {
                        runner.entry_journal.not_sent(format!("{stage} · {reason}"));
                    }
                    if !runner.has_open_authority() {
                        runner.managed = None;
                        #[cfg(any(
                            feature = "live-first-sweep-mock",
                            feature = "live-first-sweep-v2"
                        ))]
                        {
                            runner.stage_one = None;
                        }
                    }
                    runner.interrupt_observation();
                    runner.note = format!("Blocked · {reason}.");
                    None
                }
            }
        }
        _ => return Err("Unsupported First Sweep runner action".into()),
    };
    #[cfg(feature = "jack-product")]
    let request = request.filter(|(step, _)| {
        if matches!(step, Step::ExitCancelled) && !current_access {
            runner.note = "Waiting for earlier orders to clear on BingX · this Start did not grant cancellation.".into();
            return false;
        }
        true
    });
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    if let Some((step, request)) = &request {
        if request["method"] != "GET" {
            let entry = matches!(step, Step::StageOnePosted(index) if !PRODUCT
                || runner.stage_one.as_ref().is_some_and(|plan| plan.hybrid.is_some()
                    && plan.orders.get(*index).is_some_and(|order| order.kind == "LIMIT")));
            #[cfg(feature = "jack-product")]
            let protection = c.new_entries
                && runner.stage_one.as_ref().is_some_and(|plan| {
                    if !plan.position_confirmed || plan.exiting {
                        return false;
                    }
                    match step {
                        Step::ZoneStopPosted => {
                            zone_stop::known_stop(plan).is_some_and(CloseOrder::unidentified)
                        }
                        Step::TakeProfitPosted => {
                            plan.target.is_some()
                                && plan.zone_stop.as_ref().is_some_and(|stop| stop.working())
                                && plan
                                    .zone_take
                                    .as_ref()
                                    .is_some_and(CloseOrder::unidentified)
                        }
                        _ => false,
                    }
                });
            #[cfg(not(feature = "jack-product"))]
            let protection = false;
            #[cfg(feature = "jack-product")]
            let cancellation = request["method"] == "DELETE"
                && matches!(step, Step::ExitCancelled)
                && current_access
                && c.new_entries
                && runner
                    .stage_one
                    .as_ref()
                    .is_some_and(|plan| plan.exiting || plan.add_ons_closed);
            #[cfg(not(feature = "jack-product"))]
            let cancellation = false;
            if !(cancellation || (request["method"] == "POST" && (entry || protection))) {
                return Err("Unexpected staged entry or protection mutation".into());
            }
        }
    }
    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    if request.as_ref().is_some_and(|(step, request)| {
        request["method"] == "POST" && matches!(step, Step::StageOnePosted(0))
    }) {
        runner.entry_journal.dispatch_requested();
    }
    let zip_context = request.as_ref().map(|(step, request)| Pending {
        invocation: invocation.to_owned(),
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
    c.first_sweep = Some(runner);
    let checkpoint_error = "First Sweep checkpoint exceeds its workspace bound";
    let context = to_raw_value(&zip_context).map_err(|_| "Cannot save First Sweep continuation")?;
    if context.get().len() > 16 * 1024 {
        return Err(checkpoint_error.into());
    }
    let state = loop {
        let state = to_raw_value(&c).map_err(|_| "Cannot save First Sweep checkpoint")?;
        if state.get().len() <= 32 * 1024 {
            break state;
        }
        // Diagnostic history must never preclude saving an order checkpoint.
        if !c
            .first_sweep
            .as_mut()
            .unwrap()
            .entry_journal
            .discard_oldest()
        {
            return Err(checkpoint_error.into());
        }
    };
    let runner = c.first_sweep.as_ref().unwrap();
    let symbol = &c.engine.settings.symbol;
    let manual_management = !(action == CYCLE && !active)
        && (c.blocked_symbols.contains(symbol)
            || (action == "open" && !active && runner.has_open_authority()));
    let mut view = runner.status(
        &c.engine.settings,
        active,
        c.engine
            .account
            .as_ref()
            .filter(|account| account.symbol == *symbol),
        manual_management,
        c.new_entries,
        now,
    );
    if active && !PRODUCT {
        runner.assignment_controls(&mut view, &c.engine.settings);
    }
    if !PRODUCT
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
    #[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
    if let Some(account) = c
        .engine
        .account
        .as_ref()
        .filter(|_| runner.stages().next().is_some())
    {
        let unresolved = runner
            .stages()
            .flat_map(|plan| manual_stage_orders(plan, symbol))
            .collect();
        c.first_sweep_manual
            .entry(symbol.clone())
            .or_insert_with(|| ManualHandoff {
                account_id: account.account_id.clone(),
                unresolved,
            });
    }
    if let (Some(account), Some(managed)) = (&c.engine.account, &runner.managed) {
        let unresolved = managed
            .orders()
            .filter_map(|selector| {
                let leg = managed.leg(selector);
                (leg.status == Status::DeliveryUnknown).then(|| UnresolvedOrder {
                    leg: leg.clone(),
                    kind: Managed::order_kind(selector).into(),
                    side: managed.side(selector).into(),
                    position_side: PositionSide::Both,
                    #[cfg(feature = "jack-product")]
                    close_position: false,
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

#[cfg(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2"))]
fn manual_stage_orders(plan: &StageOnePlan, _symbol: &str) -> Vec<UnresolvedOrder> {
    let mut unresolved: Vec<_> = plan
        .orders
        .iter()
        .filter_map(|order| {
            (order.leg.status != Status::Planned
                && !(order.leg.status.terminal() && order.leg.terminal_confirmed))
                .then(|| UnresolvedOrder {
                    leg: order.leg.clone(),
                    kind: order.kind.clone(),
                    side: if plan.zone.buy { "BUY" } else { "SELL" }.into(),
                    position_side: plan.position_side,
                    #[cfg(feature = "jack-product")]
                    close_position: false,
                })
        })
        .collect();
    for (kind, legs) in [
        ("STOP_MARKET", &plan.stops),
        ("TAKE_PROFIT_MARKET", &plan.takes),
    ] {
        unresolved.extend(legs.iter().filter_map(|leg| {
            (!leg.status.terminal()).then(|| UnresolvedOrder {
                leg: leg.clone(),
                kind: kind.into(),
                side: if plan.zone.buy { "SELL" } else { "BUY" }.into(),
                position_side: PositionSide::Both,
                #[cfg(feature = "jack-product")]
                close_position: false,
            })
        }));
    }
    #[cfg(feature = "jack-product")]
    for (trigger, order) in [
        (
            Some(CloseTrigger::stop(plan, _symbol)),
            zone_stop::known_stop(plan),
        ),
        (CloseTrigger::take(plan, _symbol), plan.zone_take.as_ref()),
    ] {
        if let (Some(trigger), Some(order)) =
            (trigger, order.filter(|order| !order.status.terminal()))
        {
            unresolved.push(UnresolvedOrder {
                leg: Leg {
                    id: trigger.kind.into(),
                    exchange_id: order.exchange_id.clone(),
                    terminal_confirmed: false,
                    price: trigger.price,
                    quantity: order.quantity,
                    filled: order.executed,
                    status: order.status,
                },
                kind: trigger.kind.into(),
                side: trigger.side.into(),
                position_side: trigger.position_side,
                close_position: true,
            });
        }
    }
    unresolved
}

pub(super) fn detach(c: &mut Checkpoint) {
    if let Some(runner) = c.first_sweep.take() {
        remember_manual_handoff(c, &runner);
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    #[test]
    fn entry_only_position_read_never_sends_sl_or_tp() {
        use crate::AccountSnapshot;

        const NOW: i64 = 1_796_000_000_000;
        let mut checkpoint = Checkpoint::default();
        checkpoint.engine.settings.symbol = "DOGE-USDT".into();
        checkpoint.engine.account = Some(AccountSnapshot {
            symbol: "DOGE-USDT".into(),
            endpoint: crate::ENVIRONMENT.into(),
            account_id: "a".repeat(64),
            account_label: "Isolated account".into(),
            available_margin: 1.0,
            long_leverage: 300,
            short_leverage: 300,
            price_precision: 5,
            quantity_precision: 0,
            min_quantity: 1.0,
            min_notional: 2.0,
            observed_at_ms: NOW,
        });
        let zone = EntryZone {
            buy: true,
            origin_ms: NOW - 28_800_000,
            known_ms: NOW - 14_400_000,
            line: 0.06000,
            far: 0.05970,
        };
        let quote = Quote {
            at: NOW,
            bid: 0.05997,
            ask: 0.05999,
        };
        let mut runner = Runner::new(&checkpoint, Some(&"b".repeat(64))).unwrap();
        runner.stage_one = Some(
            StageOnePlan::new(&checkpoint.engine, zone, quote, &"b".repeat(64), 1, NOW).unwrap(),
        );
        let result = json!({"outcome":"response", "status":200,
            "body":json!({"code":0,"data":[{"symbol":"DOGE-USDT",
                "positionAmt":"100","positionSide":"BOTH","positionId":"42",
                "avgPrice":"0.05999"}]}).to_string()});
        assert!(receive(
            &mut runner,
            &mut checkpoint,
            Step::StageOnePosition,
            &result,
            NOW
        )
        .unwrap()
        .is_none());
        let plan = runner.stage_one.as_ref().unwrap();
        assert!(plan.stops.is_empty() && plan.takes.is_empty());
        assert!(runner
            .note
            .contains("does not match the confirmed quantity"));
    }

    #[cfg(not(feature = "jack-product"))]
    #[test]
    fn assignment_shows_and_applies_zone_settings_and_entry_budget() {
        let current = Settings::default();
        let fields = assignment_fields(&current);
        for (id, value) in [
            ("entry_margin", current.entry_margin),
            ("stop_percent", current.stop_percent),
        ] {
            let field = fields.iter().find(|field| field["id"] == id);
            if id == "stop_percent" && cfg!(feature = "live-first-sweep-v2-entry-only") {
                assert!(field.is_none());
                continue;
            }
            let field = field.unwrap();
            assert_eq!(field["type"], "number");
            assert_eq!(field["value"], json!(value));
        }
        for (id, kind, value) in [
            (
                "detection_length",
                "integer",
                json!(current.detection_length),
            ),
            ("margin", "number", json!(current.margin)),
        ] {
            let field = fields.iter().find(|field| field["id"] == id).unwrap();
            assert_ne!(field["advanced"], true);
            assert_eq!(field["type"], kind);
            assert_eq!(field["value"], value);
        }
        let next = next_assignment_settings(
            &current,
            &json!({"symbol":"BNB-USDT", "zone_timeframe":"1m",
                "detection_length":5, "margin":8.2, "entry_margin":2.5, "stop_percent":15.0}),
        )
        .unwrap();
        assert_eq!(next.symbol, "BNB-USDT");
        assert_eq!(next.zone_timeframe, "1m");
        assert_eq!(next.detection_length, 5);
        assert_eq!(next.margin, 8.2);
        assert_eq!(next.entry_margin, 2.5);
        assert_eq!(next.stop_percent, 15.0);
        assert_eq!(next.entry_mode, current.entry_mode);
        assert!(next_assignment_settings(&current, &json!({"entry_margin":0})).is_err());
        assert!(next_assignment_settings(&current, &json!({"detection_length":14})).is_err());
        assert!(next_assignment_settings(&current, &json!({"margin":3.9})).is_err());
    }

    #[cfg(feature = "live-first-sweep-v2")]
    #[test]
    fn conditional_protection_uses_exchange_identity_in_live_v2() {
        use crate::AccountSnapshot;

        const NOW: i64 = 1_796_000_000_000;
        let mut checkpoint = Checkpoint::default();
        checkpoint.engine.settings.symbol = "DOGE-USDT".into();
        checkpoint.engine.settings.entry_margin = 1.0;
        checkpoint.engine.settings.stop_percent = 20.0;
        checkpoint.engine.account = Some(AccountSnapshot {
            symbol: "DOGE-USDT".into(),
            endpoint: crate::ENVIRONMENT.into(),
            account_id: "a".repeat(64),
            account_label: "Isolated account".into(),
            available_margin: 1.0,
            long_leverage: 300,
            short_leverage: 300,
            price_precision: 5,
            quantity_precision: 0,
            min_quantity: 1.0,
            min_notional: 2.0,
            observed_at_ms: NOW,
        });
        let zone = EntryZone {
            buy: true,
            origin_ms: NOW - 28_800_000,
            known_ms: NOW - 14_400_000,
            line: 0.06000,
            far: 0.05970,
        };
        let quote = Quote {
            at: NOW,
            bid: 0.05997,
            ask: 0.05999,
        };
        let mut runner = Runner::new(&checkpoint, Some(&"b".repeat(64))).unwrap();
        runner.stage_one = Some(
            StageOnePlan::new(&checkpoint.engine, zone, quote, &"b".repeat(64), 1, NOW).unwrap(),
        );
        let (_, request) =
            stage_one_stop_send(&mut runner, &checkpoint, "DOGE-USDT", 110.0, NOW).unwrap();
        let url = request["url"].as_str().unwrap();
        assert!(url.contains("type=STOP_MARKET"));
        assert_eq!(url.contains("clientOrderId="), MOCK);
        if !MOCK {
            assert!(stage_one_stop_read(&runner, "DOGE-USDT", 0, NOW).is_err());
            assert!(stage_one_exit_read(&runner, "DOGE-USDT", 3, NOW).is_err());
        }
        runner.stage_one.as_mut().unwrap().stops[0].exchange_id = Some("123456".into());
        let (_, exact) = stage_one_stop_read(&runner, "DOGE-USDT", 0, NOW).unwrap();
        assert!(exact["url"].as_str().unwrap().contains("orderId=123456"));
    }

    #[test]
    fn status_separates_frame_progress_from_entry_decision() {
        let checkpoint = Checkpoint::default();
        let entry_frame = timeframe_label(&checkpoint.engine.settings.zone_timeframe);
        let mut runner = Runner::new(&checkpoint, Some(&"a".repeat(64))).unwrap();
        runner.note = "Waiting for a new outside-to-inside crossing.".into();
        let view = runner.status(
            &checkpoint.engine.settings,
            true,
            None,
            false,
            true,
            1_000_000,
        );
        let details = view["details"].as_str().unwrap();
        assert!(details.contains(&format!("{entry_frame}: Listing boundary not confirmed")));
        for frame in ["15m", "30m", "1H", "4H", "1D"] {
            assert_eq!(
                details.contains(&format!("{frame}: Listing boundary not confirmed")),
                !ENTRY_ONLY || frame == entry_frame,
                "unexpected progress for {frame}"
            );
        }
        assert!(details.contains("Waiting for a new outside-to-inside crossing."));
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
