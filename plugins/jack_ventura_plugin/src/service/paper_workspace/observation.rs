use super::*;
use crate::service::{presentation, runner_generation, Checkpoint, Work};

const CYCLE: &str = "observation_cycle";
const RESULT: &str = "observation_result";
const MINUTE: i64 = 60_000;

#[derive(Default, Deserialize, Serialize)]
pub(in crate::service) struct Observation {
    market: Saved,
    decision: Decision,
    next_context_ms: i64,
}

#[derive(Default, Deserialize, Serialize)]
enum Decision {
    #[default]
    Waiting,
    NoSignal,
    Historical,
    Plan,
    Blocked(String),
}

impl Observation {
    pub(in crate::service) fn new(symbol: &str) -> R<Self> {
        let mut observation = Self::default();
        let selection = json!({"symbol":symbol});
        let preset = super::selection(Some(&selection), &observation.market)?;
        observation.market.select(&preset, false)?;
        Ok(observation)
    }

    pub(in crate::service) fn start(
        &mut self,
        settings: &Value,
        generation: Option<&str>,
    ) -> R<()> {
        let recorded = match settings["source"]
            .as_str()
            .unwrap_or(if self.market.recorded {
                "replay"
            } else {
                "market"
            })
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "market" => false,
            "replay" => true,
            _ => return Err("Choose market or replay as the observation source".into()),
        };
        let preset = if recorded {
            ZIL.to_owned()
        } else {
            super::selection(Some(settings), &self.market)?
        };
        if recorded || self.market.preset.as_deref() != Some(&preset) || self.market.recorded {
            self.market.review = None;
            self.market.report = Value::Null;
            self.market.latest.clear();
            self.market.context_errors.clear();
            self.next_context_ms = 0;
        }
        self.market.select(&preset, recorded)?;
        self.reset_decision(generation)?;
        Ok(())
    }

    fn reset_decision(&mut self, generation: Option<&str>) -> R<()> {
        self.market.generation = generation.map(str::to_owned);
        self.market.interrupted = true;
        self.market.trade = None;
        self.decision = if self.market.report["cursor"].is_i64() {
            Decision::Historical
        } else {
            Decision::Waiting
        };
        self.market.advance_revision()
    }

    pub(in crate::service) fn begin(&mut self, generation: Option<&str>) -> R<(Read, Value)> {
        if self.market.generation.as_deref() != generation {
            self.reset_decision(generation)?;
        }
        let mut read = Read::begin(
            &self.market,
            self.market
                .preset
                .clone()
                .ok_or("Observation market is missing")?,
            None,
            generation.map(str::to_owned),
        );
        read.observing = true;
        if self.market.recorded {
            // Let the same scheduler try optional context between the two
            // recorded closes. Keep the final decision visible at replay end.
            read.recorded_clock = Some(if self.next_context_ms == 0 {
                DEMO_RECLAIM
            } else {
                DEMO_CLOSE
            });
        }
        Ok((read, get("clock", VENUE_CLOCK_URL.into())))
    }

    pub(in crate::service) fn receive(
        &mut self,
        read: &mut Read,
        delivered: &Value,
    ) -> R<Option<Value>> {
        let replay;
        let result = if read.recorded_clock.is_some() {
            if delivered["id"] != "replay" {
                return Err("Recorded observation continuation does not match".into());
            }
            replay = recorded_reply(read)?;
            &replay
        } else {
            delivered
        };
        let report = self.market.report["cursor"].as_i64();
        let reading_active_close =
            read.context_frame.is_none() && matches!(read.step, Step::QuoteClock);
        let outcome = (|| {
            if matches!(read.step, Step::Clock) {
                let now = venue_time(&response(result, "clock")?)?;
                let cache = self.market.calculation(&read.preset)?;
                let timeframe = read.config().signal_timeframe;
                if (!read.verifies_public_closes() || self.market.verified_close_history)
                    && cache.frame_is_current(&timeframe, now)
                    && report.is_some()
                {
                    let span = crate::duration(&timeframe)?;
                    let before_next_close = span - now.rem_euclid(span);
                    // An optional read is admitted only between active closes.
                    // Give context a separate retry window and one page per wake.
                    if now < self.next_context_ms
                        || before_next_close < 90_000
                        || cache.frame_is_current("1d", now)
                    {
                        return Ok(None);
                    }
                    read.context_frame = Some("1d".into());
                    self.next_context_ms = now + 5 * MINUTE;
                }
            }
            if reading_active_close {
                self.market.trade = None;
            }
            resume(&mut self.market, read, result)
        })();
        match outcome {
            Ok(Some(request)) => Ok(Some(request)),
            Ok(None) => {
                if reading_active_close {
                    self.decision = if read.backfill {
                        Decision::Historical
                    } else if self.market.trade.is_some() {
                        Decision::Plan
                    } else if read.history_reads > 0 {
                        self.market
                            .latest
                            .iter()
                            .find_map(|signal| {
                                (signal["trigger_open_ms"] == self.market.report["cursor"])
                                    .then(|| signal["paper_decision"].as_str())
                                    .flatten()
                                    .and_then(|reason| reason.strip_prefix("Blocked: "))
                            })
                            .map_or(Decision::NoSignal, |reason| {
                                Decision::Blocked(reason.into())
                            })
                    } else {
                        Decision::NoSignal
                    };
                }
                Ok(None)
            }
            Err(error) => {
                self.market.advance_revision()?;
                if let Some(frame) = &read.context_frame {
                    self.market.context_errors.insert(frame.clone(), error);
                } else {
                    self.market.interrupted = true;
                    self.market.trade = None;
                    self.decision = Decision::Blocked(error);
                }
                Ok(None)
            }
        }
    }

    pub(in crate::service) fn accepts(&self, read: &Read, generation: Option<&str>) -> bool {
        read.observing
            && read.base_revision == self.market.revision
            && read.generation.as_deref() == generation
            && !matches!(read.step, Step::OrderBook | Step::OrderClock)
    }

    pub(in crate::service) fn fresh_signal(&self, read: &Read) -> Option<&Value> {
        (read.context_frame.is_none()
            && matches!(read.step, Step::QuoteClock)
            && matches!(self.decision, Decision::Plan))
        .then(|| self.market.trade.as_ref())
        .flatten()
        .and_then(|trade| {
            self.market
                .latest
                .iter()
                .find(|signal| signal["id"] == trade.signal)
        })
    }

    pub(in crate::service) fn view(
        &self,
        running: bool,
        generation: Option<&str>,
        retained_orders: usize,
    ) -> R<Value> {
        let config = config(self.market.preset.as_deref().unwrap_or(ZIL));
        let timeframe = &config.signal_timeframe;
        let span = crate::duration(timeframe)?;
        let source = if self.market.recorded {
            "Recorded market replay"
        } else {
            "Public BingX market data"
        };
        let result = match &self.decision {
            Decision::Waiting => format!("Waiting for a closed {timeframe} candle"),
            Decision::Historical => "No signal · History synchronized. Waiting for the next close.".into(),
            Decision::NoSignal => "No signal · No confirmed sweep and reclaim on this candle.".into(),
            Decision::Blocked(reason) => format!("Entry blocked: {reason}"),
            Decision::Plan => self.market.trade.as_ref().map_or_else(
                || "Entry blocked: no valid plan".into(),
                |plan| format!(
                    "Plan ready · {} · Entry {} · Stop {} · Fixed TP {}\nConfirmed sweep beyond {} and close back through {}.",
                    if plan.buy { "BUY" } else { "SELL" },
                    plan.entry, plan.stop, plan.target, plan.far_boundary, plan.line
                ),
            ),
        };
        let result = if running && self.market.generation.as_deref() != generation {
            "Waiting for the runner to check the next close".into()
        } else {
            result
        };
        let cursor = self.market.report["cursor"].as_i64();
        let last_close = cursor.map_or_else(
            || "Waiting for history".into(),
            |open| {
                let utc_minutes = ((open + span) / MINUTE).rem_euclid(24 * 60);
                format!("{:02}:{:02} UTC", utc_minutes / 60, utc_minutes % 60)
            },
        );
        let mut message = format!("Last processed {timeframe} close: {last_close}\n{result}");
        if let Some(error) = self.market.context_errors.get("1d") {
            message.push_str(&format!(
                "\n1D context unavailable · {timeframe} continues independently"
            ));
            if self.market.recorded && !error.is_empty() {
                message.push_str(" in replay");
            }
        }
        if retained_orders > 0 {
            message.push_str(&format!("\nPrevious assignment · {retained_orders} order reference(s) under manual management"));
        }
        let current = if running {
            "Observation running"
        } else {
            "Observation stopped"
        };
        let mut actions = vec![
            json!({"id":"observation_start","label":"Start observation","host":"workspace.start"}),
        ];
        if running {
            actions.push(json!({"id":"observation_stop","label":"Stop observation","host":"workspace.stop","settings":false}));
        } else {
            actions.push(
                json!({"id":"observation_leave","label":"Back to trading setup","settings":false}),
            );
        }
        Ok(json!({
            "title":"Jack Ventura",
            "summary":format!("{current} · Read-only · {source}\n{} · {timeframe}",config.symbol),
            "message":message,
            "details":cursor.map_or_else(|| "Waiting for the first history checkpoint.".to_owned(),
                |open| format!("Last processed candle open (UTC ms): {open}\nLast processed candle close (UTC ms): {}", open+span)),
            "fields":[{"id":"symbol","type":"text","label":"BingX contract","value":config.symbol},
                {"id":"timeframe","type":"choice","label":"Signal timeframe","source":{"action":"observation_timeframes"},
                    "value":timeframe},
                {"id":"source","type":"choice","label":"Source","source":{"action":"observation_sources"},
                    "value":if self.market.recorded {"replay"} else {"market"}}],
            "actions":actions,"rows":[],"columns":[],
            "schedule":{"version":2,"action":CYCLE,"interval_seconds":if self.market.recorded {3} else {30},
                "access":market_access(),"description":"Observe confirmed signals on the selected timeframe using public BingX reads. Recorded replay uses ZIL-USDT 15m. Jack can calculate and display plans. This workflow has no exchange credentials and cannot send orders."}
        }))
    }
}

