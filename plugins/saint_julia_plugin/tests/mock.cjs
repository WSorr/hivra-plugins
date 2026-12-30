'use strict';

const assert = require('node:assert/strict');
const {ANCHOR, STEP, ProductVenue, loadWasm, workspace, waitForCycles, proveInventoryRecovery} =
  require('../../jack_ventura_plugin/tests/mock/product.cjs');
const {venueCode} = require('../../jack_ventura_plugin/tests/mock/mock-venue.cjs');

const pluginId = 'hivra.contract.saint-julia.v1';
const directions = ['LONG', 'SHORT'];
const lowerLine = 0.06000;
const upperLine = 0.06480;
const opposite = side => side === 'LONG' ? 'SHORT' : 'LONG';

class HedgeVenue extends ProductVenue {
  constructor(anchor = ANCHOR) {
    super(true, true);
    this.anchor = anchor;
    this.now = anchor + 60_000;
    this.dualSidePosition = true;
    this.lowerBuyZone = true;
    this.outerOppositeLine = 0.07000;
    this.positions = new Map(directions.map(side => [side, {qty: 0, notional: 0}]));
    this.missingAddOnReads = 0;
    this.market(0.06250);
  }

  entries(side) {
    return this.singleLimits.map(id => this.orders.get(id)).filter(order => order.positionSide === side);
  }

  protection(side, type) {
    return [...this.orders.values()].find(order => order.positionSide === side && order.type === type);
  }

  positionRow(side) {
    const {qty, notional} = this.positions.get(side);
    return qty ? {
      symbol: this.symbol, positionSide: side, positionId: String(888 + directions.indexOf(side)),
      positionAmt: String(qty), avgPrice: String(notional / qty),
    } : null;
  }

  reducePosition(side, quantity) {
    const position = this.positions.get(side);
    assert(quantity > 0 && quantity <= position.qty);
    const average = position.notional / position.qty;
    position.qty -= quantity;
    position.notional = position.qty * average;
  }

  fill(id, quantity) {
    const order = this.orders.get(id);
    const position = this.positions.get(order.positionSide);
    this.openQuantity = position.qty;
    super.fill(id, quantity);
    position.qty = this.openQuantity;
    position.notional += quantity * Number(order.price);
    this.openQuantity = 0;
  }

  market(price) {
    this.bid = price - 0.00001;
    this.ask = price + 0.00001;
    this.lastTrade = price;
    for (const order of this.orders.values()) {
      if (order.type !== 'LIMIT' || !['NEW', 'PARTIALLYFILLED'].includes(order.status)) continue;
      if (order.side === 'BUY' ? this.ask <= +order.price : this.bid >= +order.price) {
        this.fill(order.clientOrderId, +order.origQty - +order.executedQty);
      }
    }
    for (const order of this.orders.values()) {
      if (!order.closePosition || order.status !== 'NEW') continue;
      const position = this.positions.get(order.positionSide);
      if (position.qty === 0) continue;
      const rising = (order.side === 'SELL') === (order.type === 'TAKE_PROFIT_MARKET');
      if (rising ? price >= +order.stopPrice : price <= +order.stopPrice) {
        order.executedQty = String(position.qty);
        order.avgPrice = String(price);
        order.status = 'FILLED';
        order.updateTime = this.now;
        position.qty = 0;
        position.notional = 0;
      }
    }
  }

