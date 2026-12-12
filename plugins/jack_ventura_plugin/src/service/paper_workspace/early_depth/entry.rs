use crate::paper::EntryZone;
use crate::service::{contract_precision, contract_row, number, R};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const QUOTE_MAX_AGE: i64 = 60_000;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Contract {
    pub(super) price_dp: u32,
    qty_dp: u32,
    min_quantity: f64,
    min_notional: f64,
}

impl Contract {
    pub(super) fn read(raw: &Value, symbol: &str) -> R<Self> {
        let row = contract_row(&raw["data"], symbol)?;
        Ok(Self {
            price_dp: contract_precision(&row["pricePrecision"])?,
            qty_dp: contract_precision(&row["quantityPrecision"])?,
            min_quantity: number(&row["tradeMinQuantity"])?,
            min_notional: number(&row["tradeMinUSDT"])?,
        })
    }

    fn quantity_step(self) -> f64 {
        10_f64.powi(-(self.qty_dp as i32))
    }

    pub(super) fn leg(self, price: f64, notional: f64) -> Option<Leg> {
        let lot = self.quantity_step();
        let units = (notional / price / lot).floor();
        let qty = lot * units;
        ((1.0..=1_000_000_000_000.0).contains(&units)
            && qty >= self.min_quantity
            && qty * price >= self.min_notional
            && qty * price <= notional)
            .then_some(Leg {
                price,
                units: units as u64,
                filled: 0,
                placed_at: None,
                finished_at: None,
                missed: false,
            })
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Quote {
    pub(super) at: i64,
    bid: f64,
    ask: f64,
    bid_qty: Option<f64>,
    ask_qty: Option<f64>,
}

impl Quote {
    pub(super) fn read(raw: &Value, symbol: &str, observed_at: i64) -> R<Self> {
        let data = &raw["data"];
        let ticker = data.get("book_ticker").unwrap_or(data);
        let field = |snake, camel| number(ticker.get(snake).unwrap_or(&ticker[camel]));
        let (bid, ask) = (
            field("bid_price", "bidPrice")?,
            field("ask_price", "askPrice")?,
        );
        let at = number(&ticker["time"])?;
        if raw["code"] != 0
            || ticker["symbol"] != symbol
            || bid <= 0.0
            || ask < bid
            || at.fract() != 0.0
            || !(observed_at.saturating_sub(QUOTE_MAX_AGE) as f64
                ..=observed_at.saturating_add(5_000) as f64)
                .contains(&at)
        {
            return Err("Fresh public quote unavailable".into());
        }
        Ok(Self {
            at: at as i64,
            bid,
            ask,
            bid_qty: field("bid_qty", "bidQty").ok(),
            ask_qty: field("ask_qty", "askQty").ok(),
        })
    }

    pub(super) fn mid(self) -> f64 {
        self.bid + (self.ask - self.bid) / 2.0
    }

    pub(super) fn passive(self, buy: bool, price: f64) -> bool {
        if buy {
            price < self.ask
        } else {
            price > self.bid
        }
    }

    fn passed(self, buy: bool, price: f64) -> bool {
        if buy {
            self.ask < price
        } else {
            self.bid > price
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Leg {
    pub(super) price: f64,
    units: u64,
    filled: u64,
    placed_at: Option<i64>,
    finished_at: Option<i64>,
    missed: bool,
}

impl Leg {
    pub(super) fn status(&self) -> &'static str {
        if self.missed {
            "Skipped: price already passed"
        } else if self.filled == self.units {
            "Filled"
        } else if self.filled > 0 {
            "Partially filled"
        } else if self.placed_at.is_some() {
            "Working"
        } else {
            "Planned: waits for L1 fill"
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) zone: EntryZone,
    pub(super) first: Leg,
    pub(super) add_ons: [Option<Leg>; 2],
    pub(super) profile_note: String,
    step: f64,
    last_quote: Quote,
}

impl Entry {
    pub(super) fn post(
        zone: EntryZone,
        mut first: Leg,
        add_ons: [Option<Leg>; 2],
        profile_note: String,
        contract: Contract,
        quote: Quote,
    ) -> Self {
        first.placed_at = Some(quote.at);
        Self {
            zone,
            first,
            add_ons,
            profile_note,
            step: contract.quantity_step(),
            last_quote: quote,
        }
    }

    pub(super) fn leg_prices(&self) -> impl Iterator<Item = (usize, Option<&Leg>)> {
        std::iter::once(Some(&self.first))
            .chain(self.add_ons.iter().map(Option::as_ref))
            .enumerate()
    }

    pub(super) fn observe(&mut self, quote: Quote) {
        if quote.at <= self.last_quote.at {
            return;
        }
        self.last_quote = quote;
        let buy = self.zone.buy;
        let liquidity = if buy { quote.ask_qty } else { quote.bid_qty };
        let mut available = liquidity.map_or(u64::MAX, |qty| (qty / self.step).floor() as u64);
        let waiting_for_first = self.first.finished_at.is_none();
        for leg in std::iter::once(&mut self.first).chain(self.add_ons.iter_mut().flatten()) {
            if leg.placed_at.is_some_and(|at| at < quote.at)
                && leg.finished_at.is_none()
                && quote.passed(buy, leg.price)
            {
                let fill = (leg.units - leg.filled).min(available);
                available -= fill;
                leg.filled += fill;
                if leg.filled == leg.units {
                    leg.finished_at = Some(quote.at);
                }
            }
        }
        if waiting_for_first && self.first.finished_at.is_some() {
            // A quote can fill L1 or post the new legs, but cannot fill a newly posted leg.
            for leg in self.add_ons.iter_mut().flatten() {
                if quote.passive(buy, leg.price) {
                    leg.placed_at = Some(quote.at);
                } else {
                    leg.missed = true;
                }
            }
        }
    }

    pub(super) fn size(&self, leg: &Leg) -> f64 {
        leg.units as f64 * self.step
    }

    pub(super) fn filled_size(&self, leg: &Leg) -> f64 {
        leg.filled as f64 * self.step
    }

    pub(super) fn position(&self) -> (f64, Option<f64>) {
        let (size, notional) =
            self.leg_prices()
                .filter_map(|(_, l)| l)
                .fold((0.0, 0.0), |(size, value), leg| {
                    let filled = self.filled_size(leg);
                    (size + filled, value + filled * leg.price)
                });
        (size, (size > 0.0).then(|| notional / size))
    }

    pub(super) fn mark_pnl_pct(&self, average: f64) -> f64 {
        let direction = if self.zone.buy { 1.0 } else { -1.0 };
        direction * (self.last_quote.mid() / average - 1.0) * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(at: i64, bid: f64, ask: f64, qty: f64) -> Quote {
        Quote {
            at,
            bid,
            ask,
            bid_qty: Some(qty),
            ask_qty: Some(qty),
        }
    }

    fn leg(price: f64) -> Leg {
        Leg {
            price,
            units: 4,
            filled: 0,
            placed_at: None,
            finished_at: None,
            missed: false,
        }
    }

    fn entry(buy: bool) -> Entry {
        let zone = EntryZone {
            buy,
            line: 100.0,
            far: if buy { 90.0 } else { 110.0 },
            origin_ms: 0,
            known_ms: 1,
        };
        let prices = if buy { [96.0, 92.0] } else { [104.0, 108.0] };
        Entry::post(
            zone,
            leg(100.0),
            prices.map(|price| Some(leg(price))),
            String::new(),
            Contract {
                price_dp: 2,
                qty_dp: 0,
                min_quantity: 1.0,
                min_notional: 2.0,
            },
            quote(2, 99.0, 101.0, 100.0),
        )
    }

    #[test]
    fn add_ons_post_once_on_full_l1_fill_and_only_fill_on_later_quotes() {
        let mut order = entry(true);
        order.observe(quote(3, 98.0, 99.0, 2.0));
        assert_eq!(order.first.filled, 2);
        assert!(order
            .add_ons
            .iter()
            .flatten()
            .all(|l| l.placed_at.is_none()));
        order.observe(quote(3, 98.0, 99.0, 50.0));
        assert_eq!(order.first.filled, 2);

        order.observe(quote(4, 97.0, 98.0, 2.0));
        assert_eq!(order.first.finished_at, Some(4));
        assert!(order
            .add_ons
            .iter()
            .flatten()
            .all(|l| l.placed_at == Some(4) && l.filled == 0));
        order.observe(quote(4, 89.0, 90.0, 50.0));
        assert_eq!(order.position(), (4.0, Some(100.0)));

        order.observe(quote(5, 90.0, 91.0, 5.0));
        assert_eq!(order.add_ons[0].as_ref().unwrap().filled, 4);
        assert_eq!(order.add_ons[1].as_ref().unwrap().filled, 1);
        order.observe(quote(6, 90.0, 91.0, 50.0));
        assert_eq!(order.position(), (12.0, Some(96.0)));
        assert!(order
            .add_ons
            .iter()
            .flatten()
            .all(|l| l.placed_at == Some(4)));
        assert!(order.mark_pnl_pct(96.0) < 0.0);
    }

    #[test]
    fn already_crossed_short_limit_is_not_chased_or_repriced() {
        let mut order = entry(false);
        order.observe(quote(3, 105.0, 106.0, 50.0));
        assert_eq!(order.first.filled, 4);
        assert!(order.add_ons[0].as_ref().unwrap().missed);
        assert_eq!(order.add_ons[1].as_ref().unwrap().placed_at, Some(3));
        order.observe(quote(4, 109.0, 110.0, 50.0));
        order.observe(quote(5, 102.0, 103.0, 50.0));
        assert_eq!(order.add_ons[0].as_ref().unwrap().filled, 0);
        assert_eq!(order.add_ons[1].as_ref().unwrap().filled, 4);
        assert_eq!(order.position(), (8.0, Some(104.0)));
    }
}