fn output(
    checkpoint: &Checkpoint,
    view: Value,
    read: Option<Read>,
    request: Option<Value>,
) -> R<PackageOutput> {
    let request = match (read.as_ref(), request) {
        (Some(read), Some(_)) if read.recorded_clock.is_some() => Some(replay_tick()),
        (_, request) => request,
    };
    let requests = request
        .map(|mut request| {
            request["continuation"] = json!(RESULT);
            request
        })
        .into_iter()
        .collect::<Vec<_>>();
    if requests.iter().any(|request| {
        !matches!(
            request["kind"].as_str(),
            Some("runtime.wait" | "runtime.yield")
        ) && (request["kind"] != "http.request"
            || request["method"] != "GET"
            || request.get("auth").is_some()
            || request.get("credential").is_some()
            || request.get("body").is_some())
    }) {
        return Err("Observation may only read publicly available market data".into());
    }
    let state = to_raw_value(checkpoint).map_err(|_| "Invalid Jack checkpoint")?;
    let context = to_raw_value(&read).map_err(|_| "Invalid observation continuation")?;
    if state.get().len() > 32 * 1024 || context.get().len() > 16 * 1024 {
        return Err("Observation checkpoint exceeds its workspace bound".into());
    }
    Ok(PackageOutput {
        state,
        context,
        view,
        requests,
    })
}

