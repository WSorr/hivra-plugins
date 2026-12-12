use super::*;

pub(super) fn call(
    action: &str,
    previous: &Value,
    settings: Value,
    result: Value,
    generation: char,
) -> Value {
    call_with_execution(
        action,
        previous,
        settings,
        result,
        json!({"runner_generation":generation.to_string().repeat(64)}),
    )
}

fn call_with_execution(
    action: &str,
    previous: &Value,
    settings: Value,
    result: Value,
    execution: Value,
) -> Value {
    serde_json::from_slice(&evaluate(&serde_json::to_vec(&json!({
        "api_version":2, "schema_version":1, "plugin_id":ID,"host_method":"workspace",
        "action":action,"state":previous["state"],"context":previous["context"],"settings":settings,
        "result":result,"observed_at_ms":1_795_824_000_000_i64,
        "execution":execution
    })).unwrap())).unwrap()
}

fn passed(envelope: Value) -> Value {
    assert_eq!(envelope["status"], "executed", "{envelope}");
    envelope["result"].clone()
}

pub(super) fn replay(action: &str, previous: &Value, settings: Value) -> Value {
    let mut output = passed(call(action, previous, settings, Value::Null, 'a'));
    for _ in 0..180 {
        if output["requests"] == json!([]) {
            return output;
        }
        let request = &output["requests"][0];
        assert_eq!(request["kind"], "runtime.yield");
        output = passed(call(
            feed::CONTINUATION,
            &output,
            Value::Null,
            json!({"id":"recorded"}),
            'a',
        ));
    }
    panic!("Recorded continuation did not finish")
}

fn load(mode: Mode) -> Value {
    load_scenario(mode, Scenario::Priority)
}

pub(super) fn load_scenario(mode: Mode, scenario: Scenario) -> Value {
    replay(
        "load_ladder_demo",
        &Value::Null,
        json!({"mode":mode.label(),"risk_budget":"3","scenario":scenario.label()}),
    )
}

fn next(previous: &Value) -> Value {
    replay("advance_ladder_demo", previous, Value::Null)
}

fn state(output: &Value) -> State {
    serde_json::from_value(output["state"].clone()).unwrap()
}

#[test]
fn first_sweep_waits_for_an_intrabar_crossing_and_deduplicates_the_quote() {
    let opened = load(Mode::FirstSweep);
    let initial = state(&opened);
    assert!(initial.ladder.is_none());
    assert!(initial.first_sweep_quote.as_ref().unwrap().armed);
    assert!(opened["view"]["message"]
        .as_str()
        .unwrap()
        .contains("Paper orders: 0"));
    let active_open = initial.review.unwrap().closed_candle(ACTIVE).unwrap().0;
    let another_target = &opened["state"]["review"]["frames"]["30m"]["buyside"];
    assert!(!another_target.as_array().unwrap().is_empty());

    let crossed = next(&opened);
    let placed = state(&crossed);
    let ladder = placed
        .ladder
        .expect(crossed["view"]["message"].as_str().unwrap());
    assert!(ladder.zone.buy);
    assert_eq!(ladder.zone.line, 100.0);
    assert!(ladder.zone.known_ms < ladder.activated_at);
    assert_eq!(
        placed.review.unwrap().closed_candle(ACTIVE).unwrap().0,
        active_open
    );
    assert!((active_open + BAR..active_open + 2 * BAR).contains(&ladder.activated_at));
    assert!(ladder.zone.far > ladder.stop);
    assert_eq!(ladder.depth_edge, ladder.zone.far);
    assert_eq!(ladder.target.timeframe, "15m");
    assert_eq!(ladder.target.price, 114.0);
    assert_eq!(ladder.filled(), 0);
    assert!(placed.sweep.is_none());
    assert_eq!(crossed["view"]["rows"].as_array().unwrap().len(), 3);
    assert!(ladder.reserved_risk <= ladder.risk_budget);
    assert!(ladder
        .legs
        .windows(2)
        .all(|pair| pair[0].price > pair[1].price));
    let duplicate = next(&crossed);
    assert_eq!(crossed["state"]["ladder"], duplicate["state"]["ladder"]);
    assert_eq!(crossed["view"]["rows"], duplicate["view"]["rows"]);

    let partial = next(&duplicate);
    let part = state(&partial).ladder.unwrap();
    assert_eq!(part.quantity(part.filled()), 0.25, "legs={:?}", part.legs);
    assert!(part.legs[0].filled > 0 && part.legs[1].filled == 0 && part.legs[2].filled == 0);
    assert_eq!(part.target.price, ladder.target.price);
    let result = next(&partial);
    let closed = state(&result).ladder.unwrap();
    assert_eq!(closed.end.as_ref().unwrap().reason, "TP");
    assert_eq!(closed.end.as_ref().unwrap().closed_units, part.filled());
    let later = next(&result);
    assert_eq!(result["state"]["ladder"], later["state"]["ladder"]);
    assert!(result["view"]["rows"][1][4]
        .as_str()
        .unwrap()
        .contains("Cancelled"));
}

