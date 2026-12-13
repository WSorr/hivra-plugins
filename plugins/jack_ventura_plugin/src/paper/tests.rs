use super::*;

const ICP: &str = include_str!("../../tests/fixtures/ICP-USDT-15m.json");
const MNT: &str = include_str!("../../tests/fixtures/MNT-USDT-5m.json");

#[test]
fn confirmed_entry_snapshot_remains_usable_while_next_candle_loads() {
    let mut review = Review::new(Configuration::default()).unwrap();
    review.enable_ladder_frame("5m");
    review.listing_ms = Some(0);
    let span = 300_000;
    let clock = 10 * span;
    let frame = review.frames.get_mut("5m").unwrap();
    frame.calculation.last_open = Some(expected_open(clock, span) - span);
    assert!(!review.frame_is_current("5m", clock));
    assert!(review.entry_snapshot_ready("5m", clock));
    assert!(!review.entry_snapshot_ready("5m", clock + span));
    review.frames.get_mut("5m").unwrap().interrupted = true;
    assert!(!review.entry_snapshot_ready("5m", clock));
}

fn fixture(raw: &str) -> (Value, Vec<Value>, i64) {
    let fixture: Value = serde_json::from_str(raw).unwrap();
    let bars = fixture["candles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            json!({
                "time": row[0], "open": row[1], "high": row[2],
                "low": row[3], "close": row[4], "volume": row[5],
            })
        })
        .collect();
    let end = fixture["metadata"]["end_ms"].as_i64().unwrap();
    (fixture, bars, end)
}

fn pages(plan: &[CandlePage], bars: &[Value]) -> BTreeMap<(String, i64), Value> {
    plan.iter()
        .map(|page| {
            let mut selected: Vec<_> = bars
                .iter()
                .filter(|bar| {
                    let t = bar["time"].as_i64().unwrap();
                    (page.start_ms..page.end_ms).contains(&t)
                })
                .collect();
            selected.reverse();
            (
                (page.timeframe.clone(), page.start_ms),
                json!({"code":0, "data":selected}),
            )
        })
        .collect()
}

#[cfg(feature = "jack-product")]
#[test]
fn entry_history_retains_old_unbreached_lines_not_shown_in_present_mode() {
    let span = 900_000;
    let start = 1_796_000_000_000 / span * span;
    let now = start + ENTRY_HISTORY_BARS * span;
    let bars: Vec<_> = (0..=ENTRY_HISTORY_BARS)
        .map(|i| {
            let (line, offset) = match i {
                0..=199 => (100.0, i),
                200..=399 => (110.0, i - 200),
                4_590.. => (120.0 + ((i - 4_590) / 100) as f64 * 10.0, (i - 4_590) % 100),
                _ => (115.0, -1),
            };
            let mid = line + 5.0;
            let high = line
                + if matches!(offset, 10 | 30 | 50) {
                    10.0
                } else {
                    6.0
                };
            let low = if i == 410 {
                105.0
            } else if matches!(offset, 20 | 40 | 60) {
                line
            } else {
                line + 4.0
            };
            json!({"time":start+i*span,"open":mid,"high":high,"low":low,"close":mid,"volume":100.0})
        })
        .collect();
    let settings = Settings {
        zone_timeframe: "15m".into(),
        detection_length: 7,
        margin: 6.9,
        ..Settings::default()
    };
    let stage = |review: &mut Review, clock| {
        let mut count = 0;
        while let Some(page) = review.workspace_page(clock).unwrap() {
            assert_eq!(page.timeframe, "15m");
            let raw = &pages(std::slice::from_ref(&page), &bars)
                [&(page.timeframe.clone(), page.start_ms)];
            review.stage_workspace_page(clock, &page, raw).unwrap();
            count += page.limit;
        }
        count
    };
    let mut historical = Review::for_entry(&settings).unwrap();
    assert!(historical.config.historical);
    assert_eq!(historical.config.visible_levels, 50);
    historical.listing_ms = Some(start);
    assert_eq!(stage(&mut historical, now), ENTRY_HISTORY_BARS);
    assert!(historical.entry_snapshot_ready("15m", now));
    let zones = historical.entry_zones_for("15m", now);
    let old = zones
        .iter()
        .find(|zone| zone.buy && zone.line == 100.0)
        .expect("an old unbreached sellside line must survive the warmup");
    assert_eq!(old.origin_ms, start + 20 * span);
    assert_eq!(old.known_ms, start + 62 * span);
    assert!(zones.iter().all(|zone| zone.line != 110.0 || !zone.buy));
    assert!(historical.frames["15m"].sellside.iter().any(|zone| {
        zone.geometry.line == 110.0 && matches!(zone.sweep, Some(ZoneSweep::Breach(_)))
    }));
    assert!(historical
        .entry_zones_for("15m", old.known_ms - 1)
        .iter()
        .all(|zone| zone.line != old.line || !zone.buy));
    let mut present = Review::for_entry(&settings).unwrap();
    present.config.historical = false;
    present.config.visible_levels = 3;
    present.listing_ms = Some(start);
    assert_eq!(stage(&mut present, now), ENTRY_HISTORY_BARS);
    assert!(present
        .entry_zones_for("15m", now)
        .iter()
        .all(|zone| { zone.line != old.line || !zone.buy }));
    let config = historical.config.clone();
    let mut restored = Review::restore(config, historical.checkpoint()).unwrap();
    assert_eq!(stage(&mut restored, now), 0);
    assert_eq!(stage(&mut restored, now + span), 1);
    assert!(restored.entry_zones_for("15m", now + span).contains(old));
    assert!(restored.entry_zones_for("1h", now + span).is_empty());
}

