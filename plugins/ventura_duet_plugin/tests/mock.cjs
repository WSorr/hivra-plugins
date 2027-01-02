'use strict';

const assert = require('node:assert/strict');
const {ANCHOR, STEP, loadWasm, workspace, waitForCycles} =
  require('../../jack_ventura_plugin/tests/mock/product.cjs');

const {venueCode} = require('../../jack_ventura_plugin/tests/mock/mock-venue.cjs');

const pluginId = 'hivra.contract.ventura-duet.v1';
const {HedgeVenue} = require('../../saint_julia_plugin/tests/mock.cjs');

class Tape extends HedgeVenue {
  constructor(confirmation) {
    super();
    this.confirmation = confirmation;
  }

  answer(request) {
    const reply = super.answer(request);
    const url = new URL(request.url);
    if (reply.status === 200 && url.pathname.endsWith('/quote/klines')
        && url.searchParams.get('interval') === '5m') {
      const bars = JSON.parse(reply.body).data;
      for (const bar of bars) {
        const offset = (bar.time - this.anchor) / STEP;
        // Three independent visits with closed departures. Only the last bar sweeps.
        if ([-58, -38, -18].includes(offset)) bar.low = 0.06;
        if ([-48, -28, -8].includes(offset)) bar.high = 0.0648;
        if (this.confirmation !== 'JACK_ONLY' && [-44, -24].includes(offset)) { bar.low = 0.0610; bar.close = 0.0614; }
        if (this.confirmation === 'VISITS_ONLY' && offset === -1) bar.low = 0.05910;
        if (this.confirmation === 'STALE' && offset === -2) bar.low = 0.0582;
        if (offset === 0 && this.confirmation === 'NEXT_SHORT') bar.high = 0.0667;
        if (offset === -2 && this.confirmation === 'LATE') {
          bar.low = 0.0582;
          bar.close = 0.0594;
        }
        if (offset === -1) {
          if (this.confirmation === 'NO_RETURN') {
            bar.low = 0.0582;
            bar.close = 0.0594;
          }
          if (['LONG', 'BOTH'].includes(this.confirmation)) bar.low = 0.0582;
          if (['SHORT', 'BOTH', 'JACK_ONLY'].includes(this.confirmation)) bar.high = 0.0667;
        }
      }
      return venueCode(request, bars);
    }
    return reply;
  }
}

function open(venue, preferences = {}) {
  const surface = workspace(venue, {entry_margin: 2, ...preferences}, {pluginId});
  const view = surface.advance('open');
  assert.equal(view.title, 'Ventura Duet');
  assert.equal(view.actions[0].id, 'start_ventura_duet');
  assert.equal(view.schedule.action, 'ventura_duet_limit_cycle');
  assert.equal(view.fields.find(field => field.id === 'entry_margin').label, 'Total entry margin (USDT)');
  const stop = view.fields.find(field => field.id === 'zone_stop_percent');
  assert.equal(stop?.type, 'number');
  assert.equal(stop.value, 0.1);
  assert.equal(venue.calls.length, 0);
  assert.match(view.schedule.description, /JackV.*JV Visits/);
  surface.start();
  return surface;
}

