use super::{
    get, market_access, response, to_raw_value, Invocation, PackageEnvelope, PackageOutput,
    INPUT_LIMIT, R,
};
use crate::paper::{
    early_depth::{line_limit, EntryProfile},
    venue_time, CandlePage, Configuration, EntryZone, Review, SIGNAL_TIMEFRAMES, VENUE_CLOCK_URL,
};
use crate::service::{number, runner_generation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

mod entry;
use entry::{Contract, Entry, Leg, Quote};

const ID: &str = "hivra.contract.jack-ventura-paper-early-depth.v1";
const START: &str = "start_early_depth_paper";
const CYCLE: &str = "early_depth_paper_cycle";
const RESULT: &str = "early_depth_paper_result";
const TIMEFRAMES: &str = "early_depth_timeframes";
const CLOSE_GRACE_MS: i64 = 15_000;

#[derive(Deserialize, Serialize)]
struct Selection {
    market: Configuration,
    notional: f64,
}

impl Default for Selection {
    fn default() -> Self {
        Self {
            market: Configuration::default(),
            notional: 30.0,
        }
    }
}

impl Selection {
    fn read(value: &Value, previous: &Self) -> R<Self> {
        let market = &previous.market;
        let read_number = |key, fallback| {
            if value[key].is_null() {
                Ok(fallback)
            } else {
                number(&value[key])
            }
        };
        let detection_length = read_number("detection_length", market.detection_length as f64)?;
        let notional = read_number("notional", previous.notional)?;
        if detection_length.fract() != 0.0 || !(0.01..=100_000.0).contains(&notional) {
            return Err("Check detection length and total simulated notional".into());
        }
        Ok(Self {
            market: Configuration {
                symbol: value["symbol"]
                    .as_str()
                    .unwrap_or(&market.symbol)
                    .trim()
                    .to_ascii_uppercase(),
                signal_timeframe: value["timeframe"]
                    .as_str()
                    .unwrap_or(&market.signal_timeframe)
                    .into(),
                detection_length: detection_length as usize,
                margin: read_number("margin", market.margin)?,
                ..Configuration::default()
            },
            notional,
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Draft {
    zone: EntryZone,
    first: Leg,
    profile: Option<EntryProfile>,
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    settings: Selection,
    generation: Option<String>,
    revision: u64,
    prepared: bool,
    review: Option<Review>,
    contract: Option<Contract>,
    draft: Option<Draft>,
    entry: Option<Entry>,
    previous: Option<Entry>,
    note: String,
}

impl State {
    fn start(&mut self, settings: Selection, generation: &str) -> R<()> {
        let review = Review::for_paper_entry(settings.market.clone())?;
        self.retire();
        self.settings = settings;
        self.generation = Some(generation.into());
        self.prepared = true;
        self.review = Some(review);
        self.contract = None;
        self.note = "Loading closed candles for the selected timeframe".into();
        Ok(())
    }

    fn retire(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.previous = Some(entry);
        }
        self.draft = None;
        self.revision += 1;
    }

    fn accept_cycle(&mut self, generation: &str) -> bool {
        if self.prepared {
            self.generation = Some(generation.into());
            self.prepared = false;
        } else if self.generation.as_deref() != Some(generation) {
            self.retire();
            self.review = None;
            self.note =
                "Simulation paused after runner change. Stop and start a fresh review.".into();
        }
        self.review.is_some()
    }

    fn review(&self) -> R<&Review> {
        self.review
            .as_ref()
            .ok_or("Start a local Paper simulation first".into())
    }

    fn prepare_zone(&mut self, quote: Quote, clock: i64, contract: Contract) -> R<()> {
        let timeframe = &self.settings.market.signal_timeframe;
        let choice = self
            .review()?
            .entry_zones_for(timeframe, clock)
            .into_iter()
            .filter_map(|zone| {
                let price = line_limit(&zone, contract.price_dp)?;
                (quote.at >= zone.known_ms && quote.passive(zone.buy, price))
                    .then_some((zone, price))
            })
            .min_by(|(a, ap), (b, bp)| {
                (ap - quote.mid())
                    .abs()
                    .total_cmp(&(bp - quote.mid()).abs())
                    .then(a.known_ms.cmp(&b.known_ms))
                    .then(a.origin_ms.cmp(&b.origin_ms))
            });
        if let Some((zone, price)) = choice {
            if let Some(first) = contract.leg(price, self.settings.notional / 3.0) {
                self.draft = Some(Draft {
                    profile: EntryProfile::new(&zone, timeframe),
                    zone,
                    first,
                });
            } else {
                self.note = "Increase simulated notional to meet the contract minimum".into();
            }
        } else {
            self.note = "Waiting for a confirmed zone with a passive first limit".into();
        }
        Ok(())
    }

    fn post_first(&mut self, quote: Quote, contract: Contract) {
        let Some(draft) = self.draft.take() else {
            return;
        };
        if !quote.passive(draft.zone.buy, draft.first.price) || quote.at < draft.zone.known_ms {
            self.draft = Some(draft);
            self.note = "L1 is not passive at the current quote; no order placed".into();
            return;
        }
        let add_ons = draft
            .profile
            .as_ref()
            .map_or([None; 2], |profile| {
                profile.levels(&draft.zone, draft.first.price, contract.price_dp)
            })
            .map(|price| contract.leg(price?, self.settings.notional / 3.0));
        let ready = add_ons.iter().flatten().count();
        let note = if draft.profile.is_none() {
            "Pre-sweep volume was unavailable; L1 only".into()
        } else {
            format!("{ready} of 2 add-ons priced from closed candles up to zone confirmation")
        };
        self.entry = Some(Entry::post(
            draft.zone,
            draft.first,
            add_ons,
            note,
            contract,
            quote,
        ));
        self.note.clear();
    }
}

#[derive(Deserialize, Serialize)]
enum Step {
    Clock,
    Contract,
    History(CandlePage),
    Profile(CandlePage),
    Book,
}

#[derive(Deserialize, Serialize)]
struct Read {
    generation: String,
    revision: u64,
    clock: i64,
    step: Step,
}

impl Read {
    fn request(&self, state: &State) -> R<Value> {
        let review = state.review()?;
        let symbol = &state.settings.market.symbol;
        let (id, url) = match &self.step {
            Step::Clock => ("clock", VENUE_CLOCK_URL.into()),
            Step::Contract => ("contract", review.contract_url()),
            Step::History(page) => ("history", page.public_url(symbol)?),
            Step::Profile(page) => ("profile", page.public_url(symbol)?),
            Step::Book => ("book", review.book_url()),
        };
        let mut request = get(id, url);
        request["continuation"] = json!(RESULT);
        request["max_response_bytes"] = json!(32 * 1024);
        Ok(request)
    }

    fn prepare(&mut self, state: &mut State) -> R<bool> {
        self.step = if state.contract.is_none() || state.review()?.needs_listing() {
            Step::Contract
        } else if let Some(page) = state.review()?.workspace_page(self.clock)? {
            Step::History(page)
        } else {
            let frame = &state.settings.market.signal_timeframe;
            if !state.review()?.frame_is_current(frame, self.clock) {
                state.note = "Waiting for current closed history".into();
                return Ok(false);
            }
            if state.draft.as_ref().is_some_and(|draft| {
                !state
                    .review
                    .as_ref()
                    .expect("prepared review")
                    .entry_zones_for(frame, self.clock)
                    .contains(&draft.zone)
            }) {
                state.draft = None;
            }
            return Ok(self.next_profile_or_book(state));
        };
        Ok(true)
    }

    fn profile_page(state: &State) -> Option<CandlePage> {
        let draft = state.draft.as_ref()?;
        draft
            .profile
            .as_ref()?
            .next_page(&draft.zone, &state.settings.market.signal_timeframe)
    }

    fn next_profile_or_book(&mut self, state: &mut State) -> bool {
        if let Some(page) = Self::profile_page(state) {
            state.note = "Freezing the zone and its pre-sweep volume profile".into();
            self.step = Step::Profile(page);
        } else {
            self.step = Step::Book;
        }
        true
    }

    fn receive(&mut self, state: &mut State, result: &Value, observed_at: i64) -> R<bool> {
        match &self.step {
            Step::Clock => {
                self.clock =
                    venue_time(&response(result, "clock")?)?.saturating_sub(CLOSE_GRACE_MS);
                self.prepare(state)
            }
            Step::Contract => {
                let raw = response(result, "contract")?;
                let contract = Contract::read(&raw, &state.settings.market.symbol)?;
                if state
                    .review
                    .as_mut()
                    .ok_or("Missing Paper review")?
                    .assess_listing(&raw, self.clock)?
                {
                    state.draft = None;
                }
                state.contract = Some(contract);
                self.prepare(state)
            }
            Step::History(page) => {
                let review = state.review.as_mut().ok_or("Missing Paper review")?;
                review.stage_workspace_page(self.clock, page, &response(result, "history")?)?;
                if review.workspace_page(self.clock)?.is_some() {
                    state.note = "Loading closed candles for the selected timeframe".into();
                    return Ok(false);
                }
                self.prepare(state)
            }
            Step::Profile(page) => {
                let draft = state.draft.as_mut().ok_or("Missing Paper draft")?;
                let profile = draft.profile.as_mut().ok_or("Missing Paper profile")?;
                if response(result, "profile")
                    .and_then(|raw| {
                        profile.ingest(
                            &draft.zone,
                            &state.settings.market.signal_timeframe,
                            page,
                            &raw,
                        )
                    })
                    .is_err()
                {
                    draft.profile = None;
                }
                if Self::profile_page(state).is_some() {
                    return Ok(false);
                }
                self.step = Step::Book;
                Ok(true)
            }
            Step::Book => {
                let quote = Quote::read(
                    &response(result, "book")?,
                    &state.settings.market.symbol,
                    observed_at,
                )?;
                if let Some(entry) = &mut state.entry {
                    entry.observe(quote);
                    state.note.clear();
                    return Ok(false);
                }
                let contract = state.contract.ok_or("Missing Paper contract precision")?;
                if state.draft.is_none() {
                    state.prepare_zone(quote, self.clock, contract)?;
                    if let Some(page) = Self::profile_page(state) {
                        self.step = Step::Profile(page);
                        state.note = "Freezing the zone and its pre-sweep volume profile".into();
                        return Ok(true);
                    }
                }
                state.post_first(quote, contract);
                Ok(false)
            }
        }
    }
}

fn view(state: &State, running: bool) -> Value {
    let m = &state.settings.market;
    let assignment = format!("{} · {} · Simulation only", m.symbol, m.signal_timeframe);
    let mut details =
        "Fills are simulated at the limit on strict quote passage. No automatic SL or TP."
            .to_owned();
    let (message, rows) = if let Some(entry) = &state.entry {
        let side = if entry.zone.buy { "Buy" } else { "Sell" };
        let (size, average) = entry.position();
        let state_summary = if let Some(avg) = average {
            format!(
                "{side} · Simulated quantity {size:.8} · Average {avg:.8} · Mark {:+.2}%",
                entry.mark_pnl_pct(avg)
            )
        } else {
            format!("{side} · L1 working")
        };
        details.push_str(&format!(
            "\nFrozen zone {:.8} to {:.8}. {}",
            entry.zone.line, entry.zone.far, entry.profile_note
        ));
        if !state.note.is_empty() {
            details.push_str(&format!("\nLast mark retained: {}", state.note));
        }
        let rows = entry
            .leg_prices()
            .map(|(i, leg)| {
                if let Some(leg) = leg {
                    json!([
                        format!("L{}", i + 1),
                        format!("{:.8}", leg.price),
                        format!("{:.8}", entry.size(leg)),
                        format!("{:.8}", entry.filled_size(leg)),
                        leg.status()
                    ])
                } else {
                    json!([
                        format!("L{}", i + 1),
                        "-",
                        "-",
                        "-",
                        "No eligible price or size"
                    ])
                }
            })
            .collect::<Vec<_>>();
        (state_summary, rows)
    } else {
        (
            if state.note.is_empty() {
                "Choose your market and start the simulation".into()
            } else {
                state.note.clone()
            },
            Vec::new(),
        )
    };
    if let Some(previous) = &state.previous {
        let (size, _) = previous.position();
        details.push_str(&format!(
            "\nPrevious simulated assignment paused; last filled quantity {size:.8}."
        ));
    }
    let message = if !running && state.entry.is_some() {
        format!("Paper stopped · {message}")
    } else {
        message
    };
    let actions = if running {
        json!([{"id":"stop_early_depth_paper","label":"Stop Paper","host":"workspace.stop","settings":false}])
    } else {
        json!([{"id":START,"label":"Start Paper","host":"workspace.start"}])
    };
    json!({
        "title":"Jack Ventura Paper - Early Depth", "summary":assignment,
        "message":message,"details":details,"details_title":"Paper entry",
        "actions":actions,"access":market_access(),
        "schedule":{"version":2,"action":CYCLE,"start_action":START,"interval_seconds":5,
            "access":market_access(),"description":"Read public BingX prices and simulate passive entry locally."},
        "fields":[{"id":"symbol","type":"text","label":"BingX contract","value":m.symbol},
            {"id":"timeframe","type":"choice","label":"Zone timeframe","value":m.signal_timeframe,"source":{"action":TIMEFRAMES}},
            {"id":"detection_length","type":"text","label":"Detection length","value":m.detection_length},
            {"id":"margin","type":"text","label":"Zone margin","value":m.margin},
            {"id":"notional","type":"text","label":"Total simulated notional (USDT)","value":state.settings.notional}],
        "columns":["Entry orders","Limit price","Quantity","Filled","Status"],"rows":rows
    })
}

fn run(raw: &[u8]) -> R<PackageOutput> {
    if raw.len() > INPUT_LIMIT {
        return Err("Paper invocation exceeds its limit".into());
    }
    let input: Invocation = serde_json::from_slice(raw).map_err(|_| "Invalid Paper invocation")?;
    if input.api_version != 2
        || input.schema_version != 1
        || input.plugin_id != ID
        || input.host_method != "workspace"
        || input.observed_at_ms <= 0
    {
        return Err("Early Depth requires its own Paper workspace".into());
    }
    if input.action == TIMEFRAMES {
        return Ok(PackageOutput {
            state: input
                .state
                .map(ToOwned::to_owned)
                .unwrap_or(to_raw_value(&Value::Null).unwrap()),
            context: to_raw_value(&Value::Null).unwrap(),
            view: json!({"title":"Choose a zone timeframe","options":SIGNAL_TIMEFRAMES,"message":"","details":"",
                "fields":[],"actions":[],"columns":[],"rows":[]}),
            requests: Vec::new(),
        });
    }
    let mut state: State = match input.state.filter(|raw| raw.get() != "null") {
        Some(raw) => serde_json::from_str(raw.get()).map_err(|_| "Invalid Early Depth state")?,
        None => State::default(),
    };
    let execution = input.execution.as_ref().unwrap_or(&Value::Null);
    let generation = runner_generation(execution);
    let running = execution["running"] == true
        && execution["scope"]["action"] == CYCLE
        && execution["scope"]["access"] == market_access();
    let preparing = input.action == START && execution["preparing_start"] == true && !running;
    let read = match input.action.as_str() {
        "open" | "present" => None,
        START if preparing => {
            let settings = Selection::read(
                input.settings.as_ref().unwrap_or(&Value::Null),
                &state.settings,
            )?;
            state.start(
                settings,
                generation.ok_or("Missing local executor generation")?,
            )?;
            None
        }
        CYCLE if running => {
            let generation = generation.ok_or("Missing local executor generation")?;
            if state.accept_cycle(generation) {
                state.revision += 1;
                Some(Read {
                    generation: generation.into(),
                    revision: state.revision,
                    clock: 0,
                    step: if state.entry.is_some() {
                        Step::Book
                    } else {
                        Step::Clock
                    },
                })
            } else {
                None
            }
        }
        RESULT if running => {
            let mut read: Read =
                serde_json::from_str(input.context.ok_or("Missing Paper context")?.get())
                    .map_err(|_| "Invalid Paper context")?;
            if generation != Some(read.generation.as_str())
                || generation != state.generation.as_deref()
                || read.revision != state.revision
            {
                return Err("Paper response belongs to a previous cycle".into());
            }
            let result = input.result.as_ref().ok_or("Missing Paper response")?;
            match read.receive(&mut state, result, input.observed_at_ms) {
                Ok(more) => more.then_some(read),
                Err(reason) => {
                    state.note = reason;
                    None
                }
            }
        }
        _ => return Err("Unsupported or inactive Paper action".into()),
    };
    let requests = read
        .as_ref()
        .map(|r| r.request(&state))
        .transpose()?
        .into_iter()
        .collect();
    let rendered = view(&state, running || preparing);
    let state = to_raw_value(&state).map_err(|_| "Cannot persist Paper state")?;
    let context = to_raw_value(&read).map_err(|_| "Cannot persist Paper context")?;
    if state.get().len() > 32 * 1024 {
        return Err("Early Depth state exceeds available workspace storage".into());
    }
    Ok(PackageOutput {
        state,
        context,
        view: rendered,
        requests,
    })
}

pub(crate) fn evaluate(raw: &[u8]) -> Vec<u8> {
    let output = match run(raw) {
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
    serde_json::to_vec(&output).unwrap_or_default()
}