fn same(actual: &Value, expected: &Value, path: &str) {
    match expected {
        Value::Number(n) if n.is_f64() => {
            let a = actual
                .as_f64()
                .unwrap_or_else(|| panic!("Missing number at {path}"));
            let b = expected.as_f64().unwrap();
            assert!(
                (a - b).abs() <= b.abs().max(1.0) * 1e-12,
                "{path}: {a} versus {b}"
            );
        }
        Value::Object(expected) => {
            for (k, v) in expected {
                same(&actual[k], v, &format!("{path}.{k}"));
            }
        }
        Value::Array(expected) => {
            let actual = actual.as_array().unwrap();
            assert_eq!(actual.len(), expected.len(), "{path}");
            for (i, (a, b)) in actual.iter().zip(expected).enumerate() {
                same(a, b, &format!("{path}[{i}]"));
            }
        }
        _ => assert_eq!(actual, expected, "{path}"),
    }
}

fn config(fixture: &Value, case: &Value) -> Configuration {
    Configuration {
        symbol: fixture["metadata"]["symbol"].as_str().unwrap().into(),
        signal_timeframe: fixture["metadata"]["timeframe"].as_str().unwrap().into(),
        detection_length: case["detection_length"].as_u64().unwrap() as usize,
        visible_levels: case["visible_levels"].as_u64().unwrap() as usize,
        historical: case["historical"].as_bool().unwrap(),
        ..Configuration::default()
    }
}

#[test]
fn frozen_bingx_candles_match_the_rev46_oracle() {
    for input in [ICP, MNT] {
        let (fixture, bars, end) = fixture(input);
        for case in fixture["golden"].as_array().unwrap() {
            let config = config(&fixture, case);
            let mut review = Review::new(config.clone()).unwrap();
            let plan = review.plan(end).unwrap();
            assert_eq!(plan.iter().map(|p| p.limit).sum::<i64>(), 720);
            let result = review.apply(end, &pages(&plan, &bars), None, None).unwrap();
            assert!(result.closed_series_ready);
            assert!(!result.live_quote_ready);
            assert!(
                result.new_observations.is_empty(),
                "cold start emitted an observation"
            );
            let label = format!(
                "{} {} {} levels",
                config.symbol, config.detection_length, config.visible_levels
            );
            let frame = &result.frames[&config.signal_timeframe];
            same(&json!(frame.buyside), &case["buyside"], &label);
            same(&json!(frame.sellside), &case["sellside"], &label);
            same(&json!(result.backfilled_signals), &case["signals"], &label);
            let ids: std::collections::HashSet<_> =
                result.backfilled_signals.iter().map(|s| &s.id).collect();
            assert_eq!(ids.len(), result.backfilled_signals.len());
            assert!(review.plan(end).unwrap().is_empty());
            assert!(review
                .apply(end, &BTreeMap::new(), None, None)
                .unwrap()
                .backfilled_signals
                .is_empty());
        }
    }
}

