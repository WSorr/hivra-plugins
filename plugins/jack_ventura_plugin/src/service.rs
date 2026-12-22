//! Package-owned service protocol and workflow. The host sees only capability
//! requests and opaque checkpoints; no service DTO crosses into host policy.
use super::*;
#[cfg(any(
    feature = "live-first-sweep",
    all(test, not(feature = "paper-early-depth"))
))]
mod first_sweep;
#[cfg(feature = "live-first-sweep")]
mod first_sweep_runner;
pub(super) mod paper_workspace;
use paper_workspace::{
    observation::{self, Observation},
    Read,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(not(any(
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2-sandbox"
)))]
pub(super) const ORIGIN: &str = "https://open-api.bingx.com";
#[cfg(any(
    feature = "live-first-sweep-mock",
    feature = "live-first-sweep-v2-sandbox"
))]
pub(super) const ORIGIN: &str = "https://bingx-mock.invalid";
const TRADE_ORIGIN: &str = ORIGIN;
const CREDENTIAL: &str = "default";
const TRADE_CYCLE: &str = if SWEEP_EXECUTION {
    "sweep_cycle"
} else {
    "cycle"
};
const ENTRY_BOOK: &str = "/openApi/swap/v2/quote/bookTicker";
const UID: &str = "/openApi/account/v1/uid";
const ORDER: &str = "/openApi/swap/v2/trade/order";
const POSITIONS: &str = "/openApi/swap/v2/user/positions";
const HISTORY: &str = "/openApi/swap/v2/trade/allOrders";
const FILLS: &str = "/openApi/swap/v2/trade/allFillOrders";
const OPEN: &str = "/openApi/swap/v2/trade/openOrders";
const LEVERAGE: &str = "/openApi/swap/v2/trade/leverage";
const MODE: &str = "/openApi/swap/v1/positionSide/dual";
pub(super) const CONTRACT: &str = "/openApi/swap/v2/quote/contracts";
const BALANCE: &str = "/openApi/swap/v3/user/balance";
const CANDLE_PAGE: i64 = 96;
pub(super) const CANDLES: &str = "/openApi/swap/v3/quote/klines";

type R<T> = Result<T, String>;

#[derive(Serialize, Deserialize)]
struct StopCoverage {
    summary: String,
    details: String,
    trigger: Option<f64>,
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    version: u32,
    engine: State,
    #[serde(default)]
    intents: BTreeMap<String, String>,
    #[serde(default)]
    new_entries: bool,
    // One owned-trade locator, not a fill/history archive. Service observations
    // are reacquired on open/refresh and never become host-owned account truth.
    #[serde(default)]
    last_trade: Option<Value>,
    #[serde(default)]
    runner_generation: Option<String>,
    #[serde(default)]
    assignment_revision: u64,
    #[serde(default)]
    awaiting_runner: bool,
    #[serde(default)]
    manual_orders: Vec<ManualOrder>,
    #[serde(default)]
    blocked_symbols: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observation: Option<Observation>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sweep_assignment: bool,
    #[cfg(feature = "live-first-sweep")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_sweep: Option<first_sweep_runner::Runner>,
    #[cfg(feature = "live-first-sweep")]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    first_sweep_manual: BTreeMap<String, first_sweep_runner::ManualHandoff>,
}

#[derive(Serialize, Deserialize)]
struct ManualOrder {
    symbol: String,
    order_id: Option<String>,
    client_id: String,
    position_id: Option<String>,
    exit_order_id: Option<String>,
    exit_client_id: Option<String>,
    delivery_unknown: bool,
}

impl Default for Checkpoint {
    fn default() -> Self {
        Self {
            version: 2,
            engine: State::new(Settings::default()),
            intents: BTreeMap::new(),
            new_entries: true,
            last_trade: None,
            runner_generation: None,
            assignment_revision: 0,
            awaiting_runner: false,
            manual_orders: Vec::new(),
            blocked_symbols: BTreeSet::new(),
            observation: None,
            sweep_assignment: false,
            #[cfg(feature = "live-first-sweep")]
            first_sweep: None,
            #[cfg(feature = "live-first-sweep")]
            first_sweep_manual: BTreeMap::new(),
        }
    }
}

impl Checkpoint {
    fn retire_assignment(&mut self) -> R<()> {
        #[cfg(feature = "live-first-sweep")]
        first_sweep_runner::detach(self);
        self.assignment_revision = self
            .assignment_revision
            .checked_add(1)
            .ok_or("Assignment revision exhausted")?;
        self.runner_generation = None;
        self.awaiting_runner = false;
        self.new_entries = false;
        self.engine.complete = false;
        self.engine.retired_before_ms = 0;
        // Order authority and the candle cache have separate lifetimes.
        let retired = self.engine.entry.take().into_iter().chain(
            std::mem::take(&mut self.engine.parked)
                .into_iter()
                .filter_map(|p| p.entry),
        );
        let mut manual = Vec::new();
        for entry in retired.filter(|e| e.attempted && !e.not_sent()) {
            let plan = json!(entry.plan);
            let request_id = entry_id(&plan);
            let delivery_unknown = entry
                .evidence
                .as_ref()
                .is_some_and(|e| e.status == "unknown")
                || (entry.evidence.is_none() && self.intents.contains_key(&request_id));
            let exit = entry.profit_exit.as_ref().filter(|e| e.attempted);
            let exit_client_id = exit.map(|e| {
                e.evidence
                    .as_ref()
                    .map(|e| e.client_order_id.clone())
                    .unwrap_or_else(|| client_id(self, &json!(e.plan), true))
            });
            let exit_unknown = exit.is_some_and(|e| {
                e.evidence.as_ref().is_some_and(|e| e.status == "unknown")
                    || (e.evidence.is_none()
                        && exit_client_id
                            .as_ref()
                            .is_some_and(|id| self.intents.contains_key(&format!("exit:{id}"))))
            });
            if delivery_unknown || exit_unknown {
                self.blocked_symbols.insert(entry.plan.symbol.clone());
            }
            manual.push(ManualOrder {
                symbol: entry.plan.symbol,
                order_id: entry.evidence.as_ref().and_then(|e| e.order_id.clone()),
                client_id: entry
                    .evidence
                    .as_ref()
                    .map(|e| e.client_order_id.clone())
                    .unwrap_or_else(|| request_id[..40].into()),
                position_id: entry
                    .observed_position_id
                    .or_else(|| entry.position.map(|p| p.position_id)),
                exit_order_id: exit
                    .and_then(|e| e.evidence.as_ref())
                    .and_then(|e| e.order_id.clone()),
                exit_client_id,
                delivery_unknown: delivery_unknown || exit_unknown,
            });
        }
        if !manual.is_empty() {
            self.manual_orders = manual;
        }
        Ok(())
    }

    fn owns(&self, generation: Option<&str>) -> bool {
        generation.is_some() && self.runner_generation.as_deref() == generation
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Work {
    #[serde(skip)]
    view: Option<Value>,
    #[serde(skip)]
    pending: Option<Value>,
    #[serde(skip)]
    dirty: bool,
    queue: Vec<Value>,
    resume: Option<String>,
    job: Option<Value>,
    #[serde(default)]
    rows: Vec<Value>,
    #[serde(default)]
    verified: Option<String>,
    #[serde(default)]
    account: Value,
    #[serde(default)]
    lifecycle: Value,
    // Service observation for this action only; never part of the checkpoint.
    #[serde(default)]
    protection: Option<(PositionObservation, i64, StopCoverage)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_coverage: Option<StopCoverage>,
    #[serde(default)]
    page: usize,
    #[serde(default)]
    candle_wait: bool,
    #[serde(default)]
    read_retries: u8,
    #[serde(default)]
    read_retry_wait: bool,
    #[serde(default)]
    sequence: usize,
    #[serde(default)]
    autonomous: bool,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    orders_view: bool,
    #[serde(default)]
    trade_result: Value,
    #[serde(default)]
    runner_generation: Option<String>,
    #[serde(default)]
    assignment_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal_read: Option<Read>,
    #[serde(skip)]
    signal_request: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_signal: Option<Value>,
}

pub(super) fn hash(value: &Value) -> String {
    format!("{:x}", Sha256::digest(serde_json::to_vec(value).unwrap()))
}

pub(super) fn number(value: &Value) -> R<f64> {
    let n = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .ok_or("Invalid service number")?;
    if !n.is_finite() || n < 0.0 {
        return Err("Invalid service number".into());
    }
    Ok(n)
}
fn text(value: &Value) -> R<String> {
    match value {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err("Missing service identity".into()),
    }
}
pub(super) fn contract_launch(raw: &Value, symbol: &str, now: i64) -> R<i64> {
    let contracts = raw.as_array().ok_or("Missing contract launch evidence")?;
    let mut matching = contracts.iter().filter(|row| row["symbol"] == symbol);
    let launch = matching.next().and_then(|row| row["launchTime"].as_i64());
    launch
        .filter(|t| *t > 0 && *t <= now && matching.next().is_none())
        .ok_or_else(|| "Missing or ambiguous contract launch evidence".into())
}

fn account_id(uid: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("bingx:{ENVIRONMENT}:{uid}").as_bytes())
    )
}
fn client_id(c: &Checkpoint, p: &Value, exit: bool) -> String {
    // A new session keeps its persisted client identity after ordinary restart.
    let managed = c.engine.entry.as_ref();
    let evidence = if exit {
        managed
            .and_then(|e| e.profit_exit.as_ref())
            .filter(|e| serde_json::to_value(&e.plan).unwrap() == *p)
            .and_then(|e| e.evidence.as_ref())
    } else {
        managed
            .filter(|e| serde_json::to_value(&e.plan).unwrap() == *p)
            .and_then(|e| e.evidence.as_ref())
    };
    if let Some(evidence) = evidence {
        return evidence.client_order_id.clone();
    }
    let full = if exit {
        hash(&json!([
            "position.exit.place",
            entry_id(&p["entry_plan"]),
            p["position_id"],
            p["quantity"],
            p["average_price"],
            p["price"],
            p["prepared_at_ms"],
            p["expires_at_ms"]
        ]))
    } else {
        entry_id(p)
    };
    full[..40].into()
}
fn entry_id(p: &Value) -> String {
    if let Some(signal) = p["sweep"]["signal_id"].as_str() {
        return hash(&json!([
            "bingx-live-sweep",
            p["account_id"],
            p["symbol"],
            signal
        ]));
    }
    hash(&json!([
        p["account_id"],
        p["symbol"],
        p["side"],
        p["timeframe"],
        p["origin"],
        p["first_known"],
        p["line_price"],
        p["price"],
        p["quantity"],
        p["stop_price"],
        p["margin"],
        p["leverage"],
        p["prepared_at_ms"],
        p["expires_at_ms"]
    ]))
}

pub(super) fn market_access() -> Value {
    json!({"version":2,"network":[{"origin":ORIGIN,"methods":["GET"],"credential":null}],"credentials":{}})
}

fn contract_row<'a>(data: &'a Value, symbol: &str) -> R<&'a Value> {
    let rows = data.as_array().ok_or("Invalid contracts")?;
    let mut matching = rows.iter().filter(|row| row["symbol"] == symbol);
    let row = matching
        .next()
        .ok_or("Instrument unavailable or ambiguous")?;
    if matching.next().is_some()
        || row["status"] != 1
        || ![json!(true), json!("true")].contains(&row["apiStateOpen"])
    {
        return Err("Instrument unavailable or ambiguous".into());
    }
    Ok(row)
}

fn contract_precision(value: &Value) -> R<u32> {
    let precision = number(value)?;
    if !(0.0..=12.0).contains(&precision) || precision.fract() != 0.0 {
        return Err("Invalid contract precision".into());
    }
    Ok(precision as u32)
}

fn access(write: bool) -> Value {
    let cancel = cfg!(feature = "jack-product")
        || (!(SWEEP_EXECUTION && !cfg!(feature = "live-first-sweep"))
            && !cfg!(feature = "live-first-sweep-v2-entry-only"));
    trade_access(write, cancel)
}

fn trade_access(write: bool, cancel: bool) -> Value {
    let mut access = market_access();
    access["network"].as_array_mut().unwrap().push(json!({
        "origin":TRADE_ORIGIN,
        "methods":if !write {json!(["GET"])} else if cancel {json!(["GET","POST","DELETE"])} else {json!(["GET","POST"])},
        "credential":CREDENTIAL
    }));
    access["credentials"] = json!({(CREDENTIAL):[
        {"id":"api_key","label":if SWEEP_EXECUTION {"BingX LIVE API key"} else {"API key"}},
        {"id":"secret_key","label":if SWEEP_EXECUTION {"BingX LIVE secret key"} else {"Secret key"}}
    ]});
    access
}
fn uri(origin: &str, path: &str, params: &BTreeMap<String, String>) -> String {
    fn encode(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    }
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{origin}{path}?{query}")
}
fn http(
    w: &mut Work,
    path: &str,
    method: &str,
    mut params: BTreeMap<String, String>,
    signed: bool,
    now: i64,
) -> Value {
    w.sequence += 1;
    params.insert("timestamp".into(), now.to_string());
    let mut r = json!({"kind":"http.request","id":format!("request-{}",w.sequence),"continuation":"service_result",
        "url":uri(if signed {TRADE_ORIGIN} else {ORIGIN},path,&params),"method":method});
    if signed {
        r["credential"] = json!(CREDENTIAL);
        r["auth"] = json!({"headers":{"X-BX-APIKEY":{"field":"api_key"}},"hmac_query":{"parameter":"signature","field":"secret_key"}});
    }
    r
}
fn params(items: &[(&str, String)]) -> BTreeMap<String, String> {
    items
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn engine(
    c: &mut Checkpoint,
    w: &mut Work,
    action: &str,
    snapshot: Option<Value>,
    settings: Option<Value>,
    now: i64,
) -> R<Value> {
    // Call the private strategy directly. Encoding a second invocation envelope
    // and decoding a second result consumed the sandbox budget for no behavior.
    let final_receipt = snapshot.as_ref().and_then(|v| v.get("entry")).cloned();
    let snapshot = snapshot.map(|v| serde_json::value::to_raw_value(&v).unwrap());
    let execution = c
        .engine
        .account
        .as_ref()
        .filter(|_| w.running)
        .map(|account| ExecutionProjection {
            account_id: account.account_id.clone(),
            symbol: c.engine.settings.symbol.clone(),
            allow_new_entries: c.new_entries
                && !c.blocked_symbols.contains(&c.engine.settings.symbol),
        });
    let previous_entry = if action == "lifecycle" {
        c.engine.entry.clone()
    } else {
        None
    };
    let previous_exit = c
        .engine
        .entry
        .as_ref()
        .and_then(|e| e.profit_exit.as_ref())
        .map(|e| serde_json::to_value(&e.plan).unwrap());
    let scope = serde_json::value::to_raw_value(
        &json!({"version":1,"settings":c.engine.settings,"account":c.engine.account}),
    )
    .unwrap();
    let input = Input {
        schema_version: 1,
        plugin_id: PLUGIN_ID.into(),
        host_method: "workspace".into(),
        action: action.into(),
        observed_at_ms: now,
        state: if matches!(action, "list_orders" | "open_orders") {
            Some(&scope)
        } else {
            None
        },
        snapshot: snapshot.as_deref(),
        settings: settings
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| "Invalid settings")?,
        execution,
    };
    let output = if matches!(action, "list_orders" | "open_orders") {
        evaluate(input)?
    } else {
        evaluate_state(input, c.engine.clone())?
    };
    if let SavedState::Updated(state) = output.state {
        c.engine = state;
        if !matches!(action, "open" | "present" | "validate_exit") {
            w.dirty = true;
        }
    }
    // Full histories reconstruct the zones. Refresh the overlapping candle tails
    // together, after the slower reads, so every frame can be fresh at decision time.
    let tails: Vec<_> = output
        .requests
        .iter()
        .filter(|request| request["kind"] == "market.candles.read")
        .cloned()
        .collect();
    w.queue.extend(output.requests);
    if tails.len() > 1 {
        w.queue.extend(tails.into_iter().map(|mut request| {
            request["tail"] = json!(true);
            request
        }));
        if output.resume_action == Some("exit_ready") {
            // Keep the initial lifecycle read even when a history read fails.
            // Refresh eligible orders again before an exit or cancellation decision.
            w.queue.push(json!({"refresh_lifecycle":true}));
        }
    }
    if let Some(resume) = output.resume_action {
        w.resume = Some(resume.into());
    }
    w.orders_view = matches!(&output.view, WorkspaceView::Orders(_));
    let view = match output.view {
        WorkspaceView::Trading(view) => view,
        WorkspaceView::Orders(view) => serde_json::to_value(view).unwrap(),
    };
    w.view = Some(view.clone());
    if output.retired_entry.is_some() {
        // All exact managed orders were terminal and the position was flat.
        // A retired plan no longer needs a private duplicate-send checkpoint.
        let plan = serde_json::to_value(output.retired_entry.unwrap()).unwrap();
        if let Some(entry) = previous_entry {
            let receipt: OrderEvidence = match final_receipt {
                Some(raw) => {
                    serde_json::from_value(raw).map_err(|_| "Invalid final entry receipt")?
                }
                None => entry
                    .evidence
                    .clone()
                    .ok_or("Missing final entry receipt")?,
            };
            if receipt.filled_quantity > 0.0 {
                c.last_trade = Some(
                    json!({"account_id":plan["account_id"],"symbol":plan["symbol"],
                "side":plan["side"],"from":plan["prepared_at_ms"],"closed_at":now,
                "entry_id":receipt.order_id,"client_id":receipt.client_order_id,
                "quantity":receipt.filled_quantity,"position_id":entry.observed_position_id,
                "tp_id":entry.profit_exit.as_ref().and_then(|e| e.evidence.as_ref()).and_then(|e| e.order_id.as_ref())}),
                );
                if let Some(sweep) = &entry.plan.sweep {
                    let result = c.last_trade.as_mut().unwrap();
                    result["fixed_target"] = json!(sweep.target);
                    result["fixed_stop"] = json!(entry.plan.stop_price);
                }
                w.queue.retain(|j| j["kind"] != "trade.result.read");
                queue_trade_result(c, w);
            }
        }
        w.dirty = true;
        c.intents.remove(&entry_id(&plan));
        let prefix = format!("cancel:{}:", entry_id(&plan));
        c.intents.retain(|key, _| !key.starts_with(&prefix));
        if let Some(previous_exit) = previous_exit {
            c.intents
                .remove(&format!("exit:{}", client_id(c, &previous_exit, true)));
        }
    }
    Ok(view)
}

fn queue_trade_result(c: &Checkpoint, w: &mut Work) {
    if let Some(trade) = c.last_trade.as_ref().filter(|trade| {
        c.engine
            .account
            .as_ref()
            .is_some_and(|a| trade["account_id"] == a.account_id)
            && trade["symbol"] == c.engine.settings.symbol
    }) {
        w.trade_result = Value::Null;
        w.queue.insert(
            0,
            json!({"kind":"trade.result.read","symbol":trade["symbol"],"trade":trade}),
        );
    }
}

fn signed_number(value: &Value) -> R<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|v| v.parse().ok()))
        .filter(|v| v.is_finite())
        .ok_or_else(|| "Invalid trade accounting number".into())
}

fn fill_time(value: &Value) -> R<i64> {
    // allFillOrders supplies UTC filledTm; filledTime is its local-time display.
    let raw = value.as_str().ok_or("Missing fill time")?;
    let b = raw.as_bytes();
    if b.len() != 24
        || [4, 7, 10, 13, 16, 19, 23]
            .into_iter()
            .zip(b"--T::.Z")
            .any(|(i, separator)| b[i] != *separator)
    {
        return Err("Invalid UTC fill time".into());
    }
    let part = |start: usize, end: usize| -> R<i64> {
        if !b[start..end].iter().all(u8::is_ascii_digit) {
            return Err("Invalid UTC fill time".into());
        }
        raw[start..end]
            .parse()
            .map_err(|_| "Invalid UTC fill time".into())
    };
    let (year, month, day) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
    let (hour, minute, second, millis) =
        (part(11, 13)?, part(14, 16)?, part(17, 19)?, part(20, 23)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31_i64,
        28 + i64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=months[(month - 1) as usize]).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err("Invalid UTC fill time".into());
    }
    let days = 365 * (year - 1970) + (year - 1) / 4 - 1969 / 4 - (year - 1) / 100
        + 1969 / 100
        + (year - 1) / 400
        - 1969 / 400
        + months[..(month - 1) as usize].iter().sum::<i64>()
        + day
        - 1;
    Ok((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + millis)
}

fn position_id(row: &Value) -> Option<String> {
    row.get("positionId")
        .or_else(|| row.get("positionID"))
        .and_then(|v| text(v).ok())
        .filter(|v| v != "0")
}

fn unavailable_trade_result(w: &mut Work, error: &str) -> bool {
    if w.pending
        .as_ref()
        .is_none_or(|j| j["kind"] != "trade.result.read")
    {
        return false;
    }
    // Failure to reconstruct a completed trade must not strand management of
    // the current position or prevent fresh entries under the owner's Start.
    w.trade_result = json!({"confirmed":false,"summary":"Result not confirmed — exchange evidence unavailable or incomplete",
        "details":error});
    w.pending = None;
    w.job = None;
    true
}