#[test]
fn first_sweep_uses_thirty_minutes_with_no_fifteen_minute_snapshot() {
    let opened = load_scenario(Mode::FirstSweep, Scenario::ThirtyMinutes);
    assert!(state(&opened)
        .review
        .unwrap()
        .closed_candle(ACTIVE)
        .is_none());
    assert!(state(&opened).ladder.is_none());
    let crossed = next(&opened);
    assert!(state(&crossed)
        .review
        .unwrap()
        .closed_candle(ACTIVE)
        .is_none());
    let ladder = state(&crossed)
        .ladder
        .expect(crossed["view"]["message"].as_str().unwrap());
    assert_eq!(ladder.target.timeframe, "30m");
    assert_eq!(ladder.target.price, 111.0);
    assert_eq!(ladder.activated_at.rem_euclid(BAR), 15_500);
    assert_eq!(ladder.filled(), 0);
    assert_eq!(crossed["view"]["rows"].as_array().unwrap().len(), 3);
    assert!(crossed["view"]["message"]
        .as_str()
        .unwrap()
        .contains("Fixed 30m TP 111"));
    let repeated = next(&crossed);
    assert_eq!(crossed["state"]["ladder"], repeated["state"]["ladder"]);
}

#[test]
fn daily_target_is_fixed_when_a_higher_priority_snapshot_recovers() {
    let opened = load_scenario(Mode::FirstSweep, Scenario::Daily);
    let crossed = next(&opened);
    let ladder = state(&crossed)
        .ladder
        .expect(crossed["view"]["message"].as_str().unwrap());
    assert_eq!(ladder.target.timeframe, "1d");
    assert_eq!(ladder.target.price, 113.0);
    assert!(crossed["view"]["message"]
        .as_str()
        .unwrap()
        .contains("Fixed 1D TP 113"));
    let after_recovery = next(&next(&crossed));
    let recovered = state(&after_recovery);
    let review = recovered.review.unwrap();
    assert!(review.frame_is_current(ACTIVE, recovered.market_clock.unwrap()));
    assert_eq!(
        review
            .ladder_target(true, 99.0, recovered.market_clock.unwrap())
            .unwrap()
            .timeframe,
        "15m"
    );
    assert_eq!(recovered.ladder.unwrap().target, ladder.target);
    assert_eq!(
        state(&next(&after_recovery)).ladder.unwrap().target,
        ladder.target
    );
}

#[test]
fn unready_or_missing_targets_block_with_a_reason_and_never_chase() {
    let mut opened = load_scenario(Mode::FirstSweep, Scenario::Daily);
    let review = &mut opened["state"]["review"]["frames"]["1d"];
    // Keep an otherwise eligible but stale target in the persisted snapshot.
    review["calculation"]["last_open"] =
        json!(review["calculation"]["last_open"].as_i64().unwrap() - 86_400_000);
    let crossed = next(&opened);
    assert!(state(&crossed).ladder.is_none());
    assert!(crossed["view"]["message"]
        .as_str()
        .unwrap()
        .contains("No eligible unused opposite zone in current 15m, 30m, 1H, 4H or 1D snapshots."));
    assert!(state(&next(&crossed)).ladder.is_none());
}