fn extend_bars(bars: &[Value], start: i64, span: i64, count: i64) -> Vec<Value> {
    let mut output = bars.to_vec();
    for i in 0..count {
        let mut bar = bars[(204 + i as usize) % bars.len()].clone();
        bar["time"] = json!(start + i * span);
        output.push(bar);
    }
    output
}

#[test]
fn checkpoint_plus_incremental_candles_matches_full_processing_on_identical_history() {
    let (fixture, original, end) = fixture(ICP);
    let config = config(&fixture, &fixture["golden"][1]);
    let span = duration(&config.signal_timeframe).unwrap();
    let candles = extend_bars(&original, end, span, 16);
    let mut review = Review::new(config.clone()).unwrap();
    let cold = review.plan(end).unwrap();
    review
        .apply(end, &pages(&cold, &candles), None, None)
        .unwrap();
    let persisted = serde_json::from_str(&review.checkpoint().to_string()).unwrap();
    let mut review = Review::restore(config.clone(), persisted).unwrap();
    let key = &config.signal_timeframe;
    for i in 1..=16 {
        let now = end + i * span;
        let request = review.plan(now).unwrap();
        assert_eq!(request.len(), 1);
        assert_eq!(
            (request[0].start_ms, request[0].end_ms, request[0].limit),
            (now - span, now, 1)
        );
        let cycle = review
            .apply(now, &pages(&request, &candles), None, None)
            .unwrap();
        assert!(cycle.closed_series_ready);
        assert!(cycle.backfilled_signals.is_empty());
    }
    let mut full = ReviewFrame {
        formation_from_ms: Some(end - 501 * span),
        ..ReviewFrame::default()
    };
    for row in &candles {
        full.advance(
            Bar(
                service::candle(row).unwrap(),
                service::number(&row["volume"]).ok(),
            ),
            &config,
            key,
            span,
            Some("unused"),
        );
    }
    assert_eq!(json!(full), json!(review.frames[key]));
}

#[test]
fn required_gap_keeps_cursor_and_recovery_is_backfill_only() {
    let (fixture, bars, end) = fixture(ICP);
    let config = config(&fixture, &fixture["golden"][0]);
    let span = duration(&config.signal_timeframe).unwrap();
    let mut review = Review::new(config.clone()).unwrap();
    let boot = review.plan(end).unwrap();
    let mut data = pages(&boot, &bars);
    data.remove(&(config.signal_timeframe.clone(), boot[1].start_ms));
    let unready = review.apply(end, &data, None, None).unwrap();
    assert!(!unready.closed_series_ready);
    assert_eq!(unready.frames[&config.signal_timeframe].last_open_ms, None);

    review.apply(end, &pages(&boot, &bars), None, None).unwrap();
    let latest = end + span;
    let data = review.plan(latest).unwrap();
    let before = review.checkpoint();
    let not_ready = review.apply(latest, &BTreeMap::new(), None, None).unwrap();
    assert!(!not_ready.closed_series_ready);
    let after = review.checkpoint();
    assert_eq!(
        before["state"]["frames"]["15m"]["calculation"],
        after["state"]["frames"]["15m"]["calculation"]
    );
    let bars = extend_bars(&bars, end, span, 1);
    let catch_up = review
        .apply(latest, &pages(&data, &bars), None, None)
        .unwrap();
    assert!(catch_up.closed_series_ready);
    assert!(catch_up.new_observations.is_empty());

    let too_far = latest + 721 * span;
    let plan = review.plan(too_far).unwrap();
    assert_eq!(plan.iter().map(|p| p.limit).sum::<i64>(), 720);
    assert_eq!(plan[0].start_ms, too_far - 720 * span);
}

