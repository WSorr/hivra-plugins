'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
process.env.JACK_LIVE_WIRE = '1';
const {Venue, symbol, venueCode, HOUR} = require('./mock-venue.cjs');

const [modulePath, tracePath] = process.argv.slice(2);
assert(modulePath, 'Usage: node entry-only-contract.cjs MODULE_WASM [NATIVE_TRACE]');
const moduleBytes = new WebAssembly.Module(fs.readFileSync(modulePath));
assert.deepEqual(WebAssembly.Module.imports(moduleBytes), []);
const sweep = 'First Sweep (Market + 2 limits)';
const hybrid = 'Hybrid (1 + 2 limits)';
const pluginId = 'hivra.contract.jack-ventura.v1';

function session({mode = sweep, tf = '4h', instrument = symbol, savedSymbol = instrument, startGeometry = {}, fixture = () => {}, trace = false} = {}) {
  const wasm = new WebAssembly.Instance(moduleBytes).exports;
  const venue = new Venue(undefined, instrument);
  venue.rejectFrame = '15m';
  venue.dailyEntry = true;
  fixture(venue);
  const settings = {symbol:instrument, timeframes:'5m', zone_timeframe:tf, detection_length:7,
    margin:6.9, entry_margin:1, entry_mode:mode};
  let state, context, view, execution = {};

  function invoke(action, more = {}) {
    const input = {
      api_version:2, schema_version:1, host_method:'workspace', plugin_id:pluginId,
      action, state:state ?? null, context:context ?? null,
      observed_at_ms:venue.now, execution, ...more,
    };
    const bytes = Buffer.from(JSON.stringify(input));
    const ptr = wasm.hivra_alloc_v1(bytes.length);
    assert(ptr);
    new Uint8Array(wasm.memory.buffer, ptr, bytes.length).set(bytes);
    let packed;
    try { packed = wasm.hivra_evaluate_v1(ptr, bytes.length); }
    finally { wasm.hivra_dealloc_v1(ptr, bytes.length); }
    assert(packed > 0n);
    const out = Number(packed >> 32n), size = Number(packed & 0xffffffffn);
    let output;
    try { output = JSON.parse(Buffer.from(wasm.memory.buffer, out, size).toString()); }
    finally { wasm.hivra_dealloc_v1(out, size); }
    if (trace && tracePath && action !== 'open') {
      fs.appendFileSync(tracePath, JSON.stringify({input, output}) + '\n');
    }
    return output;
  }

  function accept(output) {
    assert.equal(output.status, 'executed', output.error_message);
    ({state, context, view} = output.result);
    return output.result.requests;
  }
  function run(action, more) {
    let requests = accept(invoke(action, more));
    for (let i = 0; requests.length; i++) {
      assert(i < 100 && requests.length === 1);
      const [request] = requests;
      const url = new URL(request.url);
      if (request.method !== 'GET') {
        assert.equal(request.method, 'POST');
        assert(url.pathname.endsWith('/trade/order'));
        assert(['MARKET','LIMIT'].includes(url.searchParams.get('type')));
        for (const field of ['stopLoss','takeProfit','reduceOnly','stopPrice']) {
          assert(!url.searchParams.has(field));
        }
      }
      const result = request.background ? venue.background(request) : venue.answer(request);
      requests = accept(invoke(request.continuation, {result}));
    }
  }
  run('open');
  run('connect', {settings:{...settings, symbol:savedSymbol}});
  const beforeStart = view;
  execution = {running:true, runner_generation:'b'.repeat(64), scope:view.schedule};
  const preparation = invoke('start_first_sweep', {
    execution:{runner_generation:execution.runner_generation, preparing_start:true},
    settings:{...settings, ...startGeometry}
  });
  assert.deepEqual(accept(preparation), [], 'Local Start must finish without capability requests');
  function tick(ms = 5000) { venue.now += ms; run('first_sweep_cycle'); }
  const frame = () => state.first_sweep.review.frames[tf];
  return {
    venue, tick, frame, beforeStart, state:() => state.first_sweep, view:() => view,
    invoke, run, checkpoint:() => state,
    reload() { run('open'); },
    restart() {
      execution = {...execution, runner_generation:'c'.repeat(64)};
      tick();
    },
    ready() {
      for (let i = 0; i < 80; i++) {
        tick();
        const f = frame();
        const lower = f.sellside.find(z => !z.sweep);
        const upper = f.buyside.find(z => !z.sweep);
        if (f.calculation.last_open !== null && lower && upper) {
          tick();
          return {lower, upper};
        }
      }
      assert.fail(view.message);
    },
  };
}

function price(s, ask, bid = +(ask - 0.00002).toFixed(5)) {
  s.venue.ask = ask;
  s.venue.bid = bid;
}
function buy(s, line) { price(s, +(line - 0.00002).toFixed(5)); s.tick(); }
function sell(s, line) {
  const bid = +(line + 0.00002).toFixed(5);
  price(s, +(bid + 0.00002).toFixed(5), bid);
  s.tick();
}
function orders(s) { return [...s.venue.orders.values()]; }
function types(s) { return orders(s).map(order => order.type); }
function test(name, fn) { fn(); console.log('PASS', name); }