  answer(request) {
    const url = new URL(request.url);
    if (url.pathname.endsWith('/user/positions')) {
      assert.equal(request.method, 'GET');
      assert(request.auth);
      assert.equal(url.searchParams.get('symbol'), this.symbol);
      return venueCode(request, directions.map(side => this.positionRow(side)).filter(Boolean));
    }
    if (request.method === 'POST' && url.searchParams.get('closePosition') === 'true') {
      const side = url.searchParams.get('positionSide');
      this.openQuantity = this.positions.get(side).qty;
      try {
        return super.answer(request);
      } finally {
        this.openQuantity = 0;
      }
    }
    if (url.pathname.endsWith('/quote/klines') && url.searchParams.get('interval') === '1m') {
      assert.equal(request.method, 'GET');
      assert(!request.background && !request.auth);
      const start = +url.searchParams.get('startTime');
      const end = +url.searchParams.get('endTime');
      const limit = +url.searchParams.get('limit');
      assert.equal(end - start, limit * 60_000);
      assert(end <= this.now - 15_000);
      this.calls.push({method: 'GET', path: url.pathname, interval: '1m'});
      return venueCode(request, Array.from({length: limit}, (_, index) => ({
        time: start + index * 60_000, open: 0.06250, close: 0.06250,
        low: 0.05850, high: 0.06615, volume: 10_000,
      })));
    }
    const isOrder = url.pathname.endsWith('/trade/order');
    const clientOrderId = url.searchParams.get('clientOrderId');
    if (isOrder && request.method === 'GET' && this.lostAddOn
        && (clientOrderId === this.lostAddOn.clientOrderId
          || url.searchParams.get('orderId') === this.lostAddOn.orderID)) {
      assert(request.auth);
      this.missingAddOnReads++;
      return venueCode(request, null, 109421);
    }
    const reply = super.answer(request);
    if (isOrder && request.method === 'POST' && this.loseNextAddOn && !this.lostAddOn
        && url.searchParams.get('type') === 'LIMIT'
        && url.searchParams.get('positionSide') === this.loseNextAddOn) {
      this.lostAddOn = this.orders.get(clientOrderId);
      assert.equal(this.entries(this.loseNextAddOn).length, 2);
      return {id: request.id, outcome: 'unknown'};
    }
    if (reply.status === 200 && url.pathname.endsWith('/quote/klines')
        && url.searchParams.get('interval') === '5m') {
      const bars = JSON.parse(reply.body).data;
      for (const bar of bars) {
        const offset = (bar.time - this.anchor) / STEP;
        if (offset === -28) bar.high = 0.06520;
        if (offset === -8) bar.high = 0.06582;
      }
      return venueCode(request, bars);
    }
    return reply;
  }
}

function protectedPosition(venue, side) {
  const position = venue.positionRow(side);
  const stop = venue.protection(side, 'STOP_MARKET');
  const take = venue.protection(side, 'TAKE_PROFIT_MARKET');
  assert(position && stop?.status === 'NEW' && take?.status === 'NEW');
  return structuredClone({position, stop, take});
}

function open(venue, preferences = {}) {
  const surface = workspace(venue, {entry_margin: 2, ...preferences}, {pluginId});
  const view = surface.advance('open');
  assert.equal(view.title, 'Saint Julia');
  assert.equal(view.actions[0].id, 'start_saint_julia');
  assert.equal(view.schedule.action, 'saint_julia_limit_cycle');
  assert.equal(view.fields.find(field => field.id === 'entry_margin').label, 'Total entry margin (USDT)');
  const stop = view.fields.find(field => field.id === 'zone_stop_percent');
  assert.equal(stop?.type, 'number');
  assert.equal(stop.value, 0.1);
  assert.equal(venue.calls.length, 0);
  surface.start();
  return surface;
}