loadWasm(process.argv[2]);
for (const side of ['LONG', 'SHORT', 'NONE', 'BOTH', 'JACK_ONLY', 'VISITS_ONLY', 'STALE', 'NO_RETURN', 'LATE']) {
  const venue = new Tape(side);
  const surface = open(venue);
  const armed = ['LONG', 'SHORT', 'LATE'].includes(side);
  // Stop before the next 5m close; that candle may legitimately reclaim the line.
  for (let i = 0; i < 43; i++) surface.run();
  assert.equal(venue.singleLimits.length, armed ? 1 : 0, side + ': ' + surface.view().message);
  const state = surface.state().first_sweep.review.frames['5m'];
  if (side === 'JACK_ONLY') assert(state.buyside.some(z => z.sweep?.fired));
  if (side === 'VISITS_ONLY') assert.equal(state.duet.lower.live.some(b => b.axis === 0.06), false);
  assert.equal(state.calculation.last_open, ANCHOR - STEP);
  assert.equal(!!state.duet.entry, armed);
  if (side === 'STALE') assert.equal(state.duet.entry, null);
  if (side === 'NO_RETURN') assert(state.duet.lower.live.some(b => b.breach === ANCHOR - STEP));
  if (!armed) {
    assert.equal(venue.orderWrites.length, 0);
    console.log('PASS no entry:', side);
    continue;
  }
  if (side === 'LATE') {
    assert.equal(venue.entries('LONG').length, 1);
    console.log('PASS reclaim one candle after the sweep');
    continue;
  }
  const [entry] = venue.entries(side);
  const long = side === 'LONG';
  assert.equal(entry.side, long ? 'BUY' : 'SELL');
  assert.equal(entry.type, 'LIMIT');
  assert.equal(entry.timeInForce, 'PostOnly');
  assert.equal(+entry.price, long ? 0.06 : 0.0648);
  assert.equal(state.duet.entry.known_ms, ANCHOR);
  assert.equal(state.duet.entry.buy, long);
  assert(surface.view().rows.some(row => row[0] === side && row.includes(entry.orderID)));
  const saved = entry.orderID;
  surface.processRestart();
  for (let i = 0; i < 5; i++) surface.run();
  assert.deepEqual(venue.singleLimits, [entry.clientOrderId]);
  assert.equal(venue.entries(side)[0].orderID, saved);
  venue.fill(entry.clientOrderId, Math.floor(+entry.origQty / 2));
  waitForCycles(surface, () => !!venue.protection(side, 'STOP_MARKET'), 8);
  assert.equal(venue.singleLimits.length, 1);
  venue.fill(entry.clientOrderId, +entry.origQty - +entry.executedQty);
  waitForCycles(surface, () => !!venue.protection(side, 'TAKE_PROFIT_MARKET'), 15);
  const stop = venue.protection(side, 'STOP_MARKET');
  const take = venue.protection(side, 'TAKE_PROFIT_MARKET');
  assert.equal(stop.closePosition, true);
  assert.equal(take.closePosition, true);
  assert.equal(stop.side, long ? 'SELL' : 'BUY');
  assert.equal(take.side, stop.side);
  assert(long ? +stop.stopPrice < +entry.price && +take.stopPrice > +entry.price :
      +stop.stopPrice > +entry.price && +take.stopPrice < +entry.price);
  // One side takes profit, the other stops out. Never reuse a consumed signal.
  const submitted = venue.singleLimits.length;
  const exit = long ? take : stop;
  venue.market(+exit.stopPrice);
  assert.equal(exit.status, 'FILLED');
  venue.market(0.0625);
  for (let i = 0; i < 10; i++) surface.run();
  assert.equal(venue.positions.get(side).qty, 0);
  assert.equal(venue.entries(side).filter(order => order.status === 'NEW').length, 0);
  assert.equal(venue.singleLimits.length, submitted, 'No re-entry on the same origin');
  assert.equal(venue.protection(side, long ? 'STOP_MARKET' : 'TAKE_PROFIT_MARKET').status, 'CANCELLED');
  console.log('PASS', side, entry.price, stop.stopPrice, take.stopPrice);
}

// A later independent upper return must not replace the first side's entry.
{
  const venue = new Tape('LONG');
  const surface = open(venue);
  waitForCycles(surface, () => venue.entries('LONG').length === 1, 100);
  const [first] = venue.entries('LONG');
  venue.fill(first.clientOrderId, +first.origQty);
  waitForCycles(surface, () => !!venue.protection('LONG', 'STOP_MARKET'), 10);
  venue.now = ANCHOR + STEP + 15000;
  venue.confirmation = 'NEXT_SHORT';
  waitForCycles(surface, () => venue.entries('SHORT').length === 1, 18);
  assert.equal(venue.entries('LONG')[0].orderID, first.orderID);
  assert.equal(venue.protection('LONG', 'STOP_MARKET').status, 'NEW');
  const [second] = venue.entries('SHORT');
  assert.equal(second.side, 'SELL');
  assert.equal(+second.price, 0.0648);
  assert.notEqual(first.clientOrderId, second.clientOrderId);
  console.log('PASS later short confirmation keeps the long protected');
}