function hybridEpisode({side = 'BUY', tf = '4h', missingVolume = false, lost = false, positionLag = false, trace = false} = {}) {
  const buy = side === 'BUY';
  const direction = buy ? -1 : 1;
  const span = (tf === '1d' ? 24 : 4) * HOUR;
  const tickSize = 0.00001;
  const profileReads = [];
  let bars, holdPosition = positionLag, holdFirstReceipt = lost, holdSecondReceipt = false, available;
  const s = session({mode:hybrid, tf, trace, fixture:venue => {
    venue.delay = 0;
    if (!buy) venue.moveBook(0.06470, 0.06471);
    if (lost) venue.mode = 'lost';
    const answer = venue.answer.bind(venue);
    venue.answer = req => {
      const url = new URL(req.url);
      if (url.pathname.endsWith('/klines') && !req.background) {
        assert(!req.auth && url.searchParams.get('interval') === tf);
        assert.equal(Number(url.searchParams.get('startTime')), bars[0].time);
        assert.equal(Number(url.searchParams.get('endTime')), bars.at(-1).time + span);
        assert.equal(Number(url.searchParams.get('limit')), bars.length);
        assert(bars.at(-1).time + span <= venue.now);
        profileReads.push(venue.now);
        return venueCode(req, [...bars].reverse());
      }
      if (holdPosition && url.pathname.endsWith('/user/positions')) return venueCode(req, []);
      if (available !== undefined && url.pathname.endsWith('/user/balance')) {
        return venueCode(req, [{asset:'USDT', availableMargin:String(available)}]);
      }
      if (req.method === 'GET' && url.pathname.endsWith('/trade/order')) {
        const clientId = url.searchParams.get('clientOrderId');
        if ((holdFirstReceipt && clientId === venue.sent[0]) ||
            (holdSecondReceipt && clientId === venue.sent[1])) return venueCode(req, {}, 109421);
      }
      return answer(req);
    };
  }});
  assert(s.invoke('entry_modes').result.view.options.includes(hybrid));
  for (let i = 0; i < 80 && !s.venue.sent.length; i++) s.tick();
  assert.deepEqual(types(s), ['LIMIT']);
  const plan = s.state().stage_one;
  const [first] = orders(s);
  assert.equal(first.status, 'NEW');
  assert.equal(first.side, side);
  assert.equal(first.timeInForce, 'PostOnly');
  const {line, far, known_ms:known} = plan.zone;
  assert.equal(plan.zone.buy, buy);
  assert(plan.activated_at >= known);
  assert(s.frame().calculation.last_open + span >= known);
  if (tf === '1d') assert.equal(line, 0.0588);
  assert.equal(Number(first.price), +(line + direction * tickSize).toFixed(5));
  assert(Number(first.origQty) * Number(first.price) <= 100);
  if (lost) {
    s.reload(); s.tick(); s.tick();
    assert.deepEqual(types(s), ['LIMIT']);
    assert.equal(s.state().stage_one.orders[0].leg.status, 'DeliveryUnknown');
    holdFirstReceipt = false;
  }

  const depth = Math.abs(far - line) * 0.75;
  const close = Math.floor(s.venue.now / span) * span + span;
  const executable = distance => +(line + direction * distance).toFixed(5);
  function move(at, distance) {
    const p = executable(distance);
    s.venue.now = at;
    s.venue.moveBook(buy ? +(p - tickSize).toFixed(5) : p, buy ? p : +(p + tickSize).toFixed(5));
    s.tick(0);
  }
  const edge = executable(depth);
  const observed = Math.abs(edge - line);
  function candle(time, deepest, opening, closing, volume) {
    const a = executable(-4 * tickSize), b = executable(deepest);
    return {time, open:executable(opening), close:executable(closing),
      high:Math.max(a, b), low:Math.min(a, b), volume};
  }
  bars = [
    candle(close - span, observed * 0.39, -tickSize, depth * 0.25, 100000),
    candle(close, observed * 1.15, depth * 0.25, -tickSize, missingVolume ? undefined : 1000),
  ];
  move(close - 10000, -3 * tickSize);
  move(close - 5000, depth * 0.25);
  assert.equal(first.status, 'FILLED');
  assert.equal(s.state().stage_one.orders[0].leg.filled, Number(first.executedQty));
  assert.deepEqual(types(s), ['LIMIT']);

  return {
    s, first, close, span, line, far, edge, depth, direction, move, profileReads,
    holdPosition(value) { holdPosition = value; },
    holdSecondReceipt(value) { holdSecondReceipt = value; },
    balance(value) { available = value; },
    freeze() {
      move(close + 1000, depth);
      move(close + 6000, -3 * tickSize);
      assert.equal(s.state().stage_one.hybrid.WaitingForVolume.edge, edge);
      assert.deepEqual(profileReads, []);
      assert.deepEqual(types(s), ['LIMIT']);
    },
    confirm(confirmationDepth = -3 * tickSize) {
      move(close + span - 1, -3 * tickSize);
      assert.deepEqual(profileReads, [], 'An open candle cannot authorize add-ons');
      move(close + span + 15000, confirmationDepth);
      assert.equal(profileReads.length, 1);
    },
  };
}