fn receive_trade_result(
    _c: &mut Checkpoint,
    w: &mut Work,
    mut j: Value,
    raw: &Value,
    now: i64,
) -> R<()> {
    let t = j["trade"].clone();
    let opening_side = if t["side"] == "long" { "BUY" } else { "SELL" };
    let closing_side = if opening_side == "BUY" { "SELL" } else { "BUY" };
    match j["stage"].as_str().ok_or("Missing result stage")? {
        "uid" => {
            let uid = text(&raw["uid"])?;
            if uid.len() > 30
                || !uid.bytes().all(|b| b.is_ascii_digit())
                || t["account_id"] != account_id(&uid)
            {
                return Err("Last trade belongs to another exchange account".into());
            }
            j["stage"] = json!("result_order");
        }
        "result_order" => {
            let r = raw.get("order").unwrap_or(raw);
            if text(r.get("orderId").unwrap_or(&r["orderID"]))? != text(&t["entry_id"])?
                || r["clientOrderId"] != t["client_id"]
                || r["symbol"] != t["symbol"]
                || r["side"] != opening_side
                || number(&r["executedQty"])? != number(&t["quantity"])?
                || !matches!(
                    r["status"].as_str(),
                    Some("FILLED" | "CANCELED" | "CANCELLED" | "EXPIRED")
                )
            {
                return Err("Last trade entry identity or final quantity is unverified".into());
            }
            let observed = t["position_id"].as_str().map(str::to_owned);
            let actual = position_id(r);
            if observed.is_some() && actual.is_some() && observed != actual {
                return Err("Last trade position identity changed".into());
            }
            j["position_id"] = json!(observed.or(actual));
            j["orders"] = json!([{ "id":t["entry_id"],"qty":t["quantity"],"side":opening_side,"kind":"entry" }]);
            j["stage"] = json!("result_history");
        }
        "result_history" => {
            let rows = raw
                .get("orders")
                .unwrap_or(raw)
                .as_array()
                .ok_or("Invalid trade order history")?;
            if rows.len() >= 100 {
                return Err(
                    "Last trade result incomplete: order history reached its bounded limit".into(),
                );
            }
            let mut ids = std::collections::BTreeSet::new();
            for r in rows {
                if r["symbol"] != t["symbol"] || r["side"] != closing_side {
                    continue;
                }
                let id = text(r.get("orderId").unwrap_or(&r["orderID"]))?;
                let tp = t["tp_id"].as_str() == Some(id.as_str());
                let matched_position = position_id(r).is_some_and(|p| j["position_id"] == p);
                if tp
                    && position_id(r).is_some()
                    && !j["position_id"].is_null()
                    && !matched_position
                {
                    return Err("Profit exit belongs to a different position".into());
                }
                if !tp && !matched_position {
                    continue;
                }
                let hedge = if t["side"] == "long" { "LONG" } else { "SHORT" };
                if r["positionSide"] != hedge
                    && !(r["positionSide"] == "BOTH"
                        && matches!(r["reduceOnly"].as_bool(), Some(true)))
                {
                    return Err("Last trade exit does not prove reducing scope".into());
                }
                let qty = number(&r["executedQty"])?;
                if qty == 0.0 {
                    continue;
                }
                if !ids.insert(id.clone())
                    || !matches!(
                        r["status"].as_str(),
                        Some("FILLED" | "CANCELED" | "CANCELLED" | "EXPIRED")
                    )
                {
                    return Err("Last trade has duplicate or nonterminal reducing orders".into());
                }
                let confirmed_target = matched_position
                    && r["type"] == "TAKE_PROFIT_MARKET"
                    && r["workingType"] == "CONTRACT_PRICE"
                    && t["fixed_target"]
                        .as_f64()
                        .zip(number(&r["stopPrice"]).ok())
                        .is_some_and(|(target, actual)| same_price(target, actual));
                let stop_matches = t["fixed_stop"].as_f64().is_none_or(|stop| {
                    r["workingType"] == "CONTRACT_PRICE"
                        && number(&r["stopPrice"]).is_ok_and(|trigger| same_price(trigger, stop))
                });
                let kind = if (tp && r["type"] == "LIMIT") || confirmed_target {
                    "TP"
                } else if matched_position
                    && stop_matches
                    && matches!(r["type"].as_str(), Some("STOP" | "STOP_MARKET"))
                {
                    "SL"
                } else {
                    "Other"
                };
                j["orders"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"id":id,"qty":qty,"side":closing_side,"kind":kind}));
            }
            if j["orders"].as_array().unwrap().len() > 16 {
                return Err("Too many closing orders for bounded trade result".into());
            }
            j["index"] = json!(0);
            j["totals"] = json!({"entry_qty":0.,"entry_cost":0.,"exit_qty":0.,"exit_cost":0.,"fee":0.,"TP":0.,"SL":0.,"Other":0.});
            j["stage"] = json!("result_fills");
        }
        "result_fills" => {
            let index = j["index"].as_u64().ok_or("Missing result order index")? as usize;
            let order = j["orders"][index].clone();
            let rows = raw
                .get("fill_orders")
                .unwrap_or(raw)
                .as_array()
                .ok_or("Invalid trade fills")?;
            if rows.len() > 1000 {
                return Err("Too many fills for bounded trade result".into());
            }
            let mut ids = std::collections::BTreeSet::new();
            let mut quantity = 0.;
            for r in rows {
                let at = fill_time(&r["filledTm"])?;
                if r["symbol"] != t["symbol"]
                    || text(&r["orderId"])? != text(&order["id"])?
                    || r["side"] != order["side"]
                    || at < t["from"].as_i64().unwrap()
                    || at > t["closed_at"].as_i64().unwrap()
                    || r["currency"] != "USDT"
                {
                    return Err(
                        "Fill identity, time or fee currency does not match the trade".into(),
                    );
                }
                let qty = number(&r["volume"])?;
                let price = number(&r["price"])?;
                let fee = signed_number(&r["commission"])?;
                if qty == 0. || price == 0. {
                    return Err("Empty trade fill".into());
                }
                // This endpoint has no fill ID. Indistinguishable rows cannot
                // prove distinct executions, so never count them twice.
                if !ids.insert(hash(&json!([at, qty, price, fee]))) {
                    return Err("Duplicate or indistinguishable trade fills".into());
                }
                quantity += qty;
                let prefix = if order["kind"] == "entry" {
                    "entry"
                } else {
                    "exit"
                };
                for (key, value) in [
                    (format!("{prefix}_qty"), qty),
                    (format!("{prefix}_cost"), qty * price),
                    ("fee".into(), fee),
                ] {
                    let total = signed_number(&j["totals"][&key])? + value;
                    if !total.is_finite() {
                        return Err("Trade result overflow".into());
                    }
                    j["totals"][key] = json!(total);
                }
                if let Some(kind) = order["kind"].as_str().filter(|s| *s != "entry") {
                    j["totals"][kind] = json!(number(&j["totals"][kind])? + qty);
                }
            }
            if !same_price(quantity, number(&order["qty"])?) {
                return Err("Last trade fills are incomplete; result not confirmed".into());
            }
            j["index"] = json!(index + 1);
            if index + 1 == j["orders"].as_array().unwrap().len() {
                let totals = &j["totals"];
                if !same_price(number(&totals["entry_qty"])?, number(&totals["exit_qty"])?) {
                    return Err(
                        "Last trade closing fills do not cover the entry; result not confirmed"
                            .into(),
                    );
                }
                j["stage"] = json!("result_positions");
            }
        }
        "result_positions" => {
            let positions = positions(raw, &t["symbol"], None)?;
            if positions
                .as_array()
                .unwrap()
                .iter()
                .any(|p| j["position_id"].is_null() || p["position_id"] == j["position_id"])
            {
                return Err(
                    "Last trade position remains open; full closure is not confirmed".into(),
                );
            }
            j["stage"] = json!("result_open");
        }
        "result_open" => {
            let rows = raw
                .get("orders")
                .unwrap_or(raw)
                .as_array()
                .ok_or("Invalid final open orders")?;
            if rows.iter().filter(|r| r["symbol"] == t["symbol"]).any(|r| {
                let id = text(r.get("orderId").unwrap_or(&r["orderID"])).ok();
                j["orders"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| id.as_ref().is_some_and(|id| o["id"] == *id))
                    || position_id(r).is_some_and(|p| j["position_id"] == p)
            }) {
                return Err(
                    "Last trade still has a matching open order; full closure is not confirmed"
                        .into(),
                );
            }
            let a = &j["totals"];
            let qty = number(&a["entry_qty"])?;
            // Linear USDT contracts: complete matched base-quantity executions
            // establish trading PnL without inventing a missing service field.
            let pnl = (number(&a["exit_cost"])? - number(&a["entry_cost"])?)
                * if t["side"] == "long" { 1.0 } else { -1.0 };
            let reason = if same_price(number(&a["TP"])?, qty) {
                "TP"
            } else if same_price(number(&a["SL"])?, qty) {
                "SL"
            } else {
                "Other / mixed exit"
            };
            w.trade_result = json!({"confirmed":true,"summary":format!("{} · {} {}\nAverage entry {} → exit {}\nRealized PnL {:+.6} USDT · fees/rebates {:+.6} USDT\nAfter trading fees {:+.6} USDT · funding excluded",
                reason,qty,text(&t["symbol"])?,number(&a["entry_cost"])?/qty,number(&a["exit_cost"])?/qty,
                pnl,signed_number(&a["fee"])?,pnl+signed_number(&a["fee"])?),
                "details":format!("Last trade: exchange fills read at {}. Position {}. Orders {}. Trading PnL calculated from matched linear USDT fills. Matching position and open orders absent; funding is not included.",now,
                    j["position_id"].as_str().unwrap_or("unavailable"),j["orders"].as_array().unwrap().iter().map(|o| text(&o["id"]).unwrap()).collect::<Vec<_>>().join(", "))});
            w.pending = None;
            return Ok(());
        }
        _ => return Err("Unknown trade-result stage".into()),
    }
    w.job = Some(j);
    w.pending = None;
    Ok(())
}