#[test]
fn a_context_gap_does_not_block_signal_history_and_unchanged_context_requests_nothing() {
    let (fixture, bars, end) = fixture(ICP);
    let mut config = config(&fixture, &fixture["golden"][0]);
    config.context_timeframes = vec!["4h".into(), "1d".into(), "1w".into()];
    let mut review = Review::new(config).unwrap();
    let plan = review.plan(end).unwrap();
    let signal_data = pages(
        &plan
            .iter()
            .filter(|p| p.timeframe == "15m")
            .cloned()
            .collect::<Vec<_>>(),
        &bars,
    );
    let first = review.apply(end, &signal_data, None, None).unwrap();
    assert!(first.closed_series_ready);
    for tf in ["4h", "1d", "1w"] {
        assert!(first.frames[tf].error.is_some());
        assert!(!first.frames[tf].closed_series_ready);
    }

    let mut data = BTreeMap::new();
    for page in review.plan(end).unwrap() {
        let step = frame_span(&page.timeframe).unwrap();
        let rows: Vec<_> = (0..page.limit)
            .map(|i| {
                json!({"time":page.start_ms + i*step, "open":"2", "high":"2.1",
                "low":"1.9", "close":"2", "volume":"1"})
            })
            .collect();
        data.insert(
            (page.timeframe.clone(), page.start_ms),
            json!({"code":0, "data":rows}),
        );
    }
    let sync = review.apply(end, &data, None, None).unwrap();
    assert!(sync.frames.values().all(|frame| frame.closed_series_ready));
    assert!(sync.backfilled_signals.is_empty());
    assert!(sync.new_observations.is_empty());
    assert!(review.plan(end + 1_000).unwrap().is_empty());
    let next = review.plan(end + 900_000).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].timeframe, "15m");
    assert_eq!(next[0].limit, 1);
}

#[test]
fn ordering_duplicates_open_bars_and_late_responses_are_checked() {
    let page = CandlePage {
        timeframe: "5m".into(),
        start_ms: 300_000,
        end_ms: 900_000,
        limit: 2,
    };
    let row =
        |time| json!({"time":time,"open":"2","high":"2.1","low":"1.9","close":"2","volume":"1"});
    let valid = json!({"code":0,"data":[row(600_000),row(300_000),row(600_000)]});
    let normalized = normalize_page(&page, &valid).unwrap();
    assert_eq!(
        normalized.iter().map(|b| b.0 .0).collect::<Vec<_>>(),
        [300_000, 600_000]
    );
    for bad in [
        json!({"code":0,"data":[row(300_000),row(900_000)]}),
        json!({"code":0,"data":[row(600_000)]}),
        json!({"code":100410,"msg":"rate limited"}),
        json!({"code":0,"data":[row(300_000),row(600_000),row(900_000)]}),
    ] {
        assert!(normalize_page(&page, &bad).is_err());
    }
    let mut changed = row(600_000);
    changed["close"] = json!("2.02");
    assert!(normalize_page(
        &page,
        &json!({"code":0,"data":[row(300_000),row(600_000),changed]})
    )
    .is_err());
}