#[test]
fn first_sweep_rejects_an_inside_first_quote_or_gap_in_both_directions() {
    for buy in [true, false] {
        let zone = EntryZone {
            buy,
            line: 100.0,
            far: if buy { 98.0 } else { 102.0 },
            origin_ms: 0,
            known_ms: 0,
        };
        let book = |at, price| Book {
            at,
            bid: if buy { price - 0.01 } else { price },
            ask: if buy { price } else { price + 0.01 },
            bid_qty: None,
            ask_qty: None,
        };
        let mut state = State::default();
        let outside = if buy { 101.0 } else { 99.0 };
        let inside = if buy { 99.9 } else { 100.1 };
        assert_eq!(
            state.first_sweep_crossing(&zone, book(1, inside)),
            Some(false)
        );
        assert_eq!(
            state.first_sweep_crossing(&zone, book(2, outside)),
            Some(false)
        );
        let after_gap = 2 + QUOTE_MAX_AGE + 1;
        assert_eq!(
            state.first_sweep_crossing(&zone, book(after_gap, inside)),
            Some(false)
        );
        assert_eq!(
            state.first_sweep_crossing(&zone, book(after_gap + 1, outside)),
            Some(false)
        );
        assert_eq!(
            state.first_sweep_crossing(&zone, book(after_gap + 2, zone.line)),
            Some(false)
        );
        assert_eq!(
            state.first_sweep_crossing(&zone, book(after_gap + 3, inside)),
            Some(true)
        );
        assert_eq!(
            state.first_sweep_crossing(&zone, book(after_gap + 3, inside)),
            None
        );
        assert_eq!(
            state.first_sweep_crossing(&zone, book(after_gap + 4, inside)),
            Some(false)
        );
    }
}

#[test]
fn first_sweep_does_not_chase_a_crossing_that_passed_its_first_limit() {
    let mut state = state(&load(Mode::FirstSweep));
    let previous_quote = state.first_sweep_quote.as_ref().unwrap().at;
    let cursor = state
        .review
        .as_ref()
        .unwrap()
        .closed_candle(ACTIVE)
        .unwrap()
        .0;
    let sample = |at, ask| Book {
        at,
        bid: ask - 0.02,
        ask,
        bid_qty: Some(10.0),
        ask_qty: Some(10.0),
    };
    let crossed = sample(previous_quote + 1000, 99.5);
    state
        .decide(crossed.at, Some(cursor), Some(crossed), None)
        .unwrap();
    assert!(state.ladder.is_none());
    assert!(state.note.contains("would cross the current quote"));

    let still_inside = sample(previous_quote + 2000, 99.9);
    state
        .decide(still_inside.at, Some(cursor), Some(still_inside), None)
        .unwrap();
    assert!(state.ladder.is_none());
}

#[test]
fn retest_requires_the_four_hour_boundary_and_a_new_retest_quote() {
    let initial = load_scenario(Mode::ConfirmedRetest, Scenario::ThirtyMinutes);
    assert!(state(&initial).ladder.is_none(), "{}", initial["view"]);
    let swept = next(&initial);
    let before = state(&swept);
    assert!(before.ladder.is_none());
    assert!(before.sweep.as_ref().unwrap().reclaimed_at.is_none());
    let reclaim = next(&swept);
    let confirmed = state(&reclaim);
    let ladder = confirmed
        .ladder
        .expect(reclaim["view"]["message"].as_str().unwrap());
    let sweep = confirmed.sweep.unwrap();
    assert_eq!(sweep.extreme, 97.8);
    assert_eq!(ladder.depth_edge, 97.8);
    assert!(ladder.stop < 97.8);
    // At the reclaim, 30m has just closed and its previous snapshot is stale.
    assert_eq!(ladder.target.timeframe, "1h");
    assert_eq!(ladder.target.price, 112.0);
    assert_eq!(ladder.filled(), 0);
    assert!(ladder.activated_at >= sweep.reclaimed_at.unwrap());
    let partial = next(&reclaim);
    let part = state(&partial).ladder.unwrap();
    assert_eq!(part.quantity(part.filled()), 0.25, "legs={:?}", part.legs);
    let end = next(&partial);
    let closed = state(&end).ladder.unwrap();
    assert_eq!(closed.end.as_ref().unwrap().reason, "TP");
    assert_eq!(closed.end.as_ref().unwrap().closed_units, part.filled());
}

