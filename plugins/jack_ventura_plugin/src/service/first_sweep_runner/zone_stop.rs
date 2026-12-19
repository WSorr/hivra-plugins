use super::{io, number, order_status, text, Leg, PositionSide, StageOnePlan, Status, Step};
use crate::service::{ORDER, R};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(in crate::service) struct ZoneStop {
    pub(super) fill_at: Option<i64>,
    pub(super) order: Option<StopOrder>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StopOrder {
    pub(super) exchange_id: Option<String>,
    pub(super) status: Status,
    pub(super) quantity: f64,
    pub(super) executed: f64,
}

impl ZoneStop {
    pub(super) fn working(&self) -> bool {
        self.order
            .as_ref()
            .is_some_and(|order| order.status == Status::Open && order.exchange_id.is_some())
    }

    pub(super) fn note(&self, trigger: f64) -> String {
        match self.order.as_ref() {
            None => "SL 0.1% beyond the zone · waiting for the first confirmed fill.".into(),
            Some(order) if self.working() => {
                format!(
                    "SL working at {trigger:.8} · order {}",
                    order.exchange_id.as_deref().unwrap()
                )
            }
            Some(order) if order.executed > 0.0 => {
                format!(
                    "SL executed quantity {} at trigger {trigger:.8}.",
                    order.executed
                )
            }
            Some(order) if order.status.terminal() => {
                "SL is no longer working. Check remaining exposure on BingX.".into()
            }
            Some(_) => {
                "SL delivery not confirmed. Check BingX; Jack will not send a duplicate.".into()
            }
        }
    }
}

pub(super) fn closing_side(buy: bool) -> &'static str {
    if buy {
        "SELL"
    } else {
        "BUY"
    }
}

impl StopOrder {
    pub(super) fn identifies(
        &self,
        symbol: &str,
        side: &str,
        position_side: PositionSide,
        trigger: f64,
        row: &Value,
    ) -> R<String> {
        self.receipt_id(symbol, side, position_side, trigger, row, false)
    }

    fn receipt_id(
        &self,
        symbol: &str,
        side: &str,
        position_side: PositionSide,
        trigger: f64,
        row: &Value,
        filled: bool,
    ) -> R<String> {
        let id = text(row.get("orderID").unwrap_or(&row["orderId"]))?;
        // An executed BingX stop can be returned as a reduce-only child of the original order.
        let filled_parent = self.exchange_id.as_ref().filter(|known| {
            filled
                && known.as_str() != id.as_str()
                && text(&row["triggerOrderId"]).is_ok_and(|parent| parent == known.as_str())
                && (row["reduceOnly"] == true || row["reduceOnly"] == "true")
        });
        if id.len() > 30
            || !id.bytes().all(|byte| byte.is_ascii_digit())
            || (filled_parent.is_none()
                && self.exchange_id.as_ref().is_some_and(|known| known != &id))
            || row["symbol"] != symbol
            || row["type"] != "STOP_MARKET"
            || row["positionSide"] != position_side.as_str()
            || row["side"] != side
            || !crate::same_price(number(&row["stopPrice"])?, trigger)
            || row
                .get("workingType")
                .is_some_and(|source| source != "CONTRACT_PRICE")
            || row.get("closePosition").is_some_and(|flag| {
                flag != true && flag != "true" && !(filled_parent.is_some() && flag == "")
            })
        {
            return Err("The stop receipt does not match the owned position and trigger".into());
        }
        Ok(filled_parent.cloned().unwrap_or(id))
    }

    pub(super) fn observe(
        &mut self,
        symbol: &str,
        side: &str,
        position_side: PositionSide,
        trigger: f64,
        raw: &Value,
    ) -> R<()> {
        let row = raw.get("order").unwrap_or(raw);
        let status = order_status(row)?;
        let executed = number(&row["executedQty"])?;
        let id = self.receipt_id(
            symbol,
            side,
            position_side,
            trigger,
            row,
            status == Status::Filled && executed > 0.0,
        )?;
        if executed < self.executed
            || (self.status.terminal() && (self.status != status || self.executed != executed))
            || (matches!(status, Status::Open | Status::Rejected) && executed != 0.0)
            || (matches!(status, Status::Filled | Status::Partial) && executed == 0.0)
        {
            return Err("Conflicting execution evidence for the position stop".into());
        }
        // A close-position stop can fill more than the quantity supplied with L1.
        self.executed = executed;
        self.status = status;
        self.exchange_id = Some(id);
        Ok(())
    }

    pub(super) fn from_leg(leg: &Leg) -> Self {
        Self {
            exchange_id: leg.exchange_id.clone(),
            status: leg.status,
            quantity: leg.quantity,
            executed: leg.filled,
        }
    }
}

pub(super) fn known_stop(plan: &StageOnePlan) -> Option<&StopOrder> {
    plan.zone_stop.as_ref()?.order.as_ref()
}

pub(super) fn read(plan: &StageOnePlan, symbol: &str, now: i64) -> Option<(Step, Value)> {
    read_with(plan, symbol, now, Step::ZoneStopExact)
}

pub(super) fn read_with(
    plan: &StageOnePlan,
    symbol: &str,
    now: i64,
    step: Step,
) -> Option<(Step, Value)> {
    let order = known_stop(plan)?;
    let id = order.exchange_id.as_ref()?;
    (!order.status.terminal()).then(|| {
        (
            step,
            io(
                ORDER,
                "GET",
                &[("symbol", symbol.into()), ("orderId", id.clone())],
                true,
                now,
            ),
        )
    })
}

pub(super) fn dispatch(
    plan: &mut StageOnePlan,
    account: &crate::AccountSnapshot,
    symbol: &str,
    quantity: f64,
    now: i64,
) -> R<(Step, Value)> {
    let stop = plan.zone_stop.as_mut().ok_or("Missing zone stop")?;
    let trigger = plan.stop_reference;
    if stop.order.is_some()
        || stop.fill_at.is_none()
        || quantity <= 0.0
        || trigger <= 0.0
        || !trigger.is_finite()
        || (if plan.zone.buy {
            trigger >= plan.zone.far
        } else {
            trigger <= plan.zone.far
        })
    {
        return Err("No valid unsubmitted stop for the confirmed fill".into());
    }
    let qty = format!("{:.*}", account.quantity_precision as usize, quantity);
    if !qty
        .parse::<f64>()
        .is_ok_and(|rounded| crate::same_price(rounded, quantity))
    {
        return Err("The confirmed position quantity does not fit the contract lot size".into());
    }
    let fields = [
        ("symbol", symbol.into()),
        ("side", closing_side(plan.zone.buy).into()),
        ("positionSide", plan.position_side.as_str().into()),
        ("type", "STOP_MARKET".into()),
        ("quantity", qty),
        (
            "stopPrice",
            format!("{:.*}", account.price_precision as usize, trigger),
        ),
        ("closePosition", "true".into()),
        ("workingType", "CONTRACT_PRICE".into()),
    ];
    stop.order = Some(StopOrder {
        exchange_id: None,
        status: Status::DeliveryUnknown,
        quantity,
        executed: 0.0,
    });
    Ok((Step::ZoneStopPosted, io(ORDER, "POST", &fields, true, now)))
}
