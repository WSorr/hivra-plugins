'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const { join } = require('node:path');
const { Venue, HOUR, origin, armedZone } = require('./mock-venue.cjs');

const [root, journal, port] = process.argv.slice(2);
assert(root && journal && Number(port) && process.env.JACK_LIVE_WIRE === '1');
assert(!fs.existsSync(journal), 'Use a fresh journal');

const venue = new Venue(Math.floor(Date.now() / (4 * HOUR)) * 4 * HOUR);
venue.contracts = ['ETH-USDT', 'DOGE-USDT'];
venue.dailyEntry = true;
venue.delay = 0;
const day = 24 * HOUR;
const fourHourLine = 0.06;
let stage = 'await-start';
let earlier, dailyGeneration, dailyRevision, firstGeneration, firstRevision;
let dayCursor, quoteCount = 0, crossed4hAt, exitLeg;

function audit(event) {
  fs.appendFileSync(journal, JSON.stringify({ at: Date.now(), ...event }) + '\n');
}

function readCheckpoint() {
  try {
    const binding = JSON.parse(fs.readFileSync(join(root, 'runner.json')));
    if (binding.plugin_id !== 'hivra.contract.jack-ventura.v1' ||
        !/^[a-f0-9]{64}$/.test(binding.owner)) return null;
    return JSON.parse(fs.readFileSync(join(root, 'capsules', binding.owner,
      'plugin_state', binding.plugin_id, 'workspace.v1.json')));
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
    return null;
  }
}

function verifyOldOrder() {
  assert.deepEqual(venue.orders.get(earlier.clientOrderId), earlier);
  assert.equal(venue.singleLimits.length, 1);
}

function verifyDailyFlat() {
  assert.equal(venue.openQuantity, 0);
  assert(![...venue.orders.values()].some(order => order.symbol === 'DOGE-USDT' &&
    ['NEW', 'PARTIALLYFILLED'].includes(order.status)));
  verifyOldOrder();
}

function cross(zone) {
  venue.ask = +((zone.buy ? zone.line - 0.00002 : zone.line + 0.00004).toFixed(5));
  venue.bid = +(venue.ask - 0.00002).toFixed(5);
  audit({ event: 'daily-crossing', side: zone.buy ? 'BUY' : 'SELL', line: zone.line,
    bid: venue.bid, ask: venue.ask, dailyOpen: dayCursor, generation: dailyGeneration });
}

