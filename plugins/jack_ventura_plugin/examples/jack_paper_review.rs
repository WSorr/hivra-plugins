//! Public BingX read-only smoke. Previous output can be reused as a checkpoint.
use hivra_jack_ventura_plugin::paper::{venue_time, Configuration, Review, VENUE_CLOCK_URL};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn public_get(url: &str) -> Result<Value, String> {
    for attempt in 0..=2 {
        std::thread::sleep(Duration::from_millis(if attempt == 0 {
            1100
        } else {
            attempt * 5000
        }));
        let output = Command::new("curl")
            .args([
                "-q",
                "--proto",
                "=https",
                "--silent",
                "--show-error",
                "--fail",
                "--max-time",
                "12",
                url,
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().into());
        }
        let raw: Value = serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
        if raw["code"] != 100410 || attempt == 2 {
            return Ok(raw);
        }
    }
    unreachable!()
}

fn run() -> Result<Value, String> {
    let mut args = std::env::args().skip(1);
    let symbol = args.next().ok_or(
        "Usage: jack_paper_review SYMBOL TIMEFRAME [CONTEXT_CSV|-] [PREVIOUS_OUTPUT.json]",
    )?;
    let signal_timeframe = args.next().ok_or("Missing signal timeframe")?;
    let context_timeframes = args
        .next()
        .filter(|value| value != "-")
        .map(|value| value.split(',').map(str::to_owned).collect())
        .unwrap_or_default();
    let config = Configuration {
        symbol,
        signal_timeframe,
        context_timeframes,
        ..Configuration::default()
    };
    let mut read_errors = Vec::new();
    let mut cold = true;
    let mut review = Review::new(config.clone())?;
    if let Some(path) = args.next() {
        let restored = std::fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                let previous: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                Review::restore(config.clone(), previous["checkpoint"].clone())
            });
        match restored {
            Ok(retained) => {
                review = retained;
                cold = false;
            }
            Err(reason) => read_errors.push(reason),
        }
    }
    if args.next().is_some() {
        return Err("Unexpected argument".into());
    }

    let venue_now = venue_time(&public_get(VENUE_CLOCK_URL)?)?;
    if cold || !review.plan(venue_now)?.is_empty() {
        review.assess_listing(&public_get(&review.contract_url())?, venue_now)?;
    }
    let mut listing_rechecked = false;
    let (plan, payloads) = 'renegotiate: loop {
        let plan = review.plan(venue_now)?;
        let mut payloads = BTreeMap::new();
        for page in &plan {
            match public_get(&page.public_url(&config.symbol)?) {
                Ok(raw) => {
                    if !listing_rechecked && Review::short_page(&raw, page.limit) {
                        listing_rechecked = true;
                        match public_get(&review.contract_url())
                            .and_then(|raw| review.assess_listing(&raw, venue_now))
                        {
                            Ok(true) => continue 'renegotiate,
                            Ok(false) => (),
                            Err(reason) => read_errors.push(reason),
                        }
                    }
                    payloads.insert((page.timeframe.clone(), page.start_ms), raw);
                }
                Err(reason) => read_errors.push(reason),
            }
        }
        break (plan, payloads);
    };
    let touch = review
        .touch_page(venue_now)
        .map(|page| {
            page.public_url(&config.symbol)
                .and_then(|url| public_get(&url))
        })
        .transpose()
        .unwrap_or_else(|reason| {
            read_errors.push(reason);
            None
        });
    let book = public_get(&review.book_url())
        .and_then(|raw| {
            let clock = venue_time(&public_get(VENUE_CLOCK_URL)?)?;
            Ok((raw, clock))
        })
        .map_err(|reason| read_errors.push(reason))
        .ok();
    let received_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    let mut cycle = review.apply(
        venue_now,
        &payloads,
        book.as_ref().map(|(raw, clock)| (raw, *clock)),
        touch.as_ref(),
    )?;
    for signal in &mut cycle.new_observations {
        if let Err(reason) = public_get(&signal.delta_page().public_url(&config.symbol)?)
            .and_then(|raw| signal.assess_reclaim_delta(&raw))
        {
            read_errors.push(reason);
        }
    }
    Ok(json!({
        "received_ms": received_ms,
        "history_requests": plan,
        "cycle": cycle,
        "read_errors": read_errors,
        "checkpoint": review.checkpoint()
    }))
}

fn main() {
    match run() {
        Ok(report) => println!("{report}"),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