for (const [side, tf] of [['BUY', '1d'], ['SELL', '4h']]) {
  test(`Hybrid ${side} on ${tf} rests, confirms profile, fills three limits and reconciles each once`, () => {
    const lost = side === 'SELL';
    const episode = hybridEpisode({side, tf, lost, positionLag:!lost, trace:true});
    const {s, first, close, span, line, far, edge, depth} = episode;
    episode.freeze();
    if (lost) episode.holdSecondReceipt(true);
    episode.confirm();
    assert.equal(orders(s).length, lost ? 2 : 1);
    s.reload(); s.tick(); s.tick();
    assert.equal(orders(s).length, lost ? 2 : 1);
    episode.holdPosition(false);
    episode.holdSecondReceipt(false);
    s.tick(); s.tick();
    assert.deepEqual(types(s), ['LIMIT','LIMIT','LIMIT']);
    const placed = orders(s);
    const profile = s.state().stage_one.hybrid.Confirmed;
    const expectedRows = side === 'BUY' ? [4, 3] : [0, 1];
    const rankedRows = profile.rows.map((v, i) => [v, i]).sort(([a],[b]) => b - a).slice(0, 2);
    assert.deepEqual(rankedRows.map(([, i]) => i).sort(), [...expectedRows].sort());
    assert.equal(profile.edge, edge);
    assert.equal(profile.page.limit, 2);
    const prices = placed.map(order => Number(order.price));
    assert.deepEqual(prices.slice(1), profile.prices);
    assert.equal(new Set(prices).size, 3);
    assert.equal(new Set(s.venue.sent).size, 3);
    assert(placed.every(order => order.side === side && order.timeInForce === 'PostOnly'));
    const profileBottom = Math.min(line, edge);
    const width = Math.abs(edge - line) / 5;
    for (const [price, row] of prices.slice(1).map((price, i) => [price, expectedRows[i]])) {
      assert(price >= profileBottom + row * width && price <= profileBottom + (row + 1) * width);
      assert(side === 'BUY' ? far < price && price < prices[0] : prices[0] < price && price < far);
    }
    assert(placed.slice(1).every(order => order.status === 'NEW'));
    assert.equal(s.venue.openQuantity, Number(first.executedQty));
    episode.move(close + span + 35000, depth);
    s.reload();
    for (let i = 0; i < 10; i++) s.tick();
    assert(placed.every(order => order.status === 'FILLED'));
    const ledger = s.state().stage_one.orders;
    for (const [index, order] of placed.entries()) {
      assert.equal(ledger[index].leg.status, 'Filled');
      assert.equal(ledger[index].leg.exchange_id, order.orderID);
      assert.equal(ledger[index].leg.filled, Number(order.executedQty));
      assert.equal(ledger[index].average_fill, Number(order.avgPrice));
    }
    const executedNotional = placed.reduce((sum, order) => sum + Number(order.executedQty) * Number(order.avgPrice), 0);
    assert(executedNotional <= 300);
    assert.equal(s.venue.openQuantity, placed.reduce((sum, order) => sum + Number(order.executedQty), 0));
    assert.equal(s.venue.openSide, side === 'BUY' ? 'LONG' : 'SHORT');
    assert.equal(s.venue.sent.length, 3);
    assert.match(s.view().message, /Entry confirmed/);
    console.log('HYBRID_FILL ' + JSON.stringify({source:'synthetic exchange mock', side, tf,
      line, far, edge, executedNotional, margin:executedNotional / 300,
      fills:placed.map(({orderID, clientOrderId, executedQty, avgPrice}) =>
        ({orderID, clientOrderId, executedQty, avgPrice})), postCount:s.venue.sent.length}));
  });
}

test('Hybrid LINK 5m rests at line contact and fills on the recorded inside bid', () => {
  const source = require('../fixtures/LINK-USDT-5m-line-contact.json');
  const begin = source.before[0];
  const s = session({mode:hybrid, tf:'5m', instrument:source.symbol, trace:true, fixture:venue => {
    venue.now = begin.at - 5000;
    venue.delay = 0;
    const answer = venue.answer.bind(venue);
    venue.answer = req => {
      if (new URL(req.url).pathname.endsWith('/quote/contracts')) {
        return venueCode(req, [{symbol:source.symbol, launchTime:source.listing_ms,
          status:1, apiStateOpen:'true', ...source.contract}]);
      }
      return answer(req);
    };
  }});
  const span = 300_000;
  s.state().review.listing_ms = source.listing_ms;
  s.frame().calculation.last_open = Math.floor(begin.at / span) * span - span;
  s.frame().buyside = [{...source.zone, touched:false, sweep:null}];
  function replay(quote) {
    s.venue.now = quote.at;
    s.venue.moveBook(quote.bid, quote.ask);
    s.tick(0);
  }
  for (const quote of source.before) {
    assert.equal(quote.bid, source.zone.line);
    replay(quote);
    assert.deepEqual(types(s), ['LIMIT']);
    assert.equal(orders(s)[0].status, 'NEW');
  }
  const [limit] = orders(s);
  assert.equal(limit.price, '7.185');
  assert.equal(limit.timeInForce, 'PostOnly');
  replay(source.inside);
  assert.equal(limit.status, 'FILLED');
  assert.equal(s.state().stage_one.hybrid.Measuring.extreme, source.inside.bid);
  s.reload(); s.tick(); s.tick();
  assert.equal(s.venue.sent.length, 1);
  assert(s.venue.openQuantity > 0);
  assert.match(s.view().message, /Entry confirmed/);
  console.log('HYBRID_LINK ' + JSON.stringify({source:'recorded public quotes, simulated execution',
    symbol:source.symbol, tf:'5m', line:source.zone.line, startBid:begin.bid, fill:limit,
    position:s.venue.openQuantity, postCount:s.venue.sent.length}));
});

test('Hybrid with missing closed volume keeps the first confirmed fill only', () => {
  const episode = hybridEpisode({missingVolume:true});
  episode.freeze(); episode.confirm();
  episode.s.reload(); episode.s.tick(); episode.s.tick();
  assert.deepEqual(types(episode.s), ['LIMIT']);
  assert.match(episode.s.view().details, /closed sweep candle is missing volume/);
  assert.equal(episode.s.venue.openQuantity, Number(episode.first.executedQty));
});

test('Hybrid refuses to profile an interrupted quote sequence', () => {
  const {s, close, span, move} = hybridEpisode();
  move(close + 20000, -0.00003);
  move(close + span + 15000, -0.00003);
  assert.deepEqual(types(s), ['LIMIT']);
  assert.match(s.view().details, /Quote coverage was interrupted/);
});

test('Hybrid keeps only the first order if current available margin cannot fund two additions', () => {
  const episode = hybridEpisode();
  episode.freeze();
  episode.balance(0.005);
  episode.confirm();
  assert.deepEqual(types(episode.s), ['LIMIT']);
  assert.match(episode.s.view().details, /minimums for 2 leg\(s\) exceed/);
});

test('Hybrid skips profile prices that would cross the new book after confirmation', () => {
  const episode = hybridEpisode();
  episode.freeze(); episode.confirm(episode.depth);
  episode.s.reload(); episode.s.tick();
  assert.deepEqual(types(episode.s), ['LIMIT']);
  assert.match(episode.s.view().details, /price reached the passive limit/);
});

test('Hybrid Stop blocks add-ons after a confirmed first fill', () => {
  const {s, close, span, move, freeze, profileReads} = hybridEpisode();
  freeze();
  s.run('stop');
  move(close + span + 15000, -0.00003);
  assert.deepEqual(profileReads, []);
  assert.deepEqual(types(s), ['LIMIT']);
  assert(s.venue.openQuantity > 0);
});