function proveHedge(addingSide) {
  const venue = new HedgeVenue();
  const customStop = addingSide === 'LONG';
  const surface = open(venue, customStop ? {zone_stop_percent: 0.6} : {});
  // The tape has far boundaries 0.0583854592 (long) and 0.0663722858 (short).
  const stopPrices = customStop
    ? {LONG: 0.05803, SHORT: 0.06678}
    : {LONG: 0.05832, SHORT: 0.06644};
  venue.mode = 'lost';
  waitForCycles(surface, () => venue.singleLimits.length === 2, 150);
  venue.mode = 'normal';
  for (let cycle = 0; cycle < 6; cycle++) {
    surface.run();
    surface.advance('open');
  }
  assert.equal(venue.singleLimits.length, 2, 'Read-back of lost acknowledgements preserves both original limits');
  const [long] = venue.entries('LONG');
  const [short] = venue.entries('SHORT');
  assert.deepEqual([long.side, short.side], ['BUY', 'SELL']);
  assert.deepEqual([+long.price, +short.price], [lowerLine, upperLine]);
  assert(surface.view().rows.some(row => row[0] === 'LONG' && row.includes(long.orderID)));
  assert(surface.view().rows.some(row => row[0] === 'SHORT' && row.includes(short.orderID)));

  venue.fill(long.clientOrderId, Math.floor(+long.origQty / 2));
  waitForCycles(surface, () => !!venue.protection('LONG', 'STOP_MARKET'), 4);
  assert.equal(venue.singleLimits.length, 2, 'A partial entry places only protection');
  assert.equal(short.status, 'NEW', 'The short remains working during the long partial fill');

  // Both entry fills reach the exchange before a take-profit can be submitted.
  venue.market(0.05990);
  venue.market(0.06490);
  venue.market(0.06250);
  waitForCycles(surface, () => directions.every(side =>
    venue.entries(side).length === 3 && venue.protection(side, 'TAKE_PROFIT_MARKET')), 10);
  assert.equal(venue.singleLimits.length, 6);
  assert.equal(venue.orderWrites.length, 10, 'Two setups place six limits, two stops and two takes');
  for (const side of directions) {
    const entries = venue.entries(side);
    const stop = venue.protection(side, 'STOP_MARKET');
    const take = venue.protection(side, 'TAKE_PROFIT_MARKET');
    const buy = side === 'LONG';
    assert.equal(stop.side, buy ? 'SELL' : 'BUY');
    assert.equal(+stop.stopPrice, stopPrices[side]);
    assert.equal(take.side, stop.side);
    assert.equal(+take.stopPrice, buy ? upperLine : lowerLine);
    assert.equal(take.closePosition, true);
    assert(entries.reduce((sum, order) => sum + order.price * order.origQty / 300, 0) <= 1 + 1e-10);
    assert(entries.slice(1).every(order => buy
      ? +stop.stopPrice < +order.price && +order.price < +entries[0].price
      : +entries[0].price < +order.price && +order.price < +stop.stopPrice));
  }

  const closingSide = opposite(addingSide);
  const closingTake = venue.protection(closingSide, 'TAKE_PROFIT_MARKET');
  const addingTake = venue.protection(addingSide, 'TAKE_PROFIT_MARKET');
  const preTakeQty = venue.positions.get(closingSide).qty;
  venue.market(addingSide === 'LONG' ? 0.05850 : 0.06615);
  assert.equal(closingTake.status, 'FILLED', 'The opposite take closes only its position');
  assert.equal(+closingTake.executedQty, preTakeQty);
  assert.equal(venue.positions.get(closingSide).qty, 0);
  const addedEntries = venue.entries(addingSide);
  assert(addedEntries.every(order => order.status === 'FILLED'), 'The market tape fills both add-ons');
  const fullQty = addedEntries.reduce((sum, order) => sum + +order.origQty, 0);
  assert.equal(venue.positions.get(addingSide).qty, fullQty);
  assert.equal(addingTake.status, 'NEW');

  const other = protectedPosition(venue, addingSide);
  const remaining = [...venue.entries(closingSide).slice(1), venue.protection(closingSide, 'STOP_MARKET')];
  assert(remaining.every(order => order.status === 'NEW'));
  const replacement = verifyReentry(surface, venue, closingSide, remaining, other);
  assert.equal(+replacement.price, closingSide === 'LONG' ? 0.05700 : 0.07000);

  venue.market(addingSide === 'LONG' ? upperLine : lowerLine);
  assert.equal(addingTake.status, 'FILLED');
  assert.equal(+addingTake.executedQty, fullQty, 'The same take closes L1 and its filled add-ons');

  surface.stop();
  const stoppedCalls = venue.calls.length;
  for (let cycle = 0; cycle < 4; cycle++) surface.run();
  assert.equal(venue.orderWrites.length, 11);
  assert.equal(venue.calls.length, stoppedCalls);
  console.log(`PASS ${addingSide} add-ons and independent full-position opposite takes`);
}

function verifyReentry(surface, venue, side, cancelled, other, start = venue.calls.length) {
  const count = venue.entries(side).length;
  const oppositeCount = venue.entries(opposite(side)).length;
  waitForCycles(surface, () => venue.entries(side).length > count, 35);
  for (let cycle = 0; cycle < 4; cycle++) surface.run();
  assert.equal(venue.entries(side).length, count + 1, 'Reentry is dispatched once');
  assert.equal(venue.entries(opposite(side)).length, oppositeCount);
  assert(venue.entries(side).slice(0, count).every(order => !['NEW', 'PARTIALLYFILLED'].includes(order.status)));
  assert(cancelled.every(order => order.status === 'CANCELLED'));
  assert.deepEqual(venue.calls.slice(start).filter(call => call.method === 'DELETE').map(call => call.orderId).sort(),
    cancelled.map(order => order.orderID).sort(), 'Cancel exactly the outstanding orders from the exit side');
  assert.deepEqual(protectedPosition(venue, opposite(side)), other);
  return venue.entries(side).at(-1);
}