pub(in crate::service) fn run(input: &Invocation, mut checkpoint: Checkpoint) -> R<PackageOutput> {
    let execution = input.execution.as_ref().unwrap_or(&Value::Null);
    let generation = runner_generation(execution);
    let scope = &execution["scope"];
    let owns = execution["running"] == true
        && scope["action"] == CYCLE
        && scope["access"] == market_access();

    let mut observation = match checkpoint.observation.take() {
        Some(observation) => observation,
        None if input.action == "observe" && execution["running"] != true => {
            checkpoint.retire_assignment()?;
            // The old engine's candle representation is reconstructible and
            // incompatible with the new calculation; retain order evidence.
            checkpoint.engine.frames.clear();
            Observation::new(&checkpoint.engine.settings.symbol)?
        }
        None => return Err("Stop the trading assignment before switching to observation".into()),
    };

    let (active, read, request) = match input.action.as_str() {
        "open" | "observe" => (owns, None, None),
        "observation_leave" if execution["running"] != true => {
            if crate::SWEEP_EXECUTION {
                checkpoint.sweep_assignment = true;
                checkpoint.observation = Some(observation);
            }
            let view = presentation(&mut checkpoint, &mut Work::default(), input.observed_at_ms)?;
            return output(&checkpoint, view, None, None);
        }
        "observation_start" if execution["preparing_start"] == true => {
            if execution["running"] == true && !owns {
                return Err("Observation cannot start under a trading grant".into());
            }
            observation.start(input.settings.as_ref().unwrap_or(&Value::Null), generation)?;
            (true, None, None)
        }
        CYCLE if owns => {
            let (read, request) = observation.begin(generation)?;
            (true, Some(read), Some(request))
        }
        RESULT if owns => {
            let mut read: Read = serde_json::from_str(
                input
                    .context
                    .ok_or("Missing observation continuation")?
                    .get(),
            )
            .map_err(|_| "Invalid observation continuation")?;
            if !observation.accepts(&read, generation) {
                return Err("Observation continuation belongs to another assignment".into());
            }
            match observation.receive(
                &mut read,
                input.result.as_ref().ok_or("Missing observation result")?,
            )? {
                Some(request) => (true, Some(read), Some(request)),
                None => (true, None, None),
            }
        }
        _ => {
            return Err(
                "Observation requires an active public-read grant and has no trading actions"
                    .into(),
            )
        }
    };

    let view = observation.view(active, generation, checkpoint.manual_orders.len())?;
    checkpoint.observation = Some(observation);
    output(&checkpoint, view, read, request)
}