// Dec 8, 2026 in Moscow. The confirmed line and far boundary come from the
// VPS checkpoint. Fill IDs identify public BingX executions. The mock uses a
// one-tick spread around the indicated side when a full book was unavailable.
const dogeSweeps = [
  {
    time: '18:28',
    outside: { at: 1796743696184, bid: 0.04806, ask: 0.04807 }, // BUY 407140964
    inside: { at: 1796743704186, bid: 0.04803, ask: 0.04804 }, // BUY 407140970
    after: { at: 1796743728184, bid: 0.04805, ask: 0.04806 }, // BUY 407140996
  },
  {
    time: '18:36',
    outside: { at: 1796744160914, bid: 0.04809, ask: 0.04810 }, // SELL 407141511
    inside: { at: 1796744166186, bid: 0.04803, ask: 0.04804 }, // BUY 407141518
    after: { at: 1796744176184, bid: 0.04804, ask: 0.04805 }, // BUY 407141535
  },
];

function doge5m(episode, configure = () => {}) {
  const s = session({tf:'5m', fixture:venue => {
    venue.now = episode.outside.at - 5000;
    venue.delay = 0;
    configure(venue);
  }});
  s.state().review.listing_ms = 1635350400000;
  const frame = s.frame();
  frame.calculation.last_open = Math.floor(episode.outside.at / 300_000) * 300_000 - 300_000;
  frame.sellside = [{
    origin_ms: 1796695200000, first_known_ms: 1796742600000, revised_ms: 1796742600000,
    line: 0.04806, top: 0.04806, bottom: 0.04784265724676826, touched: false, sweep: null,
  }];
  return s;
}

function replayQuote(s, quote) {
  s.venue.now = quote.at;
  price(s, quote.ask, quote.bid);
  s.tick(0);
}

function lastEntry(s) { return s.state().entry_journal.decisions.at(-1); }

test('ENA 5m Historical / 50 calculates the Dec 1 Buyside and sends a SELL MARKET at the Dec 8 crossing', () => {
  const fixture = require('../fixtures/ENA-USDT-5m-20261208.json');
  const span = 300_000;
  const minute = fixture.crossing_minute;
  const lastOpen = Math.floor(minute.time / span) * span - span;
  const served = [];
  const s = session({instrument:fixture.symbol, tf:'5m', trace:true, fixture:venue => {
    venue.now = lastOpen + 265_000; // 22:34:25 Moscow time
    venue.delay = 0;
    venue.bid = 0.10600;
    venue.ask = 0.10601;
    const answer = venue.answer.bind(venue);
    venue.answer = req => {
      const url = new URL(req.url);
      if (url.pathname !== fixture.source) return answer(req);
      assert.equal(req.method, 'GET');
      assert(!req.auth && req.background);
      assert.equal(url.searchParams.get('symbol'), fixture.symbol);
      assert.equal(url.searchParams.get('interval'), '5m');
      const start = Number(url.searchParams.get('startTime'));
      const end = Number(url.searchParams.get('endTime'));
      const count = Number(url.searchParams.get('limit'));
      const index = (start - fixture.first_open_ms) / span;
      assert(Number.isInteger(index) && index >= 0);
      assert.equal(end, start + count * span);
      assert(end <= venue.now && end <= lastOpen + span);
      assert(index + count <= fixture.candles.length);
      const bars = fixture.candles.slice(index, index + count).map(
        ([open, high, low, close, volume], i) => ({time:start + i * span, open, high, low, close, volume})
      );
      served.push({start, end, count});
      const result = venueCode(req, bars.reverse());
      assert(Buffer.byteLength(result.body) <= (req.max_response_bytes ?? 24 * 1024));
      return result;
    };
  }});
  while (s.frame().calculation.last_open !== lastOpen && s.venue.now + 5000 < minute.time) {
    s.tick();
  }
  assert.equal(s.frame().calculation.last_open, lastOpen);
  assert.equal(served[0].start, fixture.first_open_ms);
  assert.equal(served.reduce((sum, page) => sum + page.count, 0), fixture.candles.length);
  assert.equal(s.state().review.config.visible_levels, 50);
  assert.equal(s.state().review.config.historical, true);
  assert.equal(s.state().review.config.detection_length, 7);
  assert.equal(s.state().review.config.margin, 6.9);
  assert.equal(s.frame().formation_from_ms, null);
  // The expected ordered lists were produced from the same BingX history by
  // applying JackV's Pine pivot, ATR, cluster and breach rules independently.
  for (const side of ['buyside', 'sellside']) {
    const actual = s.frame()[side];
    const expected = fixture.expected_zones[side];
    assert.equal(actual.length, expected.length, side);
    actual.forEach((zone, i) => {
      const [origin, known, revised, line, top, bottom, breach] = expected[i];
      assert.deepEqual([zone.origin_ms, zone.first_known_ms, zone.revised_ms, zone.line, zone.sweep],
        [origin, known, revised, line, breach], `${side} zone ${i}`);
      assert(Math.abs(zone.top - top) < 1e-12 && Math.abs(zone.bottom - bottom) < 1e-12);
    });
  }
  const zone = s.frame().buyside.find(level => level.line === 0.10958 && level.sweep === null);
  assert(zone && s.frame().buyside.indexOf(zone) >= 3);
  assert(Number(fixture.previous_minute_high) < zone.line && Number(minute.high) > zone.top);

  // The public minute confirms the crossing. These book samples reproduce a
  // fresh observation inside the minute without claiming a historical bid/ask.
  replayQuote(s, {at:minute.time, bid:Number(minute.open), ask:Number(minute.open) + 0.00001});
  assert.deepEqual(types(s), [], 'No order before the crossing');
  replayQuote(s, {at:minute.time + 5_000, bid:0.10959, ask:0.10960});
  assert.deepEqual(types(s), ['MARKET', 'LIMIT', 'LIMIT']);
  assert(orders(s).every(order => order.symbol === fixture.symbol && order.side === 'SELL'));
  assert.deepEqual(orders(s).slice(1).map(order => Number(order.price)), [0.11068, 0.11178]);
  assert.equal(orders(s)[0].status, 'FILLED');
  assert.equal(lastEntry(s).market.status, 'exchange_confirmed');
  assert.equal(lastEntry(s).zone.line, zone.line);
  s.tick();
  s.reload();
  assert.deepEqual(types(s), ['MARKET', 'LIMIT', 'LIMIT'], 'Repeated inside samples create no duplicates');
  assert.match(s.view().details, /MARKET order confirmed by BingX/);
  console.log(JSON.stringify({symbol:fixture.symbol, timeframe:'5m', closedBars:fixture.candles.length,
    zone, orders:orders(s), decision:lastEntry(s)}));
});