#[test]
fn history_quote_and_closed_minute_coverage_have_independent_freshness() {
    let (fixture, bars, end) = fixture(ICP);
    let mut review = Review::new(config(&fixture, &fixture["golden"][0])).unwrap();
    let plan = review.plan(end).unwrap();
    review.apply(end, &pages(&plan, &bars), None, None).unwrap();
    let now = end + 2 * 60_000 + 1_000;
    assert!(review.plan(now).unwrap().is_empty());
    let quote = json!({"code":0, "data":{"book_ticker":{
        "symbol":"ICP-USDT", "bid_price":"2", "ask_price":"2.001", "time":now
    }}});
    let current = review
        .apply(now, &BTreeMap::new(), Some((&quote, now)), None)
        .unwrap();
    assert!(current.closed_series_ready);
    assert!(current.live_quote_ready);
    assert!(!current.touch_coverage_ready);
    let read = review.touch_page(now).unwrap();
    let touch = json!({"code":0,"data":[
        {"time":read.start_ms,"open":"2","high":"2","low":"2","close":"2","volume":"0"},
        {"time":read.end_ms-60_000,"open":"2","high":"2.1","low":"2","close":"2","volume":"1"}
    ]});
    let stale = review
        .apply(
            now,
            &BTreeMap::new(),
            Some((&quote, now + 60_001)),
            Some(&touch),
        )
        .unwrap();
    assert!(stale.closed_series_ready);
    assert!(!stale.live_quote_ready);
    assert!(stale.touch_coverage_ready);
    assert_eq!(stale.touch_coverage_through_ms, Some(end + 120_000));
    assert!(stale.touch_coverage_through_ms.unwrap() < now);
}

#[test]
fn checkpoint_cannot_switch_symbols_or_change_signal_timeframe() {
    let mut config = Configuration::default();
    let state = Review::new(config.clone()).unwrap().checkpoint();
    let mut damaged = state.clone();
    damaged["state"]["frames"]["15m"]["calculation"]["atr"] = json!(1.0);
    assert!(Review::restore(config.clone(), damaged).is_err());
    config.symbol = "ETH-USDT".into();
    assert!(Review::restore(config, state.clone()).is_err());
    let config = Configuration {
        signal_timeframe: "all".into(),
        ..Configuration::default()
    };
    assert!(Review::new(config).is_err());
    let config = Configuration {
        signal_timeframe: "1m".into(),
        ..Configuration::default()
    };
    assert!(Review::restore(config, state).is_err());
}

#[test]
fn mnt_reclaim_delta_is_advisory_and_checks_its_own_coverage() {
    let (fixture, bars, end) = fixture(MNT);
    let config = config(&fixture, &fixture["golden"][0]);
    let mut review = Review::new(config).unwrap();
    let plan = review.plan(end).unwrap();
    let mut cycle = review.apply(end, &pages(&plan, &bars), None, None).unwrap();

    for (when, file, expected_delta, expected_backing) in [
        (
            1795837500000,
            include_str!("../../tests/fixtures/MNT-buy-delta.json"),
            100.0,
            false,
        ),
        (
            1796032200000,
            include_str!("../../tests/fixtures/MNT-sell-delta.json"),
            99.43816450519921,
            false,
        ),
    ] {
        let signal = cycle
            .backfilled_signals
            .iter_mut()
            .find(|s| s.trigger_open_ms == when)
            .unwrap();
        let baseline = signal.clone();
        let raw: Value = serde_json::from_str(file).unwrap();
        signal.assess_reclaim_delta(&raw).unwrap();
        assert_eq!(baseline.id, signal.id);
        assert_eq!(baseline.side, signal.side);
        assert!((signal.estimated_reclaim_delta_percent.unwrap() - expected_delta).abs() < 1e-9);
        assert_eq!(signal.volume_backed, Some(expected_backing));
        assert_eq!(
            signal.estimated_volume.as_ref().unwrap().elevated,
            signal.side == "SELL"
        );
        let mut incomplete = raw;
        incomplete["data"].as_array_mut().unwrap().remove(0);
        assert!(signal.assess_reclaim_delta(&incomplete).is_err());
        assert_eq!(signal, &baseline);
    }
}