#[cfg(all(
    test,
    not(any(
        feature = "jack-product",
        feature = "live-first-sweep-mock",
        feature = "live-first-sweep-v2-sandbox"
    ))
))]
mod tests {
    use super::*;
    use crate::{service::evaluate_json, PLUGIN_ID};

    fn send(action: &str, previous: &Value, extra: Value, generation: char) -> Value {
        let mut input = json!({
            "schema_version":1,"api_version":2,"plugin_id":PLUGIN_ID,"host_method":"workspace",
            "action":action,"observed_at_ms":1_796_000_000_000_i64,
            "state":previous["state"],"context":previous["context"],
            "execution":{"running":true,"runner_generation":generation.to_string().repeat(64),
                "scope":{"action":CYCLE,"access":market_access()}}
        });
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_slice(&evaluate_json(&serde_json::to_vec(&input).unwrap())).unwrap()
    }

    fn result(action: &str, previous: &Value, extra: Value, generation: char) -> Value {
        let envelope = send(action, previous, extra, generation);
        assert_eq!(envelope["status"], "executed", "{action}: {envelope}");
        envelope["result"].clone()
    }

    fn start(source: &str) -> Value {
        let mode = result("observe", &Value::Null, json!({"execution":{}}), 'a');
        assert_eq!(mode["view"]["schedule"]["access"], market_access());
        assert_eq!(mode["requests"], json!([]));
        prepare(&mode, source, Value::Null)
    }

    fn prepare(previous: &Value, source: &str, timeframe: Value) -> Value {
        result(
            "observation_start",
            previous,
            json!({
                "settings":{"symbol":"ZIL-USDT","source":source,"timeframe":timeframe},
                "execution":{"preparing_start":true, "runner_generation":"a".repeat(64)}
            }),
            'a',
        )
    }

    fn cycle(previous: &Value, generation: char, reply: impl Fn(&Read, &Value) -> Value) -> Value {
        let mut next = result(CYCLE, previous, json!({}), generation);
        let mut requests = 0;
        while let Some(request) = next["requests"].as_array().unwrap().first() {
            assert!(requests < 128);
            requests += 1;
            if request["kind"] == "http.request" {
                assert_eq!(request["method"], "GET");
                assert!(request.get("credential").is_none());
                assert!(request.get("body").is_none());
                assert!(request.get("auth").is_none());
            }
            let work: Read = serde_json::from_value(next["context"].clone()).unwrap();
            let response = reply(&work, request);
            next = result(RESULT, &next, json!({"result":response}), generation);
        }
        next
    }