for (const episode of dogeSweeps) {
  test(`DOGE 5m ${episode.time} sends MARKET and two limits with the recorded crossing`, () => {
    const recheckAt = episode.inside.at + 1000;
    const afterAt = recheckAt + 1000;
    const s = doge5m(episode, venue => {
      const answer = venue.answer.bind(venue);
      let crossingBookSeen = false;
      venue.answer = req => {
        if (new URL(req.url).pathname.endsWith('/bookTicker') &&
            venue.now >= episode.inside.at && venue.now < afterAt) {
          if (crossingBookSeen) venue.now += 1000;
          crossingBookSeen = true;
        }
        return answer(req);
      };
    });
    replayQuote(s, episode.outside);
    assert.deepEqual(types(s), []);
    replayQuote(s, episode.inside);
    assert.deepEqual(types(s), ['MARKET', 'LIMIT', 'LIMIT']);
    const entry = lastEntry(s);
    assert.equal(entry.timeframe, '5m');
    assert.equal(entry.zone.line, 0.04806);
    assert.deepEqual(entry.before, [episode.outside]);
    assert.deepEqual(entry.outside, episode.outside);
    assert.deepEqual(entry.inside, episode.inside);
    assert.deepEqual(entry.recheck, {...episode.inside, at:recheckAt});
    assert.deepEqual(entry.after, [{...episode.inside, at:afterAt}]);
    assert.equal(entry.market.status, 'exchange_confirmed');
    s.reload();
    assert.match(s.view().details, /MARKET order confirmed by BingX/);
  });
}

test('DOGE 5m 18:28 preserves the expired preflight and the quote after it', () => {
  const [episode] = dogeSweeps;
  const s = doge5m(episode, venue => {
    const answer = venue.answer.bind(venue);
    venue.answer = req => {
      const result = answer(req);
      if (venue.now === episode.inside.at && new URL(req.url).pathname.endsWith('/user/balance')) {
        venue.now = episode.after.at;
        price({venue}, episode.after.ask, episode.after.bid);
      }
      return result;
    };
  });
  replayQuote(s, episode.outside);
  replayQuote(s, episode.inside);
  assert.deepEqual(types(s), []);
  const entry = lastEntry(s);
  assert.deepEqual(entry.outside, episode.outside);
  assert.deepEqual(entry.inside, episode.inside);
  assert.equal(entry.market.status, 'not_sent');
  assert.match(entry.market.reason, /Final quote and order sizing check.*Preflight outlived/);
  replayQuote(s, episode.after);
  s.reload();
  assert.match(s.view().message, /Waiting/);
  assert.match(s.view().details, /MARKET not sent.*Preflight outlived/);
  assert.deepEqual(lastEntry(s).after, [episode.after]);
});

test('DOGE 5m 18:36 records a MARKET refused by the host before dispatch', () => {
  const [, episode] = dogeSweeps;
  let dispatchRequests = 0;
  const s = doge5m(episode, venue => {
    const answer = venue.answer.bind(venue);
    venue.answer = req => {
      if (req.method === 'POST' && new URL(req.url).searchParams.get('type') === 'MARKET') {
        dispatchRequests++;
        return {id:req.id, outcome:'not_dispatched', error:'access_unavailable'};
      }
      return answer(req);
    };
  });
  replayQuote(s, episode.outside);
  replayQuote(s, episode.inside);
  assert.equal(dispatchRequests, 1);
  assert.deepEqual(types(s), []);
  assert.deepEqual(lastEntry(s).recheck, episode.inside);
  assert.deepEqual(lastEntry(s).market, {
    status:'not_sent', reason:'The host denied access before dispatch',
  });
  replayQuote(s, episode.after);
  s.reload();
  assert.match(s.view().details, /MARKET not sent · The host denied access/);
  assert.equal(s.state().entry_journal.decisions.length, 1);
  assert.deepEqual(lastEntry(s).after, [episode.after]);
});

test('DOGE 5m 18:36 records a first observation inside and keeps the reason on restart', () => {
  const [, episode] = dogeSweeps;
  const s = doge5m(episode);
  assert.equal(s.state().entry_journal, undefined, 'Older empty checkpoints need no journal');
  replayQuote(s, episode.inside);
  replayQuote(s, episode.after);
  const entry = lastEntry(s);
  assert.deepEqual(entry.before, []);
  assert.equal(entry.outside, null);
  assert.deepEqual(entry.inside, episode.inside);
  assert.deepEqual(entry.after, [episode.after]);
  assert.equal(entry.market.status, 'not_sent');
  assert.match(entry.market.reason, /first observed quote.*already inside/);
  assert.equal(s.state().entry_journal.decisions.length, 1);
  assert.deepEqual(types(s), []);
  s.restart();
  s.reload();
  assert.deepEqual(s.state().entry_journal.quotes, []);
  assert.deepEqual(lastEntry(s), entry);
  assert.match(s.view().details, /MARKET not sent.*already inside/);
});

