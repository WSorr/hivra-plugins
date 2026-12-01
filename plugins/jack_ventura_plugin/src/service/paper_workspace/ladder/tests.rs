use super::*;

pub(super) fn call(
    action: &str,
    previous: &Value,
    settings: Value,
    result: Value,
    generation: char,
) -> Value {
    serde_json::from_slice(&evaluate(&serde_json::to_vec(&json!({
        "api_version":2, "schema_version":1, "plugin_id":ID,"host_method":"workspace",
        "action":action,"state":previous["state"],"context":previous["context"],"settings":settings,
        "result":result,"observed_at_ms":1_795_824_000_000_i64,
        "execution":{"runner_generation":generation.to_string().repeat(64)}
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
    replay(
        "load_ladder_demo",
        &Value::Null,
        json!({"mode":mode.label(),"risk_budget":"3"}),
    )
}

fn next(previous: &Value) -> Value {
    replay("advance_ladder_demo", previous, Value::Null)
}

fn state(output: &Value) -> State {
    serde_json::from_value(output["state"].clone()).unwrap()
}

#[test]
fn first_sweep_places_before_reclaim_and_exits_only_the_partial_fill() {
    let opened = load(Mode::FirstSweep);
    let initial = state(&opened);
    let ladder = initial
        .ladder
        .expect(opened["view"]["message"].as_str().unwrap());
    assert!(ladder.zone.buy);
    assert_eq!(ladder.zone.line, 100.0);
    assert!(ladder.zone.known_ms < ladder.activated_at);
    assert!(ladder.zone.far > ladder.stop);
    assert_eq!(ladder.depth_edge, ladder.zone.far);
    assert_eq!(ladder.target.timeframe, "15m");
    assert_eq!(ladder.target.price, 114.0);
    assert_eq!(ladder.filled(), 0);
    assert!(initial.sweep.is_none());
    assert!(ladder.reserved_risk <= ladder.risk_budget);
    assert!(ladder
        .legs
        .windows(2)
        .all(|pair| pair[0].price > pair[1].price));
    let partial = next(&opened);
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
fn retest_requires_the_four_hour_boundary_and_a_new_retest_quote() {
    let initial = load(Mode::ConfirmedRetest);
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
    assert_eq!(ladder.target.price, 114.0);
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
fn replacement_and_restart_freeze_previous_exposure_and_discard_late_results() {
    let partial = next(&load(Mode::FirstSweep));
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
    let switched = passed(call(
        "start_ladder_market",
        &partial,
        json!({"symbol":"ETH-USDT"}),
        Value::Null,
        'a',
    ));
    assert_eq!(
        switched["state"]["manual"][0]["ladder"],
        partial["state"]["ladder"]
    );
    assert!(switched["state"]["ladder"].is_null());
    assert_eq!(switched["requests"][0]["method"], "GET");
    assert!(switched["requests"][0].get("credential").is_none());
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