    #[test]
    fn selected_market_timeframe_controls_history_and_the_reported_close() {
        let mode = result("observe", &Value::Null, json!({"execution":{}}), 'a');
        let choices = result("observation_timeframes", &mode, json!({}), 'a');
        assert_eq!(choices["view"]["options"], json!(["5m", "15m", "30m"]));
        assert_eq!(choices["state"], mode["state"]);
        assert_eq!(choices["requests"], json!([]));
        const FIRST_CLOSE: i64 = 1_795_953_600_000;
        let mut checkpoint = mode;
        for (timeframe, span, expected_close) in [
            ("5m", 300_000, "12:05 UTC"),
            ("15m", 900_000, "12:15 UTC"),
            ("30m", 1_800_000, "12:30 UTC"),
        ] {
            let first = prepare(&checkpoint, "market", json!(timeframe));
            let previous = &checkpoint["state"]["observation"]["market"]["report"];
            assert!(first["state"]["observation"]["market"]["report"].is_null());
            if previous.is_object() {
                let old_work = result(CYCLE, &checkpoint, json!({}), 'a');
                let mut stale = first.clone();
                stale["context"] = old_work["context"].clone();
                assert_eq!(
                    send(RESULT, &stale, json!({"result":{"id":"clock"}}), 'a')["status"],
                    "rejected"
                );
            }
            let feed = |now, is_warm| {
                move |work: &Read, request: &Value| match &work.step {
                    Step::Clock | Step::QuoteClock => mock_response(
                        request["id"].as_str().unwrap(),
                        json!({"code":0,"data":{"serverTime":now}}),
                    ),
                    Step::Listing => mock_response(
                        "listing",
                        json!({
                            "code":0,"data":[{"symbol":"ZIL-USDT","launchTime":FIRST_CLOSE-span*4}]
                        }),
                    ),
                    Step::Page(page) => {
                        assert_eq!(page.timeframe, timeframe);
                        assert!(request["url"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("interval={timeframe}&")));
                        assert_eq!(page.limit, if is_warm { 1 } else { 4 });
                        assert_eq!(page.end_ms, now);
                        let rows = (0..page.limit)
                            .map(|offset| {
                                json!({"time":page.start_ms+span*offset,
                            "open":1,"high":1,"low":1,"close":1,"volume":100})
                            })
                            .collect::<Vec<_>>();
                        mock_response("history", json!({"code":0,"data":rows}))
                    }
                    Step::Wait | Step::CloseWait(_) | Step::CloseNative(_) => json!({"id":"wait"}),
                    Step::CloseMinutes(page) => {
                        assert_eq!(request["id"], "close-minutes");
                        let count = span / MINUTE;
                        let rows = (0..count)
                            .map(|offset| {
                                json!({"time":page.end_ms-span+MINUTE*offset,
                                    "open":1,"high":1,"low":1,"close":1,
                                    "volume":if offset == 0 {100} else {0}})
                            })
                            .collect::<Vec<_>>();
                        mock_response("close-minutes", json!({"code":0,"data":rows}))
                    }
                    Step::Book => mock_response("book", quote("ZIL-USDT", now, 0.99, 1.01)),
                    _ => panic!("Unexpected market observation step"),
                }
            };
            let warm = cycle(&first, 'a', feed(FIRST_CLOSE, false));
            let reply = feed(FIRST_CLOSE + span, true);
            let partial = cycle(&warm, 'a', |work, request| {
                let result = reply(work, request);
                if matches!(work.step, Step::Page(_)) {
                    let mut history = response(&result, "history").unwrap();
                    history["data"][0]["volume"] = json!(99);
                    return mock_response("history", history);
                }
                result
            });
            let market = &partial["state"]["observation"]["market"];
            let warm_market = &warm["state"]["observation"]["market"];
            assert_eq!(market["report"], warm_market["report"]);
            assert_eq!(market["review"], warm_market["review"]);
            assert!(market["trade"].is_null());
            assert!(partial["state"]["observation"]["decision"]["Blocked"].is_string());
            let recovered = cycle(&partial, 'a', feed(FIRST_CLOSE + span, true));
            assert_eq!(recovered["state"]["observation"]["decision"], "Historical");
            assert_eq!(
                recovered["state"]["observation"]["market"]["report"]["cursor"],
                FIRST_CLOSE
            );
            let next = cycle(&warm, 'a', feed(FIRST_CLOSE + span, true));
            let market = &next["state"]["observation"]["market"];
            assert_eq!(market["report"]["cursor"], FIRST_CLOSE);
            assert_eq!(market["report"]["history_reads"], 1);
            assert_eq!(market["review"]["config"]["signal_timeframe"], timeframe);
            assert_eq!(next["state"]["observation"]["decision"], "NoSignal");
            let message = next["view"]["message"].as_str().unwrap();
            assert!(
                message.contains(&format!(
                    "Last processed {timeframe} close: {expected_close}"
                )),
                "{message}"
            );
            checkpoint = next;
        }
    }

