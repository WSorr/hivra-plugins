use super::Quote;
use crate::{paper::EntryZone, Settings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;

const RECENT_QUOTES: usize = 12;
const QUOTES_AROUND_ENTRY: usize = 3;
const RECENT_DECISIONS: usize = 6;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct EntryJournal {
    quotes: VecDeque<Quote>,
    decisions: VecDeque<EntryDecision>,
}

#[derive(Deserialize, Serialize)]
struct EntryDecision {
    symbol: String,
    timeframe: String,
    revision: u64,
    zone: EntryZone,
    before: Vec<Quote>,
    outside: Option<Quote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line_contact: Option<Quote>,
    inside: Quote,
    recheck: Option<Quote>,
    after: Vec<Quote>,
    market: Market,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Market {
    Checking,
    NotSent { reason: String },
    DispatchRequested,
    DeliveryUnconfirmed,
    ExchangeConfirmed,
}

impl EntryJournal {
    pub(super) fn is_empty(&self) -> bool {
        self.quotes.is_empty() && self.decisions.is_empty()
    }

    pub(super) fn observe(&mut self, revision: u64, quote: Quote) {
        if self.quotes.back().is_some_and(|last| quote.at <= last.at) {
            return;
        }
        for decision in &mut self.decisions {
            if decision.revision == revision
                && quote.at > decision.inside.at
                && decision.after.len() < QUOTES_AROUND_ENTRY
            {
                decision.after.push(quote);
            }
        }
        if self.quotes.len() == RECENT_QUOTES {
            self.quotes.pop_front();
        }
        self.quotes.push_back(quote);
    }

    pub(super) fn visit_logged(&self, revision: u64, zone: &EntryZone) -> bool {
        self.decisions
            .iter()
            .rev()
            .find(|decision| decision.revision == revision && &decision.zone == zone)
            .is_some_and(|decision| {
                !self
                    .quotes
                    .iter()
                    .any(|quote| quote.at > decision.inside.at && quote.outside(zone))
            })
    }

    pub(super) fn record(
        &mut self,
        settings: &Settings,
        revision: u64,
        zone: EntryZone,
        anchor: Option<Quote>,
        inside: Quote,
        market: Market,
    ) {
        let mut before = self
            .quotes
            .iter()
            .rev()
            .filter(|quote| quote.at < inside.at)
            .take(QUOTES_AROUND_ENTRY)
            .copied()
            .collect::<Vec<_>>();
        before.reverse();
        if self.decisions.len() == RECENT_DECISIONS {
            self.decisions.pop_front();
        }
        let line_contact = anchor.filter(|q| q.price(zone.buy) == zone.line);
        let outside = anchor.filter(|q| q.outside(&zone));
        self.decisions.push_back(EntryDecision {
            symbol: settings.symbol.clone(),
            timeframe: settings.zone_timeframe.clone(),
            revision,
            zone,
            before,
            outside,
            line_contact,
            inside,
            recheck: None,
            after: Vec::new(),
            market,
        });
    }

    pub(super) fn recheck(&mut self, quote: Quote) {
        if let Some(decision) = self.checking() {
            decision.recheck = Some(quote);
        }
    }

    pub(super) fn not_sent(&mut self, reason: String) {
        if let Some(decision) = self.checking() {
            decision.market = Market::NotSent { reason };
        }
    }

    #[cfg(feature = "live-first-sweep-v2-entry-only")]
    pub(super) fn dispatch_requested(&mut self) {
        if let Some(decision) = self.checking() {
            decision.market = Market::DispatchRequested;
        }
    }

    fn checking(&mut self) -> Option<&mut EntryDecision> {
        self.decisions
            .back_mut()
            .filter(|decision| matches!(decision.market, Market::Checking))
    }

    pub(super) fn delivery(&mut self, outcome: Market) {
        if let Some(decision) = self.decisions.back_mut().filter(|decision| {
            matches!(
                decision.market,
                Market::DispatchRequested | Market::DeliveryUnconfirmed
            )
        }) {
            decision.market = outcome;
        }
    }

    pub(super) fn end_assignment(&mut self) {
        self.not_sent("The assignment ended during the checks before submission".into());
        self.delivery(Market::DeliveryUnconfirmed);
        self.quotes.clear();
    }

    pub(super) fn discard_oldest(&mut self) -> bool {
        self.quotes.pop_front().is_some() || self.decisions.pop_front().is_some()
    }

    pub(super) fn append_to_view(&self, view: &mut Value) {
        if self.decisions.is_empty() {
            return;
        }
        let mut details = view["details"].as_str().unwrap_or_default().to_owned();
        if !details.is_empty() {
            details.push_str("\n\n");
        }
        details.push_str("Recent entry decisions");
        for decision in self.decisions.iter().rev().take(3) {
            let market = match &decision.market {
                Market::Checking => "Checking before MARKET submission".into(),
                Market::NotSent { reason } => format!("MARKET not sent · {reason}"),
                Market::DispatchRequested => "MARKET dispatch requested · awaiting receipt".into(),
                Market::DeliveryUnconfirmed => "MARKET delivery unconfirmed".into(),
                Market::ExchangeConfirmed => "MARKET order confirmed by BingX".into(),
            };
            let side = if decision.zone.buy { "BUY" } else { "SELL" };
            details.push_str(&format!(
                "\n\n{} {} {side} line {:.8} · {market}",
                decision.symbol, decision.timeframe, decision.zone.line
            ));
            for (label, quote) in [
                (
                    if decision.line_contact.is_some() {
                        "On line"
                    } else {
                        "Before"
                    },
                    decision
                        .outside
                        .or(decision.line_contact)
                        .or_else(|| decision.before.last().copied()),
                ),
                ("Inside", Some(decision.inside)),
                ("Recheck", decision.recheck),
                ("After", decision.after.last().copied()),
            ] {
                if let Some(quote) = quote {
                    details.push_str(&format!(
                        "\n{label} · bid {:.8} · ask {:.8} · {} ms UTC",
                        quote.bid, quote.ask, quote.at
                    ));
                }
            }
        }
        view["details"] = Value::String(details);
    }
}
