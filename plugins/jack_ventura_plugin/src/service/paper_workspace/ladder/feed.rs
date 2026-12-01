use super::{Book, Mode, State, Tick, ACTIVE, BAR, R, ZONES};
use crate::paper::{venue_time, CandlePage, Review, VENUE_CLOCK_URL};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const FIRST: i64 = 1_795_824_000_000;
const FOUR_HOURS: i64 = 16 * BAR;
const FIRST_SWEEP_CROSSING_MS: i64 = 15_000;
const RECORDED: &str = "recorded";
pub(super) const CONTINUATION: &str = "ladder_result";

#[derive(Serialize, Deserialize)]
enum Stage {
    Clock,
    Book,
    QuoteClock,
    Listing,
    Wait,
    Page(CandlePage),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Read {
    pub(super) revision: u64,
    pub(super) generation: String,
    stage: Stage,
    clock: i64,
    old_15m: Option<i64>,
    book_reply: Option<Value>,
    book: Option<Book>,
    lane_index: usize,
    lane: Option<Review>,
    problems: Vec<String>,
    retries: u8,
    wait_ms: u32,
}

impl Read {
    pub(super) fn begin(state: &State, generation: &str) -> Self {
        Self {
            revision: state.revision,
            generation: generation.into(),
            stage: Stage::Clock,
            clock: 0,
            old_15m: state
                .review
                .as_ref()
                .and_then(|r| r.closed_candle(ACTIVE))
                .map(|bar| bar.0),
            book_reply: None,
            book: None,
            lane_index: 0,
            lane: None,
            problems: Vec::new(),
            retries: 0,
            wait_ms: 1200,
        }
    }

    pub(super) fn request(&self, state: &State) -> R<Value> {
        if state.selection.recorded {
            return Ok(json!({"kind":"runtime.yield","id":RECORDED,"continuation":CONTINUATION}));
        }
        let review = state
            .review
            .as_ref()
            .ok_or("Paper calculation unavailable")?;
        let (id, url) = match &self.stage {
            Stage::Clock => ("clock", VENUE_CLOCK_URL.into()),
            Stage::QuoteClock => ("quote-clock", VENUE_CLOCK_URL.into()),
            Stage::Book => ("book", review.book_url()),
            Stage::Listing => ("listing", review.contract_url()),
            Stage::Page(page) => ("history", page.public_url(&state.selection.symbol)?),
            Stage::Wait => {
                return Ok(
                    json!({"kind":"runtime.wait","id":"wait","continuation":CONTINUATION,"milliseconds":self.wait_ms}),
                )
            }
        };
        let mut request = super::super::get(id, url);
        request["continuation"] = json!(CONTINUATION);
        Ok(request)
    }

    fn result(raw: &Value, id: &str) -> R<Value> {
        super::super::response(raw, id)
    }

    fn step_frame(&self) -> &'static str {
        [ZONES, ACTIVE][self.lane_index]
    }

    fn next_lane(&mut self, state: &mut State) -> R<bool> {
        let review = state
            .review
            .as_ref()
            .ok_or("Paper calculation unavailable")?;
        while self.lane_index < 2 {
            let frame = self.step_frame();
            if !review.frame_is_current(frame, self.clock) {
                let lane = review.lane(frame)?;
                if let Some(page) = lane.workspace_page(self.clock)? {
                    self.stage = Stage::Page(page);
                    self.lane = Some(lane);
                    self.retries = 0;
                    return Ok(true);
                }
                self.problems
                    .push(format!("Required {frame} closed history is unavailable"));
            }
            self.lane_index += 1;
        }
        let problem = (!self.problems.is_empty()).then(|| self.problems.join(" · "));
        state.decide(self.clock, self.old_15m, self.book, problem.as_deref())?;
        Ok(false)
    }