    #[test]
    fn recorded_scheduler_uses_the_same_signal_and_retains_plan_through_optional_failure() {
        let replay = |_: &Read, request: &Value| {
            assert_eq!(request["kind"], "runtime.yield");
            json!({"id":"replay"})
        };
        let initial = prepare(&start("market"), "replay", json!("30m"));
        assert!(initial["view"]["summary"]
            .as_str()
            .unwrap()
            .ends_with("ZIL-USDT · 15m"));
        let warm = cycle(&initial, 'a', replay);
        assert_eq!(warm["state"]["observation"]["decision"], "Historical");
        let day = cycle(&warm, 'a', replay);
        assert!(day["state"]["observation"]["market"]["context_errors"]["1d"].is_string());
        assert_eq!(
            day["state"]["observation"]["market"]["report"],
            warm["state"]["observation"]["market"]["report"]
        );
        let signal = cycle(&day, 'a', replay);
        let observation = &signal["state"]["observation"];
        assert_eq!(observation["decision"], "Plan");
        let plan = &observation["market"]["trade"];
        assert_eq!(
            (
                plan["entry"].as_f64(),
                plan["stop"].as_f64(),
                plan["target"].as_f64()
            ),
            (Some(0.000798), Some(0.000789), Some(0.000824))
        );
        assert_eq!(plan["placed"], false);
        assert!(signal["view"]["message"]
            .as_str()
            .unwrap()
            .contains("1D context unavailable"));
        let same_bar = cycle(&signal, 'a', replay);
        assert_eq!(same_bar["state"]["observation"]["market"]["trade"], *plan);
        let after_restart = cycle(&same_bar, 'b', replay);
        assert!(after_restart["state"]["observation"]["market"]["trade"].is_null());
        assert_eq!(
            after_restart["state"]["observation"]["market"]["report"],
            observation["market"]["report"]
        );
        assert_eq!(
            send("place_entry", &signal, json!({}), 'a')["status"],
            "rejected"
        );
        let broader = json!({"running":true,"scope":{"action":CYCLE,"access":{
            "version":2,"network":[{"origin":super::super::super::ORIGIN,"methods":["GET","POST"],"credential":null}],"credentials":{}
        }}});
        assert_eq!(
            send(CYCLE, &signal, json!({"execution":broader}), 'a')["status"],
            "rejected"
        );
    }

    #[test]
    fn active_gap_blocks_and_catchup_does_not_create_a_retroactive_plan() {
        let feed = |milliseconds: i64, gap: bool| {
            move |work: &Read, _: &Value| {
                if gap && matches!(work.step, Step::Page(_)) {
                    return mock_response("history", json!({"code":0,"data":[]}));
                }
                let mut work: Read = serde_json::from_value(json!(work)).unwrap();
                work.recorded_clock = Some(milliseconds);
                public_fixture_reply(work).unwrap()
            }
        };
        let initial = start("market");
        let warm = cycle(&initial, 'a', feed(DEMO_RECLAIM, false));
        let cursor = &warm["state"]["observation"]["market"]["report"]["cursor"];
        let blocked = cycle(&warm, 'a', feed(DEMO_CLOSE, true));
        assert!(blocked["state"]["observation"]["decision"]["Blocked"].is_string());
        assert_eq!(
            blocked["state"]["observation"]["market"]["report"]["cursor"],
            *cursor
        );
        assert!(blocked["state"]["observation"]["market"]["trade"].is_null());
        let resynced = cycle(&blocked, 'a', feed(DEMO_CLOSE, false));
        assert_eq!(resynced["state"]["observation"]["decision"], "Historical");
        assert!(resynced["state"]["observation"]["market"]["trade"].is_null());
        let pending = result(CYCLE, &warm, json!({}), 'a');
        assert_eq!(
            send(
                RESULT,
                &pending,
                json!({"result":mock_response("clock",
            json!({"code":0,"data":{"serverTime":DEMO_CLOSE}}))}),
                'b'
            )["status"],
            "rejected"
        );
    }
}