#[test]
fn a_confirmed_warm_reclaim_is_reported_once_and_recovery_does_not_reissue_it() {
    let (fixture, bars, _) = fixture(MNT);
    let config = config(&fixture, &fixture["golden"][0]);
    let span = duration(&config.signal_timeframe).unwrap();
    let trigger = 1796032200000;
    let mut review = Review::new(config.clone()).unwrap();
    let frame = review.frames.get_mut("5m").unwrap();
    let mut prefix_count = 0;
    for row in bars
        .iter()
        .take_while(|row| row["time"].as_i64().unwrap() < trigger)
    {
        frame.advance(
            Bar(
                service::candle(row).unwrap(),
                service::number(&row["volume"]).ok(),
            ),
            &config,
            "5m",
            span,
            Some("unused"),
        );
        prefix_count += 1;
    }
    assert!(prefix_count > 600);
    review.last_venue_time_ms = Some(trigger);
    let checkpoint = review.checkpoint();
    let now = trigger + span;
    let plan = review.plan(now).unwrap();
    assert_eq!(plan[0].limit, 1);
    let response = pages(&plan, &bars);
    let report = review.apply(now, &response, None, None).unwrap();
    let [signal] = report.new_observations.as_slice() else {
        panic!("Expected one confirmed reclaim")
    };
    assert_eq!(signal.side, "SELL");
    assert_eq!(signal.trigger_open_ms, trigger);
    let mut restored = Review::restore(config.clone(), review.checkpoint()).unwrap();
    let retry = restored.apply(now, &response, None, None).unwrap();
    assert!(retry.new_observations.is_empty());
    assert!(retry.backfilled_signals.is_empty());

    let mut interrupted = Review::restore(config, checkpoint).unwrap();
    let missing = interrupted
        .apply(now, &BTreeMap::new(), None, None)
        .unwrap();
    assert!(!missing.closed_series_ready);
    assert!(missing.new_observations.is_empty());
    let recovery = interrupted.apply(now, &response, None, None).unwrap();
    assert!(recovery.new_observations.is_empty());
    assert_eq!(recovery.backfilled_signals[0].id, signal.id);
}

#[test]
fn touches_and_exact_edges_do_not_signal_and_last_matching_zone_wins_each_side() {
    fn zone(origin_ms: i64, line: f64) -> Zone {
        Zone {
            geometry: Geometry {
                origin_ms,
                first_known_ms: 0,
                revised_ms: 0,
                line,
                top: line + 1.0,
                bottom: line - 1.0,
            },
            touched: false,
            sweep: None,
        }
    }
    let mut frame = ReviewFrame {
        calculation: Frame {
            atr: Some(5.0),
            ..Frame::default()
        },
        buyside: vec![zone(4, 106.0), zone(2, 104.0)],
        sellside: vec![zone(3, 96.0), zone(1, 95.0)],
        ..ReviewFrame::default()
    };
    let config = Configuration::default();
    let step = 900_000;
    let edge = Bar(Candle(0, 100.0, 105.0, 95.0, 100.0), Some(1.0));
    assert!(frame
        .advance(edge, &config, "15m", step, Some("settings"))
        .is_empty());
    assert!(frame.buyside[1].touched);
    assert!(frame.buyside[1].sweep.is_none());
    assert!(frame.sellside[0].touched);
    assert!(frame.sellside[0].sweep.is_none());

    let cross = Bar(Candle(step, 100.0, 108.0, 92.0, 100.0), Some(1.0));
    let signals = frame.advance(cross, &config, "15m", step, Some("settings"));
    assert_eq!(
        signals
            .iter()
            .map(|s| (s.side, s.zone.origin_ms))
            .collect::<Vec<_>>(),
        [("SELL", 2), ("BUY", 1)]
    );
    assert!(frame
        .buyside
        .iter()
        .chain(&frame.sellside)
        .all(|z| matches!(&z.sweep, Some(ZoneSweep::Review(sweep)) if sweep.fired)));
    let another = Bar(Candle(2 * step, 100.0, 108.0, 92.0, 100.0), Some(1.0));
    assert!(frame
        .advance(another, &config, "15m", step, Some("settings"))
        .is_empty());
}