test('entry diagnostics stay bounded and yield space to the workspace checkpoint', () => {
  const [, episode] = dogeSweeps;
  const s = doge5m(episode);
  replayQuote(s, episode.inside);
  for (let i = 0; i < 16; i++) {
    replayQuote(s, {...episode.after, at:episode.after.at + i * 1000});
  }
  assert.equal(s.state().entry_journal.quotes.length, 12);
  assert.equal(s.state().entry_journal.decisions.length, 1);
  assert.equal(lastEntry(s).after.length, 3);

  const state = s.checkpoint();
  state.first_sweep.context_errors.fixture = '';
  const withoutJournal = JSON.parse(JSON.stringify(state));
  delete withoutJournal.first_sweep.entry_journal;
  const available = 32 * 1024 - Buffer.byteLength(JSON.stringify(withoutJournal));
  assert(available > 32);
  state.first_sweep.context_errors.fixture = 'x'.repeat(available - 32);
  assert(Buffer.byteLength(JSON.stringify(state)) > 32 * 1024);
  s.reload();
  assert.equal(s.state().entry_journal, undefined);
  assert.equal(s.checkpoint().engine.settings.symbol, symbol);
  assert.deepEqual(types(s), []);
});

test('a full Historical / 50 snapshot keeps both sides armed within the workspace bound', () => {
  const s = session({trace:true});
  s.ready();
  const zone = (index, line, far) => ({
    origin_ms:s.venue.now - (index + 2) * 4 * HOUR,
    first_known_ms:s.venue.now - 4 * HOUR,
    revised_ms:s.venue.now - 4 * HOUR,
    line, top:Math.max(line, far), bottom:Math.min(line, far), touched:false, sweep:null,
  });
  s.frame().buyside = Array.from({length:50}, (_, i) => zone(i, 0.065 + i * 0.00015, 0.066 + i * 0.00015));
  s.frame().sellside = Array.from({length:50}, (_, i) => zone(i, 0.056 - i * 0.00015, 0.055 - i * 0.00015));
  s.tick();
  s.reload();
  const watches = s.state().zone_watches;
  assert.equal(watches.watches.length, 100);
  assert.equal(watches.quotes.length, 1);
  assert.deepEqual(types(s), []);
  sell(s, 0.065);
  assert.deepEqual(types(s), ['MARKET', 'LIMIT', 'LIMIT']);
  assert.equal(lastEntry(s).zone.line, 0.065);
});

test('Start replaces a saved Present / 3 snapshot on the same symbol and timeframe', () => {
  const s = session();
  s.ready();
  const review = s.state().review;
  delete review.entry_history;
  review.config.visible_levels = 3;
  review.config.historical = false;
  s.frame().buyside = s.frame().buyside.slice(0, 3);
  s.frame().sellside = s.frame().sellside.slice(0, 3);
  const saved = s.state().zone_watches;
  s.state().zone_watches = saved.watches.map(
    ([buy, origin_ms, known_ms, line, far, index, entered]) => [
      {buy, origin_ms, known_ms, line, far}, {previous:saved.quotes[index], entered},
    ]
  );
  s.run('start_first_sweep', {execution:{preparing_start:true, runner_generation:'e'.repeat(64)}});
  assert.equal(s.state().review.config.visible_levels, 50);
  assert.equal(s.state().review.config.historical, true);
  assert.equal(s.frame().calculation.last_open, null);
  assert.equal(s.state().zone_watches, undefined);
  assert.deepEqual(types(s), []);
});

test('local Start confirms the selected contract only after the grant is active', () => {
  const s = session({savedSymbol:'TRB-USDT', trace:true});
  const savedAccount = s.checkpoint().engine.account;
  assert.equal(savedAccount.symbol, 'TRB-USDT');
  assert.equal(s.checkpoint().engine.settings.symbol, symbol);
  const before = s.venue.calls.length;
  s.tick();
  const [contract] = s.venue.calls.slice(before);
  assert.equal(s.venue.calls.length, before + 1);
  assert.equal(contract.method, 'GET');
  assert(contract.path.endsWith('/quote/contracts'));
  assert.equal(contract.signed, false);
  const account = s.checkpoint().engine.account;
  assert.equal(account.symbol, symbol);
  assert.equal(account.account_id, savedAccount.account_id);
  s.tick();
  assert(s.venue.calls.slice(before + 1).some(call => call.path.endsWith('/bookTicker')));
  assert.deepEqual(types(s), []);
});

test('Start and same-symbol Restart apply the displayed zone calculation settings', () => {
  const saved = {detection_length:7, margin:6.9};
  const selected = {detection_length:5, margin:8.2};
  const baseline = session();
  const s = session({startGeometry:selected, trace:true});
  for (const [id, value] of Object.entries(saved)) {
    const field = s.beforeStart.fields.find(field => field.id === id);
    assert.equal(field.value, value);
    assert.notEqual(field.advanced, true);
  }
  const original = baseline.ready().lower;
  const recalculated = s.ready().lower;
  assert.equal(s.frame().calculation.last_open, baseline.frame().calculation.last_open);
  assert.notDeepEqual([recalculated.top, recalculated.bottom], [original.top, original.bottom]);
  function assertGeometry(expected) {
    for (const [id, value] of Object.entries(expected)) {
      assert.equal(s.checkpoint().engine.settings[id], value);
      assert.equal(s.state().review.config[id], value);
    }
    assert.equal(s.checkpoint().engine.settings.entry_margin, 1);
  }
  assertGeometry(selected);
  assert.match(s.view().summary, /Detection length 5 · Cluster margin 8\.2/);

  s.run('prepare_first_sweep_instrument', {settings:saved});
  const view = s.view();
  const action = view.actions.find(candidate => candidate.id.startsWith('switch_first_sweep_'));
  const confirmed = Object.fromEntries(view.fields.map(field => [field.id, field.value]));
  assertGeometry(selected);
  assert.match(view.summary, /Detection length 5 · Cluster margin 8\.2/);
  assert.match(view.message, /Detection length 7 · Cluster margin 6\.9/);
  for (const [id, value] of Object.entries(saved)) assert.equal(confirmed[id], value);
  const execution = {running:true, enabled:true, preparing_start:true,
    runner_generation:'e'.repeat(64), scope:view.schedule};
  assert.notEqual(s.invoke(action.id, {execution, settings:{...confirmed, margin:8.2}}).status, 'executed');
  s.run(action.id, {execution, settings:confirmed});
  assertGeometry(saved);
  assert.equal(s.frame().calculation.last_open, null, 'Changed geometry must not reuse the previous snapshot');
  assert.deepEqual(types(s), []);
});

