use super::{io, number, order_status, text, Leg, PositionSide, StageOnePlan, Status, Step};
use crate::service::{ORDER, R};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(in crate::service) struct ZoneStop {
    pub(super) fill_at: Option<i64>,
    pub(super) order: Option<CloseOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) verification_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::service) struct CloseOrder {
    pub(super) exchange_id: Option<String>,
    pub(super) status: Status,
    pub(super) quantity: f64,
    pub(super) executed: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) observed_trigger: Option<f64>,
    // A replacement placed outside this run can protect the position, but
    // observing it does not grant permission to cancel it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) external: bool,
}

pub(super) struct CloseTrigger<'a> {
    pub(super) symbol: &'a str,
    pub(super) kind: &'a str,
    pub(super) side: &'a str,
    pub(super) position_side: PositionSide,
    pub(super) price: f64,
}

impl<'a> CloseTrigger<'a> {
    pub(super) fn stop(plan: &StageOnePlan, symbol: &'a str) -> Self {
        let price = known_stop(plan)
            .and_then(|order| order.observed_trigger)
            .unwrap_or(plan.stop_reference);
        Self::new(plan, symbol, "STOP_MARKET", price)
    }

    pub(super) fn take(plan: &StageOnePlan, symbol: &'a str) -> Option<Self> {
        Some(Self::new(
            plan,
            symbol,
            "TAKE_PROFIT_MARKET",
            plan.zone_take
                .as_ref()
                .and_then(|order| order.observed_trigger)
                .unwrap_or(plan.target.as_ref()?.price),
        ))
    }

    pub(super) fn new(plan: &StageOnePlan, symbol: &'a str, kind: &'a str, price: f64) -> Self {
        Self {
            symbol,
            kind,
            side: closing_side(plan.zone.buy),
            position_side: plan.position_side,
            price,
        }
    }

    pub(super) fn dispatch(
        &self,
        account: &crate::AccountSnapshot,
        quantity: f64,
        now: i64,
    ) -> R<(CloseOrder, Value)> {
        let qty = format!("{:.*}", account.quantity_precision as usize, quantity);
        if !quantity.is_finite()
            || quantity <= 0.0
            || !qty
                .parse::<f64>()
                .is_ok_and(|rounded| crate::same_price(rounded, quantity))
        {
            return Err(
                "The confirmed position quantity does not fit the contract lot size".into(),
            );
        }
        let fields = [
            ("symbol", self.symbol.into()),
            ("side", self.side.into()),
            ("positionSide", self.position_side.as_str().into()),
            ("type", self.kind.into()),
            ("quantity", qty),
            (
                "stopPrice",
                format!("{:.*}", account.price_precision as usize, self.price),
            ),
            ("closePosition", "true".into()),
            ("workingType", "CONTRACT_PRICE".into()),
        ];
        let order = CloseOrder {
            exchange_id: None,
            status: Status::DeliveryUnknown,
            quantity,
            executed: 0.0,
            observed_trigger: None,
            external: false,
        };
        Ok((order, io(ORDER, "POST", &fields, true, now)))
    }
}

impl ZoneStop {
    pub(super) fn working(&self) -> bool {
        self.verification_error.is_none() && self.order.as_ref().is_some_and(CloseOrder::working)
    }

    pub(super) fn locks_profit(&self, plan: &StageOnePlan) -> bool {
        let Some(position) = &plan.confirmed_position else {
            return false;
        };
        let Some(price) = self.order.as_ref().and_then(|order| order.observed_trigger) else {
            return false;
        };
        let entry = position.average_price;
        if crate::same_price(price, entry) || crate::same_price(price, plan.stop_reference) {
            return false;
        }
        if plan.zone.buy {
            price > entry
        } else {
            price < entry
        }
    }