#[test]
fn mnt_reclaim_moves_with_a_longer_warmup_while_later_anchor_stays_identical() {
    let (fixture, short, _) = fixture(MNT);
    let config = config(&fixture, &fixture["golden"][0]);
    let step = duration("5m").unwrap();
    let prefix: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/MNT-USDT-5m-prefix.json")).unwrap();
    let previous = prefix["candles"].as_array().unwrap().iter().map(|row| {
        json!({"time":row[0], "open":row[1], "high":row[2], "low":row[3], "close":row[4], "volume":row[5]})
    }).collect::<Vec<_>>();
    assert_eq!(
        previous.last().unwrap()["time"].as_i64().unwrap() + step,
        short[0]["time"].as_i64().unwrap()
    );
    let replay = |prefix: &[Value]| {
        let mut frame = ReviewFrame::default();
        prefix
            .iter()
            .chain(&short)
            .flat_map(|row| {
                let bar = Bar(
                    service::candle(row).unwrap(),
                    service::number(&row["volume"]).ok(),
                );
                frame.advance(bar, &config, "5m", step, Some("settings"))
            })
            .collect::<Vec<_>>()
    };
    let bounded = replay(&[]);
    let extended = replay(&previous);
    let before = bounded
        .iter()
        .find(|signal| signal.trigger_open_ms == 1795837500000)
        .unwrap();
    assert_eq!(
        (before.side, before.zone.line, before.reclaim_close),
        ("BUY", 0.3663, 0.3668)
    );
    assert!(!extended
        .iter()
        .any(|signal| signal.trigger_open_ms == before.trigger_open_ms));
    let after = extended
        .iter()
        .find(|signal| signal.trigger_open_ms == 1795838100000)
        .unwrap();
    assert_eq!(
        (after.side, after.zone.line, after.reclaim_close),
        ("BUY", 0.3668, 0.3671)
    );
    let later = |signals: Vec<Signal>| {
        signals
            .into_iter()
            .find(|signal| signal.trigger_open_ms == 1796032200000)
            .unwrap()
    };
    let (mut bounded, mut extended) = (later(bounded), later(extended));
    let target_a = bounded.paper_target.take().unwrap();
    let target_b = extended.paper_target.take().unwrap();
    assert_eq!(bounded, extended);
    assert_eq!(target_a.price, target_b.price);
    assert_eq!(target_a.zone_origin_ms, target_b.zone_origin_ms);
}

#[test]
fn missing_volume_never_removes_an_ohlc_signal() {
    let (fixture, mut bars, end) = fixture(MNT);
    let config = config(&fixture, &fixture["golden"][0]);
    let trigger = 1796032200000;
    bars.iter_mut().find(|row| row["time"] == trigger).unwrap()["volume"] = Value::Null;
    let mut review = Review::new(config).unwrap();
    let plan = review.plan(end).unwrap();
    let cold = review.apply(end, &pages(&plan, &bars), None, None).unwrap();
    assert!(cold.closed_series_ready);
    let sell = cold
        .backfilled_signals
        .iter()
        .find(|signal| signal.trigger_open_ms == trigger)
        .unwrap();
    assert_eq!(sell.side, "SELL");
    assert!(sell.estimated_volume.is_none());
    assert!(sell.estimated_reclaim_delta_percent.is_none());
}

#[test]
fn only_verified_listing_can_shorten_the_leading_window_and_internal_gaps_still_fail() {
    let (fixture, bars, end) = fixture(ICP);
    let config = config(&fixture, &fixture["golden"][0]);
    let mut review = Review::new(config.clone()).unwrap();
    let span = duration("15m").unwrap();
    let launch = end - 3 * span + 30_000;
    for rejected in [
        json!({"code":0,"data":[{"symbol":"MNT-USDT","launchTime":launch}]}),
        json!({"code":0,"data":[{"symbol":"ICP-USDT","launchTime":end+1}]}),
        json!({"code":0,"data":[{"symbol":"ICP-USDT","launchTime":launch},{"symbol":"ICP-USDT","launchTime":launch}]}),
    ] {
        assert!(review.assess_listing(&rejected, end).is_err());
        assert_eq!(
            review
                .plan(end)
                .unwrap()
                .iter()
                .map(|p| p.limit)
                .sum::<i64>(),
            720
        );
    }
    let evidence = json!({"code":0,"data":[{"symbol":"ICP-USDT","launchTime":launch}]});
    review.assess_listing(&evidence, end).unwrap();
    let plan = review.plan(end).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!((plan[0].start_ms, plan[0].limit), (end - 2 * span, 2));
    let mut missing = pages(&plan, &bars);
    missing.values_mut().next().unwrap()["data"]
        .as_array_mut()
        .unwrap()
        .remove(1);
    let incomplete = review.apply(end, &missing, None, None).unwrap();
    assert!(!incomplete.closed_series_ready);
    let complete = review.apply(end, &pages(&plan, &bars), None, None).unwrap();
    assert!(complete.closed_series_ready);
    assert!(complete.new_observations.is_empty());
    assert!(Review::restore(config, review.checkpoint())
        .unwrap()
        .plan(end)
        .unwrap()
        .is_empty());
}