    fn next_page(&mut self, state: &mut State) -> R<bool> {
        let lane = self.lane.as_ref().ok_or("Missing staged paper history")?;
        if let Some(page) = lane.workspace_page(self.clock)? {
            self.stage = Stage::Page(page);
            return Ok(true);
        }
        let mut review = state.review.take().ok_or("Paper calculation unavailable")?;
        let lane = self.lane.take().ok_or("Missing staged paper history")?;
        if !lane.frame_is_current(self.step_frame(), self.clock) {
            self.problems.push(format!(
                "Required {} closed history is incomplete",
                self.step_frame()
            ));
        } else {
            review.merge_lane(lane, self.clock)?;
        }
        state.review = Some(review);
        self.lane_index += 1;
        self.next_lane(state)
    }

    fn contract(&mut self, state: &mut State, raw: &Value) -> R<bool> {
        let contract = raw["data"]
            .as_array()
            .and_then(|contracts| {
                contracts
                    .iter()
                    .find(|row| row["symbol"] == state.selection.symbol)
            })
            .ok_or("Contract precision is unavailable")?;
        let dp = |key| {
            contract[key]
                .as_u64()
                .filter(|v| *v <= 10)
                .map(|v| v as u32)
                .or_else(|| {
                    contract[key]
                        .as_str()
                        .and_then(|v| v.parse::<u32>().ok())
                        .filter(|v| *v <= 10)
                })
                .ok_or_else(|| format!("Contract {key} is unavailable"))
        };
        let tick = Tick {
            price_dp: dp("pricePrecision")?,
            qty_dp: dp("quantityPrecision")?,
        };
        let review = state
            .review
            .as_mut()
            .ok_or("Paper calculation unavailable")?;
        if review.assess_listing(raw, self.clock)? {
            state.clear_watch();
            state.gap = true;
            self.old_15m = None;
        }
        state.tick = Some(tick);
        self.next_lane(state)
    }

    pub(super) fn receive(&mut self, state: &mut State, result: &Value) -> R<bool> {
        let output;
        let result = if state.selection.recorded {
            if result["id"] != RECORDED {
                return Err("Recorded paper continuation does not match".into());
            }
            output = self.recorded(state)?;
            &output
        } else {
            result
        };
        match &self.stage {
            Stage::Clock => {
                match Self::result(result, "clock").and_then(|raw| venue_time(&raw)) {
                    Ok(clock) => self.clock = clock,
                    Err(reason) => {
                        state.decide(0, None, None, Some(&reason))?;
                        return Ok(false);
                    }
                }
                self.stage = Stage::Book;
                Ok(true)
            }
            Stage::Book => {
                self.book_reply = Self::result(result, "book").ok();
                self.stage = Stage::QuoteClock;
                Ok(true)
            }
            Stage::QuoteClock => {
                let quote_clock = Self::result(result, "quote-clock")
                    .and_then(|raw| venue_time(&raw))
                    .ok();
                self.book = self
                    .book_reply
                    .take()
                    .zip(quote_clock)
                    .and_then(|(raw, clock)| Book::read(&raw, &state.selection.symbol, clock));
                if let (Some(book), Some(ladder)) = (self.book, &mut state.ladder) {
                    ladder.observe(book);
                }
                let needs_listing = state.tick.is_none()
                    || state.review.as_ref().is_some_and(Review::needs_listing)
                    || state.gap;
                if needs_listing {
                    self.stage = Stage::Listing;
                    Ok(true)
                } else {
                    self.next_lane(state)
                }
            }
            Stage::Listing => {
                match Self::result(result, "listing").and_then(|raw| self.contract(state, &raw)) {
                    Ok(more) => Ok(more),
                    Err(reason) => {
                        state.decide(self.clock, None, self.book, Some(&reason))?;
                        Ok(false)
                    }
                }
            }
            Stage::Wait => {
                if result["id"] != "wait" {
                    return Err("Paper pacing continuation does not match".into());
                }
                self.next_page(state)
            }
            Stage::Page(page) => {
                let frame = self.step_frame();
                let parsed = Self::result(result, "history");
                if parsed.as_ref().is_ok_and(|raw| raw["code"] == 100410) && self.retries < 2 {
                    self.retries += 1;
                    self.wait_ms = 5_000 * u32::from(self.retries);
                    self.stage = Stage::Wait;
                    return Ok(true);
                }
                let lane = self.lane.as_mut().ok_or("Missing staged paper history")?;
                if let Err(reason) =
                    parsed.and_then(|raw| lane.stage_workspace_page(self.clock, page, &raw))
                {
                    self.problems.push(format!(
                        "Required {frame} closed history unavailable: {reason}"
                    ));
                    self.lane.take();
                    self.lane_index += 1;
                    return self.next_lane(state);
                }
                self.retries = 0;
                self.wait_ms = 1200;
                self.stage = Stage::Wait;
                Ok(true)
            }
        }
    }