function advance() {
  if (stage === 'done' || stage === 'error') return;
  const checkpoint = readCheckpoint();
  const runner = checkpoint?.first_sweep;
  if (!runner?.generation) return;
  const settings = checkpoint.engine.settings;
  const managed = runner.managed;
  const watched = armedZone(runner);
  const readyTarget = /target ready at/.test(runner.note);
  const shield = managed?.protection.find(item =>
    item.stop.status === 'Open' && item.take.status === 'Open');

  if (dailyGeneration) {
    assert.equal(runner.generation, dailyGeneration, 'Unexpected Start or Restart');
    assert.equal(checkpoint.assignment_revision, dailyRevision);
    verifyOldOrder();
  }

  switch (stage) {
    case 'await-start':
      assert.equal(settings.symbol, 'ETH-USDT');
      assert.equal(settings.entry_mode, 'One limit');
      assert.equal(settings.zone_timeframe, '4h');
      firstGeneration = runner.generation;
      firstRevision = checkpoint.assignment_revision;
      stage = 'first-warmup';
      audit({ event: 'start', symbol: settings.symbol, mode: settings.entry_mode,
        timeframe: settings.zone_timeframe, generation: firstGeneration, revision: firstRevision });
      break;
    case 'first-warmup':
      if (venue.singleLimits.length === 0 || !managed) return;
      assert.equal(venue.singleLimits.length, 1);
      assert.equal(venue.batches.length, 0);
      assert.equal(managed.ladder.legs.length, 1);
      assert(venue.ask > managed.ladder.zone.line);
      earlier = structuredClone(venue.orders.get(venue.singleLimits[0]));
      assert.equal(earlier.symbol, 'ETH-USDT');
      assert.equal(earlier.type, 'LIMIT');
      assert(Number(earlier.price) < managed.ladder.zone.line);
      stage = 'first-resting';
      audit({ event: 'one-limit-before-crossing', ask: venue.ask, order: earlier,
        zone: managed.ladder.zone, stop: managed.ladder.stop, target: managed.ladder.target });
      break;
    case 'first-resting':
      if (runner.generation === firstGeneration) return;
      assert.equal(settings.symbol, 'DOGE-USDT');
      assert.equal(settings.entry_mode, 'First Sweep (3 limits)');
      assert.equal(settings.zone_timeframe, '1d');
      assert.equal(checkpoint.assignment_revision, firstRevision + 1);
      assert(checkpoint.blocked_symbols.includes('ETH-USDT'));
      assert.equal(managed, null);
      verifyOldOrder();
      dailyGeneration = runner.generation;
      dailyRevision = checkpoint.assignment_revision;
      stage = 'daily-warmup';
      audit({ event: 'restart', symbol: settings.symbol, mode: settings.entry_mode,
        timeframe: settings.zone_timeframe, generation: dailyGeneration, revision: dailyRevision,
        retainedManualOrder: earlier.clientOrderId });
      break;
    case 'daily-warmup': {
      if (!watched?.buy || !readyTarget) return;
      assert.equal(watched.line, 0.0588);
      dayCursor = runner.review.frames['1d'].calculation.last_open;
      assert.equal(dayCursor, Math.floor(Date.now() / day) * day - day);
      assert(venue.ask > fourHourLine);
      venue.bid = 0.05996;
      venue.ask = 0.05998;
      crossed4hAt = quoteCount;
      stage = 'four-hour-probe';
      audit({ event: 'four-hour-crossing', line: fourHourLine, dailyLine: watched.line,
        dailyOpen: dayCursor, bid: venue.bid, ask: venue.ask });
      break;
    }
    case 'four-hour-probe':
      if (quoteCount < crossed4hAt + 2) return;
      assert.equal(venue.batches.length, 0);
      assert.equal(watched.line, 0.0588);
      assert.equal(managed, null);
      audit({ event: 'four-hour-crossing-ignored', quoteCount, dailyLine: watched.line });
      stage = 'daily-buy-crossed';
      cross(watched);
      break;
    case 'daily-buy-crossed':
    case 'daily-sell-crossed': {
      const buy = stage === 'daily-buy-crossed';
      if (!managed || venue.batches.length !== (buy ? 1 : 2) ||
          !managed.ladder.legs.every(leg => leg.status === 'Open')) return;
      const plan = managed.ladder;
      assert.equal(plan.zone.buy, buy);
      assert.equal(plan.legs.length, 3);
      assert(plan.legs.every(leg => buy ? leg.price < plan.zone.line : leg.price > plan.zone.line));
      assert.equal(runner.review.frames['1d'].calculation.last_open, dayCursor);
      const qty = buy ? 30 : plan.legs[0].quantity;
      assert(buy ? plan.legs[0].quantity > qty : qty > 0);
      venue.fill(plan.legs[0].id, qty);
      audit({ event: 'entry-fill', side: buy ? 'BUY' : 'SELL', quantity: qty, plan });
      stage = buy ? 'partial-buy' : 'filled-sell';
      break;
    }
    case 'partial-buy':
    case 'filled-sell': {
      if (!shield) return;
      const buy = stage === 'partial-buy';
      const quantity = buy ? 30 : managed.ladder.legs[0].quantity;
      assert.equal(shield.stop.quantity, quantity);
      assert.equal(shield.take.quantity, quantity);
      exitLeg = buy ? shield.stop : shield.take;
      stage = buy ? 'protected-buy' : 'protected-sell';
      audit({ event: 'protection-confirmed', side: buy ? 'BUY' : 'SELL', quantity, shield });
      break;
    }
    case 'buy-exiting':
      if (managed || !runner.last_closed?.includes('closed · SL')) return;
      verifyDailyFlat();
      audit({ event: 'ladder-clean', reason: 'SL', result: runner.last_closed });
      venue.bid = 0.06400;
      venue.ask = 0.06402;
      stage = 'daily-sell-outside';
      break;
    case 'daily-sell-outside':
      if (watched?.buy !== false || !readyTarget) return;
      stage = 'daily-sell-crossed';
      cross(watched);
      break;
    case 'sell-exiting':
      if (managed || !runner.last_closed?.includes('closed · TP')) return;
      verifyDailyFlat();
      assert.equal(venue.batches.length, 2);
      assert.equal(new Set(venue.batches.flat().map(order => order.clientOrderId)).size, 6);
      stage = 'done';
      audit({ event: 'done', generation: dailyGeneration, revision: dailyRevision,
        result: runner.last_closed, remainingDogePosition: 0, remainingDogeOrders: 0,
        retainedManualOrders: [earlier] });
      break;
  }
}

function failed(error) {
  stage = 'error';
  audit({ event: 'error', message: error.message });
  process.exitCode = 1;
}

setInterval(() => {
  try { advance(); } catch (error) { failed(error); }
}, 250);

http.createServer(async (req, res) => {
  try {
    if (req.method === 'GET' && req.url === '/stage') {
      res.end(JSON.stringify({ stage, quoteCount, dailyGeneration, dailyRevision }));
      return;
    }
    if (req.method === 'POST' && req.url === '/control/exit') {
      const buy = stage === 'protected-buy';
      assert(buy || stage === 'protected-sell');
      venue.fill(exitLeg.exchange_id, exitLeg.quantity);
      audit({ event: 'exit-fill', reason: buy ? 'SL' : 'TP', quantity: exitLeg.quantity });
      stage = buy ? 'buy-exiting' : 'sell-exiting';
      res.end(JSON.stringify({ stage }));
      return;
    }
    assert.equal(req.method, 'POST');
    assert.equal(req.url, '/exchange');
    let body = '';
    for await (const chunk of req) body += chunk;
    const { method, path, query, signed } = JSON.parse(body);
    const target = new URL(path, origin);
    assert.equal(target.origin, origin);
    target.search = new URLSearchParams(query);
    if (path.endsWith('/bookTicker')) quoteCount++;
    if (dailyGeneration && method === 'POST' && query.type === 'LIMIT') {
      assert.fail('Unexpected single limit after Restart');
    }
    if (method === 'DELETE') {
      assert.notEqual(query.symbol, 'ETH-USDT', 'The retired ETH order was targeted');
    }
    const batch = query.batchOrders ? JSON.parse(query.batchOrders) : undefined;
    const at = Date.now();
    audit({ event: 'request', method, path, stage, signed, symbol: query.symbol,
      interval: query.interval, endTime: query.endTime, orderType: query.type,
      exactId: query.clientOrderId ?? query.orderId, orders: batch });
    venue.now = at;
    const result = venue.answer({ url: target.href, method, auth: signed });
    res.setHeader('content-type', 'application/json');
    res.end(JSON.stringify({ status: result.status, body: result.body }));
  } catch (error) {
    failed(error);
    res.writeHead(500).end('Mock fixture request failed');
  }
}).listen(Number(port), '127.0.0.1', () => audit({ event: 'listening', port: Number(port) }));
