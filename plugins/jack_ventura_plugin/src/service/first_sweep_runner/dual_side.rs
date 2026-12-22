use super::{
    json, receipt_identity, scoped_positions, take_profit_note, zone_stop, CloseTrigger,
    PositionSide, Runner, StageOnePlan, Status, Value, R,
};
use crate::service::first_sweep::hybrid_add_on_id;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct OppositeSide {
    // The active side occupies Runner::stage_one through the entire request chain.
    pub(super) buy: bool,
    pub(super) plan: Option<StageOnePlan>,
    note: String,
    last_closed: Option<String>,
}

impl OppositeSide {
    pub(super) fn new(note: String) -> Self {
        Self {
            buy: false,
            plan: None,
            note,
            last_closed: None,
        }
    }

    pub(super) fn validate(&self, active: Option<&StageOnePlan>) -> R<()> {
        for (buy, plan) in [(self.buy, active), (!self.buy, self.plan.as_ref())] {
            if plan.is_some_and(|plan| {
                plan.zone.buy != buy || plan.position_side != PositionSide::hedge_entry(buy)
            }) {
                return Err("The saved entry does not match its hedge side".into());
            }
        }
        Ok(())
    }

    pub(super) fn present(
        &self,
        runner: &Runner,
        view: &mut Value,
        qty_dp: usize,
        price_dp: usize,
        manual: bool,
    ) {
        let mut messages = Vec::new();
        let mut details = Vec::new();
        let mut rows = Vec::new();
        for buy in [true, false] {
            let side = PositionSide::hedge_entry(buy).as_str();
            let (plan, note, closed) = if self.buy == buy {
                (&runner.stage_one, &runner.note, &runner.last_closed)
            } else {
                (&self.plan, &self.note, &self.last_closed)
            };
            messages.push(format!("{side} · {note}"));
            if let Some(plan) = plan {
                details.push(format!(
                    "{side} · liquidity line {:.*} · far boundary {:.*}.",
                    price_dp, plan.zone.line, price_dp, plan.zone.far
                ));
                if let Some(stop) = &plan.zone_stop {
                    details.push(stop.note(plan.stop_reference));
                    details.push(take_profit_note(plan));
                }
                if let Some(hybrid) = &plan.hybrid {
                    details.push(hybrid.description(&plan.zone));
                }
                let first = &plan.orders[0].leg.id;
                let far = hybrid_add_on_id(first, 1);
                for order in &plan.orders {
                    let leg = &order.leg;
                    let entry = if &leg.id == first {
                        "L1"
                    } else if leg.id == far {
                        "L3"
                    } else {
                        "L2"
                    };
                    rows.push(json!([
                        side,
                        entry,
                        format!("{:.*}", price_dp, leg.price),
                        format!("{:.*} / {:.*}", qty_dp, leg.filled, qty_dp, leg.quantity),
                        leg.exchange_id.as_deref().unwrap_or(""),
                        order
                            .note
                            .clone()
                            .unwrap_or_else(|| format!("{:?}", leg.status)),
                    ]));
                }
            }
            if let Some(closed) = closed {
                details.push(format!("{side} · {closed}"));
            }
        }
        if !manual {
            view["message"] = json!(messages.join("\n"));
        }
        view["details_title"] = json!("Long and short orders");
        let market = view["details"].as_str().unwrap_or("");
        view["details"] = json!([market, &details.join("\n\n")].join("\n\n").trim());
        view["columns"] = json!([
            "Side",
            "Entry",
            "Price",
            "Filled / Size",
            "Exchange order ID",
            "Status"
        ]);
        view["rows"] = json!(rows);
    }
}

impl Runner {
    pub(super) fn rotate_side(&mut self) {
        if let Some(side) = &mut self.dual_side {
            side.buy = !side.buy;
            std::mem::swap(&mut self.stage_one, &mut side.plan);
            std::mem::swap(&mut self.note, &mut side.note);
            std::mem::swap(&mut self.last_closed, &mut side.last_closed);
        }
    }

    pub(super) fn side_entry_is_flat(&self, data: &Value, symbol: &str) -> R<bool> {
        let Some(side) = &self.dual_side else {
            return Ok(scoped_positions(data, symbol, None)?
                .as_array()
                .unwrap()
                .is_empty());
        };
        let own = positions_for(data, symbol, PositionSide::hedge_entry(side.buy))?;
        if !own.as_array().unwrap().is_empty() {
            return Ok(false);
        }
        let other = positions_for(data, symbol, PositionSide::hedge_entry(!side.buy))?;
        match other.as_array().unwrap().as_slice() {
            [] => Ok(true),
            [row] => {
                let quantity = super::number(&row["quantity"])?;
                Ok(side.plan.as_ref().is_some_and(|plan| {
                    plan.position_confirmed
                        && !plan.exiting
                        && crate::same_price(
                            quantity,
                            plan.orders.iter().map(|order| order.leg.filled).sum(),
                        )
                }))
            }
            _ => Ok(false),
        }
    }

    pub(super) fn side_open_orders<'a>(
        &self,
        mut rows: Vec<&'a Value>,
        symbol: &str,
    ) -> Vec<&'a Value> {
        if let Some(other) = self.dual_side.as_ref().and_then(|side| side.plan.as_ref()) {
            rows.retain(|row| !identifies(other, symbol, row));
        }
        rows
    }
}

pub(super) fn positions_for(data: &Value, symbol: &str, side: PositionSide) -> R<Value> {
    let rows = data
        .as_array()
        .filter(|rows| rows.len() <= 64 && rows.iter().all(|row| row["symbol"] == symbol))
        .ok_or("Invalid position scope for this contract")?;
    let other = match side {
        PositionSide::Long => PositionSide::Short,
        PositionSide::Short => PositionSide::Long,
        PositionSide::Both => return Err("BingX Hedge Mode is required".into()),
    };
    let selected: Vec<&Value> = rows
        .iter()
        .filter(|row| row["positionSide"] != other.as_str())
        .collect();
    scoped_positions(&json!(selected), symbol, Some(side.as_str()))
}

fn identifies(plan: &StageOnePlan, symbol: &str, row: &Value) -> bool {
    if row["positionSide"] != plan.position_side.as_str() {
        return false;
    }
    let side = if plan.zone.buy { "BUY" } else { "SELL" };
    let is_entry = plan.orders.iter().any(|order| {
        order.leg.status != Status::Planned
            && receipt_identity(
                &order.leg,
                symbol,
                &order.kind,
                side,
                plan.position_side,
                row,
            )
            .is_ok()
    });
    is_entry
        || zone_stop::known_stop(plan).is_some_and(|stop| {
            stop.known_identity(&CloseTrigger::stop(plan, symbol), row)
                .is_some()
        })
        || plan.zone_take.as_ref().is_some_and(|take| {
            CloseTrigger::take(plan, symbol)
                .is_some_and(|trigger| take.known_identity(&trigger, row).is_some())
        })
}