function openBothPositions(venue, beforeFill = () => {}) {
  const surface = open(venue);
  waitForCycles(surface, () => venue.singleLimits.length === 2, 150);
  beforeFill();
  venue.market(0.05990);
  venue.market(0.06490);
  venue.market(0.06250);
  return surface;
}

const ready = (venue, side) => venue.entries(side).length === 3 && venue.protection(side, 'TAKE_PROFIT_MARKET');

function movedStop(venue, side) {
  const stop = venue.protection(side, 'STOP_MARKET');
  const otherTake = venue.protection(opposite(side), 'TAKE_PROFIT_MARKET');
  // The other side's owner has an outer take profit, beyond this excursion.
  otherTake.stopPrice = side === 'LONG' ? '0.05700' : '0.07000';
  const [, near, far] = venue.entries(side);
  stop.stopPrice = ((Number(near.price) + Number(far.price)) / 2).toFixed(5);
  const other = protectedPosition(venue, opposite(side));
  const firstQty = venue.positions.get(side).qty;
  venue.market(Number(stop.stopPrice));
  assert.equal(near.status, 'FILLED');
  assert.equal(far.status, 'NEW');
  assert.equal(stop.status, 'FILLED');
  assert.equal(+stop.executedQty, firstQty + +near.origQty);
  assert.equal(venue.positionRow(side), null);
  assert.deepEqual(protectedPosition(venue, opposite(side)), other);
  return {other, residual: [far, venue.protection(side, 'TAKE_PROFIT_MARKET')]};
}

function proveExitRecovery(side) {
  const moved = new HedgeVenue();
  const movedSurface = openBothPositions(moved);
  waitForCycles(movedSurface, () => directions.every(direction => ready(moved, direction)), 16);
  const {other, residual} = movedStop(moved, side);
  verifyReentry(movedSurface, moved, side, residual, other);

  const manual = new HedgeVenue();
  const manualSurface = openBothPositions(manual);
  waitForCycles(manualSurface, () => directions.every(direction => ready(manual, direction)), 16);
  const otherBefore = protectedPosition(manual, opposite(side));
  const entries = manual.entries(side).slice(1);
  manual.reducePosition(side, Math.floor(manual.positions.get(side).qty / 2));
  const reduced = protectedPosition(manual, side);
  const from = manual.calls.length;
  waitForCycles(manualSurface, () => entries.every(order => order.status === 'CANCELLED'), 22);
  assert.equal(manual.entries(side).length, 3);
  assert.deepEqual(protectedPosition(manual, side), reduced);
  assert.deepEqual(protectedPosition(manual, opposite(side)), otherBefore);
  manual.reducePosition(side, manual.positions.get(side).qty);
  verifyReentry(manualSurface, manual, side, [...entries,
    manual.protection(side, 'STOP_MARKET'), manual.protection(side, 'TAKE_PROFIT_MARKET')], otherBefore, from);

  const lost = new HedgeVenue();
  const lostSurface = openBothPositions(lost, () => { lost.loseNextAddOn = side; });
  waitForCycles(lostSurface, () => lost.missingAddOnReads > 0 && ready(lost, opposite(side)), 22);
  const otherLost = protectedPosition(lost, opposite(side));
  assert.equal(lost.lostAddOn.status, 'NEW', 'The exact lookup misses an accepted order');
  lost.reducePosition(side, lost.positions.get(side).qty);
  const protection = [...lost.orders.values()].filter(order =>
    order.positionSide === side && order.closePosition && order.status === 'NEW');
  assert(protection.some(order => order.type === 'STOP_MARKET'));
  verifyReentry(lostSurface, lost, side, [lost.lostAddOn, ...protection], otherLost);
  console.log(`PASS ${side} moved stop, manual partial exit and lost add-on acknowledgement`);
}