test('inside at startup, equality, duplicate timestamp and a gap require a new crossing', () => {
  let duplicateAt;
  const s = session({fixture:venue => {
    venue.ask = 0.05995;
    venue.bid = 0.05993;
    const original = venue.answer.bind(venue);
    venue.answer = req => {
      const reply = original(req);
      if (!duplicateAt || !new URL(req.url).pathname.endsWith('/bookTicker')) return reply;
      const body = JSON.parse(reply.body);
      body.data.book_ticker.time = duplicateAt;
      return {...reply, body:JSON.stringify(body)};
    };
  }});
  const {lower} = s.ready();
  assert(s.venue.ask < lower.line);
  assert.deepEqual(types(s), []);
  price(s, +(lower.line + 0.00004).toFixed(5)); s.tick();
  price(s, lower.line); s.tick();
  assert.deepEqual(types(s), [], 'Equality is only a touch');
  duplicateAt = s.state().last_quote.at - 1;
  buy(s, lower.line);
  assert.deepEqual(types(s), [], 'A delayed inside quote cannot trigger');
  duplicateAt = undefined;
  s.tick(16000);
  assert.deepEqual(types(s), [], 'No trade can be replayed across a quote gap');
  price(s, +(lower.line + 0.00004).toFixed(5)); s.tick();
  price(s, lower.line); s.tick();
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
});

test('a later BUY works even when the previous quote was nearest a sell trigger', () => {
  const s = session();
  const {lower, upper} = s.ready();
  const nearUpper = +(upper.line - 0.00005).toFixed(5);
  price(s, nearUpper); s.tick();
  assert(Math.abs(upper.line - s.venue.bid) < Math.abs(s.venue.ask - lower.line));
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
  assert(orders(s).every(order => order.side === 'BUY'));
});

test('a revised line cannot borrow an outside sample from its old geometry', () => {
  const s = session();
  s.ready();
  const lower = s.frame().sellside.find(zone => !zone.sweep);
  // Change only the retained zone revision in this synthetic checkpoint.
  lower.line = +(s.venue.ask + 0.00006).toFixed(5);
  lower.revised_ms = s.venue.now;
  s.tick();
  assert.deepEqual(types(s), []);
  price(s, +(lower.line + 0.00004).toFixed(5)); s.tick();
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
});

test('one quote move selects the first line crossed along it', () => {
  const s = session();
  const {lower} = s.ready();
  const firstLine = +(lower.line + 0.00012).toFixed(5);
  s.frame().sellside.unshift({...lower, line:firstLine, origin_ms:lower.origin_ms - 4 * HOUR});
  s.tick();
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
  assert.equal(s.state().stage_one.zone.line, firstLine);
});

test('the last confirmed zone is usable while the next active candle is loading', () => {
  const s = session();
  const {lower} = s.ready();
  const lastOpen = s.frame().calculation.last_open;
  s.venue.now = lastOpen + 8 * HOUR + 20000;
  s.venue.historyDelay = 60000;
  s.tick();
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
  assert.equal(s.frame().calculation.last_open, lastOpen);
});

test('a proven active history gap blocks a new entry until contiguous recovery', () => {
  let shortPage = false;
  const s = session({fixture:venue => {
    const original = venue.answer.bind(venue);
    venue.answer = req => {
      const url = new URL(req.url);
      if (shortPage && url.pathname.endsWith('/klines') && url.searchParams.get('interval') === '4h') {
        return venueCode(req, []);
      }
      return original(req);
    };
  }});
  const {lower} = s.ready();
  const lastOpen = s.frame().calculation.last_open;
  s.venue.now = lastOpen + 8 * HOUR + 20000;
  shortPage = true;
  for (let i=0; i<10 && !s.frame().interrupted; i++) s.tick();
  assert(s.frame().interrupted);
  buy(s, lower.line);
  assert.deepEqual(types(s), []);
  assert.equal(s.frame().calculation.last_open, lastOpen);
  shortPage = false;
  for (let i=0; i<10 && s.frame().interrupted; i++) s.tick();
  assert(!s.frame().interrupted);
  assert.equal(s.frame().calculation.last_open, lastOpen + 4 * HOUR);
  s.tick();
  assert.deepEqual(types(s), [], 'Recovery cannot replay a crossing');
  price(s, +(lower.line + 0.00004).toFixed(5)); s.tick();
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
});

test('zero fill makes no add-ons and a fresh outside quote can rearm the same zone', () => {
  let cancelled = false;
  const s = session({fixture:venue => {
    const fill = venue.fill.bind(venue);
    venue.fill = (id, qty) => {
      const order = venue.orders.get(id);
      if (!cancelled && order.type === 'MARKET') {
        cancelled = true;
        order.status = 'CANCELLED';
      } else fill(id, qty);
    };
  }});
  const {lower} = s.ready();
  buy(s, lower.line);
  for (let i=0; i<5; i++) s.tick();
  assert.deepEqual(types(s), ['MARKET']);
  assert.equal(s.venue.openQuantity, 0);
  assert.match(s.state().last_closed, /zero fill/);
  price(s, +(lower.line + 0.00004).toFixed(5)); s.tick();
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','MARKET','LIMIT','LIMIT']);
  assert.equal(new Set(s.venue.sent).size, 4);
});

test('partial MARKET and a lost receipt wait for exact fill and matching position', () => {
  let exactUnavailable = true, positionUnavailable = true;
  const s = session({trace:true, fixture:venue => {
    venue.mode = 'lost';
    const original = venue.answer.bind(venue);
    const fill = venue.fill.bind(venue);
    venue.fill = (id, qty) => fill(id, Math.floor(qty / 2));
    venue.answer = req => {
      const path = new URL(req.url).pathname;
      if (path.endsWith('/trade/order') && req.method === 'GET' && exactUnavailable) {
        return venueCode(req, {}, 109421);
      }
      if (path.endsWith('/user/positions') && positionUnavailable && venue.sent.length) {
        return venueCode(req, []);
      }
      return original(req);
    };
  }});
  const {lower} = s.ready();
  buy(s, lower.line);
  s.reload(); s.tick();
  assert.deepEqual(types(s), ['MARKET']);
  assert.equal(lastEntry(s).market.status, 'delivery_unconfirmed');
  exactUnavailable = false;
  s.tick();
  assert.deepEqual(types(s), ['MARKET']);
  assert.equal(lastEntry(s).market.status, 'exchange_confirmed');
  assert(s.state().stage_one.orders[0].leg.filled > 0);
  positionUnavailable = false;
  s.tick();
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
  const market = orders(s)[0];
  assert.equal(market.status, 'PARTIALLYFILLED');
  assert.equal(s.venue.openQuantity, Number(market.executedQty));
  assert.match(s.view().details, /filled at average/);
});