#[test]
fn older_first_sweep_replay_is_retired_without_replaying_its_orders() {
    let active = next(&load(Mode::FirstSweep));
    let mut previous = active["state"].clone();
    previous["paper_ladder_version"] = json!(1);
    previous
        .as_object_mut()
        .unwrap()
        .remove("first_sweep_quote");
    let migrated = passed(call(
        "open",
        &json!({"state": previous}),
        Value::Null,
        Value::Null,
        'a',
    ));
    assert_eq!(
        migrated["state"]["manual"][0]["ladder"],
        active["state"]["ladder"]
    );
    assert!(migrated["state"]["ladder"].is_null());
    assert!(migrated["state"]["review"].is_null());
    assert_eq!(migrated["state"]["step"], 0);
}

#[test]
fn replacement_and_restart_freeze_previous_exposure_and_discard_late_results() {
    let crossed = next(&load(Mode::FirstSweep));
    let partial = next(&next(&crossed));
    let pending = passed(call(
        "advance_ladder_demo",
        &partial,
        Value::Null,
        Value::Null,
        'a',
    ));
    let reopened = passed(call("open", &pending, Value::Null, Value::Null, 'b'));
    assert_eq!(
        reopened["state"]["manual"][0]["ladder"],
        partial["state"]["ladder"]
    );
    assert!(reopened["state"]["ladder"].is_null());
    let mismatch = json!({"state":reopened["state"],"context":pending["context"]});
    let late = call(
        feed::CONTINUATION,
        &mismatch,
        Value::Null,
        json!({"id":"recorded"}),
        'b',
    );
    assert_eq!(late["status"], "rejected");
    assert!(late["result"].is_null());
    let switched = passed(call_with_execution(
        "start_ladder_market",
        &partial,
        json!({"symbol":"ETH-USDT"}),
        Value::Null,
        json!({"preparing_start":true,"runner_generation":"a".repeat(64)}),
    ));
    assert_eq!(
        switched["state"]["manual"][0]["ladder"],
        partial["state"]["ladder"]
    );
    assert!(switched["state"]["ladder"].is_null());
    assert_eq!(switched["requests"], json!([]));
    assert_eq!(switched["view"]["schedule"]["access"], market_access());
    let scheduled = passed(call_with_execution(
        MARKET_CYCLE,
        &switched,
        Value::Null,
        Value::Null,
        json!({"running":true,"scope":switched["view"]["schedule"],"runner_generation":"a".repeat(64)}),
    ));
    assert_eq!(scheduled["requests"][0]["method"], "GET");
    assert!(scheduled["requests"][0].get("credential").is_none());
    let denied = call_with_execution(
        MARKET_CYCLE,
        &switched,
        Value::Null,
        Value::Null,
        json!({"running":true,"scope":{"action":MARKET_CYCLE,"access":{"network":[{"methods":["POST"]}]}},"runner_generation":"a".repeat(64)}),
    );
    assert_eq!(denied["status"], "rejected");
    let reopened_again = passed(call("open", &reopened, Value::Null, Value::Null, 'b'));
    assert_eq!(reopened_again["state"], reopened["state"]);
}

#[test]
fn price_precision_can_reject_a_collapsed_ladder() {
    let plan = Ladder::place(Activation {
        mode: Mode::FirstSweep,
        zone: EntryZone {
            buy: false,
            line: 100.0,
            far: 100.3,
            origin_ms: 0,
            known_ms: 0,
        },
        edge: 100.3,
        target: PaperTarget {
            timeframe: "15m".into(),
            price: 90.0,
            near_boundary: 91.0,
            zone_origin_ms: 0,
            zone_first_known_ms: 0,
        },
        tick: Tick {
            price_dp: 0,
            qty_dp: 3,
        },
        budget: 3.0,
        book: Book {
            at: 1000,
            bid: 99.0,
            ask: 99.1,
            bid_qty: None,
            ask_qty: None,
        },
    });
    assert!(plan.unwrap_err().contains("three distinct limits"));
}