function proveClosedSweepFallback() {
  const venue = new HedgeVenue();
  venue.profileFailure = true;
  const surface = open(venue);
  waitForCycles(surface, () => venue.singleLimits.length === 2, 150);
  venue.market(0.05990);
  venue.market(0.06490);
  venue.market(0.06250);
  waitForCycles(surface, () => directions.every(side =>
    venue.entries(side).length === 3 && venue.protection(side, 'TAKE_PROFIT_MARKET')), 42);
  assert(venue.calls.filter(call => call.interval === '1m').length >= 2);
  assert.equal(venue.orderWrites.length, 10);
  console.log('PASS both sides recover their add-on prices from closed 1m candles');
}

function provePreflight() {
  const settingsVenue = new HedgeVenue();
  const configured = open(settingsVenue, {zone_timeframe: '1h', detection_length: 8, entry_margin: 5, zone_stop_percent: 0.6});
  const reopenedView = configured.call('open', {
    settings: {...configured.confirm(), entry_margin: 8, zone_stop_percent: 1.5},
  }).result.view;
  assert.match(reopenedView.summary, /Total entry margin 5 USDT\nLONG 2\.5 USDT · SHORT 2\.5 USDT\nStop loss beyond zone 0\.6%/);
  const {zone_timeframe, detection_length, zone_stop_percent} = configured.state().engine.settings;
  assert.deepEqual({zone_timeframe, detection_length, zone_stop_percent},
    {zone_timeframe: '1h', detection_length: 8, zone_stop_percent: 0.6});
  assert.equal(settingsVenue.orderWrites.length, 0);

  const legacyState = structuredClone(configured.state());
  delete legacyState.engine.settings.zone_stop_percent;
  const reopened = configured.call('open', {state: legacyState});
  assert.equal(reopened.status, 'executed', reopened.error_message);
  assert.equal(reopened.result.view.fields.find(field => field.id === 'zone_stop_percent').value, 0.1);

  const oneWay = new HedgeVenue();
  oneWay.dualSidePosition = false;
  const oneWaySurface = open(oneWay);
  waitForCycles(oneWaySurface, () => /requires BingX Hedge Mode/.test(oneWaySurface.view().message), 150);
  assert.equal(oneWay.orderWrites.length, 0);

  const occupied = new HedgeVenue();
  occupied.orders.set('previous', {
    symbol: occupied.symbol, orderID: '200', clientOrderId: 'earlier-assignment',
    side: 'SELL', positionSide: 'SHORT', type: 'LIMIT', price: '0.075', status: 'NEW',
  });
  const occupiedSurface = open(occupied);
  waitForCycles(occupiedSurface, () => /existing order.*manual management/.test(occupiedSurface.view().message), 150);
  for (let cycle = 0; cycle < 6; cycle++) occupiedSurface.run();
  assert.equal(occupied.orderWrites.length, 0);
  console.log('PASS one-way mode and earlier working orders prevent new entries');
}

