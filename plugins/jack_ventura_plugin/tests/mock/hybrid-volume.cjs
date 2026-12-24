'use strict';

const assert = require('node:assert/strict');

module.exports = ({session, venueCode, orders, types, test, hybrid}) => {
  const line = 100;
  const span = 60000;
  const open = 1796802600000;
  const listing = 1604851200000;
  const firstProfileAt = open + 5 * span + 15000;
  const peaks25 = [1200, 900, 300, 200, 600];
  const peaks34 = [1200, 170, 700, 1100, 150];
  const closeEnough = (a, b) => assert(Math.abs(a - b) < 1e-8, a + ' differs from ' + b);

  function scenario({
    side = 'SELL', volumes = peaks25, width = 1, depth = width,
    fault, flat = false, missing = false, lost = false, positionLag = false,
    trace = false, instrument, openInventory, blocked, dualSidePosition = false,
  } = {}) {
    const buy = side === 'BUY';
    const direction = buy ? -1 : 1;
    const far = line + direction * width;
    const price = (distance) => line + direction * distance;
    const bookPrice = distance => +price(distance).toFixed(2);
    const candles = volumes.map((volume, index) => {
      const centre = width * (index + 0.5) / volumes.length;
      const halfRange = flat ? 2 : width / 20;
      const bounds = [price(centre - halfRange), price(centre + halfRange)];
      if (flat) bounds.splice(0, 2, 98, 102);
      return {time:open + index * span, open:price(centre), close:price(centre),
        low:Math.min(...bounds), high:Math.max(...bounds),
        volume:missing && index === 4 ? undefined : volume};
    });
    let pendingPosition = positionLag;
    let available;
    let withholdAddOn = lost;
    const reads = [];
    const s = session({mode:hybrid, tf:'1m', trace, instrument, fixture:venue => {
      venue.now = open;
      venue.delay = 0;
      venue.dualSidePosition = dualSidePosition;
      if (lost) venue.mode = 'lost';
      const answer = venue.answer.bind(venue);
      venue.answer = req => {
        const url = new URL(req.url);
        if (openInventory && url.pathname.endsWith('/trade/openOrders')) {
          assert.equal(req.method, 'GET');
          assert(!url.searchParams.has('symbol'));
          const current = JSON.parse(answer(req).body).data;
          return venueCode(req, {...openInventory, orders:[...openInventory.orders, ...current]});
        }
        if (url.pathname.endsWith('/quote/contracts')) {
          return venueCode(req, [{symbol:venue.symbol, launchTime:listing, status:1, apiStateOpen:'true',
            pricePrecision:2, quantityPrecision:2, tradeMinQuantity:0.01, tradeMinUSDT:2}]);
        }
        if (url.pathname.endsWith('/quote/klines')) {
          assert.equal(req.method, 'GET');
          assert(!req.auth && !req.background);
          const params = url.searchParams;
          assert.equal(params.get('interval'), '1m');
          assert.equal(Number(params.get('startTime')), open);
          assert.equal(Number(params.get('endTime')), open + candles.length * span);
          assert.equal(Number(params.get('limit')), candles.length);
          assert(Number(params.get('endTime')) <= venue.now);
          reads.push({time:venue.now, url:String(url)});
          if (fault === 'always429' || (fault === '429' && reads.length === 1)) {
            return {...venueCode(req, {}), status:429};
          }
          if (fault === 'late' && reads.length === 1) return venueCode(req, candles.slice(0, -1));
          return venueCode(req, [...candles].reverse());
        }
        if (url.pathname.endsWith('/user/positions') && pendingPosition) return venueCode(req, []);
        if (url.pathname.endsWith('/user/balance') && available !== undefined) {
          return venueCode(req, [{asset:'USDT', availableMargin:String(available)}]);
        }
        if (withholdAddOn && req.method === 'GET' && url.pathname.endsWith('/trade/order') &&
            url.searchParams.get('clientOrderId') === venue.sent[1]) {
          return venueCode(req, {}, 109421);
        }
        return answer(req);
      };
    }});
    s.state().review.listing_ms = listing;
    s.frame().calculation.last_open = open - span;
    s.frame()[buy ? 'sellside' : 'buyside'] = [{
      origin_ms:open - 10 * span, first_known_ms:open - span, revised_ms:open - span,
      line, top:Math.max(line, far), bottom:Math.min(line, far), touched:false, sweep:null,
    }];

    function move(at, distance) {
      assert(at >= s.venue.now);
      const executable = bookPrice(distance);
      s.venue.now = at;
      const bid = buy ? +(executable - 0.01).toFixed(2) : executable;
      const ask = buy ? executable : +(executable + 0.01).toFixed(2);
      s.venue.moveBook(bid, ask);
      s.tick(0);
    }
    move(open + 5000, 0); // On the confirmed line, with a passive tick available.
    if (blocked) {
      assert.match(s.view().message, blocked);
      assert.deepEqual(s.venue.sent, []);
      return;
    }
    assert.deepEqual(types(s), ['LIMIT']);
    const [initial] = orders(s);
    assert.equal(initial.price, bookPrice(0.01).toFixed(2));
    assert.equal(initial.timeInForce, 'PostOnly');
    assert.equal(initial.status, 'NEW');
    const hedge = dualSidePosition === true || dualSidePosition === 'true';
    assert.equal(s.state().stage_one.position_side,
      hedge ? (buy ? 'LONG' : 'SHORT') : undefined);
    assert.deepEqual(reads, []);

    const returnAt = open + 4 * span + 45000;
    function freeze() {
      for (let at = open + 15000; at < returnAt; at += 10000) {
        const centre = width * (Math.floor((at - open) / span) + 0.5) / volumes.length;
        move(at, Math.max(0.01, Math.min(centre, depth)));
      }
      move(returnAt - 1000, depth);
      assert.equal(initial.status, 'FILLED');
      assert.equal(s.state().stage_one.orders[0].leg.filled, Number(initial.executedQty));
      move(returnAt, -0.02);
      const frozen = s.state().stage_one.hybrid.WaitingForVolume;
      assert.equal(frozen.observed_extreme, bookPrice(depth));
      assert.equal(frozen.edge, buy ? Math.max(far, bookPrice(depth)) : Math.min(far, bookPrice(depth)));
      assert.deepEqual(reads, []);
      assert.deepEqual(types(s), ['LIMIT']);
    }
    return {
      s, readings:reads, far, side, depth, candles, initial, move, freeze,
      restorePosition() { pendingPosition = false; },
      restoreReceipt() { withholdAddOn = false; },
      balance(value) { available = value; },
      confirm(at = firstProfileAt, confirmationDepth = -0.02) {
        move(at, confirmationDepth);
      },
      profile() { return s.state().stage_one.hybrid.Confirmed; },
    };
  }

  function assertResting({s, side}, prices) {
    const placed = orders(s);
    assert.deepEqual(placed.map(o => Number(o.price)), prices);
    assert(placed.every(o => o.type === 'LIMIT' && o.side === side && o.timeInForce === 'PostOnly'));
    assert(placed.slice(1).every(o => o.status === 'NEW'));
    assert.equal(placed[0].status, 'FILLED');
    assert.equal(new Set(s.venue.sent).size, placed.length);
    assert.equal(s.venue.openQuantity, Number(placed[0].executedQty));
    return placed;
  }

  function fillResting(sweep, prices, at = firstProfileAt + 35000) {
    const placed = assertResting(sweep, prices);
    sweep.move(at, sweep.depth);
    sweep.s.reload();
    for (let i = 0; i < 6; i++) sweep.s.tick();
    const ledger = sweep.s.state().stage_one.orders;
    for (const order of placed) {
      const observed = ledger.find(row => row.leg.id === order.clientOrderId);
      assert.equal(order.status, 'FILLED');
      assert.equal(observed.leg.status, 'Filled');
      assert.equal(observed.leg.exchange_id, order.orderID);
      assert.equal(observed.leg.filled, Number(order.executedQty));
      assert.equal(observed.average_fill, Number(order.avgPrice));
    }
    const executedNotional = placed.reduce((sum, o) => sum + Number(o.executedQty) * Number(o.avgPrice), 0);
    assert(executedNotional <= 300);
    closeEnough(sweep.s.venue.openQuantity, placed.reduce((sum, o) => sum + Number(o.executedQty), 0));
    assert.equal(sweep.s.venue.sent.length, prices.length);
    assert.equal(sweep.s.venue.openSide, sweep.side === 'BUY' ? 'LONG' : 'SHORT');
    assert.match(sweep.s.view().message, /Entry confirmed/);
    return {placed, executedNotional};
  }

  function evidence(name, sweep, {placed, executedNotional}) {
    const result = sweep.profile();
    console.log('HYBRID_VOLUME ' + JSON.stringify({
      case:name, source:'synthetic exchange mock', side:sweep.side, timeframe:'1m',
      line, far:sweep.far, observedExtreme:result.observed_extreme,
      depth:Math.abs(result.observed_extreme - line),
      rows:result.rows, slots:result.selection.slots, reads:sweep.readings,
      fills:placed.map(({orderID, clientOrderId, positionSide, price, executedQty, avgPrice}) =>
        ({orderID, clientOrderId, positionSide, price, executedQty, avgPrice})),
      executedMargin:executedNotional / 300, posts:sweep.s.venue.sent.length,
    }));
  }

  const otherOrders = ['BTC-USDT', 'ETH-USDT', 'LINK-USDT', 'FET-USDT', 'ENA-USDT'].map(
    (symbol, index) => ({symbol, orderId:String(index + 1), status:'NEW', type:'STOP_MARKET'}),
  );
  test('Hybrid trades THETA with five confirmed open orders on other contracts', () => {
    const name = 'theta-open-inventory';
    const x = scenario({instrument:'THETA-USDT', openInventory:{orders:otherOrders}, trace:name});
    x.freeze();
    x.confirm();
    evidence(name, x, fillResting(x, [100.01,100.30,100.90]));
  });

  for (const [side, dualSidePosition, positionSide, prices] of [
    ['SELL', 'true', 'SHORT', [100.01,100.30,100.90]],
    ['BUY', true, 'LONG', [99.99,99.70,99.10]],
  ]) {
    test(`Hedge Hybrid ${side} fills all three ${positionSide} limits on THETA`, () => {
      const name = `theta-hedge-${side.toLowerCase()}`;
      const x = scenario({side, dualSidePosition, instrument:'THETA-USDT',
        openInventory:{orders:otherOrders}, trace:name});
      x.s.reload();
      x.freeze();
      x.confirm();
      const fills = fillResting(x, prices);
      assert(fills.placed.every(order => order.positionSide === positionSide));
      assert.equal(x.s.state().stage_one.position_side, positionSide);
      assert.match(x.s.view().details, new RegExp(`Hedge position side ${positionSide}`));
      evidence(name, x, fills);
    });
  }

  test('Hybrid blocks Hedge add-ons if the confirmed position mode changes', () => {
    const x = scenario({dualSidePosition:'true'});
    x.freeze();
    x.s.venue.dualSidePosition = false;
    x.confirm();
    assert.match(x.s.view().message, /position mode changed after the first Hybrid limit/);
    assert.equal(x.s.venue.sent.length, 1);
    assert.equal(x.s.state().stage_one.position_side, 'SHORT');
  });

  function changeEvidence(venue, path, change) {
    const answer = venue.answer.bind(venue);
    venue.answer = req => {
      const response = answer(req);
      if (req.method !== 'GET' || !new URL(req.url).pathname.endsWith(path)) return response;
      const {code, data} = JSON.parse(response.body);
      return code === 0 ? venueCode(req, change(data)) : response;
    };
  }

  test('Hybrid does not use a contradictory exact order receipt for a Hedge fill', () => {
    const x = scenario({dualSidePosition:true});
    changeEvidence(x.s.venue, '/trade/order', data => {
      data.order.positionSide = 'LONG';
      return data;
    });
    x.move(open + 15_000, 0.1);
    assert.equal(x.initial.status, 'FILLED');
    assert.equal(x.s.state().stage_one.orders[0].leg.filled, 0);
    assert.match(x.s.view().message, /receipt does not match the owned order and scope/);
    assert.equal(x.s.venue.sent.length, 1);
  });

  test('Hybrid blocks Hedge add-ons when the position report has a different position side', () => {
    const x = scenario({side:'BUY', dualSidePosition:true});
    x.freeze();
    changeEvidence(x.s.venue, '/user/positions', rows => rows.map(row => ({...row, positionSide:'BOTH'})));
    x.confirm();
    assert.match(x.s.view().message, /Conflicting position on this contract/);
    assert.equal(x.s.venue.sent.length, 1);
  });

  test('Hybrid keeps exact Hedge order scope for manual verification after loss of assignment continuity', () => {
    const x = scenario({dualSidePosition:true, instrument:'THETA-USDT'});
    const s = x.s;
    s.restart(false);
    assert.match(s.view().message, /saved Start could not be confirmed/);
    const [previous] = s.checkpoint().first_sweep_manual['THETA-USDT'].unresolved;
    assert.equal(previous.position_side, 'SHORT');
    s.run('check_manual_close');
    assert.match(s.view().message, /earlier order still requires manual management/);
    x.initial.status = 'CANCELLED'; // Operator action in the fixture.
    s.run('check_manual_close');
    assert.match(s.view().message, /Position is flat and all orders are closed/);
    assert.equal(s.venue.sent.length, 1);
  });

  for (const [name, openInventory, blocked] of [
    ['a conditional order on THETA', {orders:[...otherOrders, {...otherOrders[0], symbol:'THETA-USDT', orderId:'6'}]}, /An existing order on this contract/],
    ['an order without a symbol', {orders:[...otherOrders, {orderId:'6'}]}, /Invalid open-order scope/],
    ['an incomplete inventory', {orders:otherOrders, total:6}, /Incomplete open-order inventory/],
    ['an inventory without conditional orders', {orders:otherOrders, includesConditional:false}, /did not include conditional orders/],
  ]) {
    test('Hybrid does not enter with ' + name, () => {
      scenario({instrument:'THETA-USDT', openInventory, blocked});
    });
  }

  test('Hybrid blocks entry when BingX does not confirm the position mode', () => {
    scenario({dualSidePosition:null, blocked:/BingX did not confirm the position mode/});
  });

  let firstShape, fullSell25;
  for (const [name, side, volumes, prices, bands] of [
    ['sell25', 'SELL', peaks25, [100.01,100.30,100.90], [2,5]],
    ['sell34', 'SELL', peaks34, [100.01,100.50,100.70], [3,4]],
    ['buy25', 'BUY', peaks25, [99.99,99.70,99.10], [2,5]],
    ['buy34', 'BUY', peaks34, [99.99,99.50,99.30], [3,4]],
  ]) {
    test('Hybrid ' + name + ' chooses each band pair independently and fills all three limits', () => {
      const x = scenario({side, volumes, trace:name});
      const shape = x.candles.map(({volume, ...prices}) => prices);
      if (name === 'sell25') firstShape = shape;
      if (name === 'sell34') assert.deepEqual(shape, firstShape);
      x.freeze();
      x.confirm(open + 5 * span - 1); // The last candle is still open.
      assert.deepEqual(x.readings, []);
      x.confirm();
      assert.equal(x.readings.length, 1);
      const profile = x.profile();
      volumes.forEach((volume, i) => closeEnough(profile.rows[i], volume));
      assert.deepEqual(profile.selection.slots.map(({Limit}) => Limit.band), bands);
      const fills = fillResting(x, prices);
      if (name === 'sell25') fullSell25 = fills.placed;
      evidence(name, x, fills);
    });
  }

  test('Hybrid shallow sweep confirms only band 2 and keeps its original margin share', () => {
    const x = scenario({depth:0.39, trace:'shallow'});
    x.freeze(); x.confirm();
    const profile = x.profile();
    assert.deepEqual(profile.rows.slice(2), [0,0,0]);
    assert.deepEqual(profile.selection.slots, [{Limit:{band:2, price:100.30}}, 'NoVolume']);
    const fills = fillResting(x, [100.01,100.30]);
    assert.equal(fills.placed[1].origQty, fullSell25[1].origQty);
    evidence('shallow', x, fills);
  });

  test('Hybrid can skip the middle pair and keep slot 3 identity and margin share', () => {
    const x = scenario({volumes:[1200,0,0,200,600]});
    x.freeze(); x.confirm();
    assert.deepEqual(x.profile().selection.slots, ['NoVolume', {Limit:{band:5,price:100.90}}]);
    const {placed} = fillResting(x, [100.01,100.90]);
    assert.equal(placed[1].clientOrderId, fullSell25[2].clientOrderId);
    assert.equal(placed[1].origQty, fullSell25[2].origQty);
  });

  test('Hybrid flat within floating point precision leaves the first fill alone', () => {
    const x = scenario({flat:true, trace:'flat'});
    x.freeze(); x.confirm();
    const p = x.profile();
    assert(p.rows.every(n => n > 0));
    assert.deepEqual(p.selection.slots, ['FlatProfile','FlatProfile']);
    assert.match(x.s.view().details, /volume bands are flat/);
    evidence('flat', x, fillResting(x, [100.01]));
  });

  test('Hybrid chooses the shallower band for a tie in a nonflat profile', () => {
    const x = scenario({volumes:[1200,500,500,250,250]});
    x.freeze(); x.confirm();
    assert.deepEqual(x.profile().selection.slots.map(({Limit}) => Limit.band), [2,4]);
    fillResting(x, [100.01,100.30,100.70]);
  });

  test('Hybrid skips a winning band without an eligible tick and still fills the deeper slot', () => {
    const x = scenario({width:0.043, depth:0.04});
    x.freeze(); x.confirm();
    const profile = x.profile();
    assert.deepEqual(profile.selection.slots, [{NoTick:{band:2}}, {Limit:{band:5,price:100.04}}]);
    const {placed} = fillResting(x, [100.01,100.04]);
    assert.equal(placed[1].clientOrderId, fullSell25[2].clientOrderId);
  });

  for (const fault of ['429','late']) {
    test('Hybrid retries the same closed window after ' + fault + ' and fills the unchanged prices once', () => {
      const x = scenario({fault, trace:fault === '429' ? 'retry429' : false});
      x.freeze(); x.confirm();
      assert.equal(x.readings.length, 1);
      assert.equal(x.s.state().stage_one.hybrid.WaitingForVolume.attempts, 1);
      assert.deepEqual(types(x.s), ['LIMIT']);
      x.s.reload(); x.confirm(firstProfileAt + 5000);
      assert.equal(x.readings.length, 1);
      x.confirm(firstProfileAt + 10000);
      assert.deepEqual(x.readings.map(r => [r.time, r.url]), [
        [firstProfileAt, x.readings[0].url], [firstProfileAt + 10000, x.readings[0].url],
      ]);
      const fills = fillResting(x, [100.01,100.30,100.90]);
      assert.deepEqual(fills.placed.map(o => o.clientOrderId), fullSell25.map(o => o.clientOrderId));
      if (fault === '429') evidence('retry429', x, fills);
    });
  }

  test('Hybrid exhausts a rate-limited profile after a bounded number of reads', () => {
    const x = scenario({fault:'always429'});
    x.freeze(); x.confirm();
    for (let i = 1; i <= 8; i++) x.confirm(firstProfileAt + i * 5000);
    assert.equal(x.readings.length, 3);
    assert.deepEqual(types(x.s), ['LIMIT']);
    assert.match(x.s.view().details, /rate-limited.*after 3 attempts/);
  });

  test('Hybrid missing volume leaves the first fill with a distinct reason', () => {
    const x = scenario({missing:true});
    x.freeze(); x.confirm(); x.confirm(firstProfileAt + 10000);
    assert.equal(x.readings.length, 1);
    assert.deepEqual(types(x.s), ['LIMIT']);
    assert.match(x.s.view().details, /closed sweep candle is missing volume/);
  });

  test('Hybrid leaves the first fill on its own after an interruption in depth observations', () => {
    const x = scenario();
    x.move(open + 15000, 0.10);
    x.move(open + 35000, -0.02);
    x.confirm();
    assert.deepEqual(x.readings, []);
    assert.deepEqual(types(x.s), ['LIMIT']);
    assert.match(x.s.view().details, /Quote coverage was interrupted/);
  });

  test('Hybrid waits for matching position before reading volume and reserves a lost order identity', () => {
    const x = scenario({lost:true, positionLag:true});
    x.freeze(); x.confirm();
    assert.deepEqual(x.readings, []);
    assert.deepEqual(types(x.s), ['LIMIT']);
    x.restorePosition();
    x.confirm(firstProfileAt + 5000);
    assert.equal(x.readings.length, 1);
    assert.deepEqual(types(x.s), ['LIMIT','LIMIT']);
    x.s.reload(); x.confirm(firstProfileAt + 10000);
    assert.deepEqual(types(x.s), ['LIMIT','LIMIT']);
    x.restoreReceipt();
    x.confirm(firstProfileAt + 15000);
    fillResting(x, [100.01,100.30,100.90]);
  });

  test('Hybrid with insufficient available margin skips each unaffordable slot', () => {
    const x = scenario();
    x.freeze();
    x.balance(0.005);
    x.confirm();
    assert.deepEqual(types(x.s), ['LIMIT']);
    assert.match(x.s.view().details, /minimums within its margin share/);
  });

  test('Hybrid leaves a marketable price unsent while keeping the other slot and its size', () => {
    const x = scenario();
    x.freeze(); x.confirm(firstProfileAt, 0.45);
    const {placed} = fillResting(x, [100.01, 100.90]);
    assert.equal(placed[1].origQty, fullSell25[2].origQty);
    assert.match(x.s.view().details, /price reached the passive limit/);
  });

  for (const action of ['Stop','Unconfirmed Start']) {
    test('Hybrid ' + action + ' leaves existing fill under manual management and ends profile retries', () => {
      const x = scenario({fault:'429'});
      x.freeze(); x.confirm();
      assert.equal(x.readings.length, 1);
      if (action === 'Stop') x.s.run('stop');
      else x.s.restart(false);
      x.confirm(firstProfileAt + 20000);
      assert.equal(x.readings.length, 1);
      assert.deepEqual(types(x.s), ['LIMIT']);
      assert(x.s.venue.openQuantity > 0);
    });
  }

  test('Hybrid initial limit can rest on daily history before any entry observation', () => {
    const s = session({mode:hybrid, tf:'1d'});
    for (let i = 0; i < 80 && !s.venue.sent.length; i++) s.tick();
    assert.deepEqual(types(s), ['LIMIT']);
    assert.equal(s.state().stage_one.zone.line, 0.0588);
    assert.equal(orders(s)[0].price, '0.05879');
    assert.equal(orders(s)[0].status, 'NEW');
  });
};