#[test]
fn same_frame_target_must_be_unclaimed_at_reclaim_and_stays_fixed_in_the_event() {
    fn zone(line: f64, touched: bool) -> Zone {
        Zone {
            geometry: Geometry {
                origin_ms: 0,
                first_known_ms: 0,
                revised_ms: 0,
                line,
                top: line + 0.5,
                bottom: line - 0.5,
            },
            touched,
            sweep: None,
        }
    }
    let config = Configuration::default();
    let mut frame = ReviewFrame {
        calculation: Frame {
            atr: Some(5.0),
            ..Frame::default()
        },
        buyside: vec![zone(104.0, false)],
        sellside: vec![
            zone(101.0, false),
            zone(98.0, true),
            zone(96.0, false),
            zone(92.0, false),
        ],
        ..ReviewFrame::default()
    };
    let span = duration("15m").unwrap();
    let candle = Bar(Candle(span, 102.0, 110.0, 101.0, 102.0), Some(1.0));
    let signals = frame.advance(candle.clone(), &config, "15m", span, Some("settings"));
    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0].side, "SELL");
    let target = signals[0].paper_target.as_ref().unwrap();
    assert_eq!(target.timeframe, "15m");
    assert_eq!(target.price, 96.0);
    assert_eq!(target.near_boundary, 96.5);

    let next = Bar(Candle(2 * span, 102.0, 103.0, 95.0, 101.0), Some(1.0));
    frame.advance(next, &config, "15m", span, Some("settings"));
    assert!(frame.sellside[2].touched);
    assert_eq!(signals[0].paper_target.as_ref(), Some(target));

    let mut no_target = ReviewFrame {
        calculation: Frame {
            atr: Some(5.0),
            ..Frame::default()
        },
        buyside: vec![zone(104.0, false)],
        sellside: vec![zone(101.0, false), zone(98.0, true)],
        ..ReviewFrame::default()
    };
    let signals = no_target.advance(candle.clone(), &config, "15m", span, Some("settings"));
    assert!(signals[0].paper_target.is_none());
    assert!(no_target
        .advance(candle, &config, "1m", 60_000, Some("settings"))
        .is_empty());
}

#[test]
fn weekly_bingx_fixture_uses_monday_and_remains_current_until_next_monday() {
    let source: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/ZIL-USDT-runtime-lanes.json"
    ))
    .unwrap();
    let opens: Vec<i64> = source["weekly"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["time"].as_i64().unwrap())
        .collect();
    let monday = *opens.iter().max().unwrap() + WEEK_MS;
    let page = CandlePage {
        timeframe: "1w".into(),
        start_ms: monday - 4 * WEEK_MS,
        end_ms: monday,
        limit: 4,
    };
    assert_eq!(expected_open(monday, WEEK_MS), monday - WEEK_MS);
    assert_eq!(
        expected_open(monday + WEEK_MS - 1, WEEK_MS),
        monday - WEEK_MS
    );
    assert_eq!(expected_open(monday - 1, WEEK_MS), monday - 2 * WEEK_MS);
    assert_eq!((monday - MONDAY_MS) % WEEK_MS, 0);
    assert_ne!(monday % WEEK_MS, 0);
    assert_eq!(normalize_page(&page, &source["weekly"]).unwrap().len(), 4);
}