    fn recorded(&self, state: &State) -> R<Value> {
        let mode = state.selection.mode;
        let offset = match (mode, state.step) {
            (Mode::FirstSweep, 0) => 0,
            (Mode::FirstSweep, 1) => FIRST_SWEEP_CROSSING_MS,
            (Mode::FirstSweep, 2) => 2 * FIRST_SWEEP_CROSSING_MS,
            (Mode::FirstSweep, step) => i64::from(step - 2) * BAR,
            (Mode::ConfirmedRetest, step) => i64::from(step) * BAR,
        };
        let clock = FIRST + offset;
        let response = |id, data: Value| {
            json!({"id":id,"outcome":"response","status":200,
            "body":json!({"code":0,"data":data}).to_string()})
        };
        Ok(match &self.stage {
            Stage::Clock => response("clock", json!({"serverTime":clock})),
            Stage::QuoteClock => response("quote-clock", json!({"serverTime":clock+1000})),
            Stage::Listing => response(
                "listing",
                json!([{"symbol":state.selection.symbol,
                "launchTime":1_635_350_400_000_i64,"pricePrecision":2,"quantityPrecision":3}]),
            ),
            Stage::Book => {
                let (bid, ask, size) = match (mode, state.step) {
                    (Mode::FirstSweep, 1 | 2) => (99.84, 99.86, 10.0),
                    (Mode::FirstSweep, 3) => (99.43, 99.44, 0.250),
                    (Mode::FirstSweep, 4) | (Mode::ConfirmedRetest, 4) => (115.0, 115.02, 10.0),
                    (Mode::ConfirmedRetest, 1) => (98.64, 98.66, 10.0),
                    (Mode::ConfirmedRetest, 3) => (99.47, 99.48, 0.250),
                    _ => (104.97, 105.0, 10.0),
                };
                let quote_at = if (mode, state.step) == (Mode::FirstSweep, 2) {
                    FIRST + FIRST_SWEEP_CROSSING_MS + 500
                } else {
                    clock + 500
                };
                response(
                    "book",
                    json!({"book_ticker":{"symbol":state.selection.symbol,
                    "bid_price":bid, "ask_price":ask, "bid_qty":size, "ask_qty":size, "time":quote_at}}),
                )
            }
            Stage::Wait => json!({"id":"wait"}),
            Stage::Page(page) => {
                let rows = recorded_page(page, state.selection.mode)?;
                response("history", json!(rows))
            }
        })
    }
}