fn presentation(c: &mut Checkpoint, w: &mut Work, now: i64) -> R<Value> {
    // Presentation is pure: no host-selected private continuation.
    let mut idle = Work::default();
    idle.running = w.running;
    let mut view = match w.view.take() {
        Some(view) => view,
        None => engine(c, &mut idle, "present", None, None, now)?,
    };
    view["access"] = access(!SWEEP_EXECUTION);
    if SWEEP_EXECUTION {
        view["title"] = json!("Jack Ventura");
    }
    view["confirmation"] = Value::Null;
    if c.engine.account.is_some() {
        view["schedule"] = json!({"version":2,"action":TRADE_CYCLE,"interval_seconds":60,"access":access(true),
        "description":if SWEEP_EXECUTION {
            "Run the selected timeframe on BingX LIVE. Allow real orders with a fixed stop and take-profit. Previous assignments stay under manual management."
        } else {
            "Run Jack Ventura with the settings selected at Start. Permit reading the account, placing and cancelling managed orders and reducing exits. The package enforces the selected settings; network permission is not a host financial-loss guarantee. Each Start replaces the previous run. Earlier exchange orders and positions remain at the exchange for the owner to manage. Revocation does not cancel them."
        }});
    }
    if w.orders_view {
        return Ok(view);
    }
    let evidence = view["message"].as_str().unwrap_or("").to_owned();
    let protection = c
        .engine
        .entry
        .as_ref()
        .and_then(|e| e.position.as_ref())
        .and_then(|position| {
            w.protection
                .as_ref()
                .filter(|(seen, at, _)| {
                    seen.position_id == position.position_id
                        && seen.side == position.side
                        && seen.quantity == position.quantity
                        && seen.average_price == position.average_price
                        && *at <= now
                        && now - *at <= 60_000
                })
                .map(|(_, _, observation)| observation)
        });
    let mut message = if let Some(entry) = c.engine.entry.as_ref() {
        if !entry.attempted {
            "Entry not sent\nStart Jack to calculate and manage entries from current market and account data.".into()
        } else if entry.not_sent() {
            "Entry not sent\nNo exchange order was created. Jack recalculates on the next running cycle.".into()
        } else if let Some(position) = entry.position.as_ref() {
            format!(
                "{} · {} {} {}\nAverage fill {}",
                if protection.is_some() {
                    "Position observed"
                } else {
                    "Saved position — refresh required"
                },
                position.side.to_uppercase(),
                position.quantity,
                entry.plan.symbol,
                position.average_price
            )
        } else if let Some(receipt) = entry.evidence.as_ref() {
            format!(
                "Entry {} · {} at {}\nFilled {} of {}. Refresh to observe the current position.",
                receipt.status,
                entry.plan.symbol,
                entry.plan.price,
                receipt.filled_quantity,
                entry.plan.quantity
            )
        } else {
            "Entry outcome unknown\nRefresh its exact identity; no repeat order is sent blindly."
                .into()
        }
    } else if c.engine.account.is_none() {
        if cfg!(feature = "live-first-sweep-v2-entry-only") {
            "Connect a BingX Futures account to configure entries.".into()
        } else if SWEEP_EXECUTION {
            "Connect a BingX LIVE account\nChoose your instrument and risk settings before starting real trading.".into()
        } else {
            "Connect an account to trade\nChoose your instrument, entry margin and stop budget before Start.".into()
        }
    } else if w.running && c.new_entries {
        "Jack is running\nWaiting for an eligible entry. Orders and positions are managed automatically; no further entry confirmation is needed.".into()
    } else if c.engine.retired_before_ms > 0 {
        if w.trade_result["confirmed"] == true {
            "Last managed trade is closed.".into()
        } else {
            "Previous position/order is no longer active\nRead exchange executions to confirm its result.".into()
        }
    } else {
        "Ready to observe the market\nStart enables new entries within your saved settings and permissions.".into()
    };
    let mut stop_details = String::new();
    if let Some(position) = c.engine.entry.as_ref().and_then(|e| e.position.as_ref()) {
        message.push_str(&format!(
            "\nStop protection: {}",
            protection
                .map(|p| p.summary.as_str())
                .unwrap_or("Unverified — refresh the position and its stop orders.")
        ));
        if let Some(p) = protection {
            stop_details = p.details.clone();
            if let (Some(trigger), Some((target, _, _))) =
                (p.trigger, position_stop(&c.engine, position))
            {
                if (position.side == "long" && trigger < target)
                    || (position.side == "short" && trigger > target)
                {
                    message.push_str("\nStop trigger is beyond the fill-based budget estimate.");
                }
            }
        }
        if SWEEP_EXECUTION {
            message.push_str(&format!(
                "\nTake-profit protection: {}",
                protection
                    .and(w.target_coverage.as_ref())
                    .map(|p| p.summary.as_str())
                    .unwrap_or("Unverified")
            ));
        } else {
            message.push_str(
                &match c.engine.entry.as_ref().and_then(|e| e.profit_exit.as_ref()) {
                    Some(exit) => format!(
                        "\nProfit exit: {} at {} · {} / {} filled",
                        exit.evidence.as_ref().map(|e| e.status.as_str()).unwrap_or(
                            if exit.attempted {
                                "unverified"
                            } else {
                                "not sent"
                            }
                        ),
                        exit.plan.price,
                        exit.evidence
                            .as_ref()
                            .map(|e| e.filled_quantity)
                            .unwrap_or(0.0),
                        exit.plan.quantity
                    ),
                    None => "\nProfit exit: no confirmed target yet.".into(),
                },
            );
        }
    }
    if SWEEP_EXECUTION {
        if let Some(entry) = c.engine.entry.as_ref() {
            if let Some(sweep) = &entry.plan.sweep {
                message.push_str(&format!(
                    "\nConfirmed sweep and reclaim · {}\nPlanned entry {} · Stop {} · Fixed TP {}",
                    entry.plan.timeframe, entry.plan.price, entry.plan.stop_price, sweep.target
                ));
            }
        } else if let Some(observation) = c.observation.as_ref() {
            let plan = observation.view(w.running, c.runner_generation.as_deref(), 0)?;
            message.push_str("\n");
            message.push_str(plan["message"].as_str().unwrap_or(""));
        }
    }
    if c.engine.account.is_some() && c.engine.entry.is_none() {
        message.push_str("\nEach Start begins a new run. Earlier orders and positions stay at the exchange for you to manage.");
    }
    if !c.new_entries {
        message = format!(
            "New entries off\nExisting orders and positions remain at the exchange.\n{message}"
        );
    }
    if let Some(result) = w.trade_result["summary"].as_str() {
        message.push_str("\n\nLast trade · ");
        message.push_str(result);
    } else if c.last_trade.is_some() {
        message.push_str("\n\nLast trade result requires a fresh exchange read.");
    }
    if cfg!(feature = "live-first-sweep-v2-entry-only") {
        message.push_str("\nManage exits and any unfilled orders manually.");
    }
    view["message"] = json!(message);
    view["summary"] = json!(format!(
        "BingX · {ENVIRONMENT} · {} · {}\n{} · Entry margin {} USDT · Stop budget {}% of margin",
        c.engine.settings.symbol,
        if c.engine.settings.timeframes == "all" {
            "All six timeframes"
        } else {
            c.engine.settings.timeframes.as_str()
        },
        c.engine
            .account
            .as_ref()
            .map(|a| a.account_label.as_str())
            .unwrap_or("Account not connected"),
        c.engine.settings.entry_margin,
        c.engine.settings.stop_percent
    ));
    view["details"] = json!(format!(
        "{}\n\n{}\n{}",
        view["details"].as_str().unwrap_or(""),
        format!(
            "{}\n{}",
            evidence,
            w.trade_result["details"].as_str().unwrap_or("")
        ),
        stop_details
    ));
    view["details_title"] = json!("Orders and calculation evidence");
    // One public trading journey. Private prepare/place/cancel commands are
    // used by the same cycle executor, never a parallel manual-entry workflow.
    let connected = c.engine.account.is_some();
    let accepting_entries = w.running && c.new_entries;
    let managed = c
        .engine
        .entry
        .as_ref()
        .filter(|e| e.attempted && !e.not_sent());
    let mut actions = Vec::new();
    if connected {
        #[cfg(not(feature = "live-first-sweep"))]
        actions.push(json!({"id":"start","label":if SWEEP_EXECUTION {"Start LIVE"} else {"Start Jack"},"host":"workspace.start"}));
        #[cfg(feature = "live-first-sweep")]
        {
            view["schedule"] = first_sweep_runner::schedule();
            actions.push(json!({"id":first_sweep_runner::START,"label":first_sweep_runner::START_LABEL,"host":"workspace.start"}));
        }
    }
    if connected && accepting_entries {
        actions.push(json!({"id":"stop","label":"Stop new entries","settings":false}));
    } else {
        actions.push(json!({"id":"connect","label":if connected {"Refresh account"} else if cfg!(any(feature = "live-first-sweep-mock", feature = "live-first-sweep-v2-sandbox")) {"Connect mock account"} else if SWEEP_EXECUTION {"Connect BingX LIVE"} else {"Connect account"},"host":"workspace.authorize","settings":!connected}));
    }
    actions.extend(match managed {
        Some(entry) => Some(json!({"id":"refresh_order","label":if entry.position.is_some() {"Refresh position"} else {"Refresh order"},"settings":false})),
        None if !SWEEP_EXECUTION && !w.running => Some(json!({"id":"inspect","label":"Preview market","settings":true,
            "public_access":market_access()})),
        None => None,
    });
    if connected {
        actions.push(json!({"id":"list_orders","label":"Open orders","settings":false}));
    }
    if !w.running
        && !cfg!(any(
            feature = "live-first-sweep-mock",
            feature = "live-first-sweep-v2-sandbox"
        ))
    {
        actions.push(json!({"id":"observe","label":"Observation mode","settings":false}));
    }
    view["actions"] = json!(actions);
    if let Some(field) = view["fields"]
        .as_array_mut()
        .and_then(|fields| fields.iter_mut().find(|f| f["id"] == "timeframes"))
    {
        field["type"] = json!("choice");
        field["label"] = json!("Timeframe");
        field["source"] = json!({"action":"timeframes"});
        field.as_object_mut().unwrap().remove("advanced");
    }
    #[cfg(feature = "live-first-sweep")]
    {
        let fields = view["fields"].as_array_mut().unwrap();
        fields.retain(|field| {
            field["id"] != "timeframes"
                && !(cfg!(feature = "live-first-sweep-v2-entry-only")
                    && field["id"] == "stop_percent")
        });
        let settings = &c.engine.settings;
        for (index, field) in first_sweep_runner::entry_fields(settings, false)
            .into_iter()
            .enumerate()
        {
            fields.insert(index + 1, field);
        }
        view["summary"] = json!(format!(
            "BingX · {} · {} · Not started",
            ENVIRONMENT, c.engine.settings.symbol
        ));
    }
    if !c.manual_orders.is_empty() {
        let manual = c
            .manual_orders
            .iter()
            .map(|order| {
                let orders = format!(
                    "{} entry {} · position {} · take-profit {}",
                    order.symbol,
                    order.order_id.as_deref().unwrap_or(&order.client_id),
                    order.position_id.as_deref().unwrap_or("unconfirmed"),
                    order
                        .exit_order_id
                        .as_deref()
                        .or(order.exit_client_id.as_deref())
                        .unwrap_or("unconfirmed")
                );
                if order.delivery_unknown {
                    format!("{orders} · prior delivery unconfirmed")
                } else {
                    orders
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        view["details"] = json!(format!(
            "{}\n\nPrevious assignment · manual management\n{manual}",
            view["details"].as_str().unwrap_or_default()
        ));
    }
    Ok(view)
}

fn stop_coverage(raw: &Value, position: &PositionObservation) -> R<StopCoverage> {
    conditional_coverage(raw, position, "STOP_MARKET", None)
}

fn conditional_coverage(
    raw: &Value,
    position: &PositionObservation,
    kind: &str,
    fixed_price: Option<f64>,
) -> R<StopCoverage> {
    let rows = raw
        .get("orders")
        .unwrap_or(raw)
        .as_array()
        .ok_or("Invalid stop-order observation")?;
    let mut stops = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    for r in rows {
        let side = if position.side == "long" {
            "SELL"
        } else {
            "BUY"
        };
        let hedge_side = if position.side == "long" {
            "LONG"
        } else {
            "SHORT"
        };
        let flag = |field: &str| r[field] == true || r[field] == "true";
        if r["type"] != kind
            || ![json!("NEW"), json!("PENDING")].contains(&r["status"])
            || r["side"] != side
            || !(r["positionSide"] == hedge_side
                || (r["positionSide"] == "BOTH" && (flag("reduceOnly") || flag("closePosition"))))
        {
            continue;
        }
        if let Some(id) = r.get("positionId").or_else(|| r.get("positionID")) {
            if text(id)? != position.position_id {
                continue;
            }
        } else if fixed_price.is_some() {
            continue;
        }
        let id = text(r.get("orderID").unwrap_or(&r["orderId"]))?;
        if id.len() > 30 || !id.bytes().all(|b| b.is_ascii_digit()) || !ids.insert(id.clone()) {
            return Err("Ambiguous stop-order identity".into());
        }
        let trigger = number(&r["stopPrice"])?;
        let source = text(&r["workingType"])?;
        if trigger <= 0.0
            || !["MARK_PRICE", "CONTRACT_PRICE", "INDEX_PRICE"].contains(&source.as_str())
        {
            return Err("Stop trigger is unavailable".into());
        }
        if fixed_price
            .is_some_and(|expected| source != "CONTRACT_PRICE" || !same_price(expected, trigger))
        {
            continue;
        }
        let quantity = if flag("closePosition") {
            position.quantity
        } else {
            let original = number(&r["origQty"])?;
            let filled = number(&r["executedQty"])?;
            if filled > original {
                return Err("Invalid stop remaining quantity".into());
            }
            original - filled
        };
        stops.push((
            quantity,
            format!("order {id}: trigger {trigger} ({source}), remaining {quantity}"),
            trigger,
        ));
    }
    if stops.is_empty() {
        return Ok(StopCoverage {
            summary: format!("No matching active {kind} confirmed"),
            details: if kind == "STOP_MARKET" {
                "A requested stop or a stop-limit is not verified market-stop coverage.".into()
            } else {
                "A target in the entry request is not verified exchange coverage.".into()
            },
            trigger: None,
        });
    }
    let coverage = if stops.len() > 1 {
        "Multiple matching stops — review possible duplicates; quantities are not added"
    } else if stops[0].0 == 0.0 {
        "No observed quantity covered"
    } else if stops[0].0 >= position.quantity {
        "Full observed quantity covered"
    } else {
        "Partial observed quantity covered"
    };
    Ok(StopCoverage {
        summary: if stops.len() == 1 { format!("{coverage} · Trigger {} · Qty {}", stops[0].2, stops[0].0) } else { coverage.into() },
        details: format!("Position {} ({}). {}. Observation only; trigger acceptance does not guarantee execution price or a maximum loss.", position.position_id, position.quantity, stops.iter().take(4).map(|(_, text, _)| text.as_str()).collect::<Vec<_>>().join("; ")),
        trigger: if stops.len() == 1 { Some(stops[0].2) } else { None },
    })
}

fn service_response(result: &Value) -> R<Value> {
    if result["outcome"] != "response"
        || result["status"]
            .as_u64()
            .is_none_or(|s| !(200..300).contains(&s))
    {
        return Err("Service response unavailable; no blind resubmission".into());
    }
    let raw: Value = serde_json::from_str(result["body"].as_str().ok_or("Missing response body")?)
        .map_err(|_| "Unreadable service response")?;
    Ok(raw)
}

fn order(c: &Checkpoint, job: &Value, raw: &Value, now: i64, exit: bool) -> R<Value> {
    let p = &job["plan"];
    let entry = if exit { &p["entry_plan"] } else { p };
    let r = if raw["order"].is_object() {
        &raw["order"]
    } else {
        raw
    };
    let expected = client_id(c, p, exit);
    let id = text(r.get("orderID").unwrap_or(&r["orderId"]))?;
    let expected_order = c
        .engine
        .entry
        .as_ref()
        .and_then(|e| {
            if exit {
                e.profit_exit.as_ref().and_then(|e| e.evidence.as_ref())
            } else {
                e.evidence.as_ref()
            }
        })
        .and_then(|e| e.order_id.as_deref());
    let side = if (entry["side"] == "long") != exit {
        "BUY"
    } else {
        "SELL"
    };
    let position_side = if entry["side"] == "long" {
        "LONG"
    } else {
        "SHORT"
    };
    if r["symbol"] != entry["symbol"]
        || r["clientOrderId"] != expected
        || r["side"] != side
        || r["type"] != "LIMIT"
        || ![json!(position_side), json!("BOTH")].contains(&r["positionSide"])
        || (exit
            && r["positionSide"] == "BOTH"
            && ![json!(true), json!("true")].contains(&r["reduceOnly"]))
        || number(&r["origQty"])? != number(&p["quantity"])?
        || number(&r["price"])? != number(&p["price"])?
        || expected_order.is_some_and(|expected| expected != id)
    {
        return Err("Service order changed its exact identity or reducing scope".into());
    }
    let status = match r["status"].as_str() {
        Some("NEW" | "PENDING") => "open",
        Some("PARTIALLYFILLED" | "PARTIALLY_FILLED") => "partial",
        Some("FILLED") => "filled",
        Some("CANCELED" | "CANCELLED") => "cancelled",
        Some("REJECTED") => "rejected",
        Some("EXPIRED") => "expired",
        _ => return Err("Unknown service order status".into()),
    };
    Ok(
        json!({"account_id":entry["account_id"],"symbol":entry["symbol"],"client_order_id":expected,"order_id":id,"status":status,
        "filled_quantity":number(&r["executedQty"])?,"average_price":number(&r["avgPrice"])?,"observed_at_ms":now}),
    )
}
fn positions(raw: &Value, symbol: &Value, expected_position_side: Option<&str>) -> R<Value> {
    let rows = raw.as_array().ok_or("Invalid position list")?;
    if rows.len() > 64 {
        return Err("Too many position observations".into());
    }
    let mut out = Vec::new();
    for r in rows {
        if &r["symbol"] != symbol {
            continue;
        }
        let amount = r["positionAmt"]
            .as_f64()
            .or_else(|| r["positionAmt"].as_str().and_then(|s| s.parse().ok()))
            .ok_or("Invalid position quantity")?;
        if !amount.is_finite() {
            return Err("Invalid position quantity".into());
        }
        if amount == 0.0 {
            continue;
        }
        if expected_position_side.is_some_and(|side| r["positionSide"] != side) {
            return Err("Conflicting position on this contract".into());
        }
        let side = match r["positionSide"].as_str() {
            Some("LONG") => "long",
            Some("SHORT") => "short",
            Some("BOTH") => {
                if amount > 0.0 {
                    "long"
                } else {
                    "short"
                }
            }
            _ => return Err("Invalid position side".into()),
        };
        out.push(json!({"position_id":text(&r["positionId"])?,"side":side,"quantity":amount.abs(),"average_price":number(&r["avgPrice"])?}));
    }
    Ok(json!(out))
}
fn open_orders(raw: &Value, symbol: &Value) -> R<Value> {
    let data = if raw["orders"].is_array() {
        &raw["orders"]
    } else {
        raw
    };
    let rows = data.as_array().ok_or("Invalid open orders")?;
    if rows.len() > 64 {
        return Err("Too many open orders".into());
    }
    let mut out = Vec::new();
    for r in rows {
        if &r["symbol"] != symbol {
            continue;
        }
        out.push(json!({"order_id":text(r.get("orderId").unwrap_or(&r["orderID"]))?,"side":r["side"],"position_side":r["positionSide"],"type":r["type"],"status":r["status"],
            "price":number(&r["price"])?.to_string(),"stop_price":if r["stopPrice"].is_null() || r["stopPrice"]=="" {"0".into()} else {number(&r["stopPrice"])?.to_string()},
            "quantity":number(&r["origQty"])?.to_string(),"filled_quantity":number(&r["executedQty"])?.to_string()}));
    }
    Ok(json!(out))
}

fn bars(raw: &Value) -> R<Vec<Value>> {
    let rows = raw.as_array().ok_or("Invalid candle response")?;
    let mut out = rows.iter().map(candle).collect::<R<Vec<_>>>()?;
    out.sort_by_key(|row| row.0);
    if out.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("Duplicate candle".into());
    }
    Ok(out.into_iter().map(|bar| json!(bar)).collect())
}

pub(super) fn candle(row: &Value) -> R<Candle> {
    let (time, open, high, low, close) = if let Some(fields) = row.as_array() {
        if fields.len() < 5 {
            return Err("Incomplete candle".into());
        }
        (&fields[0], &fields[1], &fields[2], &fields[3], &fields[4])
    } else {
        (
            &row["time"],
            &row["open"],
            &row["high"],
            &row["low"],
            &row["close"],
        )
    };
    let time = number(time)?;
    if time.fract() != 0.0 || time >= i64::MAX as f64 {
        return Err("Invalid candle time".into());
    }
    let bar = Candle(
        time as i64,
        number(open)?,
        number(high)?,
        number(low)?,
        number(close)?,
    );
    bar.validate()?;
    Ok(bar)
}

fn contiguous_candle_rows(rows: &[Value], first: i64, span: i64) -> bool {
    rows.iter()
        .enumerate()
        .all(|(i, row)| row[0].as_i64() == Some(first + i as i64 * span))
}

fn structural_quantities<const N: usize>(
    state: &State,
    side: &str,
    prices: [f64; N],
    stop: f64,
    now: i64,
) -> R<([f64; N], f64, u32)> {
    state.settings.validate()?;
    if !matches!(side, "long" | "short") || N == 0 {
        return Err("Invalid entry side or number of legs".into());
    }
    let account = state
        .account
        .as_ref()
        .ok_or("Connect a BingX LIVE account")?;
    account.validate()?;
    if account.symbol != state.settings.symbol
        || !(now.saturating_sub(60_000)..=now).contains(&account.observed_at_ms)
    {
        return Err("Fresh account limits for this contract are required".into());
    }
    let long = side == "long";
    let leverage = if long {
        account.long_leverage
    } else {
        account.short_leverage
    };
    let scale = 10_f64.powi(account.quantity_precision as i32);
    let margin_cap = state.settings.entry_margin.min(account.available_margin);
    let notional_cap = margin_cap * f64::from(leverage);
    let risk_cap = state.settings.entry_margin * state.settings.stop_percent / 100.0;
    let mut minimum_units = [0.0; N];
    let mut distance = [0.0; N];
    for (i, price) in prices.into_iter().enumerate() {
        let risk = if long { price - stop } else { stop - price };
        if !price.is_finite() || price <= 0.0 || !stop.is_finite() || stop <= 0.0 || risk <= 0.0 {
            return Err("The structural stop must be beyond every entry price".into());
        }
        let required = account.min_quantity.max(account.min_notional / price);
        let mut units = (required * scale).ceil().max(1.0);
        if units / scale < account.min_quantity || units / scale * price < account.min_notional {
            units += 1.0;
        }
        minimum_units[i] = units;
        distance[i] = risk;
    }
    let exposure = |sizes: &[f64; N], weights: &[f64; N]| {
        sizes
            .iter()
            .zip(weights)
            .map(|(size, weight)| size * weight)
            .sum::<f64>()
    };
    let minimum = minimum_units.map(|units| units / scale);
    let minimum_notional = exposure(&minimum, &prices);
    let minimum_risk = exposure(&minimum, &distance);
    if !minimum_notional.is_finite() || minimum_notional > notional_cap {
        return Err(format!(
            "Exchange minimums for {N} leg(s) exceed the available margin cap"
        ));
    }
    if !minimum_risk.is_finite() || minimum_risk > risk_cap {
        return Err(format!(
            "Exchange minimums for {N} leg(s) exceed the structural loss budget"
        ));
    }
    let additional = ((notional_cap - minimum_notional) / prices.iter().sum::<f64>())
        .min((risk_cap - minimum_risk) / distance.iter().sum::<f64>());
    let units = (additional * scale).floor();
    if !units.is_finite() || units >= (1_u64 << 53) as f64 {
        return Err("Authorized quantity exceeds the exact exchange step range".into());
    }
    let quantities = minimum_units.map(|minimum| (minimum + units) / scale);
    let quantities = if exposure(&quantities, &prices) <= notional_cap
        && exposure(&quantities, &distance) <= risk_cap
    {
        quantities
    } else {
        minimum_units.map(|minimum| (minimum + (units - 1.0).max(0.0)) / scale)
    };
    let notional = exposure(&quantities, &prices);
    if notional > notional_cap || exposure(&quantities, &distance) > risk_cap {
        return Err("Rounded sizes exceed the authorized entry limits".into());
    }
    Ok((quantities, notional / f64::from(leverage), leverage))
}

fn prepare_sweep_entry(state: &mut State, signal: &Value, now: i64) -> R<()> {
    if signal["symbol"] != state.settings.symbol || signal["timeframe"] != state.settings.timeframes
    {
        return Err("Signal belongs to a different contract or timeframe".into());
    }
    let decided = signal["decision_ms"]
        .as_i64()
        .ok_or("Signal timestamp unavailable")?;
    if decided > now || now - decided >= 60_000 {
        return Err("Confirmed signal is stale; no entry sent".into());
    }
    let side = match signal["side"].as_str() {
        Some("BUY") => "long",
        Some("SELL") => "short",
        _ => return Err("Invalid signal side".into()),
    };
    let close = number(&signal["reclaim_close"])?;
    let account = state
        .account
        .as_ref()
        .ok_or("Connect a BingX LIVE account")?;
    let scale = 10f64.powi(account.price_precision as i32);
    let extreme = number(&signal["actual_extreme"])?;
    let target = number(&signal["paper_target"]["price"])?;
    let (stop_price, target) = if side == "long" {
        (
            (extreme * scale).floor() / scale,
            (target * scale).floor() / scale,
        )
    } else {
        (
            (extreme * scale).ceil() / scale,
            (target * scale).ceil() / scale,
        )
    };
    let price = if side == "long" {
        (close * scale).floor() / scale
    } else {
        (close * scale).ceil() / scale
    };
    let ([quantity], margin, leverage) =
        structural_quantities(state, side, [price], stop_price, now)?;
    let entry = ManagedEntry {
        plan: EntryPlan {
            account_id: account.account_id.clone(),
            symbol: state.settings.symbol.clone(),
            side: side.into(),
            timeframe: state.settings.timeframes.clone(),
            origin: signal["zone"]["origin_ms"]
                .as_i64()
                .ok_or("Missing zone origin")?,
            first_known: signal["zone"]["first_known_ms"]
                .as_i64()
                .ok_or("Missing zone confirmation")?,
            line_price: close,
            price,
            quantity,
            stop_price,
            margin,
            leverage,
            prepared_at_ms: now,
            expires_at_ms: decided + 60_000,
            sweep: Some(SweepOrder {
                signal_id: text(&signal["id"])?,
                target,
            }),
        },
        attempted: false,
        evidence: None,
        validation: None,
        observed_position_id: None,
        lifecycle_observed_at_ms: None,
        flat_observed_at_ms: None,
        position: None,
        profit_exit: None,
    };
    entry.validate()?;
    state.entry = Some(entry);
    Ok(())
}

fn validate_entry_book(plan: &Value, raw: &Value, now: i64) -> R<()> {
    let book = &raw["book_ticker"];
    let symbol = text(&plan["symbol"])?;
    let timestamp = crate::paper::quote_observed_at(&json!({"code":0,"data":raw}), &symbol)
        .ok_or("Missing book ticker evidence")?;
    if timestamp > now
        || now - timestamp > 60_000
        || timestamp
            < plan["expires_at_ms"]
                .as_i64()
                .ok_or("Missing plan expiry")?
                - 60_000
    {
        return Err("Fresh quote for the planned contract is unavailable".into());
    }
    let price = number(&plan["price"])?;
    let stop = number(&plan["stop_price"])?;
    let target = number(&plan["sweep"]["target"])?;
    let bid = number(&book["bid_price"])?;
    let ask = number(&book["ask_price"])?;
    let inside = if plan["side"] == "long" {
        bid > stop && ask <= price && ask < target
    } else {
        ask < stop && bid >= price && bid > target
    };
    if bid <= 0.0 || ask < bid || !inside {
        return Err("Quote is outside the confirmed order and protection prices".into());
    }
    Ok(())
}

fn request_for(c: &mut Checkpoint, w: &mut Work, now: i64) -> R<Option<Value>> {
    if let Some(mut request) = w.signal_request.take() {
        request["continuation"] = json!("service_result");
        return Ok(Some(request));
    }
    if w.read_retry_wait {
        w.read_retry_wait = false;
        return Ok(Some(json!({"kind":"runtime.wait","id":"read_retry",
            "continuation":"service_result","milliseconds":5000 * i64::from(w.read_retries)})));
    }
    loop {
        if w.job.is_none() {
            if !w.queue.is_empty() {
                let mut job = w.queue.remove(0);
                if job["refresh_lifecycle"] == true {
                    let Some(entry) = c.engine.entry.as_ref().filter(|entry| entry.attempted)
                    else {
                        continue;
                    };
                    job = entry.lifecycle_request();
                }
                w.job = Some(job);
                w.account = Value::Null;
                w.lifecycle = Value::Null;
                w.rows.clear();
                w.page = 0;
            } else if let Some(resume) = w.resume.take() {
                if resume == "sweep_plan" {
                    let signal = w.pending_signal.take().ok_or("Missing confirmed signal")?;
                    prepare_sweep_entry(&mut c.engine, &signal, now)?;
                    w.dirty = true;
                } else {
                    engine(c, w, &resume, None, None, now)?;
                }
                continue;
            } else if w.autonomous {
                // The package, not the host, chooses whether its current plan
                // calls for cancellation, a reducing exit, or another entry.
                let parsed = &c.engine;
                let action = if parsed.entry.as_ref().is_some_and(|e| !e.attempted) && c.new_entries
                {
                    Some("place_entry")
                } else if !SWEEP_EXECUTION
                    && pending_cancellation(parsed, now).is_some()
                    && c.new_entries
                {
                    Some("cancel_entry")
                } else if !SWEEP_EXECUTION
                    && parsed
                        .entry
                        .as_ref()
                        .and_then(|e| e.profit_exit.as_ref())
                        .is_some_and(|e| !e.attempted)
                {
                    Some("place_exit")
                } else {
                    None
                };
                w.autonomous = false; // At most one semantic mutation per wake.
                if let Some(action) = action {
                    engine(c, w, action, None, None, now)?;
                    continue;
                }
                return Ok(None);
            } else {
                return Ok(None);
            }
        }
        let mut j = w.job.take().unwrap();
        w.pending = Some(j.clone());
        let mut kind = j["kind"]
            .as_str()
            .ok_or("Unknown package operation")?
            .to_owned();
        if kind == "entry.dispatch" {
            if now - j["checked_at"].as_i64().unwrap_or(0) > 60_000 {
                return Err("Final market validation is stale; no entry sent".into());
            }
            kind = "order.entry.place".into();
            j["kind"] = json!(kind);
            j["stage"] = json!("mutation");
            j["intent"] = json!(entry_id(&j["plan"]));
        }
        if kind == "market.candles.read" {
            // A provider rate rejection changes the rest of this bounded read,
            // not just its retry: shared-IP limits can outlast one short pause.
            let pause = if w.read_retries == 0 { 1200 } else { 3000 };
            if w.candle_wait {
                w.candle_wait = false;
                w.job = Some(j);
                return Ok(Some(json!({"kind":"runtime.wait","id":"candle_wait",
                    "continuation":"service_result","milliseconds":pause})));
            }
            if !w.rows.is_empty() {
                let count = 12.min(w.rows.len());
                let page = w.rows.drain(..count).collect::<Vec<_>>();
                let at = j["at"].as_i64().unwrap();
                let span = duration(j["timeframe"].as_str().unwrap())?;
                let last = j["last"].as_i64().unwrap();
                let final_batch =
                    w.rows.is_empty() && page.last().unwrap()[0].as_i64() == Some(last);
                let snap = json!({"symbol":j["symbol"],"timeframe":j["timeframe"],"candles":page,
                    "current_price":j["current"][4],"current_candle":j["current"],
                    "history_start_ms":j["first"],"history_end_ms":last,"batch_complete":final_batch});
                let next = if j["validate"] == true {
                    "validate_entry"
                } else {
                    "market"
                };
                // Keep the validation observation identical across streamed
                // chunks; actual expiry is checked again before dispatch.
                engine(c, w, next, Some(snap), None, at)?;
                if final_batch {
                    for job in &mut w.queue {
                        if job["kind"] == "entry.dispatch" {
                            job["checked_at"] = json!(at);
                        }
                    }
                    w.job = None;
                } else {
                    w.job = Some(j);
                }
                let _ = span;
                // Pace the next HTTP page through the common wait primitive.
                // Internal strategy chunks need no service throttle; reuse the
                // final chunk continuation rather than adding one per page.
                return Ok(Some(if w.rows.is_empty() {
                    json!({"kind":"runtime.wait","id":"chunk","continuation":"service_result","milliseconds":pause})
                } else {
                    json!({"kind":"runtime.yield","id":"chunk","continuation":"service_result"})
                }));
            }
            if j["stage"].is_null() {
                j["stage"] = json!("quote");
                j["at"] = json!(now);
            }
            let at = j["at"].as_i64().unwrap();
            let tf = j["timeframe"].as_str().ok_or("Missing timeframe")?;
            let span = duration(tf)?;
            let current = at - at % span;
            let mut p = params(&[("symbol", text(&j["symbol"])?), ("interval", tf.into())]);
            if j["stage"] == "history_contract" {
                p.remove("interval");
                w.job = Some(j);
                return Ok(Some(http(w, CONTRACT, "GET", p, false, now)));
            }
            if j["stage"] == "quote" {
                let limit = if j["tail"] == true {
                    let first = c
                        .engine
                        .frames
                        .iter()
                        .find(|frame| frame.timeframe == tf && frame.checked_at_ms.is_some())
                        .and_then(|frame| frame.last_open)
                        .ok_or("Complete history is required before refreshing its tail")?;
                    let limit = (current - first) / span + 1;
                    if !(2..=CANDLE_PAGE).contains(&limit) {
                        return Err("Candle tail no longer overlaps the bounded history".into());
                    }
                    j["first"] = json!(first);
                    limit
                } else {
                    2
                };
                p.insert("limit".into(), limit.to_string());
            } else {
                p.insert("limit".into(), CANDLE_PAGE.to_string());
                let start = j["first"].as_i64().unwrap() + w.page as i64 * span;
                p.insert("startTime".into(), start.to_string());
                p.insert(
                    "endTime".into(),
                    // The service excludes endTime; the package's history_end
                    // remains the last closed candle, inclusive.
                    (start + CANDLE_PAGE * span).min(current).to_string(),
                );
            }
            w.job = Some(j);
            return Ok(Some(http(w, CANDLES, "GET", p, false, now)));
        }
        if j["stage"].is_null() {
            j["stage"] = json!("uid");
            j["at"] = json!(now);
        }
        let symbol = if j["plan"]["entry_plan"].is_object() {
            text(&j["plan"]["entry_plan"]["symbol"])?
        } else if j["plan"].is_object() {
            text(&j["plan"]["symbol"])?
        } else {
            text(&j["symbol"])?
        };
        let mut p = params(&[("symbol", symbol)]);
        if kind == "trade.result.read" {
            let trade = &j["trade"];
            let from = trade["from"].as_i64().ok_or("Missing trade start")?;
            let end = trade["closed_at"].as_i64().ok_or("Missing trade closure")?;
            if from <= 0 || end < from || end - from > 7 * 86_400_000 {
                return Err(
                    "Last trade result unavailable: exchange history window exceeds seven days"
                        .into(),
                );
            }
            let stage = text(&j["stage"])?;
            let path = match stage.as_str() {
                "uid" => {
                    p.clear();
                    UID
                }
                "result_order" => {
                    p.insert("orderId".into(), text(&trade["entry_id"])?);
                    ORDER
                }
                "result_history" => {
                    p.extend(params(&[
                        ("startTime", from.to_string()),
                        ("endTime", end.to_string()),
                        ("limit", "100".into()),
                    ]));
                    HISTORY
                }
                "result_fills" => {
                    p.extend(params(&[
                        ("tradingUnit", "COIN".into()),
                        ("startTs", from.to_string()),
                        ("endTs", end.to_string()),
                        (
                            "orderId",
                            text(&j["orders"][j["index"].as_u64().unwrap_or(0) as usize]["id"])?,
                        ),
                    ]));
                    FILLS
                }
                "result_positions" => POSITIONS,
                "result_open" => OPEN,
                _ => return Err("Invalid trade-result continuation".into()),
            };
            w.job = Some(j);
            return Ok(Some(http(w, path, "GET", p, true, now)));
        }
        let stage = j["stage"].as_str().unwrap();
        let path = match stage {
            "uid" => {
                p.clear();
                UID
            }
            "balance" => {
                p.clear();
                BALANCE
            }
            "leverage" => LEVERAGE,
            "contract" => CONTRACT,
            "positions" => POSITIONS,
            "open" => OPEN,
            "mode" => MODE,
            "order" | "exit" => {
                let exit =
                    stage == "exit" || (kind == "position.exit.place" && !j["intent"].is_null());
                let plan = if stage == "exit" && kind == "order.snapshot.read" {
                    &j["exit_plan"]
                } else if kind == "position.exit.place" && j["intent"].is_null() {
                    &j["plan"]["entry_plan"]
                } else {
                    &j["plan"]
                };
                p.insert("clientOrderId".into(), client_id(c, plan, exit));
                ORDER
            }
            "entry_quote" => ENTRY_BOOK,
            "mutation" => ORDER,
            _ => return Err("Unknown service stage".into()),
        };
        let mut method = "GET";
        if stage == "mutation" {
            method = if kind == "order.entry.cancel" {
                "DELETE"
            } else {
                "POST"
            };
            let intent = text(&j["intent"])?;
            if c.intents.contains_key(&intent) {
                return Err("Delivery is already uncertain; reconcile its exact ID".into());
            }
            let plan = &j["plan"];
            if SWEEP_EXECUTION && (kind != "order.entry.place" || !plan["sweep"].is_object()) {
                return Err("Only a confirmed sweep bracket can be sent".into());
            }
            if kind != "order.entry.cancel" && now > plan["expires_at_ms"].as_i64().unwrap_or(0) {
                return Err("Plan expired during preflight; no mutation sent".into());
            }
            if kind == "order.entry.cancel" {
                p.insert("orderId".into(), text(&j["order_id"])?);
            } else {
                let exit = kind == "position.exit.place";
                let entry = if exit { &plan["entry_plan"] } else { plan };
                let side = if (entry["side"] == "long") != exit {
                    "BUY"
                } else {
                    "SELL"
                };
                p.extend(params(&[
                    ("side", side.into()),
                    ("type", "LIMIT".into()),
                    (
                        "timeInForce",
                        if exit {
                            "GTC".into()
                        } else if SWEEP_EXECUTION {
                            "IOC".into()
                        } else {
                            "PostOnly".into()
                        },
                    ),
                    ("quantity", number(&plan["quantity"])?.to_string()),
                    ("price", number(&plan["price"])?.to_string()),
                    ("clientOrderId", client_id(c, plan, exit)),
                ]));
                let hedge = j["hedge"].as_bool().ok_or("Unknown position mode")?;
                p.insert(
                    "positionSide".into(),
                    if hedge {
                        if entry["side"] == "long" {
                            "LONG"
                        } else {
                            "SHORT"
                        }
                    } else {
                        "BOTH"
                    }
                    .into(),
                );
                if exit {
                    p.insert("positionId".into(), text(&plan["position_id"])?);
                    if !hedge {
                        p.insert("reduceOnly".into(), "true".into());
                    }
                } else {
                    p.insert("stopLoss".into(),json!({"type":"STOP_MARKET","stopPrice":plan["stop_price"],"workingType":"CONTRACT_PRICE"}).to_string());
                    if let Some(target) = plan["sweep"]["target"].as_f64() {
                        p.insert("takeProfit".into(), json!({"type":"TAKE_PROFIT_MARKET","stopPrice":target,"workingType":"CONTRACT_PRICE"}).to_string());
                    }
                }
            }
            if c.intents.len() >= 128 {
                return Err("Resolve pending delivery evidence before another effect".into());
            }
            w.dirty = true;
            c.intents.insert(intent, kind.clone()); // Durable before host dispatch.
        }
        let signed = !matches!(stage, "contract" | "entry_quote");
        w.job = Some(j);
        return Ok(Some(http(w, path, method, p, signed, now)));
    }
}

fn receive(c: &mut Checkpoint, w: &mut Work, result: &Value, now: i64) -> R<()> {
    if let Some(mut read) = w.signal_read.take() {
        let observation = c.observation.as_mut().ok_or("Missing signal calculation")?;
        if !w.autonomous || !observation.accepts(&read, w.runner_generation.as_deref()) {
            return Err("Signal result belongs to a previous or unauthorized cycle".into());
        }
        w.signal_request = observation.receive(&mut read, result)?;
        w.dirty = true;
        if w.signal_request.is_some() {
            w.signal_read = Some(read);
        } else if let Some(signal) = observation.fresh_signal(&read) {
            w.pending_signal = Some(signal.clone());
            let account = c
                .engine
                .account
                .as_ref()
                .ok_or("Connect a BingX LIVE account")?;
            w.queue.push(
                json!({"kind":"account.snapshot.read", "symbol":c.engine.settings.symbol,
                "account_id":account.account_id}),
            );
            w.resume = Some("sweep_plan".into());
        }
        return Ok(());
    }
    if matches!(
        result["id"].as_str(),
        Some("chunk" | "candle_wait" | "read_retry")
    ) {
        return Ok(());
    }
    let mut j = w.job.take().ok_or("No pending package continuation")?;
    w.pending = Some(j.clone());
    let kind = text(&j["kind"])?;
    if j["stage"] == "mutation" {
        // HTTP acceptance is not an order receipt. Reconcile even on response
        // loss; a confirmed non-dispatch alone may release a delivery intent.
        if result["outcome"] == "not_dispatched" {
            if let Some(intent) = j["intent"].as_str() {
                c.intents.remove(intent);
                w.dirty = true;
            }
            if kind != "order.entry.cancel" {
                let exit = kind == "position.exit.place";
                let p = &j["plan"];
                let entry = if exit { &p["entry_plan"] } else { p };
                let e = json!({"account_id":entry["account_id"],"symbol":entry["symbol"],"client_order_id":client_id(c,p,exit),"order_id":null,
                    "status":"not_sent","filled_quantity":0.0,"average_price":0.0,"observed_at_ms":now,"error_message":"Host confirmed non-dispatch"});
                engine(
                    c,
                    w,
                    if exit { "exit" } else { "order" },
                    Some(e),
                    None,
                    now,
                )?;
                return Ok(());
            }
        }
        j["stage"] = json!("order");
        w.job = Some(j);
        return Ok(());
    }
    let response = service_response(result)?;
    if response["code"] != 0 {
        // Only a read rejected before returning data is repeated. Bound retries
        // across the entire action; mutations keep their reconcile-only path.
        if kind == "market.candles.read" && response["code"] == 100410 && w.read_retries < 2 {
            w.read_retries += 1;
            w.read_retry_wait = true;
            w.job = Some(j);
            return Ok(());
        }
        return Err(format!("Service rejected read: {}", response["code"]));
    }
    let raw = response["data"].clone();
    if kind == "market.candles.read" {
        let at = j["at"].as_i64().unwrap();
        let span = duration(j["timeframe"].as_str().unwrap())?;
        let current = at - at % span;
        if j["stage"] == "history_contract" {
            let symbol = j["symbol"].as_str().ok_or("Missing contract symbol")?;
            let launch = contract_launch(&raw, symbol, at)?;
            let first = launch - launch % span;
            if first <= j["first"].as_i64().unwrap() || first >= current {
                return Err(
                    "Incomplete candle history after contract launch; no effect sent".into(),
                );
            }
            // Only authoritative listing evidence may shorten the leading
            // window. Re-read it normally; internal gaps still fail closed.
            j["first"] = json!(first);
            j["stage"] = json!("history");
            w.candle_wait = true;
            w.job = Some(j);
            return Ok(());
        }
        let mut rows = bars(&raw)?;
        if j["stage"] == "quote" {
            let latest = rows.pop().ok_or("Missing current candle")?;
            if latest[0].as_i64() != Some(current) {
                return Err("Current candle is unavailable".into());
            }
            j["current"] = latest;
            j["last"] = json!(current - span);
            j["stage"] = json!("history");
            if j["tail"] == true {
                let first = j["first"].as_i64().ok_or("Missing candle tail start")?;
                if rows.len() as i64 != (current - first) / span
                    || !contiguous_candle_rows(&rows, first, span)
                {
                    return Err("Partial or gapped candle tail; no effect sent".into());
                }
                w.rows = rows;
            } else {
                j["first"] = json!((current - 600 * span).max(0));
                w.candle_wait = true;
            }
        } else {
            let start = j["first"].as_i64().unwrap() + w.page as i64 * span;
            let expected =
                ((j["last"].as_i64().unwrap() - start) / span + 1).clamp(0, CANDLE_PAGE) as usize;
            if rows.len() < expected && w.page == 0 && j["launch_checked"] != true {
                j["launch_checked"] = json!(true);
                j["stage"] = json!("history_contract");
                w.candle_wait = true;
                w.job = Some(j);
                return Ok(());
            }
            if rows.len() != expected || !contiguous_candle_rows(&rows, start, span) {
                return Err("Partial or gapped candle history; no effect sent".into());
            }
            w.page += rows.len();
            w.rows = rows;
        }
        w.job = Some(j);
        return Ok(());
    }
    if kind == "trade.result.read" {
        return receive_trade_result(c, w, j, &raw, now);
    }
    let stage = text(&j["stage"])?;
    let symbol = if j["plan"]["entry_plan"].is_object() {
        j["plan"]["entry_plan"]["symbol"].clone()
    } else if j["plan"].is_object() {
        j["plan"]["symbol"].clone()
    } else {
        j["symbol"].clone()
    };
    match stage.as_str() {
        "uid" => {
            let uid = text(&raw["uid"])?;
            if uid.len() > 30 || !uid.bytes().all(|b| b.is_ascii_digit()) {
                return Err("Invalid account UID".into());
            }
            let id = account_id(&uid);
            let expected = if j["plan"]["entry_plan"].is_object() {
                &j["plan"]["entry_plan"]["account_id"]
            } else if j["plan"].is_object() {
                &j["plan"]["account_id"]
            } else {
                &j["account_id"]
            };
            if !expected.is_null() && expected != &json!(id) {
                return Err("Reconnect the exact account owning the managed attempt".into());
            }
            w.verified = Some(id.clone());
            w.account = json!({"account_id":id,"account_label":format!("BingX {ENVIRONMENT} / account ending {}",&uid[uid.len().saturating_sub(4)..])});
            j["stage"] = json!(
                if kind == "account.connect" || kind == "account.snapshot.read" {
                    "balance"
                } else if kind == "order.snapshot.read" && j["scope"] == "open" {
                    "open"
                } else if kind == "order.entry.place" {
                    "positions"
                } else {
                    "order"
                }
            );
        }
        "balance" => {
            let matches = raw
                .as_array()
                .ok_or("Invalid balance")?
                .iter()
                .filter(|r| r["asset"] == "USDT")
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                return Err("Ambiguous account balance".into());
            }
            w.account["available_margin"] = json!(number(&matches[0]["availableMargin"])?);
            j["stage"] = json!("leverage");
        }
        "leverage" => {
            for (key, field) in [
                ("long_leverage", "longLeverage"),
                ("short_leverage", "shortLeverage"),
            ] {
                let value = number(&raw[field])?;
                if value.fract() != 0.0 || !(1.0..=10000.0).contains(&value) {
                    return Err("Invalid account leverage".into());
                }
                w.account[key] = json!(value as u32);
            }
            if kind == "order.entry.place" {
                let key = if j["plan"]["side"] == "long" {
                    "long_leverage"
                } else {
                    "short_leverage"
                };
                if w.account[key] != j["plan"]["leverage"] {
                    return Err("Leverage changed; no entry sent".into());
                }
                j["stage"] = json!("mode");
            } else {
                j["stage"] = json!("contract");
            }
        }
        "contract" => {
            let r = contract_row(&raw, symbol.as_str().ok_or("Missing instrument")?)?;
            let mut a = w.account.take();
            for (target, source) in [
                ("price_precision", "pricePrecision"),
                ("quantity_precision", "quantityPrecision"),
            ] {
                a[target] = json!(contract_precision(&r[source])?);
            }
            a["min_quantity"] = json!(number(&r["tradeMinQuantity"])?);
            a["min_notional"] = json!(number(&r["tradeMinUSDT"])?);
            a["symbol"] = symbol;
            a["endpoint"] = json!(ENVIRONMENT);
            a["observed_at_ms"] = json!(now);
            engine(c, w, "account", Some(a), None, now)?;
            return Ok(());
        }
        "order" => {
            let exit = kind == "position.exit.place" && !j["intent"].is_null();
            let original = if kind == "position.exit.place" && !exit {
                json!({"plan":j["plan"]["entry_plan"]})
            } else {
                j.clone()
            };
            let e = order(c, &original, &raw, now, exit)?;
            if kind == "order.snapshot.read" && j["scope"] == "lifecycle" {
                w.lifecycle =
                    json!({"account_id":j["plan"]["account_id"],"symbol":symbol,"entry":e});
                j["stage"] = json!("positions");
            } else if kind == "order.entry.cancel" {
                if e["status"] != "open" || number(&e["filled_quantity"])? != 0.0 {
                    engine(c, w, "order", Some(e), None, now)?;
                    return Ok(());
                }
                j["stage"] = json!("positions");
                w.lifecycle = json!({"entry":e});
            } else if kind == "position.exit.place" && j["intent"].is_null() {
                // A new reducing send first verifies the original entry.
                w.lifecycle = json!({"entry":e});
                j["stage"] = json!("positions");
            } else {
                engine(
                    c,
                    w,
                    if exit { "exit" } else { "order" },
                    Some(e),
                    None,
                    now,
                )?;
                return Ok(());
            }
        }
        "positions" => {
            let p = positions(&raw, &symbol, None)?;
            j["positions_observed_at_ms"] = json!(now);
            if kind == "order.entry.place" {
                if !p.as_array().unwrap().is_empty() {
                    return Err("Current position exists; no new entry sent".into());
                }
                j["stage"] = json!("open");
            } else if kind == "order.snapshot.read" {
                w.lifecycle["positions"] = p;
                j["stage"] = json!("open");
            } else if kind == "order.entry.cancel" {
                if !p.as_array().unwrap().is_empty() {
                    return Err("Position changed; no cancellation sent".into());
                }
                j["intent"] = json!(format!(
                    "cancel:{}:{}",
                    entry_id(&j["plan"]),
                    text(&j["order_id"])?
                ));
                j["stage"] = json!("mutation");
            } else {
                let rows = p.as_array().unwrap();
                let plan = &j["plan"];
                if rows.len() != 1
                    || rows[0]["position_id"] != plan["position_id"]
                    || rows[0]["side"] != plan["entry_plan"]["side"]
                    || number(&rows[0]["quantity"])? != number(&plan["quantity"])?
                    || !same_price(
                        number(&rows[0]["average_price"])?,
                        number(&plan["average_price"])?,
                    )
                    || number(&w.lifecycle["entry"]["filled_quantity"])?
                        < number(&plan["quantity"])?
                {
                    return Err("Reducing position changed; no exit sent".into());
                }
                engine(c, w, "validate_exit", None, None, now)?;
                j["stage"] = json!("mode");
            }
        }
        "open" => {
            if kind == "order.entry.place" {
                let rows = if raw["orders"].is_array() {
                    &raw["orders"]
                } else {
                    &raw
                };
                let client = client_id(c, &j["plan"], false);
                if rows
                    .as_array()
                    .ok_or("Invalid open orders")?
                    .iter()
                    .any(|r| {
                        (SWEEP_EXECUTION && !r["symbol"].is_string())
                            || (r["symbol"] == symbol
                                && (SWEEP_EXECUTION || r["clientOrderId"] == client))
                    })
                {
                    return Err(if SWEEP_EXECUTION {
                        "An open order exists for this contract; no new entry sent"
                    } else {
                        "This exact entry already exists"
                    }
                    .into());
                }
                j["stage"] = json!("leverage");
            } else {
                let orders = open_orders(&raw, &symbol)?;
                if j["scope"] == "open" {
                    engine(
                        c,
                        w,
                        "open_orders",
                        Some(
                            json!({"account_id":w.verified,"symbol":symbol,"orders":orders,"observed_at_ms":now}),
                        ),
                        None,
                        now,
                    )?;
                    return Ok(());
                }
                // A unique current service position may be observed without
                // adopting it. Presentation additionally requires the strategy's
                // exact managed-fill match after lifecycle reconciliation.
                w.protection = None;
                w.target_coverage = None;
                if let Some(rows) = w.lifecycle["positions"].as_array() {
                    if let [position] = rows.as_slice() {
                        let position: PositionObservation =
                            serde_json::from_value(position.clone())
                                .map_err(|_| "Invalid protection position")?;
                        let scoped = raw
                            .get("orders")
                            .unwrap_or(&raw)
                            .as_array()
                            .ok_or("Invalid open orders")?
                            .iter()
                            .filter(|r| r["symbol"] == symbol)
                            .cloned()
                            .collect::<Vec<_>>();
                        let at = j["positions_observed_at_ms"]
                            .as_i64()
                            .ok_or("Missing position observation time")?;
                        let scoped = json!(scoped);
                        let plan = c.engine.entry.as_ref().map(|entry| &entry.plan);
                        let stop = match plan.and_then(|plan| plan.sweep.as_ref().map(|_| plan)) {
                            Some(plan) => {
                                w.target_coverage = Some(conditional_coverage(
                                    &scoped,
                                    &position,
                                    "TAKE_PROFIT_MARKET",
                                    plan.sweep.as_ref().map(|s| s.target),
                                )?);
                                conditional_coverage(
                                    &scoped,
                                    &position,
                                    "STOP_MARKET",
                                    Some(plan.stop_price),
                                )?
                            }
                            None => stop_coverage(&scoped, &position)?,
                        };
                        w.protection = Some((position, at, stop));
                    }
                }
                w.lifecycle["orders"] = orders;
                if j["exit_plan"].is_object() {
                    j["stage"] = json!("exit");
                } else {
                    let mut snapshot = w.lifecycle.take();
                    snapshot["observed_at_ms"] = json!(now);
                    engine(c, w, "lifecycle", Some(snapshot), None, now)?;
                    return Ok(());
                }
            }
        }
        "exit" => {
            let e = order(c, &json!({"plan":j["exit_plan"]}), &raw, now, true)?;
            let mut snapshot = w.lifecycle.take();
            snapshot["exit"] = e;
            snapshot["observed_at_ms"] = json!(now);
            engine(c, w, "lifecycle", Some(snapshot), None, now)?;
            return Ok(());
        }
        "entry_quote" => {
            validate_entry_book(&j["plan"], &raw, now)?;
            j["kind"] = json!("entry.dispatch");
            j["checked_at"] = json!(now);
        }
        "mode" => {
            let hedge = match raw["dualSidePosition"].clone() {
                Value::Bool(v) => v,
                Value::String(v) if v == "true" => true,
                Value::String(v) if v == "false" => false,
                _ => return Err("Position mode unavailable".into()),
            };
            j["hedge"] = json!(hedge);
            if kind == "order.entry.place" && SWEEP_EXECUTION {
                j["stage"] = json!("entry_quote");
                w.job = Some(j);
                return Ok(());
            }
            if kind == "order.entry.place" {
                // Final market validation remains entirely package owned.
                let tf = if j["plan"]["timeframe"] == "1m" {
                    "1m"
                } else {
                    "5m"
                };
                w.queue.insert(
                    0,
                    json!({"kind":"entry.dispatch","plan":j["plan"],"hedge":hedge}),
                );
                w.queue.insert(0,json!({"kind":"market.candles.read","symbol":symbol,"timeframe":tf,"validate":true}));
                return Ok(());
            }
            j["intent"] = json!(format!("exit:{}", client_id(c, &j["plan"], true)));
            j["stage"] = json!("mutation");
        }
        _ => return Err("Invalid service continuation".into()),
    }
    w.job = Some(j);
    Ok(())
}

fn proven_preflight_failure(c: &mut Checkpoint, w: &mut Work, now: i64) -> R<()> {
    let Some(j) = w.pending.take() else {
        return Ok(());
    };
    let kind = j["kind"].as_str().unwrap_or("");
    let exit = kind == "position.exit.place";
    if !["order.entry.place", "entry.dispatch", "position.exit.place"].contains(&kind) {
        return Ok(());
    }
    let p = &j["plan"];
    let managed = serde_json::to_value(if exit {
        c.engine
            .entry
            .as_ref()
            .and_then(|e| e.profit_exit.as_ref())
            .map(|e| (&e.plan, e.attempted, e.evidence.is_none()))
            .map(|(p, a, n)| json!({"plan":p,"attempted":a,"no_evidence":n}))
    } else {
        c.engine.entry.as_ref().map(
            |e| json!({"plan":e.plan,"attempted":e.attempted,"no_evidence":e.evidence.is_none()}),
        )
    })
    .unwrap();
    let identity = if exit {
        format!("exit:{}", client_id(c, p, true))
    } else {
        entry_id(p)
    };
    if managed["plan"] != *p
        || managed["attempted"] != true
        || managed["no_evidence"] != true
        || c.intents.contains_key(&identity)
    {
        return Ok(());
    }
    let entry = if exit { &p["entry_plan"] } else { p };
    let e = json!({"account_id":entry["account_id"],"symbol":entry["symbol"],"client_order_id":client_id(c,p,exit),
        "order_id":null,"status":"not_sent","filled_quantity":0.0,"average_price":0.0,"observed_at_ms":now,
        "error_message":"Package preflight ended before dispatch"});
    engine(
        c,
        w,
        if exit { "exit" } else { "order" },
        Some(e),
        None,
        now,
    )?;
    Ok(())
}

#[derive(Deserialize)]
struct Invocation<'a> {
    api_version: u32,
    schema_version: u32,
    plugin_id: String,
    host_method: String,
    observed_at_ms: i64,
    action: String,
    #[serde(borrow)]
    state: Option<&'a RawValue>,
    #[serde(borrow)]
    context: Option<&'a RawValue>,
    settings: Option<Value>,
    execution: Option<Value>,
    result: Option<Value>,
}
#[derive(Serialize)]
struct PackageOutput {
    state: Box<RawValue>,
    context: Box<RawValue>,
    view: Value,
    requests: Vec<Value>,
}
#[derive(Serialize)]
struct PackageEnvelope {
    schema_version: u32,
    status: &'static str,
    result: Option<PackageOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<String>,
}

