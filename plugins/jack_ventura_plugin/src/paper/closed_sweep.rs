//! The resting order tracks the same closed-candle sweep as the Pine marker.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum ClosedSweep {
    Confirmed {
        page: CandlePage,
        edge: f64,
        rows: [f64; VOLUME_PROFILE_ROWS],
        relative_peak: f64,
        sweep_share: f64,
    },
    Skipped(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct EntrySweep {
    zone: EntryZone,
    from_open: i64,
    sweep: Option<Sweep>,
    result: Option<ClosedSweep>,
}

impl EntrySweep {
    pub(super) fn advance(&mut self, bars: &[Bar], config: &Configuration, atr: f64, span: i64) {
        let candle = &bars.last().expect("closed candle").0;
        if candle.0 < self.from_open || self.result.is_some() {
            return;
        }
        let buy = self.zone.buy;
        let (direction, extreme, range) = if buy {
            (-1.0, candle.3, config.sellside_sweep_atr * atr)
        } else {
            (1.0, candle.2, config.buyside_sweep_atr * atr)
        };
        let line = self.zone.line;
        if let Some(sweep) = &mut self.sweep {
            sweep.extend(candle, line, range, direction);
            if !sweep.active || (candle.0 - sweep.breach_open_ms) / span >= 100 {
                self.result = Some(ClosedSweep::Skipped(
                    "The sweep ended without a confirmed reclaim".into(),
                ));
                return;
            }
        } else if direction * (extreme - self.zone.far) > 0.0 {
            self.sweep = Some(Sweep::new(
                Geometry {
                    origin_ms: self.zone.origin_ms,
                    first_known_ms: self.zone.known_ms,
                    revised_ms: self.zone.known_ms,
                    line,
                    top: line.max(self.zone.far),
                    bottom: line.min(self.zone.far),
                },
                candle.0,
                extreme,
                range,
                direction,
            ));
        }
        if direction * (candle.4 - line) < 0.0 {
            if let Some(sweep) = &self.sweep {
                self.result = Some(closed_profile(bars, config, sweep, buy, span));
            }
        }
    }
}

fn closed_profile(
    bars: &[Bar],
    config: &Configuration,
    sweep: &Sweep,
    buy: bool,
    span: i64,
) -> ClosedSweep {
    let Some(grade) = sweep_volume(bars, sweep, config.volume_multiplier) else {
        return ClosedSweep::Skipped(
            "Closed sweep volume or its 20-candle baseline is incomplete".into(),
        );
    };
    if !grade.elevated {
        return ClosedSweep::Skipped(format!(
            "Sweep volume did not qualify (peak {:.2}x; {:.0}% inside)",
            grade.relative_peak,
            100.0 * grade.sweep_share,
        ));
    }
    let line = sweep.zone.line;
    let edge = sweep.drawn_extreme;
    let bottom = line.min(edge);
    let top = line.max(edge);
    let row_height = (top - bottom) / VOLUME_PROFILE_ROWS as f64;
    let mut rows = [0.0; VOLUME_PROFILE_ROWS];
    for Bar(candle, volume) in bars.iter().filter(|bar| bar.0 .0 >= sweep.breach_open_ms) {
        let volume = volume.expect("complete graded volumes");
        let (low, high) = (candle.3, candle.2);
        if high > low {
            for (i, row) in rows.iter_mut().enumerate() {
                let low_edge = bottom + i as f64 * row_height;
                let overlap = (high.min(low_edge + row_height) - low.max(low_edge)).max(0.0);
                *row += volume * overlap / (high - low);
            }
        } else if (bottom..=top).contains(&low) {
            let index = (((low - bottom) / row_height) as usize).min(VOLUME_PROFILE_ROWS - 1);
            rows[index] += volume;
        }
    }
    if buy {
        rows.reverse();
    }
    let end_ms = bars.last().expect("confirmed reclaim").0 .0 + span;
    ClosedSweep::Confirmed {
        page: CandlePage {
            timeframe: config.signal_timeframe.clone(),
            start_ms: sweep.breach_open_ms,
            end_ms,
            limit: (end_ms - sweep.breach_open_ms) / span,
        },
        edge,
        rows,
        relative_peak: grade.relative_peak,
        sweep_share: grade.sweep_share,
    }
}

impl Review {
    pub(crate) fn track_entry_sweep(
        &mut self,
        timeframe: &str,
        zone: EntryZone,
        placed_at: i64,
    ) -> Result<()> {
        let from_open = bar_open(placed_at, frame_span(timeframe)?);
        let frame = self
            .frames
            .get_mut(timeframe)
            .ok_or("Missing selected timeframe")?;
        frame.entry_sweep = Some(EntrySweep {
            zone,
            from_open,
            sweep: None,
            result: None,
        });
        Ok(())
    }

    pub(crate) fn entry_sweep(&self, timeframe: &str) -> Option<ClosedSweep> {
        let frame = self.frames.get(timeframe)?;
        match &frame.entry_sweep {
            Some(track) => track.result.clone(),
            None => Some(ClosedSweep::Skipped(
                "The selected timeframe snapshot was rebuilt; the original sweep is unavailable"
                    .into(),
            )),
        }
    }
}