fn recorded_page(page: &CandlePage, mode: Mode) -> R<Vec<Value>> {
    let span = match page.timeframe.as_str() {
        ZONES => FOUR_HOURS,
        ACTIVE => BAR,
        _ => return Err("Unknown recorded timeframe".into()),
    };
    Ok((0..page.limit)
        .map(|i| {
            let open = page.start_ms + i * span;
            let offset = (open - FIRST) / span;
            let (o, h, l, c) = match (page.timeframe.as_str(), offset, mode) {
                (ZONES, -58, _) => (105.0, 106.0, 100.0, 105.0),
                (ZONES, -38, _) => (105.0, 106.0, 100.3, 105.0),
                (ZONES, -18, _) => (105.0, 106.0, 100.2, 105.0),
                (ZONES, -48 | -28, _) => (105.0, 108.0, 104.0, 105.0),
                (ACTIVE, -58, _) => (105.0, 114.0, 104.0, 105.0),
                (ACTIVE, -38, _) => (105.0, 114.3, 104.0, 105.0),
                (ACTIVE, -18, _) => (105.0, 114.2, 104.0, 105.0),
                (ACTIVE, -48 | -28, _) => (105.0, 106.0, 101.5, 105.0),
                (ACTIVE, 0, Mode::FirstSweep) => (105.0, 106.0, 99.43, 99.44),
                (ACTIVE, 1, Mode::FirstSweep) => (99.44, 115.05, 99.43, 115.0),
                (ACTIVE, 0, Mode::ConfirmedRetest) => (105.0, 106.0, 97.8, 98.65),
                (ACTIVE, 1, Mode::ConfirmedRetest) => (98.65, 105.2, 98.3, 105.0),
                (ACTIVE, 2, Mode::ConfirmedRetest) => (105.0, 106.0, 99.47, 99.48),
                (ACTIVE, 3, Mode::ConfirmedRetest) => (99.48, 115.05, 99.47, 115.0),
                _ => (105.0, 106.0, 104.0, 105.0),
            };
            json!({"time":open,"open":o,"high":h,"low":l,"close":c,"volume":100.0})
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::paper_workspace::ladder::tests::replay;

    fn fixture_pass(state: &mut State, missing: Option<&str>) -> (usize, usize) {
        state.selection.recorded = false;
        let mut read = Read::begin(state, &"a".repeat(64));
        let (mut h4, mut m15) = (0, 0);
        let mut injected = false;
        for _ in 0..180 {
            let request = read.request(state).unwrap();
            assert!(
                request["kind"] == "runtime.wait"
                    || (request["method"] == "GET" && request["credential"].is_null())
            );
            let mut answer = read.recorded(state).unwrap();
            if let Stage::Page(page) = &read.stage {
                if page.timeframe == ZONES {
                    h4 += 1;
                } else {
                    m15 += 1;
                }
                if !injected && missing == Some(page.timeframe.as_str()) {
                    let mut body: Value =
                        serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
                    body["data"].as_array_mut().unwrap().remove(0);
                    answer["body"] = json!(body.to_string());
                    injected = true;
                }
            }
            if !read.receive(state, &answer).unwrap() {
                assert_eq!(injected, missing.is_some());
                return (h4, m15);
            }
        }
        panic!("Fixture public history pass did not finish")
    }

    #[test]
    fn four_hour_gap_blocks_entry_without_preventing_fifteen_minute_progress() {
        let mut state = State::default();
        state.bind(&"a".repeat(64));
        state.begin(state.selection.clone()).unwrap();
        let (h4, m15) = fixture_pass(&mut state, Some(ZONES));
        assert_eq!(h4, 1);
        assert!(m15 > 0);
        assert!(state.ladder.is_none());
        assert!(state.note.contains("4h closed history unavailable"));
        assert!(state
            .review
            .as_ref()
            .unwrap()
            .closed_candle(ACTIVE)
            .is_some());
        assert!(state
            .review
            .as_ref()
            .unwrap()
            .closed_candle(ZONES)
            .is_none());
    }

    #[test]
    fn fifteen_minute_gap_keeps_quote_fills_and_reuses_the_four_hour_snapshot() {
        let working = replay(
            "load_ladder_demo",
            &Value::Null,
            json!({"mode":"First Sweep"}),
        );
        let crossed = replay("advance_ladder_demo", &working, Value::Null);
        let mut state: State = serde_json::from_value(crossed["state"].clone()).unwrap();
        state.step = 3;
        let (h4, m15) = fixture_pass(&mut state, Some(ACTIVE));
        assert_eq!((h4, m15), (0, 1));
        assert!(state.note.contains("15m closed history unavailable"));
        let ladder = state.ladder.as_ref().unwrap();
        assert_eq!(ladder.quantity(ladder.filled()), 0.25);
        assert!(ladder.end.is_none());
        state.bind(&"b".repeat(64));
        assert!(state.ladder.is_none());
        assert_eq!(state.manual.len(), 1);
        assert!(state
            .review
            .as_ref()
            .unwrap()
            .closed_candle(ZONES)
            .is_some());
    }
}