// Choices never interpret or rewrite the strategy checkpoint.
fn choices(input: &Invocation) -> R<PackageOutput> {
    let mut requests = Vec::new();
    let mut view = if input.action == "entry_modes" && cfg!(feature = "live-first-sweep") {
        #[cfg(feature = "live-first-sweep")]
        let options = [
            crate::EntryMode::OneLimit.label(),
            crate::EntryMode::FirstSweep.label(),
            #[cfg(feature = "live-first-sweep-v2-entry-only")]
            crate::EntryMode::Hybrid.label(),
        ];
        #[cfg(not(feature = "live-first-sweep"))]
        let options: [&str; 0] = [];
        let message = if cfg!(feature = "live-first-sweep-v2-entry-only") {
            "One limit rests in a known zone. First Sweep waits for a crossing. Hybrid rests one limit and uses confirmed sweep volume for up to two add-ons."
        } else {
            "One limit rests in a known zone. First Sweep waits for the first observed crossing into that zone."
        };
        json!({"title":"Choose entry mode","options":options,"message":message})
    } else if input.action == "zone_timeframes" && cfg!(feature = "live-first-sweep") {
        #[cfg(feature = "live-first-sweep")]
        let frames = crate::ZONE_TIMEFRAMES.as_slice();
        #[cfg(not(feature = "live-first-sweep"))]
        let frames: &[&str] = &[];
        json!({"title":"Choose zone timeframe","options":frames,
            "message":"Only this timeframe supplies the confirmed entry zone."})
    } else if input.action == "timeframes" {
        if SWEEP_EXECUTION {
            json!({"title":"Choose signal timeframe","options":crate::paper::SIGNAL_TIMEFRAMES,
                "message":"The entry signal and its target use this timeframe."})
        } else {
            json!({"title":"Choose timeframe","message":"All uses 1D, 4H, 1H, 30m, 15m and 5m. A managed order keeps its original plan.","options":["all","5m","1m"]})
        }
    } else if input.action == "observation_sources" {
        json!({"title":"Choose observation source","options":["market","replay"],
            "message":"Market uses the selected contract and timeframe. Replay always uses recorded ZIL-USDT 15m candles."})
    } else if input.action == "observation_timeframes" {
        json!({"title":"Choose signal timeframe","options":crate::paper::SIGNAL_TIMEFRAMES,
            "message":"Market observation calculates the signal and target on this timeframe. Recorded replay uses 15m."})
    } else if input.action == "instruments" {
        requests.push(json!({"kind":"api.describe","id":"instrument-api","continuation":"instruments_capabilities"}));
        json!({"title":"Choose instrument","message":"Checking the common response capabilities"})
    } else if input.action == "instruments_capabilities" {
        let catalog = input
            .result
            .as_ref()
            .map(|r| &r["catalog"])
            .ok_or("Common HTTP capabilities unavailable")?;
        let optional = catalog["http.request"]["optional"]
            .as_array()
            .ok_or("Common HTTP capabilities unavailable")?;
        if !optional.contains(&json!("response_json_paths")) {
            return Err("Update Capsule to load the complete instrument list; this host lacks bounded JSON response selection".into());
        }
        if catalog["http.request"]["max_response_json_source_bytes"]
            .as_u64()
            .unwrap_or(0)
            < 1024 * 1024
        {
            return Err("Update Capsule to load the complete contract catalog; the common HTTP source bound is too small".into());
        }
        requests.push(json!({"kind":"http.request","id":"instruments","continuation":"instruments_result",
            "url":format!("{TRADE_ORIGIN}{CONTRACT}"),"method":"GET","max_response_bytes":1024*1024,
            "response_json_paths":{"code":["code"],"symbols":["data","*","symbol"],"statuses":["data","*","status"],"open":["data","*","apiStateOpen"]}}));
        json!({"title":"Choose instrument","message":"Loading current available contracts"})
    } else {
        let response = input.result.as_ref().ok_or("Missing instrument result")?;
        if response["outcome"] != "response" || response["status"] != 200 {
            return Err("Instrument list unavailable; retry the service read".into());
        }
        let contracts = &response["json"];
        let names = contracts["symbols"]
            .as_array()
            .ok_or("Missing contract symbols")?;
        let statuses = contracts["statuses"]
            .as_array()
            .ok_or("Missing contract statuses")?;
        let open = contracts["open"]
            .as_array()
            .ok_or("Missing contract API availability")?;
        if contracts["code"] != 0
            || names.len() > 4096
            || names.len() != statuses.len()
            || names.len() != open.len()
        {
            return Err("Instrument list unavailable or exceeds package bounds".into());
        }
        let mut symbols: Vec<&str> = names
            .iter()
            .zip(statuses)
            .zip(open)
            .filter_map(|((name, status), open)| {
                let s = name.as_str()?;
                (*status == 1
                    && open == "true"
                    && s.len() > 5
                    && s.len() <= 64
                    && s.ends_with("-USDT")
                    && s[..s.len() - 5]
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
                .then_some(s)
            })
            .collect();
        symbols.sort_unstable();
        symbols.dedup();
        if symbols.is_empty() {
            return Err("No USDT contracts currently open for API entry".into());
        }
        json!({"title":"Choose instrument","options":symbols,"message":"Active USDT contracts open for API entry. Availability is checked again before entry."})
    };
    view["details"] = json!("");
    for field in ["fields", "actions", "columns", "rows"] {
        view[field] = json!([]);
    }
    Ok(PackageOutput {
        state: input
            .state
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| serde_json::value::to_raw_value(&Checkpoint::default()).unwrap()),
        context: serde_json::value::to_raw_value(&Value::Null).unwrap(),
        view,
        requests,
    })
}

fn runner_generation(execution: &Value) -> Option<&str> {
    workspace_identifier(&execution["runner_generation"])
}