function proveRestart() {
  const venue = new HedgeVenue();
  const surface = open(venue);
  waitForCycles(surface, () => venue.singleLimits.length === 2, 150);
  // The working orders keep their identity while the public book moves.
  const calls = venue.calls.length;
  venue.market(0.06291);
  surface.run();
  surface.advance('open');
  const cycle = venue.calls.slice(calls);
  const book = cycle.findIndex(c => c.path.endsWith('/quote/bookTicker'));
  const order = cycle.findIndex(c => c.path.endsWith('/trade/order'));
  assert(order >= 0 && order < book);
  assert(!cycle[book].signed);
  const prices = /Bid 0\.06290000 · Ask 0\.06292000/;
  assert.match(surface.view().details, prices);
  assert.match(surface.view().details, /Candle history checked/);

  // An old ticker must not make the last good sample look new.
  const answer = venue.answer.bind(venue);
  venue.answer = req => {
    const reply = answer(req);
    if (!new URL(req.url).pathname.endsWith('/bookTicker')) return reply;
    const data = JSON.parse(reply.body).data;
    data.book_ticker.time -= 60_000;
    return venueCode(req, data);
  };
  venue.market(0.06341);
  for (let i=0; i<4; i++) surface.run();
  assert.match(surface.view().details, /Stale quote/);
  assert.match(surface.view().details, prices);
  venue.answer = answer;
  surface.run();
  assert.doesNotMatch(surface.view().details, /Stale quote/);
  assert.match(surface.view().details, /Bid 0\.06340000 · Ask 0\.06342000/);
  assert.equal(venue.orderWrites.length, 2);

  const firstAssignment = directions.map(side => venue.entries(side)[0]);
  const expectedRows = firstAssignment.map(order => [order.positionSide, order.orderID]).sort();
  const orderRows = () => surface.view().rows
    .filter(row => row[1] === 'L1').map(row => [row[0], row[4]]).sort();
  const atRestart = venue.calls.length;
  surface.processRestart();
  surface.advance('open');
  assert.deepEqual(orderRows(), expectedRows);
  assert.doesNotMatch(surface.view().message, /remain manual/);
  waitForCycles(surface, () => firstAssignment.every(order => venue.calls.slice(atRestart)
    .some(call => call.method === 'GET' && call.path.endsWith('/trade/order')
      && call.orderId === order.orderID)), 6);
  assert.deepEqual(orderRows(), expectedRows);
  assert.equal(venue.orderWrites.length, 2);
  assert(firstAssignment.every(order => order.status === 'NEW'));

  const earlier = firstAssignment.map(order => JSON.stringify(order));
  const evidence = surface.state().first_sweep;
  assert(!('vps_assignment' in evidence) && !('generation' in evidence));

  const originalOrderSeed = evidence.order_seed;
  assert(originalOrderSeed);
  // An enabled schedule alone does not confirm the saved Start.
  const beforeDifferentGrant = venue.calls.length;
  surface.processRestart(false);
  surface.run();
  assert.equal(venue.calls.length, beforeDifferentGrant);
  assert.match(surface.view().message, /saved Start could not be confirmed/);

  assert.deepEqual(orderRows(), expectedRows);

  // The replacement is a new strategy. Neither old side may be adopted or cancelled.
  venue.contracts = [venue.symbol, 'ZIL-USDT'];
  const settings = surface.confirm('ZIL-USDT');
  settings.zone_timeframe = '4h';
  const start = surface.view().actions.find(action=>action.host==='workspace.start');
  assert(start);
  surface.advance(start.id,{settings, execution:{preparing_start:true, continuing:false}});
  const replacement = surface.state();
  assert.equal(replacement.engine.settings.symbol,'ZIL-USDT');
  assert.equal(replacement.engine.settings.zone_timeframe,'4h');
  const retained = replacement.first_sweep_manual[venue.symbol].unresolved;
  assert.deepEqual(retained.map(item => [item.position_side, item.leg.exchange_id]).sort(),expectedRows);
  assert.deepEqual(firstAssignment.map(order => JSON.stringify(order)), earlier);
  assert.equal(venue.orderWrites.length, 2);
  assert.equal(venue.calls.length, beforeDifferentGrant);
  assert.notEqual(replacement.first_sweep.order_seed, originalOrderSeed);
  assert.equal(replacement.first_sweep.stage_one, undefined);
  assert.equal(replacement.first_sweep.dual_side.plan, null);

  surface.start(venue.symbol);
  firstAssignment[0].status = 'CANCELLED';
  for (let cycle = 0; cycle < 6; cycle++) surface.run();
  assert.equal(venue.singleLimits.length, 2, 'The surviving order from the earlier pair blocks a new assignment');
  firstAssignment[1].status = 'CANCELLED';
  waitForCycles(surface, () => venue.singleLimits.length === 4, 150);
  for (const [index, side] of directions.entries()) {
    const orders = venue.entries(side);
    assert.equal(orders[0].orderID, firstAssignment[index].orderID);
    assert.notEqual(orders[1].orderID, orders[0].orderID);
    assert.equal(orders[1].status, 'NEW');
  }
  console.log('PASS restart reconciles both existing orders without resubmitting and requires Start for a new grant');
}

module.exports = {HedgeVenue, protectedPosition, movedStop, ready};

if (require.main === module) {
  loadWasm(process.argv[2]);
  const venue = new HedgeVenue();
  proveInventoryRecovery(venue, open(venue), 2);
  proveHedge('LONG');
  proveHedge('SHORT');
  proveExitRecovery('LONG');
  proveExitRecovery('SHORT');
  proveClosedSweepFallback();
  provePreflight();
  proveRestart();
}