test('a refused add-on keeps the confirmed MARKET and the accepted sibling', () => {
  let rejected = false;
  const s = session({fixture:venue => {
    const original = venue.answer.bind(venue);
    venue.answer = req => {
      const url = new URL(req.url);
      if (!rejected && req.method === 'POST' && url.searchParams.get('type') === 'LIMIT') {
        rejected = true;
        return {id:req.id, outcome:'not_dispatched'};
      }
      return original(req);
    };
  }});
  buy(s, s.ready().lower.line);
  s.tick();
  assert.deepEqual(types(s), ['MARKET','LIMIT']);
  assert(s.venue.openQuantity > 0);
  assert.match(s.view().details, /host confirmed non-dispatch/);
});

test('the two add-ons share only the margin left after the actual fill', () => {
  const s = session({fixture:venue => {
    const fill = venue.fill.bind(venue);
    venue.fill = (id, qty) => {
      fill(id, qty);
      const order = venue.orders.get(id);
      if (order.type === 'MARKET') order.avgPrice = String(venue.ask * 1.2);
    };
  }});
  buy(s, s.ready().lower.line);
  const [market, first, second] = orders(s);
  assert.equal(orders(s).length, 3);
  const total = Number(market.executedQty) * Number(market.avgPrice)
    + [first, second].reduce((sum, order) => sum + Number(order.origQty) * Number(order.price), 0);
  assert(total <= 300);
  assert.match(s.view().details, /remaining margin after the fill/);
});

test('First Sweep uses the selected 1D line and ignores a separate 4H crossing', () => {
  const s = session({tf:'1d'});
  const daily = s.ready().lower;
  assert(Math.abs(daily.line - 0.0588) < 1e-8);
  buy(s, 0.06);
  assert.deepEqual(types(s), []);
  buy(s, daily.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
  assert.equal(s.state().stage_one.zone.line, daily.line);
  assert(s.venue.calls.some(call => call.interval === '1d'));
});

test('One limit uses the selected 1D midpoint and keeps its exit manual', () => {
  const s = session({tf:'1d', mode:'One limit'});
  for (let i=0; i<80 && !s.venue.sent.length; i++) s.tick();
  assert.deepEqual(types(s), ['LIMIT']);
  const [order] = orders(s);
  const zone = s.state().stage_one.zone;
  assert(Math.abs(zone.line - 0.0588) < 1e-8);
  assert.equal(Number(order.price), Math.floor((zone.line + zone.far) / 2 * 100000 + 1e-8) / 100000);
  s.venue.fill(order.clientOrderId, Number(order.origQty));
  s.reload(); s.tick(); s.tick();
  assert.deepEqual(types(s), ['LIMIT']);
  assert.match(s.view().message, /Entry confirmed/);
});

test('Restart carries the reviewed settings in the host confirmation', () => {
  const s = session({mode:'One limit'});
  s.ready();
  const previous = structuredClone(orders(s));
  assert.equal(previous.length, 1);
  const draft = {symbol:'ETH-USDT', entry_mode:sweep, zone_timeframe:'1d', entry_margin:0.75};
  s.run('prepare_first_sweep_instrument', {settings:draft});
  const view = s.view();
  const action = view.actions.find(candidate => candidate.id.startsWith('switch_first_sweep_'));
  assert(action);
  const confirmed = action.settings === false ? {} : Object.fromEntries(
    view.fields.map(field => [field.id, field.value]),
  );
  for (const [key, value] of Object.entries(draft)) assert.equal(confirmed[key], value, key);
  const execution = {running:true, enabled:true, preparing_start:true,
    runner_generation:'e'.repeat(64), scope:view.schedule};
  for (const settings of [{}, {...confirmed, zone_timeframe:'4h'}, {...confirmed, entry_mode:'One limit'}]) {
    const denied = s.invoke(action.id, {execution, settings});
    assert.notEqual(denied.status, 'executed');
    assert.match(denied.error_message, /reviewed settings/i);
  }
  s.run(action.id, {execution, settings:confirmed});
  const active = s.checkpoint().engine.settings;
  for (const [key, value] of Object.entries(draft)) assert.equal(active[key], value, key);
  assert.deepEqual(orders(s), previous);
  assert.match(s.view().message, /manual management: DOGE-USDT/);
});

test('manual cleanup permits a second entry without replacing the runner', () => {
  const s = session();
  const {lower, upper} = s.ready();
  buy(s, lower.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT']);
  // These are operator actions inside the fixture, independent of Jack.
  s.venue.openQuantity = 0;
  s.tick();
  assert.equal(s.venue.sent.length, 3);
  for (const order of orders(s).slice(1)) order.status = 'CANCELLED';
  for (let i=0; i<5; i++) s.tick();
  assert.match(s.state().last_closed, /Manually closed/);
  price(s, 0.061); s.tick();
  sell(s, upper.line);
  assert.deepEqual(types(s), ['MARKET','LIMIT','LIMIT','MARKET','LIMIT','LIMIT']);
  assert(orders(s).slice(3).every(order => order.side === 'SELL'));
});

test('new runner generation takes no authority over a partial old entry', () => {
  const s = session();
  buy(s, s.ready().lower.line);
  const before = JSON.stringify(orders(s));
  s.restart();
  s.reload();
  for (let i=0; i<3; i++) s.tick();
  assert.equal(JSON.stringify(orders(s)), before);
  assert.match(s.view().message, /manual management/);
});