fn workspace_identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(super) fn evaluate_json(raw: &[u8]) -> Vec<u8> {
    fn run(raw: &[u8]) -> R<PackageOutput> {
        if raw.len() > INPUT_LIMIT {
            return Err("Input exceeds the bounded ABI".into());
        }
        let input: Invocation =
            serde_json::from_slice(raw).map_err(|_| "Invalid invocation JSON")?;
        if input.api_version != 2
            || input.schema_version != 1
            || input.plugin_id != PLUGIN_ID
            || input.host_method != "workspace"
        {
            return Err("Common capability API v2 is required".into());
        }
        let now = input.observed_at_ms;
        if now <= 0 {
            return Err("Invalid observation time".into());
        }
        let action = if SWEEP_EXECUTION {
            match input.action.as_str() {
                "sweep_cycle" => "cycle",
                "cycle" => return Err("Start the new LIVE assignment before trading".into()),
                action => action,
            }
        } else {
            input.action.as_str()
        };
        #[cfg(feature = "jack-product")]
        if !matches!(
            action,
            "instruments" | "instruments_capabilities" | "instruments_result" | "zone_timeframes"
        ) && !first_sweep_runner::handles(action, &Checkpoint::default())
        {
            return Err("Jack has one passive entry workflow. Open Jack and use Start.".into());
        }
        if matches!(
            action,
            "timeframes"
                | "entry_modes"
                | "zone_timeframes"
                | "observation_sources"
                | "observation_timeframes"
                | "instruments"
                | "instruments_capabilities"
                | "instruments_result"
        ) {
            return choices(&input);
        }
        if matches!(
            action,
            "prepare_entry" | "place_entry" | "place_exit" | "cancel_entry"
        ) {
            return Err("Use Start Jack for automatic order management, or Stop new entries. Manual exchange actions remain available at the exchange.".into());
        }
        let mut c = match input.state {
            None => Checkpoint::default(),
            Some(raw) => serde_json::from_str::<Checkpoint>(raw.get()).map_err(|_| "This package starts a new workspace session. Old local test checkpoints are not migrated; remove the package with saved-data deletion, then reinstall for a fresh session.")?,
        };
        if c.version != 2 {
            return Err("Unsupported package checkpoint".into());
        }
        #[cfg(feature = "live-first-sweep")]
        if action == "connect"
            && input
                .settings
                .as_ref()
                .and_then(|settings| settings["symbol"].as_str())
                .is_some_and(|symbol| symbol != c.engine.settings.symbol)
            && c.engine.account.is_some()
        {
            if input
                .execution
                .as_ref()
                .is_some_and(|execution| execution["running"] == true)
            {
                return Err(
                    "Stop the current assignment before connecting another instrument".into(),
                );
            }
            c.retire_assignment()?;
            c.engine.account = None;
        }
        #[cfg(feature = "live-first-sweep")]
        if first_sweep_runner::handles(action, &c) {
            return first_sweep_runner::workspace(&input, c);
        }
        #[cfg(feature = "live-first-sweep")]
        if action == "start" || action == "cycle" {
            return Err("This package requires the First Sweep Start action".into());
        }
        #[cfg(any(
            feature = "live-first-sweep-mock",
            feature = "live-first-sweep-v2-sandbox"
        ))]
        if action == "observe" {
            return Err("Open the offline First Sweep workspace".into());
        }
        if action == "observe" && SWEEP_EXECUTION {
            if input
                .execution
                .as_ref()
                .is_some_and(|e| e["running"] == true)
            {
                return Err("End the current assignment before switching to observation".into());
            }
            c.retire_assignment()?;
            c.sweep_assignment = false;
        }
        if action == "observe" || (c.observation.is_some() && !c.sweep_assignment) {
            return observation::run(&input, c);
        }
        if SWEEP_EXECUTION && action == "inspect" {
            return Err("Open Observation mode for a read-only market preview".into());
        }
        if action == "service_result" {
            c.engine.validate()?;
        }
        let execution = input.execution.as_ref().unwrap_or(&Value::Null);
        let generation = runner_generation(execution);
        let scheduled = execution["running"] == true
            && (!SWEEP_EXECUTION
                || (c.sweep_assignment
                    && execution["scope"]["action"] == TRADE_CYCLE
                    && execution["scope"]["access"] == access(true)));
        let mut assignment_changed = false;
        if action != "service_result" && action != "start" && generation.is_some() {
            if scheduled && action == "cycle" && c.awaiting_runner {
                c.runner_generation = generation.map(str::to_owned);
                c.awaiting_runner = false;
                assignment_changed = true;
            } else if !c.awaiting_runner
                && !c.owns(generation)
                && (c.runner_generation.is_some()
                    || c.engine.entry.is_some()
                    || !c.engine.parked.is_empty())
            {
                c.retire_assignment()?;
                assignment_changed = true;
            }
        }
        let enabled = scheduled && c.owns(generation);
        if enabled && action == "inspect" {
            return Err("Market preview is available before Start".into());
        }
        let mut w = if action == "service_result" {
            let mut work: Work =
                serde_json::from_str(input.context.ok_or("Missing package continuation")?.get())
                    .map_err(|_| "Invalid package continuation")?;
            if work.runner_generation.as_deref() != generation
                || work.assignment_revision != c.assignment_revision
                || (!enabled
                    && work
                        .job
                        .as_ref()
                        .is_some_and(|job| job["stage"] == "mutation"))
            {
                return Err(
                    "The result belongs to a previous or unauthorized runner assignment".into(),
                );
            }
            work.running = enabled;
            work.autonomous &= enabled;
            work
        } else {
            Work {
                autonomous: enabled && action == "cycle",
                running: enabled,
                dirty: assignment_changed,
                runner_generation: generation.map(str::to_owned),
                assignment_revision: c.assignment_revision,
                ..Work::default()
            }
        };
        let mut failure = None;
        let operation = if action == "service_result" {
            receive(
                &mut c,
                &mut w,
                input.result.as_ref().ok_or("Missing operation result")?,
                now,
            )
            .map(|_| ())
        } else if action == "stop" {
            c.new_entries = false;
            w.dirty = true;
            Ok(())
        } else if action == "start" {
            if execution["preparing_start"] != true {
                return Err("Owner-authorized Start is required for a new assignment".into());
            }
            let configured = input
                .settings
                .clone()
                .unwrap_or_else(|| serde_json::to_value(&c.engine.settings).unwrap());
            let next: Settings =
                serde_json::from_value(configured.clone()).map_err(|_| "Invalid Start settings")?;
            next.validate()?;
            c.retire_assignment()?;
            let candles = (next.symbol == c.engine.settings.symbol
                && next.margin == c.engine.settings.margin
                && next.detection_length == c.engine.settings.detection_length)
                .then(|| std::mem::take(&mut c.engine.frames));
            engine(&mut c, &mut w, "start", None, Some(configured), now)?;
            if SWEEP_EXECUTION {
                if c.engine.account.is_none() {
                    return Err("Connect a BingX LIVE account before Start".into());
                }
                if !crate::paper::SIGNAL_TIMEFRAMES.contains(&next.timeframes.as_str()) {
                    return Err("Choose one signal timeframe (5m, 15m or 30m) before Start".into());
                }
                c.sweep_assignment = true;
                let observation = match c.observation.take() {
                    Some(observation) => observation,
                    None => Observation::new(&next.symbol)?,
                };
                c.observation = Some(observation);
                c.observation.as_mut().unwrap().start(
                    &json!({"symbol":next.symbol,"timeframe":next.timeframes,"source":"market"}),
                    generation,
                )?;
            }
            if let Some(mut frames) = candles {
                for frame in &mut frames {
                    frame.checked_at_ms = None;
                }
                c.engine.frames = frames;
            }
            c.runner_generation = generation.map(str::to_owned);
            c.awaiting_runner = generation.is_none();
            c.new_entries = true;
            w.dirty = true;
            w.assignment_revision = c.assignment_revision;
            Ok(())
        } else {
            let settings = match action {
                "refresh_order" | "list_orders" => None,
                "connect" if c.engine.account.is_some() => {
                    Some(serde_json::to_value(&c.engine.settings).unwrap())
                }
                _ => input.settings,
            };
            if action == "inspect" {
                if let Some(settings) = &settings {
                    let selected: Settings = serde_json::from_value(settings.clone())
                        .map_err(|_| "Invalid market settings")?;
                    selected.validate()?;
                    if selected.symbol != c.engine.settings.symbol {
                        c.retire_assignment()?;
                        w.dirty = true;
                        w.assignment_revision = c.assignment_revision;
                    }
                }
            }
            let action = if action == "cycle" && !enabled {
                if c.engine
                    .entry
                    .as_ref()
                    .is_some_and(|entry| entry.attempted && !entry.not_sent())
                {
                    "refresh_order"
                } else {
                    "present"
                }
            } else if action == "refresh_order" && c.engine.entry.is_none() {
                "present"
            } else {
                action
            };
            if enabled && matches!(action, "open" | "cycle" | "refresh_order") {
                // In the same assignment only, the absence of an intent proves
                // preflight stopped before the durable dispatch boundary.
                let interrupted = c.engine.entry.as_ref().and_then(|entry| {
                    if entry.attempted && entry.evidence.is_none() {
                        Some(json!({"kind":"order.entry.place","plan":entry.plan}))
                    } else {
                        entry
                            .profit_exit
                            .as_ref()
                            .filter(|exit| exit.attempted && exit.evidence.is_none())
                            .map(|exit| json!({"kind":"position.exit.place","plan":exit.plan}))
                    }
                });
                if let Some(job) = interrupted {
                    w.pending = Some(job);
                    proven_preflight_failure(&mut c, &mut w, now)?;
                }
            }
            if SWEEP_EXECUTION && action == "cycle" {
                if c.engine
                    .entry
                    .as_ref()
                    .is_some_and(|entry| entry.attempted && !entry.not_sent())
                {
                    engine(&mut c, &mut w, "refresh_order", None, None, now)?;
                } else if enabled
                    && c.new_entries
                    && !c.blocked_symbols.contains(&c.engine.settings.symbol)
                {
                    c.engine.entry = None;
                    let observation = c
                        .observation
                        .as_mut()
                        .ok_or("Start a LIVE assignment first")?;
                    let (read, request) = observation.begin(generation)?;
                    w.signal_read = Some(read);
                    w.signal_request = Some(request);
                }
                queue_trade_result(&c, &mut w);
                Ok(())
            } else {
                engine(&mut c, &mut w, action, None, settings, now).map(|_| {
                    if matches!(action, "open" | "cycle" | "refresh_order") {
                        queue_trade_result(&c, &mut w);
                    }
                })
            }
        };
        if let Err(error) = operation {
            if !unavailable_trade_result(&mut w, &error) {
                proven_preflight_failure(&mut c, &mut w, now)?;
                failure = Some(error);
                w = Work {
                    dirty: w.dirty,
                    running: enabled,
                    trade_result: w.trade_result.take(),
                    ..Work::default()
                };
            }
        }
        let request = if failure.is_none() {
            loop {
                match request_for(&mut c, &mut w, now) {
                    Ok(r) => break r,
                    Err(error) if unavailable_trade_result(&mut w, &error) => continue,
                    Err(error) => {
                        proven_preflight_failure(&mut c, &mut w, now)?;
                        failure = Some(error);
                        w = Work {
                            dirty: w.dirty,
                            running: enabled,
                            trade_result: w.trade_result.take(),
                            ..Work::default()
                        };
                        break None;
                    }
                }
            }
        } else {
            None
        };
        if request
            .as_ref()
            .is_some_and(|r| r["kind"] == "http.request" && r["method"] != "GET")
            && (!enabled || !c.owns(generation) || w.assignment_revision != c.assignment_revision)
        {
            return Err("Order mutation requires the current runner assignment".into());
        }
        let mut view = if request.is_some() && action != "open" {
            // Status may consume the initial open view without dispatching
            // requests. Keep it complete, but avoid rebuilding a full chart
            // between subsequent bounded HTTP/chunk continuation steps.
            json!({"title":"Jack Ventura","message":"Reading service evidence","details":"","fields":[],"actions":[],"rows":[],"columns":[]})
        } else {
            presentation(&mut c, &mut w, now)?
        };
        if let Some(error) = failure {
            view["message"] = json!(format!(
                "{}\n{}",
                view["message"].as_str().unwrap_or(""),
                error
            ));
        }
        // Serialize large opaque state once, then embed its original bytes.
        let state = if !w.dirty && input.state.is_some() {
            input.state.unwrap().to_owned()
        } else {
            serde_json::value::to_raw_value(&c).map_err(|_| "Invalid checkpoint")?
        };
        let context = serde_json::value::to_raw_value(&w).map_err(|_| "Invalid continuation")?;
        if state.get().len() > 32 * 1024 || context.get().len() > 16 * 1024 {
            return Err("Package checkpoint or continuation exceeds its bound".into());
        }
        Ok(PackageOutput {
            state,
            context,
            view,
            requests: request.into_iter().collect(),
        })
    }
    let out = match run(raw) {
        Ok(result) => PackageEnvelope {
            schema_version: 1,
            status: "executed",
            result: Some(result),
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
    serde_json::to_vec(&out).unwrap_or_default()
}

#[cfg(all(test, not(feature = "jack-product")))]
mod tests {
    use super::*;
    fn e(c: &Checkpoint) -> Value {
        serde_json::to_value(&c.engine).unwrap()
    }

    fn invoke(action: &str, state: Value, context: Value, result: Value, now: i64) -> Value {
        serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&json!({
            "api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
            "action":action,"state":state,"context":context,"result":result,"observed_at_ms":now,
            "execution":{"enabled":false,"scope":null,"running":state["runner_generation"].is_string(),
                "runner_generation":state["runner_generation"]}
        })).unwrap())).unwrap()
    }
    fn managed(status: &str, filled: f64) -> Checkpoint {
        let mut engine = crate::tests::lifecycle_state(status, filled);
        let account = account_id("123456789");
        engine["account"]["account_id"] = json!(account);
        engine["entry"]["plan"]["account_id"] = json!(account);
        engine["entry"]["evidence"]["account_id"] = json!(account);
        Checkpoint {
            version: 2,
            engine: serde_json::from_value(engine).unwrap(),
            new_entries: true,
            ..Checkpoint::default()
        }
    }

    #[cfg(feature = "live-first-sweep-mock")]
    #[test]
    fn offline_package_rejects_the_live_observation_action() {
        let out = invoke(
            "observe",
            Value::Null,
            Value::Null,
            Value::Null,
            100_000_000,
        );
        assert_eq!(out["status"], "rejected");
        assert!(out["result"].is_null());
        assert_eq!(ORIGIN, "https://bingx-mock.invalid");
    }

    #[test]
    fn doge_reclaim_size_is_capped_by_the_structural_stop() {
        let now = 1_796_190_321_000;
        let mut state = State::new(Settings {
            symbol: "DOGE-USDT".into(),
            timeframes: "5m".into(),
            entry_margin: 1.0,
            stop_percent: 20.0,
            ..Settings::default()
        });
        state.account = Some(AccountSnapshot {
            symbol: "DOGE-USDT".into(),
            endpoint: ENVIRONMENT.into(),
            account_id: "a".repeat(64),
            account_label: "Mock".into(),
            available_margin: 1.0,
            long_leverage: 300,
            short_leverage: 300,
            price_precision: 5,
            quantity_precision: 0,
            min_quantity: 1.0,
            min_notional: 2.0,
            observed_at_ms: now,
        });
        let (entry, legacy_qty, _, legacy_margin, _) =
            sizing(&state, "short", 0.05946, now).unwrap();
        assert_eq!(legacy_qty, 5_045.0);
        let stop = 0.05965;
        assert!(same_price((stop - entry) * legacy_qty, 0.95855));
        assert!((stop - entry) * legacy_qty > legacy_margin * 0.2);
        let ([new_qty], actual_margin, leverage) =
            structural_quantities(&state, "short", [entry], stop, now).unwrap();
        assert_eq!((new_qty, leverage), (1_052.0, 300));
        assert!(actual_margin <= 1.0);
        assert!(same_price((stop - entry) * new_qty, 0.19988));
        assert!((stop - entry) * (new_qty + 1.0) > 0.20);
        state.account.as_mut().unwrap().min_quantity = 1_053.0;
        assert!(structural_quantities(&state, "short", [entry], stop, now)
            .unwrap_err()
            .contains("structural loss budget"));
    }

    #[cfg(all(feature = "live-sweep", not(feature = "live-first-sweep")))]
    #[test]
    fn live_sweep_bracket_survives_lost_receipt_and_reports_fills() {
        use paper_workspace::reply_to_live_fixture;
        const CLOSE: i64 = 1_795_954_500_000;
        let generation = "b".repeat(64);
        let mut settings = json!(Settings::default());
        settings["symbol"] = json!("ZIL-USDT");
        let call = |action: &str, previous: &Value, response: Value, now, owner: &str| {
            let input = json!({
                "api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
                "action":if action=="cycle" {TRADE_CYCLE} else {action},"state":previous["state"],"context":previous["context"],"result":response,
                "settings":settings,"observed_at_ms":now,
                "execution":{"preparing_start":action=="start","running":action!="connect" && action!="start",
                    "runner_generation":owner,"scope":{"action":TRADE_CYCLE,"access":access(true)}}
            });
            serde_json::from_slice::<Value>(&evaluate_json(&serde_json::to_vec(&input).unwrap()))
                .unwrap()
        };
        let success = |envelope: Value| {
            assert_eq!(envelope["status"], "executed", "{envelope}");
            envelope["result"].clone()
        };
        let mut plan = Value::Null;
        let mut sent = 0;
        let mut mutation = Value::Null;
        let mut service_exchange = |mut step: Value, now, confirmation, phase| {
            for _ in 0..220 {
                let request = &step["requests"][0];
                if request.is_null() {
                    return step;
                }
                let context: Work = serde_json::from_value(step["context"].clone()).unwrap();
                let reply = if let Some(read) = context.signal_read {
                    assert!(request["auth"].is_null());
                    reply_to_live_fixture(read, confirmation).unwrap()
                } else {
                    let job = context.job.unwrap();
                    let url = request["url"].as_str().unwrap();
                    if request["auth"].is_object() {
                        assert!(url.starts_with(TRADE_ORIGIN));
                        assert_eq!(request["credential"], "default");
                    }
                    if request["method"] == "POST" {
                        sent += 1;
                        assert!(url.starts_with(TRADE_ORIGIN));
                        assert!(url.contains("timeInForce=IOC"));
                        assert!(url.contains("takeProfit=") && url.contains("stopLoss="));
                        assert_eq!(step["state"]["intents"].as_object().unwrap().len(), 1);
                        plan = job["plan"].clone();
                        assert!(same_price(
                            number(&plan["sweep"]["target"]).unwrap(),
                            0.000824
                        ));
                        mutation = step.clone();
                        json!({"id":request["id"], "outcome":"unknown"})
                    } else {
                        assert_eq!(request["method"], "GET");
                        let quantity = plan["quantity"].as_f64().unwrap_or(0.0);
                        let filled = (quantity * 0.4 * 1000.0).floor() / 1000.0;
                        let client = plan.is_object().then(|| entry_id(&plan)[..40].to_owned());
                        let entry = json!({"orderID":"123","symbol":"ZIL-USDT","clientOrderId":client,
                            "positionID":"456","side":"BUY","positionSide":"LONG","type":"LIMIT",
                            "origQty":quantity,"price":plan["price"],"executedQty":filled,"avgPrice":"0.0007979",
                            "status":if phase < 2 {"PARTIALLYFILLED"} else {"CANCELLED"}});
                        let target = json!({"orderID":"789","positionID":"456","symbol":"ZIL-USDT",
                            "positionSide":"LONG","side":"SELL","type":"TAKE_PROFIT_MARKET","workingType":"CONTRACT_PRICE",
                            "origQty":filled,"price":0,"stopPrice":plan["sweep"]["target"],
                            "status":if phase < 2 {"NEW"} else {"FILLED"},"executedQty":if phase < 2 {0.0} else {filled}});
                        let body = match job["stage"].as_str().unwrap() {
                            "uid" => json!({"uid":"123456789"}),
                            "balance" => json!([{"asset":"USDT","availableMargin":1000}]),
                            "leverage" => json!({"longLeverage":2,"shortLeverage":2}),
                            "contract" => {
                                json!([{"symbol":"ZIL-USDT","status":1,"apiStateOpen":true,
                                "pricePrecision":8,"quantityPrecision":3,"tradeMinQuantity":1,"tradeMinUSDT":0.1}])
                            }
                            "mode" => json!({"dualSidePosition":true}),
                            "entry_quote" => json!({"book_ticker":{"symbol":"ZIL-USDT","time":now,
                                "bid_price":0.000797,"ask_price":0.0007979}}),
                            "order" | "result_order" => json!({"order":entry}),
                            "positions" | "result_positions" if phase == 1 => {
                                json!([{"symbol":"ZIL-USDT",
                                "positionId":"456","positionSide":"LONG","positionAmt":filled,"avgPrice":"0.0007979"}])
                            }
                            "open" if phase == 1 => {
                                json!({"orders":[target,{"orderID":"790","positionID":"456","symbol":"ZIL-USDT",
                                "positionSide":"LONG","side":"SELL","type":"STOP_MARKET","workingType":"CONTRACT_PRICE",
                                "origQty":filled,"price":0,"executedQty":0,"stopPrice":plan["stop_price"],"status":"NEW"}]})
                            }
                            "positions" | "open" | "result_positions" | "result_open" => json!([]),
                            "result_history" => json!({"orders":[target]}),
                            "result_fills" => {
                                let opening = job["index"] == 0;
                                json!({"fill_orders":[{"symbol":"ZIL-USDT","orderId":if opening {"123"} else {"789"},
                                    "side":if opening {"BUY"} else {"SELL"},"filledTm":CLOSE + 3_000,
                                    "volume":filled,"price":if opening {0.0007979} else {0.000825},
                                    "commission":-0.01,"currency":"USDT"}]})
                            }
                            other => panic!("Unexpected LIVE request {other} at {url}"),
                        };
                        json!({"id":request["id"],"outcome":"response","status":200,
                            "body":json!({"code":0,"data":body}).to_string()})
                    }
                };
                step = success(call("service_result", &step, reply, now, &generation));
            }
            panic!("LIVE cycle exceeded fixture limit")
        };
        let legacy = json!({"api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
            "action":"cycle","observed_at_ms":CLOSE,"execution":{"running":true,"runner_generation":generation}});
        let refused: Value =
            serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&legacy).unwrap())).unwrap();
        assert_eq!(refused["status"], "rejected");
        let opened = success(call(
            "connect",
            &Value::Null,
            Value::Null,
            CLOSE - 900_000,
            &generation,
        ));
        let connected = service_exchange(opened, CLOSE - 900_000, false, 0);
        assert!(connected["view"]["access"]["network"]
            .as_array()
            .unwrap()
            .iter()
            .all(|rule| rule["methods"] == json!(["GET"])));
        assert_eq!(
            connected["view"]["schedule"]["access"]["network"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|rule| rule["methods"].as_array().unwrap().contains(&json!("POST")))
                .map(|rule| rule["origin"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [TRADE_ORIGIN]
        );
        let started = success(call("start", &connected, Value::Null, CLOSE - 900_000, ""));
        assert_eq!(started["state"]["awaiting_runner"], true);
        let invalid = json!({"api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
            "state":started["state"],"action":TRADE_CYCLE,"observed_at_ms":CLOSE,
            "execution":{"running":true,"runner_generation":generation,"scope":{"action":"cycle","access":access(true)}}});
        let denied: Value =
            serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&invalid).unwrap())).unwrap();
        assert_eq!(denied["result"]["requests"], json!([]));
        let cold = success(call(
            "cycle",
            &started,
            Value::Null,
            CLOSE - 898_000,
            &generation,
        ));
        let warmed = service_exchange(cold, CLOSE - 898_000, false, 0);
        assert!(warmed["state"]["engine"]["entry"].is_null());
        let next = success(call(
            "cycle",
            &warmed,
            Value::Null,
            CLOSE + 2_000,
            &generation,
        ));
        let accepted = service_exchange(next, CLOSE + 2_000, true, 0);
        assert_eq!(
            accepted["state"]["engine"]["entry"]["evidence"]["status"], "partial",
            "{}",
            accepted["view"]["message"]
        );
        let next = success(call(
            "cycle",
            &accepted,
            Value::Null,
            CLOSE + 4_000,
            &generation,
        ));
        let protected = service_exchange(next, CLOSE + 4_000, true, 1);
        let info = protected["view"]["message"].as_str().unwrap();
        assert!(
            info.contains("Stop protection: Full observed quantity covered"),
            "{info}"
        );
        assert!(
            info.contains("Take-profit protection: Full observed quantity covered"),
            "{info}"
        );
        let other_generation = "c".repeat(64);
        let restarted = success(call(
            "cycle",
            &protected,
            Value::Null,
            CLOSE + 6_000,
            &other_generation,
        ));
        assert_eq!(restarted["requests"], json!([]));
        assert_eq!(restarted["state"]["manual_orders"][0]["order_id"], "123");
        let next = success(call(
            "cycle",
            &protected,
            Value::Null,
            CLOSE + 8_000,
            &generation,
        ));
        let completed = service_exchange(next, CLOSE + 8_000, true, 2);
        let info = completed["view"]["message"].as_str().unwrap();
        assert!(info.contains("Last trade") && info.contains("TP"), "{info}");
        assert_eq!(sent, 1);
        let late = call(
            "service_result",
            &mutation,
            json!({"outcome":"unknown"}),
            CLOSE + 10_000,
            &other_generation,
        );
        assert_eq!(late["status"], "rejected");
    }

    #[cfg(not(any(
        feature = "live-first-sweep-mock",
        feature = "live-first-sweep-v2-sandbox"
    )))]
    #[test]
    fn observation_preserves_previous_order_evidence_without_adoption_or_dispatch() {
        let mut checkpoint = managed("partial", 0.5);
        checkpoint.runner_generation = Some("a".repeat(64));
        let plan = e(&checkpoint)["entry"]["plan"].clone();
        checkpoint
            .intents
            .insert(entry_id(&plan), "order.entry.place".into());
        let saved = json!(checkpoint);
        let call = |execution| {
            let raw = json!({
                "schema_version":1,"api_version":2,"plugin_id":PLUGIN_ID,"host_method":"workspace",
                "action":"observe","state":saved,"execution":execution,"observed_at_ms":100_000_001
            });
            serde_json::from_slice::<Value>(&evaluate_json(&serde_json::to_vec(&raw).unwrap()))
                .unwrap()
        };
        assert_eq!(call(json!({"running":true}))["status"], "rejected");
        let observer = call(json!({"running":false}));
        assert_eq!(observer["status"], "executed");
        assert_eq!(observer["result"]["requests"], json!([]));
        let next = &observer["result"]["state"];
        assert!(next["engine"]["entry"].is_null());
        assert_eq!(next["intents"], saved["intents"]);
        assert_eq!(next["manual_orders"][0]["order_id"], "123");
        assert!(next["runner_generation"].is_null());
    }

    fn observe(
        mut c: Checkpoint,
        status: &str,
        filled: f64,
        position: bool,
        manual: bool,
        now: i64,
    ) -> Checkpoint {
        let plan = e(&c)["entry"]["plan"].clone();
        let client = client_id(&c, &plan, false);
        let filled = number(&plan["quantity"]).unwrap() * filled;
        let mut w = Work {
            job: Some(json!({"kind":"order.snapshot.read","scope":"lifecycle","plan":plan})),
            ..Work::default()
        };
        for _ in 0..8 {
            if c.engine.entry.is_none() {
                return c;
            }
            let Some(request) = request_for(&mut c, &mut w, now).unwrap() else {
                return c;
            };
            assert_eq!(request["method"], "GET");
            let url = request["url"].as_str().unwrap();
            let raw = if url.contains(UID) {
                json!({"uid":"123456789"})
            } else if url.contains(ORDER) {
                json!({"orderId":"123","symbol":plan["symbol"],"clientOrderId":client,"side":"BUY","positionSide":"LONG","type":"LIMIT",
                    "origQty":plan["quantity"],"price":plan["price"],"executedQty":filled,"avgPrice":if filled>0.0 {96.5}else{0.0},"status":status})
            } else if url.contains(POSITIONS) {
                if position {
                    json!([{"symbol":plan["symbol"],"positionId":"456","positionSide":"LONG","positionAmt":filled,"avgPrice":96.5}])
                } else {
                    json!([])
                }
            } else if url.contains(OPEN) {
                if manual {
                    json!([{"symbol":plan["symbol"],"orderId":"789","clientOrderId":"","side":"BUY","positionSide":"LONG","type":"TRIGGER_LIMIT","status":"NEW","price":"90","stopPrice":"91","origQty":"2","executedQty":"0"}])
                } else {
                    json!([])
                }
            } else {
                panic!("Unexpected capability request {request}")
            };
            receive(&mut c,&mut w,&json!({"outcome":"response","status":200,"body":json!({"code":0,"data":raw}).to_string()}),now).unwrap();
        }
        panic!("Unbounded observation")
    }
    fn trade_result_fixture(
        reason: &str,
        side: &str,
        mut change: impl FnMut(&str, &mut Value),
    ) -> R<(Checkpoint, Work)> {
        let now = 1_793_916_970_001;
        let mut c = managed("filled", 1.0);
        let plan = serde_json::to_value(&c.engine.entry.as_ref().unwrap().plan).unwrap();
        let qty = number(&plan["quantity"])?;
        c.last_trade = Some(
            json!({"account_id":plan["account_id"],"symbol":plan["symbol"],"side":side,
            "from":now-1000,"closed_at":now,"entry_id":"123","client_id":"b".repeat(40),
            "position_id":"456","quantity":qty,"tp_id":if reason=="TP" {json!("999")} else {Value::Null}}),
        );
        c.engine.entry = None;
        let original = serde_json::to_value(&c).unwrap();
        let opening = if side == "long" { "BUY" } else { "SELL" };
        let closing = if side == "long" { "SELL" } else { "BUY" };
        let mut w = Work::default();
        queue_trade_result(&c, &mut w);
        for _ in 0..16 {
            let Some(r) = request_for(&mut c, &mut w, now)? else {
                assert_eq!(
                    serde_json::to_value(&c).unwrap(),
                    original,
                    "Exchange history must remain transient"
                );
                return Ok((c, w));
            };
            assert_eq!(r["method"], "GET");
            let url = r["url"].as_str().unwrap();
            let stage = text(&w.job.as_ref().unwrap()["stage"])?;
            let mut raw = match stage.as_str() {
                "uid" => json!({"uid":"123456789"}),
                "result_order" => {
                    json!({"order":{"orderId":"123","clientOrderId":"b".repeat(40),"symbol":"BTC-USDT",
                    "side":opening,"status":"FILLED","executedQty":qty,"positionID":"456"}})
                }
                "result_history" => {
                    json!({"orders":[{"orderId":"999","positionID":"456","symbol":"BTC-USDT","side":closing,
                    "positionSide":if side=="long" {"LONG"} else {"SHORT"},"status":"FILLED","executedQty":qty,"type":if reason=="SL" {"STOP_MARKET"} else if reason=="TP" {"LIMIT"} else {"MARKET"}},
                    {"orderId":"789","positionID":"other","symbol":"BTC-USDT","side":"SELL","executedQty":qty}]})
                }
                "result_fills" => {
                    assert!(
                        url.contains("startTs=")
                            && url.contains("endTs=")
                            && url.contains("tradingUnit=COIN")
                    );
                    let entry = url.contains("orderId=123&");
                    json!({"fill_orders":[{"orderId":if entry {"123"} else {"999"},
                        "symbol":"BTC-USDT","side":if entry {opening} else {closing},"volume":qty.to_string(),
                        "price":if entry {"96.5"} else {"105.0"},"commission":if entry {"-0.01"} else {"-0.02"},"currency":"USDT",
                        "filledTm":"2026-11-05T22:16:10.000Z","filledTime":"2026-11-06T06:16:10.000+08:00"}]})
                }
                "result_positions" => json!([]),
                "result_open" => {
                    json!({"orders":[{"orderId":"789","symbol":"BTC-USDT","positionID":"other"}]})
                }
                _ => panic!("Unexpected result stage {stage}"),
            };
            change(&stage, &mut raw);
            receive(
                &mut c,
                &mut w,
                &json!({"outcome":"response","status":200,"body":json!({"code":0,"data":raw}).to_string()}),
                now,
            )?;
            // Every continuation is serializable with the unchanged bounds;
            // a fresh invocation needs no host interpretation of its shape.
            let context = serde_json::to_vec(&w).unwrap();
            assert!(context.len() < 16 * 1024);
            w = serde_json::from_slice(&context).unwrap();
        }
        panic!("Unbounded result reads")
    }

    #[test]
    fn closed_trade_reads_exact_fills_fees_and_reason_without_archiving_service_history() {
        for side in ["long", "short"] {
            for reason in ["TP", "SL", "Other"] {
                let (c, mut w) = trade_result_fixture(reason, side, |_, _| {}).unwrap();
                assert!(w.trade_result["summary"]
                    .as_str()
                    .unwrap()
                    .starts_with(reason));
                assert!(w.trade_result["summary"]
                    .as_str()
                    .unwrap()
                    .contains("-0.030000"));
                let qty = number(&c.last_trade.as_ref().unwrap()["quantity"]).unwrap();
                let pnl = 8.5 * qty * if side == "long" { 1.0 } else { -1.0 };
                assert!(w.trade_result["summary"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("Realized PnL {pnl:+.6}")));
                assert!(w.trade_result["summary"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("After trading fees {:+.6}", pnl - 0.03)));
                assert!(w.trade_result["details"]
                    .as_str()
                    .unwrap()
                    .contains("123, 999"));
                // Reopen loses transient observations, retains only the locator.
                let mut restarted: Checkpoint =
                    serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
                w = Work::default();
                queue_trade_result(&restarted, &mut w);
                assert!(w.trade_result.is_null());
                assert!(request_for(&mut restarted, &mut w, 1_793_916_970_002)
                    .unwrap()
                    .unwrap()["url"]
                    .as_str()
                    .unwrap()
                    .contains(UID));
            }
        }
    }

    #[test]
    fn distinct_partial_fills_preserve_weighted_prices_and_signed_rebates() {
        let (c, w) = trade_result_fixture("TP", "long", |stage, raw| {
            if stage != "result_fills" {
                return;
            }
            let mut first = raw["fill_orders"][0].clone();
            first["volume"] = json!(number(&first["volume"]).unwrap() / 2.0);
            first["commission"] = json!(0.005);
            let mut second = first.clone();
            first["filledTm"] = json!("2026-11-05T22:16:09.500Z");
            second["price"] = json!(number(&second["price"]).unwrap() + 2.0);
            *raw = json!({"fill_orders":[first,second]});
        })
        .unwrap();
        let qty = number(&c.last_trade.as_ref().unwrap()["quantity"]).unwrap();
        let result = w.trade_result["summary"].as_str().unwrap();
        assert!(result.contains("Average entry 97.5 → exit 106"));
        assert!(result.contains("fees/rebates +0.020000"));
        assert!(result.contains(&format!("After trading fees {:+.6}", 8.5 * qty + 0.02)));
    }

    #[test]
    fn fill_timestamps_keep_utc_milliseconds_and_reject_impossible_dates() {
        for (raw, expected) in [
            ("1970-01-01T00:00:00.000Z", 0),
            ("2000-02-29T00:00:00.001Z", 951_782_400_001),
            ("2024-02-29T00:00:00.000Z", 1_709_164_800_000),
            ("2026-11-05T22:16:10.000Z", 1_793_916_970_000),
        ] {
            assert_eq!(fill_time(&json!(raw)).unwrap(), expected);
        }
        for raw in [
            "2026-02-29T00:00:00.000Z",
            "2100-02-29T00:00:00.000Z",
            "2026-00-01T00:00:00.000Z",
            "2026-13-01T00:00:00.000Z",
            "2026-04-31T00:00:00.000Z",
            "2026-11-05T24:00:00.000Z",
            "2026-11-05T22:60:00.000Z",
            "2026-11-05T22:16:60.000Z",
            "2026-11-05T22:16:10.000+08:00",
            "2026-11-05T22:16:10Z",
            "é026-11-05T22:16:10.000Z",
        ] {
            assert!(fill_time(&json!(raw)).is_err(), "{raw}");
        }
    }

    #[test]
    fn unavailable_last_result_keeps_current_management_queue_and_never_creates_a_retry_loop() {
        let mut c = managed("filled", 1.0);
        let mut w = Work {
            pending: Some(json!({"kind":"trade.result.read"})),
            job: Some(json!({"kind":"trade.result.read"})),
            queue: vec![json!({"kind":"order.snapshot.read","scope":"open","symbol":"BTC-USDT"})],
            autonomous: true,
            running: true,
            ..Work::default()
        };
        assert!(unavailable_trade_result(&mut w, "Service unavailable"));
        assert_eq!(w.trade_result["confirmed"], false);
        assert!(w.autonomous && w.running);
        assert_eq!(w.queue.len(), 1);
        let request = request_for(&mut c, &mut w, 100_000_001).unwrap().unwrap();
        assert!(request["url"].as_str().unwrap().contains(UID));
        assert!(!unavailable_trade_result(
            &mut w,
            "Current management failure"
        ));
    }

    #[test]
    fn closure_locator_uses_the_final_fill_quantity_and_never_persists_result_observations() {
        let mut c = managed("partial", 0.5);
        c = observe(c, "PARTIALLY_FILLED", 0.5, true, false, 100_000_000);
        c = observe(c, "FILLED", 1.0, false, false, 100_000_001);
        assert!(c.engine.entry.is_none());
        assert_eq!(
            c.last_trade.as_ref().unwrap()["quantity"],
            json!(crate::tests::lifecycle_state("filled", 1.0)["entry"]["plan"]["quantity"])
        );
        let raw = serde_json::to_string(&c).unwrap();
        assert!(
            !raw.contains("realizedPnl")
                && !raw.contains("trade_result")
                && !raw.contains("fill_orders")
        );
    }

    #[test]
    fn incomplete_foreign_duplicate_and_still_open_trade_evidence_never_claims_a_result() {
        for case in 0..16 {
            let result = trade_result_fixture("TP", "long", |stage, raw| match (case, stage) {
                (0, "uid") => raw["uid"] = json!("987"),
                (1, "result_order") => raw["order"]["clientOrderId"] = json!("foreign"),
                (2, "result_history") => raw["orders"][0]["positionID"] = json!("other"),
                (3, "result_history") => raw["orders"][0]["status"] = json!("PARTIALLY_FILLED"),
                (4, "result_fills") => raw["fill_orders"][0]["volume"] = json!(0.001),
                (5, "result_fills") => raw["fill_orders"][0]["orderId"] = json!("other"),
                (6, "result_fills") => {
                    let row = raw["fill_orders"][0].clone();
                    raw["fill_orders"].as_array_mut().unwrap().push(row);
                }
                (7, "result_fills") => raw["fill_orders"][0]["commission"] = Value::Null,
                (8, "result_positions") => {
                    *raw = json!([{"symbol":"BTC-USDT","positionId":"456","positionSide":"LONG","positionAmt":"0.01","avgPrice":"96.5"}])
                }
                (9, "result_open") => raw["orders"][0]["positionID"] = json!("456"),
                (10, "result_history") => raw["orders"] = json!([]),
                (11, "result_fills") => raw["fill_orders"][0]["currency"] = json!("USDC"),
                (12, "result_fills") => raw["fill_orders"][0]["filledTm"] = Value::Null,
                (13, "result_fills") => {
                    raw["fill_orders"][0]["filledTm"] = json!("2026-11-05T22:16:11.000Z")
                }
                (14, "result_fills") => {
                    raw["fill_orders"][0]["filledTm"] = json!("2026-11-05T22:16:08.000Z")
                }
                (15, "result_fills") => raw["fill_orders"][0]["currency"] = Value::Null,
                _ => {}
            });
            assert!(result.is_err(), "case {case} must not confirm a result");
        }
    }

    #[test]
    fn transient_candle_rejections_have_two_read_only_retries_per_action() {
        let now = 1_800_000_000_000_i64;
        let mut c = Checkpoint::default();
        let original = serde_json::to_value(&c).unwrap();
        let first = now - 600 * 60_000;
        let job = json!({"kind":"market.candles.read","symbol":"ACH-USDT",
            "timeframe":"1m","stage":"history","at":now,"first":first,
            "last":now-60_000,"current":[now,100,101,99,100]});
        let mut w = Work {
            job: Some(job),
            page: 96,
            ..Work::default()
        };
        let rejection = json!({"status":200,"outcome":"response","body":"{\"code\":100410}"});
        for attempt in 1..=2 {
            let read = request_for(&mut c, &mut w, now).unwrap().unwrap();
            assert_eq!(read["method"], "GET");
            assert!(read["url"]
                .as_str()
                .unwrap()
                .contains(&format!("startTime={}", first + 96 * 60_000)));
            receive(&mut c, &mut w, &rejection, now).unwrap();
            assert_eq!(w.page, 96);
            assert!(w.rows.is_empty());
            let wait = request_for(&mut c, &mut w, now).unwrap().unwrap();
            assert_eq!(wait["kind"], "runtime.wait");
            assert_eq!(wait["milliseconds"], 5000 * attempt);
            receive(
                &mut c,
                &mut w,
                &json!({"id":"read_retry"}),
                now + 5000 * attempt,
            )
            .unwrap();
        }
        request_for(&mut c, &mut w, now).unwrap();
        assert!(receive(&mut c, &mut w, &rejection, now).is_err());
        assert_eq!(serde_json::to_value(&c).unwrap(), original);
    }
    #[test]
    fn candle_reads_keep_slower_pacing_after_a_rejection_across_pages_and_context() {
        let now = 1_800_000_000_000_i64;
        for (retries, pause) in [(0, 1200), (1, 3000), (2, 3000)] {
            let mut c = Checkpoint::default();
            c.engine.settings.timeframes = "1m".into();
            let mut w = Work {
                job: Some(
                    json!({"kind":"market.candles.read","symbol":"BTC-USDT", "timeframe":"1m"}),
                ),
                read_retries: retries,
                ..Work::default()
            };
            let quote = request_for(&mut c, &mut w, now).unwrap().unwrap();
            assert_eq!(quote["kind"], "http.request");
            receive(
                &mut c,
                &mut w,
                &json!({"status":200,"outcome":"response",
                "body":json!({"code":0,"data":[[now,100,101,99,100]]}).to_string()}),
                now,
            )
            .unwrap();
            let wait = request_for(&mut c, &mut w, now).unwrap().unwrap();
            assert_eq!(wait["kind"], "runtime.wait");
            assert_eq!(wait["milliseconds"], pause);
            let context = serde_json::to_value(&w).unwrap();
            let mut w: Work = serde_json::from_value(context.clone()).unwrap();
            receive(&mut c, &mut w, &json!({"id":"candle_wait"}), now + pause).unwrap();
            assert_eq!(serde_json::to_value(&w).unwrap(), context);
            let history = request_for(&mut c, &mut w, now + pause).unwrap().unwrap();
            assert_eq!(history["kind"], "http.request");
            assert_ne!(history["id"], quote["id"]);
            let start = now - 600 * 60_000;
            assert!(history["url"]
                .as_str()
                .unwrap()
                .contains(&format!("startTime={start}")));
            let rows: Vec<_> = (0..96)
                .map(|i| json!([start + i * 60_000, 100, 101, 99, 100]))
                .collect();
            receive(
                &mut c,
                &mut w,
                &json!({"status":200,"outcome":"response",
                "body":json!({"code":0,"data":rows}).to_string()}),
                now + pause,
            )
            .unwrap();
            for chunk in 0..8 {
                let next = request_for(&mut c, &mut w, now + pause).unwrap().unwrap();
                assert_eq!(
                    next["kind"],
                    if chunk == 7 {
                        "runtime.wait"
                    } else {
                        "runtime.yield"
                    }
                );
                if chunk == 7 {
                    assert_eq!(next["milliseconds"], pause);
                }
                receive(&mut c, &mut w, &json!({"id":"chunk"}), now + pause).unwrap();
            }
            assert_eq!(w.page, 96);
            let mut w: Work = serde_json::from_value(serde_json::to_value(w).unwrap()).unwrap();
            let next_page = request_for(&mut c, &mut w, now + 2 * pause)
                .unwrap()
                .unwrap();
            assert_eq!(next_page["method"], "GET");
            assert!(next_page["url"]
                .as_str()
                .unwrap()
                .contains(&format!("startTime={}", start + 96 * 60_000)));
            assert_eq!(w.read_retries, retries);
            assert!(!c.engine.complete);
        }
    }
    #[test]
    fn all_timeframes_refresh_overlapping_tails_before_using_slow_history() {
        for case in ["untouched", "captured", "gap", "corrected_overlap"] {
            let start = 1_800_000_000_000_i64;
            let mut now = start + 360_000;
            let mut c = Checkpoint::default();
            c.engine.settings.timeframes = "all".into();
            let mut w = Work::default();
            let settings = json!(c.engine.settings);
            engine(&mut c, &mut w, "inspect", None, Some(settings), start).unwrap();
            for (i, (tf, span)) in TIMEFRAMES.into_iter().enumerate() {
                let at = start + i as i64 * 30_000;
                let current = at - at % span;
                let first = current - 8 * span;
                let last = current - span;
                let candles: Vec<_> = (first..current)
                    .step_by(span as usize)
                    .map(|t| json!([t, 100, 101, 99, 100]))
                    .collect();
                engine(
                    &mut c,
                    &mut w,
                    "market",
                    Some(json!({"symbol":"BTC-USDT","timeframe":tf,"candles":candles,
                        "current_price":100,"current_candle":[current,100,101,99,100],
                        "history_start_ms":first,"history_end_ms":last,"batch_complete":true})),
                    None,
                    at,
                )
                .unwrap();
            }
            let frame = c
                .engine
                .frames
                .iter_mut()
                .find(|f| f.timeframe == "5m")
                .unwrap();
            frame.buy.push(Level {
                origin: start - 900_000,
                first_known: start - 600_000,
                price: 110.0,
                bottom: 108.0,
                top: 112.0,
                touched: false,
                zone_checked: true,
                consumed: false,
            });
            assert!(c.engine.complete);
            assert!(!market_is_current(&c.engine, now));
            assert!(candidate(&c.engine).is_some());
            // The seeded state represents the six finished history reads.
            w.queue.drain(..TIMEFRAMES.len());

            let mut completed_tails = 0;
            let outcome = loop {
                let request = match request_for(&mut c, &mut w, now) {
                    Ok(Some(request)) => request,
                    Ok(None) => break Ok(()),
                    Err(error) => break Err(error),
                };
                if request["kind"] == "runtime.wait" {
                    now += request["milliseconds"].as_i64().unwrap();
                    continue;
                }
                assert_eq!(request["method"], "GET");
                let query: BTreeMap<_, _> = request["url"]
                    .as_str()
                    .unwrap()
                    .split_once('?')
                    .unwrap()
                    .1
                    .split('&')
                    .map(|part| part.split_once('=').unwrap())
                    .collect();
                let tf = query["interval"];
                let span = duration(tf).unwrap();
                let current = now - now % span;
                let mut t = c
                    .engine
                    .frames
                    .iter()
                    .find(|f| f.timeframe == tf)
                    .unwrap()
                    .last_open
                    .unwrap();
                let first = t;
                assert_eq!(
                    query["limit"].parse::<i64>().unwrap(),
                    (current - first) / span + 1
                );
                let mut rows = Vec::new();
                while t <= current {
                    let high = if tf == "5m"
                        && ((case == "captured" && t == current - span)
                            || (case == "corrected_overlap" && t == first))
                    {
                        108
                    } else {
                        101
                    };
                    if !(tf == "5m" && case == "gap" && t == current - span) {
                        rows.push(json!([t, 100, high, 99, 100]));
                    }
                    t += span;
                }
                let result = receive(
                    &mut c,
                    &mut w,
                    &json!({"outcome":"response","status":200,
                        "body":json!({"code":0,"data":rows}).to_string()}),
                    now,
                );
                if let Err(error) = result {
                    break Err(error);
                }
                completed_tails += 1;
                assert!(completed_tails <= TIMEFRAMES.len());
            };
            match case {
                "gap" => assert!(outcome.unwrap_err().contains("gapped candle tail")),
                "corrected_overlap" => assert!(outcome.unwrap_err().contains("history changed")),
                _ => {
                    outcome.unwrap();
                    assert_eq!(completed_tails, TIMEFRAMES.len());
                    assert!(market_is_current(&c.engine, now));
                    assert_eq!(candidate(&c.engine).is_some(), case == "untouched");
                    let oldest = c
                        .engine
                        .frames
                        .iter()
                        .filter_map(|f| f.checked_at_ms)
                        .min()
                        .unwrap();
                    assert!(market_is_current(&c.engine, oldest + 60_000));
                    assert!(!market_is_current(&c.engine, oldest + 60_001));
                }
            }
            assert!(c.engine.entry.is_none());
            assert!(c.intents.is_empty());
        }
    }

    #[test]
    fn market_http_pages_exclude_end_time_and_keep_strict_gap_checks() {
        let current = 1_800_000_000_000_i64;
        let span = 60_000_i64;
        for count in [600, 24, 3] {
            let start = current - count * span;
            let mut c = Checkpoint::default();
            let mut w = Work {
                job: Some(
                    json!({"kind":"market.candles.read","symbol":"ACH-USDT", "timeframe":"1m",
                    "stage":"history","at":current,"first":start,"last":current-span}),
                ),
                ..Work::default()
            };
            let request = request_for(&mut c, &mut w, current).unwrap().unwrap();
            let query: BTreeMap<_, _> = request["url"]
                .as_str()
                .unwrap()
                .split_once('?')
                .unwrap()
                .1
                .split('&')
                .map(|p| p.split_once('=').unwrap())
                .collect();
            let end = (start + CANDLE_PAGE * span).min(current);
            assert_eq!(query["startTime"], start.to_string());
            assert_eq!(query["endTime"], end.to_string());
            let pending = serde_json::to_value(&w).unwrap();
            for gapped in [false, true] {
                let mut w: Work = serde_json::from_value(pending.clone()).unwrap();
                let mut rows: Vec<_> = (start..end)
                    .step_by(span as usize)
                    .map(|t| json!([t, 100, 101, 99, 100]))
                    .collect();
                if gapped {
                    rows.remove(0);
                }
                let mut result = receive(
                    &mut c,
                    &mut w,
                    &json!({"outcome":"response","status":200,
                    "body":json!({"code":0,"data":rows}).to_string()}),
                    current,
                );
                if gapped {
                    // A short leading page is not accepted without service
                    // evidence that the contract did not exist before it.
                    assert!(w.rows.is_empty());
                    result = receive(
                        &mut c,
                        &mut w,
                        &json!({"outcome":"response","status":200,
                        "body":json!({"code":0,"data":[{"symbol":"ACH-USDT","launchTime":start-span}]}).to_string()}),
                        current,
                    );
                }
                assert_eq!(result.is_ok(), !gapped);
                if !gapped {
                    assert_eq!(w.rows.len(), count.min(CANDLE_PAGE) as usize);
                    assert!(w.rows.iter().all(|r| r[0].as_i64().unwrap() < current));
                }
            }
        }
    }
    #[test]
    fn recently_listed_contract_history_is_reread_from_verified_launch_after_restart() {
        let now = 1_800_000_000_000_i64;
        let span = 86_400_000;
        let current = now - now % span;
        let first = current - 600 * span;
        // Empty first page, or a listing inside the first page.
        for age in [458, 550] {
            let listed = current - age * span;
            let mut c = Checkpoint::default();
            let original = serde_json::to_value(&c).unwrap();
            let mut w = Work {
                job: Some(json!({"kind":"market.candles.read","symbol":"MNT-USDT",
                    "timeframe":"1d","stage":"history","at":now,"first":first,"last":current-span})),
                ..Work::default()
            };
            let leading: Vec<_> = (listed..first + CANDLE_PAGE * span)
                .step_by(span as usize)
                .map(|t| json!([t, 100, 101, 99, 100]))
                .collect();
            receive(
                &mut c,
                &mut w,
                &json!({"outcome":"response","status":200,
                "body":json!({"code":0,"data":leading}).to_string()}),
                now,
            )
            .unwrap();
            assert!(w.rows.is_empty());
            // No persistent service metadata or alternate owner is needed.
            let mut w: Work = serde_json::from_value(serde_json::to_value(w).unwrap()).unwrap();
            assert_eq!(
                request_for(&mut c, &mut w, now).unwrap().unwrap()["kind"],
                "runtime.wait"
            );
            let contract = request_for(&mut c, &mut w, now).unwrap().unwrap();
            assert!(contract["url"].as_str().unwrap().contains(CONTRACT));
            assert_eq!(contract["method"], "GET");
            assert!(contract["credential"].is_null());
            receive(&mut c,&mut w,&json!({"outcome":"response","status":200,
                "body":json!({"code":0,"data":[{"symbol":"MNT-USDT","launchTime":listed+span/6}]}).to_string()}),now).unwrap();
            assert_eq!(
                request_for(&mut c, &mut w, now).unwrap().unwrap()["kind"],
                "runtime.wait"
            );
            let history = request_for(&mut c, &mut w, now).unwrap().unwrap();
            assert!(history["url"]
                .as_str()
                .unwrap()
                .contains(&format!("startTime={listed}")));
            let rows: Vec<_> = (0..CANDLE_PAGE)
                .map(|i| json!([listed + i * span, 100, 101, 99, 100]))
                .collect();
            for missing in [0, 12] {
                let mut incomplete = rows.clone();
                incomplete.remove(missing);
                let mut resumed: Work =
                    serde_json::from_value(serde_json::to_value(&w).unwrap()).unwrap();
                assert!(receive(
                    &mut c,
                    &mut resumed,
                    &json!({"outcome":"response","status":200,
                    "body":json!({"code":0,"data":incomplete}).to_string()}),
                    now
                )
                .is_err());
            }
            receive(
                &mut c,
                &mut w,
                &json!({"outcome":"response","status":200,
                "body":json!({"code":0,"data":rows}).to_string()}),
                now,
            )
            .unwrap();
            assert_eq!(w.rows.len(), CANDLE_PAGE as usize);
            assert_eq!(w.page, CANDLE_PAGE as usize);
            assert_eq!(serde_json::to_value(c).unwrap(), original);
            assert!(w.job.as_ref().unwrap()["launch_checked"] == true);
            // The next short page is a gap, never another trimming attempt.
            let mut job = w.job.take().unwrap();
            job["stage"] = json!("history");
            w.job = Some(job);
            assert!(receive(
                &mut Checkpoint::default(),
                &mut w,
                &json!({"outcome":"response","status":200,
                "body":"{\"code\":0,\"data\":[]}"}),
                now
            )
            .is_err());
        }
    }
    #[test]
    fn absent_foreign_ambiguous_or_unhelpful_listing_evidence_cannot_trim_history() {
        let now = 1_800_000_000_000_i64;
        let span = 86_400_000;
        let current = now - now % span;
        let first = current - 600 * span;
        for data in [
            json!([]),
            json!([{"symbol":"OTHER-USDT","launchTime":first+span}]),
            json!([{"symbol":"MNT-USDT"}]),
            json!([{"symbol":"MNT-USDT","launchTime":now+1}]),
            json!([{"symbol":"MNT-USDT","launchTime":first-span}]),
            json!([{"symbol":"MNT-USDT","launchTime":current}]),
            json!([{"symbol":"MNT-USDT","launchTime":first+span},{"symbol":"MNT-USDT","launchTime":first+span}]),
        ] {
            let mut c = Checkpoint::default();
            let mut w = Work {
                job: Some(json!({"kind":"market.candles.read","symbol":"MNT-USDT",
                "timeframe":"1d","stage":"history_contract","at":now,"first":first,
                "last":current-span,"launch_checked":true})),
                ..Work::default()
            };
            assert!(receive(
                &mut c,
                &mut w,
                &json!({"outcome":"response","status":200,
                "body":json!({"code":0,"data":data}).to_string()}),
                now
            )
            .is_err());
            assert!(w.rows.is_empty());
        }
    }
    #[test]
    fn exported_api_has_only_common_operations_and_an_opaque_checkpoint() {
        let out = invoke("open", Value::Null, Value::Null, Value::Null, 100_000_000);
        assert_eq!(out["status"], "executed", "{out}");
        assert!(out["result"]["requests"].as_array().unwrap().is_empty());
        let view = &out["result"]["view"];
        assert_eq!(view["actions"][0]["host"], "workspace.authorize");
        assert_eq!(out["result"]["state"]["version"], 2);
        let old: Value =
            serde_json::from_slice(&evaluate_json(br#"{"schema_version":1}"#)).unwrap();
        assert_eq!(old["status"], "rejected");
        let old_state = invoke(
            "open",
            serde_json::to_value(State::new(Settings::default())).unwrap(),
            Value::Null,
            Value::Null,
            100_000_000,
        );
        assert_eq!(old_state["status"], "rejected");
        assert!(old_state["error_message"]
            .as_str()
            .unwrap()
            .contains("not migrated"));
    }

    #[test]
    fn initial_open_exposes_controls_before_recovery_requests() {
        let mut cases = Vec::new();
        for reason in ["TP", "SL"] {
            for side in ["long", "short"] {
                let (c, _) = trade_result_fixture(reason, side, |_, _| {}).unwrap();
                cases.push((format!("{reason}/{side}"), c));
            }
        }
        let mut switched = managed("open", 0.0);
        let mut settings = switched.engine.settings.clone();
        settings.symbol = "MNT-USDT".into();
        switched.engine.select_instrument(settings).unwrap();
        cases.push(("account symbol recovery".into(), switched));
        for (case, c) in cases {
            let mut expected = vec![
                ("symbol", json!(c.engine.settings.symbol)),
                ("entry_margin", json!(c.engine.settings.entry_margin)),
            ];
            if !cfg!(feature = "live-first-sweep-v2-entry-only") {
                expected.push(("stop_percent", json!(c.engine.settings.stop_percent)));
            }
            if !cfg!(feature = "live-first-sweep") {
                expected.push(("timeframes", json!(c.engine.settings.timeframes)));
            }
            let saved = serde_json::to_value(c).unwrap();
            let out = invoke(
                "open",
                saved.clone(),
                Value::Null,
                Value::Null,
                1_793_916_970_002,
            );
            assert_eq!(out["status"], "executed", "{case}: {out}");
            let result = &out["result"];
            let requests = result["requests"].as_array().unwrap();
            assert!(!requests.is_empty(), "{case}: expected recovery reads");
            assert!(requests.iter().all(|r| r["method"] == "GET"));
            assert_eq!(result["state"], saved);
            let view = &result["view"];
            for (field, value) in expected {
                let shown = view["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|f| f["id"] == field)
                    .unwrap_or_else(|| panic!("{case}: missing setting {field}"));
                assert_eq!(shown["value"], value);
            }
            assert!(view["actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["host"] == "workspace.start"));
        }
    }

    // The historical Start accepted a 1m configuration and could switch
    // instruments without fresh account evidence.
    #[cfg(not(feature = "live-sweep"))]
    #[test]
    fn explicit_start_replaces_open_partial_filled_and_unknown_assignments_without_effects() {
        for (status, filled) in [
            ("unknown", 0.0),
            ("open", 0.0),
            ("partial", 0.5),
            ("filled", 1.0),
        ] {
            for symbol in ["BTC-USDT", "MNT-USDT"] {
                for changed in [false, true] {
                    let mut c = managed(status, filled);
                    if filled > 0.0 {
                        c = observe(
                            c,
                            if filled == 1.0 {
                                "FILLED"
                            } else {
                                "PARTIALLY_FILLED"
                            },
                            filled,
                            true,
                            false,
                            100_000_000,
                        );
                        let plan = e(&c)["entry"]["plan"].clone();
                        let quantity = c
                            .engine
                            .entry
                            .as_ref()
                            .unwrap()
                            .position
                            .as_ref()
                            .unwrap()
                            .quantity;
                        c.engine.entry.as_mut().unwrap().profit_exit = Some(serde_json::from_value(json!({
                            "plan":{"entry_plan":plan,"position_id":"456","quantity":quantity,"average_price":96.5,
                                "price":105.0,"prepared_at_ms":100_000_000,"expires_at_ms":100_060_000},
                            "attempted":true,"evidence":null
                        })).unwrap());
                    }
                    let plan = e(&c)["entry"]["plan"].clone();
                    let identity = entry_id(&plan);
                    c.intents.insert(identity, "order.entry.place".into());
                    c.intents
                        .insert("d".repeat(64), "position.exit.place".into());
                    c.new_entries = false;
                    let saved = serde_json::to_value(&c).unwrap();
                    let previous = invoke(
                        "present",
                        saved.clone(),
                        Value::Null,
                        Value::Null,
                        100_000_000,
                    );
                    let mut settings = serde_json::to_value(&c.engine.settings).unwrap();
                    settings["symbol"] = json!(symbol);
                    if changed {
                        settings["entry_margin"] = json!(2.0);
                        settings["stop_percent"] = json!(15.0);
                        settings["timeframes"] = json!("1m");
                        settings["detection_length"] = json!(7);
                    }
                    let raw = json!({"api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
                        "action":"start","state":saved,"settings":settings,"observed_at_ms":100_000_001,"execution":{"running":true,"preparing_start":true}});
                    let out: Value =
                        serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&raw).unwrap()))
                            .unwrap();
                    assert_eq!(
                        out["status"], "executed",
                        "{status}, {symbol}, {changed}: {out}"
                    );
                    let next = &out["result"]["state"];
                    assert_eq!(next["engine"]["settings"], settings);
                    assert!(
                        next["engine"]["entry"].is_null(),
                        "Ended assignment remained active: {out}"
                    );
                    assert!(next["engine"]["parked"].is_null());
                    assert_eq!(next["intents"], raw["state"]["intents"]);
                    assert_eq!(next["engine"]["account"], raw["state"]["engine"]["account"]);
                    assert_eq!(next["new_entries"], true);
                    assert_eq!(
                        out["result"]["view"]["schedule"],
                        previous["result"]["view"]["schedule"]
                    );
                    for field in out["result"]["view"]["fields"].as_array().unwrap() {
                        let id = field["id"].as_str().unwrap();
                        let expected = if id == "timeframes" && settings[id].is_null() {
                            json!("all")
                        } else {
                            settings[id].clone()
                        };
                        assert_eq!(field["value"], expected);
                    }
                    assert!(out["result"]["requests"].as_array().unwrap().is_empty());
                    let mut started: Checkpoint = serde_json::from_value(next.clone()).unwrap();
                    let mut wake = Work {
                        running: true,
                        ..Work::default()
                    };
                    engine(&mut started, &mut wake, "cycle", None, None, 100_000_002).unwrap();
                    assert!(!wake.queue.is_empty());
                    assert!(wake.queue.iter().all(|job| {
                        matches!(
                            job["kind"].as_str(),
                            Some("market.candles.read" | "account.snapshot.read")
                        ) && job["symbol"] == settings["symbol"]
                    }));
                    let mut replay = Work {
                        job: Some(
                            json!({"kind":"entry.dispatch","plan":plan,"hedge":true,"checked_at":100_000_002}),
                        ),
                        ..Work::default()
                    };
                    assert!(request_for(&mut started, &mut replay, 100_000_002).is_err());
                    assert_eq!(
                        serde_json::to_value(&started.intents).unwrap(),
                        next["intents"]
                    );
                    let reopened =
                        invoke("open", next.clone(), Value::Null, Value::Null, 100_000_002);
                    assert_eq!(reopened["status"], "executed", "{reopened}");
                    assert!(reopened["result"]["state"]["engine"]["entry"].is_null());
                    assert_eq!(reopened["result"]["state"]["intents"], next["intents"]);
                    assert!(reopened["result"]["requests"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|r| r["method"] == "GET"));
                }
            }
        }
    }

    #[test]
    fn late_mutation_result_requires_the_same_process_and_assignment() {
        let mut checkpoint = managed("partial", 0.5);
        let generation = "a".repeat(64);
        checkpoint.runner_generation = Some(generation.clone());
        checkpoint.assignment_revision = 1;
        let saved = json!(checkpoint);
        let request = json!({
            "api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
            "action":"service_result","state":saved,"observed_at_ms":100_000_001,
            "context":Work {
                runner_generation:Some(generation.clone()),
                assignment_revision:1,
                job:Some(json!({"stage":"mutation","kind":"order.entry.cancel"})),
                ..Work::default()
            },
            "result":{"outcome":"ok","status":200}
        });
        let evaluate = |request: &Value| -> Value {
            serde_json::from_slice(&evaluate_json(&serde_json::to_vec(request).unwrap())).unwrap()
        };
        let mut start = request.clone();
        start["action"] = json!(if cfg!(feature = "live-first-sweep") {
            "start_first_sweep"
        } else {
            "start"
        });
        if SWEEP_EXECUTION {
            let mut settings = checkpoint.engine.settings.clone();
            settings.timeframes = "5m".into();
            start["settings"] = json!(settings);
        }
        start["execution"] = json!({
            "running":true,"runner_generation":generation,"preparing_start":true
        });
        let started = evaluate(&start);
        assert_eq!(started["status"], "executed", "{started}");
        let new_assignment = &started["result"]["state"];
        if cfg!(feature = "live-first-sweep") {
            assert_eq!(new_assignment["first_sweep"]["generation"], generation);
        } else {
            assert_eq!(new_assignment["runner_generation"], generation);
        }
        assert_eq!(new_assignment["assignment_revision"], 2);
        assert!(new_assignment["engine"]["entry"].is_null());
        assert_eq!(new_assignment["manual_orders"][0]["order_id"], "123");
        assert_eq!(started["result"]["requests"], json!([]));

        for (state, runner) in [
            (&saved, Value::Null),
            (&saved, json!("invalid")),
            (&saved, json!("b".repeat(64))),
            (new_assignment, json!(generation)),
        ] {
            let mut late = request.clone();
            late["state"] = state.clone();
            late["execution"] = json!({"running":true,"runner_generation":runner});
            let rejected = evaluate(&late);
            assert_eq!(rejected["status"], "rejected", "{rejected}");
            assert_eq!(
                rejected["error_message"],
                "The result belongs to a previous or unauthorized runner assignment"
            );
            assert!(rejected["result"].is_null());
        }
    }

    #[cfg(not(feature = "live-sweep"))]
    #[test]
    fn explicit_start_does_not_reactivate_a_previous_instrument_assignment() {
        let mut c = managed("open", 0.0);
        let mut original = serde_json::to_value(&c.engine.settings).unwrap();
        original["timeframes"] = json!("1m");
        let mut selected = c.engine.settings.clone();
        selected.symbol = "MNT-USDT".into();
        c.engine.select_instrument(selected).unwrap();
        assert_eq!(c.engine.parked.len(), 1);
        let raw = json!({"api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
            "action":"start","state":c,"settings":original,"observed_at_ms":100_000_001,"execution":{"running":true,"preparing_start":true}});
        let out: Value =
            serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&raw).unwrap())).unwrap();
        assert_eq!(out["status"], "executed", "{out}");
        let next = &out["result"]["state"];
        assert_eq!(next["engine"]["settings"]["symbol"], original["symbol"]);
        assert_eq!(next["engine"]["settings"]["timeframes"], "1m");
        assert_eq!(next["new_entries"], true);
        assert!(next["engine"]["entry"].is_null());
        assert!(next["engine"]["parked"].is_null());
        assert!(out["result"]["requests"].as_array().unwrap().is_empty());
    }

    #[cfg(feature = "live-first-sweep")]
    #[test]
    fn first_sweep_upgrade_preserves_unknown_legacy_delivery() {
        let c = managed("unknown", 0.0);
        let generation = "a".repeat(64);
        let mut start = json!({
            "api_version":2, "schema_version":1, "plugin_id":PLUGIN_ID,
            "host_method":"workspace", "action":first_sweep_runner::START,
            "state":c, "observed_at_ms":100_000_001,
            "execution":{"preparing_start":true, "runner_generation":generation},
        });
        let call = |input: &Value| -> Value {
            serde_json::from_slice(&evaluate_json(&serde_json::to_vec(input).unwrap())).unwrap()
        };
        let accepted = call(&start);
        assert_eq!(accepted["status"], "executed", "{accepted}");
        let next = &accepted["result"]["state"];
        assert!(next["engine"]["entry"].is_null());
        assert_eq!(next["blocked_symbols"], json!(["BTC-USDT"]));
        assert_eq!(next["manual_orders"][0]["client_id"], "b".repeat(40));
        assert_eq!(next["manual_orders"][0]["delivery_unknown"], true);
        assert_eq!(accepted["result"]["requests"], json!([]));

        start["settings"] = json!({
            "symbol": "BTC-USDT",
            "entry_mode": "One limit",
            "zone_timeframe": "1d"
        });
        let submitted = call(&start);
        assert_eq!(submitted["status"], "executed", "{submitted}");
        let settings = &submitted["result"]["state"]["engine"]["settings"];
        assert_eq!(settings["entry_mode"], "One limit");
        assert_eq!(settings["zone_timeframe"], "1d");
        assert_eq!(settings["margin"], json!(c.engine.settings.margin));
        assert!(submitted["result"]["requests"]
            .as_array()
            .unwrap()
            .is_empty());

        start["settings"] = json!({
            "symbol": "MNT-USDT",
            "entry_mode": "One limit",
            "zone_timeframe": "1d",
            "entry_margin": 1.0,
        });
        let prepared = call(&start);
        assert_eq!(prepared["status"], "executed", "{prepared}");
        let next = &prepared["result"]["state"];
        assert_eq!(prepared["result"]["requests"], json!([]));
        for (field, value) in start["settings"].as_object().unwrap() {
            assert_eq!(&next["engine"]["settings"][field], value);
        }
        assert_eq!(next["engine"]["account"]["symbol"], "BTC-USDT");
        assert_eq!(next["blocked_symbols"], json!(["BTC-USDT"]));

        start["action"] = json!("first_sweep_cycle");
        start["state"] = next.clone();
        start["execution"] = json!({
            "enabled":true, "running":true, "runner_generation":generation,
            "scope":prepared["result"]["view"]["schedule"],
        });
        let first = call(&start);
        assert_eq!(first["status"], "executed", "{first}");
        let request = &first["result"]["requests"][0];
        assert_eq!(request["method"], "GET");
        assert!(request["credential"].is_null());
        assert!(request["url"]
            .as_str()
            .unwrap()
            .contains("quote/contracts?symbol=MNT-USDT"));
        let receipt = json!({
            "id": request["id"],
            "outcome": "response",
            "status": 200,
            "body": json!({"code":0,"data":[{
                "symbol":"MNT-USDT","pricePrecision":3,"quantityPrecision":0,
                "tradeMinQuantity":1,"tradeMinUSDT":2,"status":1,"apiStateOpen":"true"
            }]})
            .to_string()
        });
        let mut delivery = start.clone();
        delivery["action"] = json!("first_sweep_result");
        delivery["state"] = first["result"]["state"].clone();
        delivery["context"] = first["result"]["context"].clone();
        delivery["result"] = receipt;
        let mut unauthorized = delivery.clone();
        unauthorized["execution"]["running"] = json!(false);
        assert_eq!(call(&unauthorized)["status"], "rejected");

        let mut unavailable = delivery.clone();
        unavailable["result"]["body"] = json!(r#"{"code":0,"data":[]}"#);
        let blocked = call(&unavailable);
        assert_eq!(blocked["status"], "executed", "{blocked}");
        assert_eq!(blocked["result"]["requests"], json!([]));
        assert_eq!(
            blocked["result"]["state"]["engine"]["account"]["symbol"],
            "BTC-USDT"
        );
        assert!(blocked["result"]["view"]["message"]
            .as_str()
            .unwrap()
            .contains("Instrument unavailable"));
        let mut retry = start.clone();
        retry["state"] = blocked["result"]["state"].clone();
        assert_eq!(call(&retry)["result"]["requests"][0]["url"], request["url"]);

        let activated = call(&delivery);
        assert_eq!(activated["status"], "executed", "{activated}");
        let active_state = &activated["result"]["state"];
        assert_eq!(
            active_state["engine"]["settings"],
            next["engine"]["settings"]
        );
        assert_eq!(
            active_state["engine"]["account"]["symbol"], "MNT-USDT",
            "{activated}"
        );
        assert_eq!(active_state["engine"]["account"]["price_precision"], 3);
        assert_eq!(active_state["blocked_symbols"], json!(["BTC-USDT"]));
        assert_eq!(active_state["new_entries"], true);
        assert!(activated["result"]["requests"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn public_trading_uses_one_start_stop_workflow_and_keeps_manual_commands_private() {
        let now = 100_000_001;
        let start = if cfg!(feature = "live-first-sweep") {
            "start_first_sweep"
        } else {
            "start"
        };
        let mut c = managed("open", 0.0);
        let saved = serde_json::to_value(&c).unwrap();
        let view = presentation(
            &mut c,
            &mut Work {
                running: true,
                ..Work::default()
            },
            now,
        )
        .unwrap();
        let ids: Vec<_> = view["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [start, "stop", "refresh_order", "list_orders"]);
        assert_eq!(view["actions"][0]["host"], "workspace.start");
        assert_eq!(view["actions"][1]["settings"], false);
        assert_eq!(serde_json::to_value(&c).unwrap(), saved);
        for action in ["prepare_entry", "place_entry", "place_exit", "cancel_entry"] {
            let output = invoke(action, saved.clone(), Value::Null, Value::Null, now);
            assert_eq!(output["status"], "rejected");
            assert!(output["result"].is_null());
        }
        let stopped = invoke("stop", saved.clone(), Value::Null, Value::Null, now);
        assert_eq!(stopped["status"], "executed", "{stopped}");
        assert_eq!(stopped["result"]["state"]["engine"], saved["engine"]);
        assert_eq!(stopped["result"]["state"]["new_entries"], false);
        assert!(stopped["result"]["requests"].as_array().unwrap().is_empty());
        let reopened = invoke(
            "present",
            stopped["result"]["state"].clone(),
            Value::Null,
            Value::Null,
            now + 1,
        );
        assert_eq!(reopened["result"]["view"]["actions"][0]["id"], start);
        assert_eq!(
            reopened["result"]["view"]["actions"][0]["host"],
            "workspace.start"
        );
    }

    #[test]
    fn market_preview_is_public_and_available_only_when_the_cycle_is_idle() {
        let mut c = managed("open", 0.0);
        c.engine.entry = None;
        let mut settings = json!(c.engine.settings);
        let symbol = c.engine.settings.symbol.clone();
        settings["timeframes"] = json!("5m");
        c.last_trade = Some(json!({
            "account_id": c.engine.account.as_ref().unwrap().account_id,
            "symbol": symbol,
        }));
        let mut preview_state = serde_json::from_value(json!(c)).unwrap();
        let mut preview_work = Work::default();
        engine(
            &mut preview_state,
            &mut preview_work,
            "inspect",
            None,
            Some(settings.clone()),
            100_000_001,
        )
        .unwrap();
        assert!(!preview_work.queue.is_empty());
        assert!(preview_work
            .queue
            .iter()
            .all(|job| job["kind"] == "market.candles.read"));
        c.runner_generation = Some("a".repeat(64));
        for (running, new_entries) in [(false, true), (true, true), (true, false)] {
            c.new_entries = new_entries;
            let view = presentation(
                &mut c,
                &mut Work {
                    running,
                    ..Work::default()
                },
                100_000_001,
            )
            .unwrap();
            let preview = view["actions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|action| action["id"] == "inspect");
            if running || SWEEP_EXECUTION {
                assert!(preview.is_none());
            } else {
                let preview = preview.unwrap();
                assert_eq!(preview["settings"], true);
                assert_eq!(preview["public_access"], market_access());
            }
            let raw = json!({
                "api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
                "action":"inspect","state":c,"settings":settings,"observed_at_ms":100_000_001,
                "execution":{"running":running,"runner_generation":"a".repeat(64)}
            });
            let result: Value =
                serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&raw).unwrap())).unwrap();
            if running || SWEEP_EXECUTION {
                assert_eq!(result["status"], "rejected", "{result}");
                assert!(result["result"].is_null());
            } else {
                assert_eq!(result["status"], "executed", "{result}");
                let request = &result["result"]["requests"][0];
                assert_eq!(request["method"], "GET");
                assert!(request["credential"].is_null());
                let url = request["url"].as_str().unwrap();
                assert!(url.starts_with(&format!("{ORIGIN}{CANDLES}?")));
                assert!(url.contains(&format!("symbol={symbol}")) && url.contains("interval=5m"));
            }
        }
    }

    #[test]
    fn current_assignment_reads_ignore_the_next_start_settings() {
        let now = 100_000_001;
        for action in ["refresh_order", "list_orders", "connect"] {
            let c = managed("open", 0.0);
            let committed = serde_json::to_value(&c.engine.settings).unwrap();
            let mut edited = committed.clone();
            edited["timeframes"] = json!("5m");
            edited["entry_margin"] = json!(2.5);
            let raw = json!({
                "api_version":2,"schema_version":1,"plugin_id":PLUGIN_ID,"host_method":"workspace",
                "action":action,"state":c,"settings":edited,"observed_at_ms":now,"execution":{"running":true}
            });
            let result: Value =
                serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&raw).unwrap())).unwrap();
            assert_eq!(result["status"], "executed", "{result}");
            assert_eq!(result["result"]["state"]["engine"]["settings"], committed);
            let requests = result["result"]["requests"].as_array().unwrap();
            assert!(requests
                .iter()
                .all(|r| r["kind"] != "http.request" || r["method"] == "GET"));
        }
    }

    #[test]
    fn timeframe_chooser_uses_the_existing_choice_contract_without_reading_private_state() {
        let private =
            json!({"different_package_schema":"keep unchanged","pending":"not ours to interpret"});
        let output = invoke(
            "timeframes",
            private.clone(),
            Value::Null,
            Value::Null,
            100_000_001,
        );
        assert_eq!(output["status"], "executed", "{output}");
        assert_eq!(output["result"]["state"], private);
        let expected = if SWEEP_EXECUTION {
            json!(["5m", "15m", "30m"])
        } else {
            json!(["all", "5m", "1m"])
        };
        assert_eq!(output["result"]["view"]["options"], expected);
        for key in ["title", "message", "details"] {
            assert!(output["result"]["view"][key].is_string(), "{key}");
        }
        assert!(output["result"]["requests"].as_array().unwrap().is_empty());
        for key in ["fields", "actions", "columns", "rows"] {
            assert!(output["result"]["view"][key].is_array());
        }
        let view = invoke(
            "present",
            Value::Null,
            Value::Null,
            Value::Null,
            100_000_001,
        );
        let timeframe = view["result"]["view"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "timeframes");
        if cfg!(feature = "live-first-sweep") {
            assert!(timeframe.is_none());
        } else {
            let field = timeframe.unwrap();
            assert_eq!(field["type"], "choice");
            assert_eq!(field["source"]["action"], "timeframes");
            assert_ne!(field["advanced"], true);
        }
    }

    #[test]
    fn raw_service_lifecycle_ignores_manual_orders_but_keeps_partial_exposure() {
        let c = managed("partial", 0.5);
        let c = observe(c, "PARTIALLY_FILLED", 0.5, true, true, 100_000_000);
        assert_eq!(
            number(&e(&c)["entry"]["evidence"]["filled_quantity"]).unwrap(),
            number(&e(&c)["entry"]["plan"]["quantity"]).unwrap() / 2.0
        );
        assert_eq!(e(&c)["entry"]["position"]["position_id"], "456");
        let c = managed("filled", 1.0);
        let c = observe(c, "FILLED", 1.0, false, true, 100_000_000);
        assert!(e(&c)["entry"].is_object());
        let c: Checkpoint = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        let c = observe(c, "FILLED", 1.0, false, true, 100_000_001);
        assert!(e(&c)["entry"].is_null());
    }
    #[test]
    fn cancelled_unfilled_entry_retires_without_adopting_an_owner_order() {
        let c = observe(
            managed("open", 0.0),
            "CANCELED",
            0.0,
            false,
            true,
            100_000_000,
        );
        assert!(e(&c)["entry"].is_null());
    }
    #[test]
    fn uncertain_dispatch_identity_survives_restart_and_blocks_a_second_send() {
        let mut c = managed("open", 0.0);
        let plan = e(&c)["entry"]["plan"].clone();
        let intent = entry_id(&plan);
        c.intents.insert(intent.clone(), "order.entry.place".into());
        let saved = serde_json::to_value(&c).unwrap();
        let reopened = invoke("open", saved.clone(), Value::Null, Value::Null, 100_000_001);
        assert!(reopened["result"]["requests"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(reopened["result"]["state"]["intents"], saved["intents"]);
        let mut w = Work {
            job: Some(
                json!({"kind":"entry.dispatch","plan":plan,"hedge":true,"checked_at":100_000_001}),
            ),
            ..Work::default()
        };
        assert!(request_for(&mut c, &mut w, 100_000_001).is_err());
        assert_eq!(c.intents.len(), 1);
    }
    #[test]
    fn restart_before_dispatch_checkpoint_recovers_as_not_sent_but_keeps_uncertain_delivery() {
        for dispatched in [false, true] {
            let mut c = managed("open", 0.0);
            c.engine.entry.as_mut().unwrap().evidence = None;
            c.runner_generation = Some("a".repeat(64));
            let plan = e(&c)["entry"]["plan"].clone();
            if dispatched {
                c.intents
                    .insert(entry_id(&plan), "order.entry.place".into());
            }
            let reopened = invoke(
                "open",
                serde_json::to_value(&c).unwrap(),
                Value::Null,
                Value::Null,
                100_000_001,
            );
            assert_eq!(reopened["status"], "executed");
            let receipt = &reopened["result"]["state"]["engine"]["entry"]["evidence"];
            if dispatched || SWEEP_EXECUTION {
                assert!(receipt.is_null());
            } else {
                assert_eq!(receipt["status"], "not_sent");
            }
            assert!(reopened["result"]["requests"]
                .as_array()
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn one_unknown_mutation_is_checkpointed_then_only_queried_after_restart() {
        let now = 100_000_001;
        let mut c = managed("open", 0.0);
        c.engine.entry.as_mut().unwrap().evidence = None;
        let plan = e(&c)["entry"]["plan"].clone();
        let mut w = Work {
            job: Some(json!({"kind":"entry.dispatch","plan":plan,"hedge":false,"checked_at":now})),
            ..Work::default()
        };
        if SWEEP_EXECUTION {
            assert!(request_for(&mut c, &mut w, now).is_err());
            assert!(c.intents.is_empty());
            return;
        }
        let send = request_for(&mut c, &mut w, now).unwrap().unwrap();
        assert_eq!(send["method"], "POST");
        assert!(send["url"].as_str().unwrap().contains("stopLoss="));
        assert!(send["url"].as_str().unwrap().contains("positionSide=BOTH"));
        assert_eq!(c.intents.len(), 1);
        receive(&mut c, &mut w, &json!({"outcome":"unknown"}), now).unwrap();
        let query = request_for(&mut c, &mut w, now).unwrap().unwrap();
        assert_eq!(query["method"], "GET");
        assert!(receive(
            &mut c,
            &mut w,
            &json!({"outcome":"response","status":200,"body":"{\"code\":100004}"}),
            now
        )
        .is_err());
        proven_preflight_failure(&mut c, &mut w, now).unwrap();
        assert!(e(&c)["entry"]["evidence"].is_null());
        let reopened = invoke(
            "open",
            serde_json::to_value(&c).unwrap(),
            Value::Null,
            Value::Null,
            now + 1,
        );
        assert_eq!(reopened["status"], "executed", "{reopened}");
        assert_eq!(
            reopened["result"]["state"]["intents"],
            serde_json::to_value(c.intents).unwrap()
        );
        assert!(reopened["result"]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["method"] != "POST"));
    }
    #[test]
    fn confirmed_host_non_dispatch_releases_only_the_new_intent() {
        let now = 100_000_001;
        let mut c = managed("open", 0.0);
        c.engine.entry.as_mut().unwrap().evidence = None;
        let mut w = Work {
            job: Some(
                json!({"kind":"entry.dispatch","plan":e(&c)["entry"]["plan"],"hedge":true,"checked_at":now}),
            ),
            ..Work::default()
        };
        if SWEEP_EXECUTION {
            assert!(request_for(&mut c, &mut w, now).is_err());
            assert!(c.intents.is_empty());
            return;
        }
        request_for(&mut c, &mut w, now).unwrap();
        receive(&mut c, &mut w, &json!({"outcome":"not_dispatched"}), now).unwrap();
        assert!(c.intents.is_empty());
        assert_eq!(e(&c)["entry"]["evidence"]["status"], "not_sent");
    }
    #[test]
    fn account_mismatch_during_new_preflight_is_proven_not_sent() {
        let now = 100_000_001;
        let mut c = managed("open", 0.0);
        c.engine.entry.as_mut().unwrap().evidence = None;
        let mut w = Work {
            job: Some(json!({"kind":"order.entry.place","plan":e(&c)["entry"]["plan"]})),
            ..Work::default()
        };
        let read = request_for(&mut c, &mut w, now).unwrap().unwrap();
        assert_eq!(read["method"], "GET");
        let out = invoke(
            "service_result",
            serde_json::to_value(c).unwrap(),
            serde_json::to_value(w).unwrap(),
            json!({"outcome":"response","status":200,"body":"{\"code\":0,\"data\":{\"uid\":\"999999999\"}}"}),
            now,
        );
        assert_eq!(out["status"], "executed", "{out}");
        assert_eq!(
            out["result"]["state"]["engine"]["entry"]["evidence"]["status"],
            "not_sent"
        );
        assert!(out["result"]["requests"].as_array().unwrap().is_empty());
        assert!(out["result"]["view"]["message"]
            .as_str()
            .unwrap()
            .contains("exact account"));
    }
    #[test]
    fn malformed_partial_and_foreign_service_results_cannot_become_order_evidence() {
        let c = managed("open", 0.0);
        let j = json!({"plan":e(&c)["entry"]["plan"]});
        for raw in [json!({}), json!({"orderId":"999","symbol":"OTHER-USDT"})] {
            assert!(order(&c, &j, &raw, 100_000_000, false).is_err());
        }
        assert!(service_response(&json!({"outcome":"unknown","body":"{}"})).is_err());
        assert!(bars(&json!([[0, 1, 2]])).is_err());
    }

    fn protected_position() -> PositionObservation {
        PositionObservation {
            position_id: "456".into(),
            side: "long".into(),
            quantity: 1.0,
            average_price: 96.5,
        }
    }

    fn stop() -> Value {
        json!({"symbol":"BTC-USDT","orderId":"789","side":"SELL","positionSide":"LONG",
            "type":"STOP_MARKET","status":"NEW","price":"0","stopPrice":"95.5","workingType":"CONTRACT_PRICE",
            "origQty":"1","executedQty":"0","reduceOnly":true})
    }

    #[test]
    fn stop_observation_distinguishes_quantity_scope_and_trigger_without_effects() {
        let p = protected_position();
        assert!(stop_coverage(&json!([stop()]), &p)
            .unwrap()
            .summary
            .contains("Full observed quantity"));
        let mut partial = stop();
        partial["origQty"] = json!("0.5");
        assert!(stop_coverage(&json!([partial]), &p)
            .unwrap()
            .summary
            .contains("Partial observed quantity"));
        let mut close = stop();
        close["closePosition"] = json!("true");
        close["origQty"] = json!("0.1");
        assert!(stop_coverage(&json!([close]), &p)
            .unwrap()
            .summary
            .contains("Full observed quantity"));
        let mut both = stop();
        both["positionSide"] = json!("BOTH");
        both["reduceOnly"] = json!(false);
        assert!(stop_coverage(&json!([both]), &p)
            .unwrap()
            .summary
            .starts_with("No matching"));
        for (field, value) in [
            ("side", json!("BUY")),
            ("positionSide", json!("SHORT")),
            ("positionId", json!("999")),
            ("type", json!("STOP")),
            ("type", json!("TAKE_PROFIT_MARKET")),
            ("status", json!("CANCELED")),
            ("status", json!("FILLED")),
        ] {
            let mut wrong = stop();
            wrong[field] = value;
            assert!(
                stop_coverage(&json!([wrong]), &p)
                    .unwrap()
                    .summary
                    .starts_with("No matching"),
                "{field}"
            );
        }
        let mut short = protected_position();
        short.side = "short".into();
        let mut short_stop = stop();
        short_stop["side"] = json!("BUY");
        short_stop["positionSide"] = json!("SHORT");
        short_stop["stopPrice"] = json!("98");
        short_stop["workingType"] = json!("MARK_PRICE");
        let text = stop_coverage(&json!([short_stop]), &short).unwrap();
        assert!(
            text.summary.contains("Full observed quantity")
                && text.details.contains("98 (MARK_PRICE)")
        );
        let mut duplicate = stop();
        duplicate["orderId"] = json!("790");
        assert!(stop_coverage(&json!([stop(), duplicate]), &p)
            .unwrap()
            .summary
            .starts_with("Multiple matching"));
        assert!(stop_coverage(&json!([stop(), stop()]), &p).is_err());
        let mut malformed = stop();
        malformed["stopPrice"] = json!("NaN");
        assert!(stop_coverage(&json!([malformed]), &p).is_err());
    }

    #[test]
    fn lifecycle_stop_display_is_transient_and_expires_without_authorizing_a_mutation() {
        let now = 100_000_001;
        let mut c = managed("filled", 1.0);
        let plan = e(&c)["entry"]["plan"].clone();
        let quantity = number(&plan["quantity"]).unwrap();
        let mut p = protected_position();
        p.quantity = quantity;
        let mut current_stop = stop();
        current_stop["origQty"] = json!(quantity);
        let mut w = Work {
            job: Some(
                json!({"kind":"order.snapshot.read","scope":"lifecycle","stage":"open",
            "plan":plan,"positions_observed_at_ms":now}),
            ),
            lifecycle: json!({"account_id":c.engine.account.as_ref().unwrap().account_id,"symbol":"BTC-USDT",
                "entry":c.engine.entry.as_ref().unwrap().evidence,"positions":[p]}),
            ..Work::default()
        };
        receive(
            &mut c,
            &mut w,
            &json!({"outcome":"response","status":200,
            "body":json!({"code":0,"data":{"orders":[current_stop]}}).to_string()}),
            now,
        )
        .unwrap();
        assert!(w.queue.is_empty() && c.intents.is_empty());
        let message = presentation(&mut c, &mut w, now).unwrap()["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            message.contains("Full observed quantity")
                && presentation(&mut c, &mut w, now).unwrap()["details"]
                    .as_str()
                    .unwrap()
                    .contains("order 789"),
            "{message}"
        );
        let state = serde_json::to_value(&c).unwrap();
        assert!(message.contains("beyond the fill-based budget estimate"));
        assert!(!state.to_string().contains("protection") && !state.to_string().contains("789"));
        let resumed: Work = serde_json::from_value(serde_json::to_value(&w).unwrap()).unwrap();
        assert!(resumed.protection.is_some()); // Same action across bounded continuations.
        w.protection.as_mut().unwrap().0.position_id = "999".into();
        assert!(presentation(&mut c, &mut w, now).unwrap()["message"]
            .as_str()
            .unwrap()
            .contains("Stop protection: Unverified"));
        w.protection.as_mut().unwrap().0.position_id = "456".into();
        let mut failed = serde_json::to_value(&w).unwrap();
        failed["job"] =
            json!({"kind":"order.snapshot.read","scope":"lifecycle","stage":"uid","plan":plan});
        let lost = invoke(
            "service_result",
            state.clone(),
            failed,
            json!({"outcome":"unknown"}),
            now,
        );
        assert_eq!(lost["status"], "executed", "{lost}");
        assert!(lost["result"]["view"]["message"]
            .as_str()
            .unwrap()
            .contains("Stop protection: Unverified"));
        assert!(lost["result"]["requests"].as_array().unwrap().is_empty());
        let stale = presentation(&mut c, &mut w, now + 60_001).unwrap();
        assert!(stale["message"]
            .as_str()
            .unwrap()
            .contains("Stop protection: Unverified"));
        let reopened = invoke("present", state, Value::Null, Value::Null, now + 1);
        assert_eq!(reopened["status"], "executed", "{reopened}");
        assert!(reopened["result"]["view"]["message"]
            .as_str()
            .unwrap()
            .contains("Stop protection: Unverified"));
        assert!(reopened["result"]["requests"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn open_orders_keep_their_own_observation_view_beside_a_managed_entry() {
        let mut c = managed("filled", 1.0);
        let account = c.engine.account.as_ref().unwrap().account_id.clone();
        let mut w = Work {
            verified: Some(account),
            job: Some(
                json!({"kind":"order.snapshot.read","scope":"open","stage":"open","symbol":"BTC-USDT"}),
            ),
            ..Work::default()
        };
        receive(&mut c, &mut w, &json!({"outcome":"response","status":200,"body":json!({"code":0,"data":{"orders":[stop()]}}).to_string()}), 100_000_001).unwrap();
        let view = presentation(&mut c, &mut w, 100_000_001).unwrap();
        assert!(view["message"]
            .as_str()
            .unwrap()
            .contains("1 open orders returned"));
        assert_eq!(view["details_title"], "Open orders");
        assert_eq!(view["rows"][0][0], "789");
        assert!(c.intents.is_empty() && w.queue.is_empty());
    }
    #[test]
    fn public_instrument_selection_preserves_opaque_state_and_requires_the_common_ability() {
        let complete_view = |response: &Value| {
            let view = &response["result"]["view"];
            for field in ["title", "message", "details"] {
                assert!(view[field].is_string());
            }
            for field in ["fields", "actions", "columns", "rows"] {
                assert!(view[field].is_array());
            }
        };
        let now = 100_000_001;
        let state = json!({"private_shape":"replacement","unresolved_delivery":"keep"});
        let start = invoke("instruments", state.clone(), Value::Null, Value::Null, now);
        complete_view(&start);
        assert_eq!(start["result"]["state"], state);
        assert_eq!(start["result"]["requests"][0]["kind"], "api.describe");
        let old = invoke(
            "instruments_capabilities",
            state.clone(),
            Value::Null,
            json!({"catalog":{"http.request":{"optional":["max_response_bytes"]}}}),
            now,
        );
        assert_eq!(old["status"], "rejected");
        assert!(old["error_message"]
            .as_str()
            .unwrap()
            .contains("Update Capsule"));
        let available = invoke(
            "instruments_capabilities",
            state.clone(),
            Value::Null,
            json!({"catalog":{"http.request":{"optional":["response_json_paths"],"max_response_json_source_bytes":1048576}}}),
            now,
        );
        assert_eq!(available["result"]["state"], state);
        complete_view(&available);
        let request = &available["result"]["requests"][0];
        assert_eq!(request["method"], "GET");
        assert!(request.get("credential").is_none());
        assert_eq!(
            request["response_json_paths"]["symbols"],
            json!(["data", "*", "symbol"])
        );
        for symbol in ["ACH-USDT", "NEW-USDT"] {
            let result = json!({"outcome":"response","status":200,"json":json!({"code":0,"symbols":[symbol,"BTC-USDT",symbol,"BTC-USDC","invalid-USDT","CLOSED-USDT","INACTIVE-USDT"],"statuses":[1,1,1,1,1,1,25],"open":["true","true","true","true","true","false","true"]})});
            let options = invoke(
                "instruments_result",
                state.clone(),
                Value::Null,
                result,
                now,
            );
            let mut expected = vec![symbol, "BTC-USDT"];
            complete_view(&options);
            expected.sort();
            assert_eq!(options["result"]["view"]["options"], json!(expected));
            assert_eq!(options["result"]["state"], state);
            assert!(options["result"]["requests"].as_array().unwrap().is_empty());
        }
        for result in [
            json!({"outcome":"unknown"}),
            json!({"outcome":"response","status":200,"json":json!({"code":0,"symbols":["BTC-USDT"],"statuses":[],"open":["true"]})}),
            json!({"outcome":"response","status":200,"body":"{bad"}),
            json!({"outcome":"response","status":200,"body":"{\"code\":17,\"symbols\":[\"BTC-USDT\"]}"}),
        ] {
            let failed = invoke(
                "instruments_result",
                state.clone(),
                Value::Null,
                result,
                now,
            );
            assert_eq!(failed["status"], "rejected");
            assert!(failed["result"].is_null());
        }
    }

    #[test]
    fn managed_order_refresh_requires_no_chart_history() {
        let now = 100_000_001;
        let mut c = managed("partial", 0.5);
        c.engine.settings.timeframes = "all".into();
        c.engine.complete = false;
        c.engine.frames.clear();
        let checkpoint = serde_json::to_value(&c).unwrap();
        let reply = invoke("refresh_order", checkpoint, Value::Null, Value::Null, now);
        assert_eq!(reply["status"], "executed");
        assert_eq!(reply["result"]["requests"][0]["method"], "GET");
        assert!(reply["result"]["requests"][0]["url"]
            .as_str()
            .unwrap()
            .contains(UID));
        let queued: Work = serde_json::from_value(reply["result"]["context"].clone()).unwrap();
        assert_eq!(queued.job.unwrap()["kind"], "order.snapshot.read");
        assert!(queued.queue.is_empty());
        // The existing exact-order, position and open-order read reducer
        // proceeds independently of incomplete market evidence.
        let reconciled = observe(c, "PARTIALLY_FILLED", 0.5, true, false, now);
        assert!(!reconciled.engine.complete);
        assert!(reconciled.engine.frames.is_empty());
        let entry = reconciled.engine.entry.unwrap();
        assert!(entry.position.is_some());
        assert_eq!(entry.evidence.unwrap().status, "partial");
        assert!(entry.profit_exit.is_none());
    }
}