    pub(super) fn note(&self, trigger: f64) -> String {
        if let Some(reason) = &self.verification_error {
            return format!("SL verification blocked · {reason}.");
        }
        match self.order.as_ref() {
            None => format!("SL planned at {trigger:.8} · waiting for the first confirmed fill."),
            Some(order) if self.working() => {
                let trigger = order.observed_trigger.unwrap_or(trigger);
                format!(
                    "SL working at {trigger:.8} · order {}",
                    order.exchange_id.as_deref().unwrap()
                )
            }
            Some(order) if order.executed > 0.0 => {
                let trigger = order.observed_trigger.unwrap_or(trigger);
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

impl CloseOrder {
    pub(super) fn working(&self) -> bool {
        self.status == Status::Open && self.exchange_id.is_some()
    }

    pub(super) fn unidentified(&self) -> bool {
        self.status == Status::DeliveryUnknown && self.exchange_id.is_none()
    }

    pub(super) fn identifies(&self, trigger: &CloseTrigger<'_>, row: &Value) -> R<String> {
        self.receipt_id(trigger, row, None)
    }

    pub(super) fn known_identity(&self, trigger: &CloseTrigger<'_>, row: &Value) -> Option<String> {
        self.exchange_id.as_ref()?;
        self.order_identity(trigger, row, None)
            .ok()
            .map(|(id, _)| id)
    }

    fn order_identity(
        &self,
        trigger: &CloseTrigger<'_>,
        row: &Value,
        execution: Option<(Status, f64)>,
    ) -> R<(String, bool)> {
        let id = text(row.get("orderID").unwrap_or(&row["orderId"]))?;
        // BingX can return an executed conditional as a reduce-only child.
        let filled_parent = self.exchange_id.as_ref().filter(|known| {
            matches!(execution, Some((Status::Filled, quantity)) if quantity > 0.0)
                && known.as_str() != id.as_str()
                && text(&row["triggerOrderId"]).is_ok_and(|parent| parent == known.as_str())
                && (row["reduceOnly"] == true || row["reduceOnly"] == "true")
        });
        if id.len() > 30
            || !id.bytes().all(|byte| byte.is_ascii_digit())
            || (filled_parent.is_none()
                && self.exchange_id.as_ref().is_some_and(|known| known != &id))
            || row["symbol"] != trigger.symbol
            || row["type"] != trigger.kind
            || row["positionSide"] != trigger.position_side.as_str()
            || row["side"] != trigger.side
        {
            return Err(
                "The closing order receipt does not match the owned position and trigger".into(),
            );
        }
        Ok((
            filled_parent.cloned().unwrap_or(id),
            filled_parent.is_some(),
        ))
    }

    fn receipt_id(
        &self,
        trigger: &CloseTrigger<'_>,
        row: &Value,
        execution: Option<(Status, f64)>,
    ) -> R<String> {
        let (id, filled_child) = self.order_identity(trigger, row, execution)?;
        // A terminal receipt for a known order establishes its disposition.
        // Any still-working protection must match the configured terms.
        if self.exchange_id.as_ref() == Some(&id)
            && execution.is_some_and(|(status, _)| status.terminal())
        {
            return Ok(id);
        }
        let reported = number(&row["stopPrice"])?;
        if !crate::same_price(reported, trigger.price) {
            return Err(format!(
                "The closing order receipt does not match the owned position and trigger · expected {:.8}, BingX reports {reported:.8}",
                trigger.price
            ));
        }
        if row
            .get("workingType")
            .is_some_and(|source| source != "CONTRACT_PRICE")
            || row
                .get("closePosition")
                .is_some_and(|flag| flag != true && flag != "true" && !(filled_child && flag == ""))
        {
            return Err(
                "The closing order receipt does not match the owned position and trigger".into(),
            );
        }
        Ok(id)
    }

    // Only an exact read of an already identified, full-position order can
    // change its trigger. Submission receipts and final write checks stay strict.
    pub(super) fn reconcile(
        &mut self,
        trigger: &CloseTrigger<'_>,
        raw: &Value,
        allow_edit: bool,
    ) -> R<()> {
        let row = raw.get("order").unwrap_or(raw);
        if allow_edit
            && self.working()
            && order_status(row)? == Status::Open
            && (row["closePosition"] == true || row["closePosition"] == "true")
            && row["workingType"] == "CONTRACT_PRICE"
        {
            let price = number(&row["stopPrice"])?;
            if price.is_finite() && price > 0.0 {
                return self.observe(&CloseTrigger { price, ..*trigger }, raw);
            }
        }
        self.observe(trigger, raw)
    }

    pub(super) fn observe(&mut self, trigger: &CloseTrigger<'_>, raw: &Value) -> R<()> {
        let row = raw.get("order").unwrap_or(raw);
        let status = order_status(row)?;
        let executed = number(&row["executedQty"])?;
        let id = self.receipt_id(trigger, row, Some((status, executed)))?;
        if executed < self.executed
            || (self.status.terminal() && (self.status != status || self.executed != executed))
            || (matches!(status, Status::Open | Status::Rejected) && executed != 0.0)
            || (matches!(status, Status::Filled | Status::Partial) && executed == 0.0)
        {
            return Err("Conflicting execution evidence for the closing order".into());
        }
        // A close-position order also covers later fills.
        self.executed = executed;
        self.status = status;
        self.exchange_id = Some(id);
        self.observed_trigger = number(&row["stopPrice"]).ok().filter(|price| *price > 0.0);
        Ok(())
    }

    pub(super) fn replacement(plan: &StageOnePlan, symbol: &str, row: &Value) -> R<Self> {
        let position = plan
            .confirmed_position
            .as_ref()
            .ok_or("Missing confirmed position")?;
        let old = known_stop(plan).ok_or("Missing previous stop")?;
        let price = number(&row["stopPrice"])?;
        if old.status != Status::Cancelled
            || old.executed != 0.0
            || old.exchange_id.is_none()
            || order_status(row)? != Status::Open
            || !(row["closePosition"] == true || row["closePosition"] == "true")
            || row["workingType"] != "CONTRACT_PRICE"
            || !price.is_finite()
            || price <= 0.0
        {
            return Err("Missing a verified full-position stop after cancellation".into());
        }
        // Regular hedge-mode receipts may omit the position ID.
        for key in ["positionId", "positionID"] {
            if let Some(value) = row
                .get(key)
                .filter(|v| !v.is_null() && *v != "" && *v != "0" && *v != 0)
            {
                if text(value)? != position.position_id {
                    return Err("The replacement stop belongs to a different position".into());
                }
            }
        }
        let mut next = Self {
            exchange_id: None,
            status: Status::DeliveryUnknown,
            quantity: position.quantity,
            executed: 0.0,
            observed_trigger: None,
            external: true,
        };
        next.observe(&CloseTrigger::new(plan, symbol, "STOP_MARKET", price), row)?;
        if next.exchange_id == old.exchange_id || next.exchange_id.as_deref() == Some("0") {
            return Err("Missing a distinct working stop ID".into());
        }
        Ok(next)
    }

    pub(super) fn from_leg(leg: &Leg) -> Self {
        Self {
            exchange_id: leg.exchange_id.clone(),
            status: leg.status,
            quantity: leg.quantity,
            executed: leg.filled,
            observed_trigger: None,
            external: false,
        }
    }

    pub(super) fn read(&self, symbol: &str, now: i64, step: Step) -> Option<(Step, Value)> {
        let id = self.exchange_id.as_ref()?;
        (!self.status.terminal()).then(|| {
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
}

pub(super) fn known_stop(plan: &StageOnePlan) -> Option<&CloseOrder> {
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
    known_stop(plan)?.read(symbol, now, step)
}

pub(super) fn dispatch(
    plan: &mut StageOnePlan,
    account: &crate::AccountSnapshot,
    symbol: &str,
    quantity: f64,
    now: i64,
) -> R<(Step, Value)> {
    let stop = plan.zone_stop.as_ref().ok_or("Missing zone stop")?;
    let trigger = plan.stop_reference;
    if stop.order.is_some()
        || stop.fill_at.is_none()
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
    let (order, request) = CloseTrigger::stop(plan, symbol).dispatch(account, quantity, now)?;
    plan.zone_stop.as_mut().unwrap().order = Some(order);
    Ok((Step::ZoneStopPosted, request))
}
