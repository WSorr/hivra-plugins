'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const modulePath = process.argv[2];
const tracePath = process.argv[3];
if (tracePath) fs.writeFileSync(tracePath, '');
const workspaceViews = {};
assert(modulePath, 'Pass the live-first-sweep-mock WASM path');
const wasm = new WebAssembly.Instance(new WebAssembly.Module(fs.readFileSync(modulePath))).exports;
assert.equal(wasm.hivra_plugin_abi_version(), 2);

const HOUR = 3600000;
const anchor = Math.floor(1796190300000 / (4 * HOUR)) * 4 * HOUR;
const symbol = 'DOGE-USDT';
const pluginId = 'hivra.contract.jack-ventura-first-sweep-mock.v1';
const origin = 'https://bingx-mock.invalid';
const gen = 'a'.repeat(64);
const settings = {symbol, timeframes: '5m', detection_length: 7, margin: 6.9, entry_margin: 1, stop_percent: 20};
const span = {'4h':4*HOUR,'15m':HOUR/4,'30m':HOUR/2,'1h':HOUR,'1d':24*HOUR};
const venueCode = (request, data, code = 0) => ({
  id: request.id, outcome: 'response', status: 200, body: JSON.stringify({code, data}),
});

function invoke(action, current, now, execution = {}, more = {}, accept = true) {
  const input = Buffer.from(JSON.stringify({
    api_version: 2, schema_version: 1, host_method: 'workspace',
    plugin_id: pluginId, action, state: current?.state ?? null,
    context: current?.context ?? null, observed_at_ms: now, execution, ...more,
  }));
  const ptr = wasm.hivra_alloc_v1(input.length);
  assert(ptr);
  new Uint8Array(wasm.memory.buffer, ptr, input.length).set(input);
  let packed;
  try { packed = wasm.hivra_evaluate_v1(ptr, input.length); }
  finally { wasm.hivra_dealloc_v1(ptr, input.length); }
  assert(packed > 0n);
  const out = Number(packed >> 32n);
  const size = Number(packed & 0xFFFFFFFFn);
  let result;
  try { result = JSON.parse(Buffer.from(wasm.memory.buffer, out, size).toString()); }
  finally { wasm.hivra_dealloc_v1(out, size); }
  if (tracePath) fs.appendFileSync(tracePath, JSON.stringify({input:JSON.parse(input),output:result})+'\n');
  const view = result.result?.view;
  if (view?.message?.includes('Blocked · confirmed 4H history')) workspaceViews.blocked ??= view;
  if (view?.message?.includes('Waiting for the first fresh crossing')) workspaceViews.waiting ??= view;
  if (view?.message?.includes('Confirmed protection · stop quantity 30 · take-profit quantity 30.')) {
    workspaceViews.protected ??= view;
  }

  assert.equal(result.status, accept ? 'executed' : 'rejected', JSON.stringify(result));
  return result.result;
}

function candle(frame, time) {
  const offset = (time - anchor) / span[frame];
  const highPivots = [-48, -28, -8];
  const lowPivots = [-58, -38, -18];
  let [o, h, l, c] = [105, 106, 104, 105];
  if (frame === '4h') {
    if (lowPivots.includes(offset)) l = 100 + (offset === -38 ? 0.3 : offset === -18 ? 0.2 : 0);
    if (highPivots.includes(offset)) h = 108 + (offset === -28 ? 0.3 : offset === -8 ? 0.2 : 0);
  } else {
    const target = {'15m': 114, '30m': 111, '1h': 112, '1d': 113}[frame];
    if (lowPivots.includes(offset)) h = target + (offset === -38 ? 0.3 : offset === -18 ? 0.2 : 0);
    if (highPivots.includes(offset)) l = 101.5;
  }
  return {time, open:(o*0.0006).toFixed(7), high:(h*0.0006).toFixed(7),
    low:(l*0.0006).toFixed(7), close:(c*0.0006).toFixed(7), volume:'10000'};
}

class Venue {
  constructor() {
    this.now = anchor + 60000;
    this.orders = new Map();
    this.batches = [];
    this.sent = [];
    this.bid = 0.06051;
    this.ask = 0.06053;
    this.openQuantity = 0;
    this.openSide = 'LONG';
    this.mode = 'normal';
    this.calls = [];
    this.delay = 180;
    this.rejectFrame = null;
  }

  order(fields) {
    assert(!fields.clientOrderId || !this.orders.has(fields.clientOrderId), 'An order ID was sent twice');
    assert.equal(fields.positionSide, 'BOTH');
    const order = {
      symbol, clientOrderId:fields.clientOrderId ?? '', positionSide:fields.positionSide, side:fields.side,
      orderID:String(1000 + this.orders.size), type:fields.type, price:fields.price ?? '0',
      stopPrice:fields.stopPrice ?? '0', reduceOnly:fields.reduceOnly === 'true',
      origQty:fields.quantity, executedQty:'0', status:'NEW',
    };
    this.orders.set(order.clientOrderId || order.orderID, order);
    this.sent.push(order.clientOrderId || order.orderID);
    return order;
  }

  fill(id, quantity) {
    const order = this.orders.get(id) ?? [...this.orders.values()].find(row => row.orderID === id);
    assert(order);
    assert(['NEW','PARTIALLYFILLED'].includes(order.status));
    const total = Number(order.executedQty) + quantity;
    assert(total <= Number(order.origQty));
    order.executedQty = String(total);
    order.status = total === Number(order.origQty) ? 'FILLED' : 'PARTIALLYFILLED';
    if (order.reduceOnly) this.openQuantity -= quantity;
    else {
      this.openQuantity += quantity;
      this.openSide = order.side === 'BUY' ? 'LONG' : 'SHORT';
    }
    assert(this.openQuantity >= 0);
  }

  answer(request) {
    const url = new URL(request.url);
    assert.equal(url.origin, origin);
    assert(!request.body && typeof request.method === 'string');
    this.calls.push({method:request.method, path:url.pathname, now:this.now, signed:!!request.auth});
    this.now += this.delay;
    const q = Object.fromEntries(url.searchParams);
    const success = data => venueCode(request, data);
    switch (url.pathname) {
      case '/openApi/swap/v2/server/time':
        assert(!request.auth);
        return success({serverTime:this.now});
      case '/openApi/swap/v2/quote/bookTicker':
        assert(!request.auth);
        return success({book_ticker:{symbol,bid_price:this.bid,ask_price:this.ask,time:this.now}});
      case '/openApi/swap/v2/quote/contracts':
        assert(!request.auth);
        return success([{symbol:q.symbol ?? symbol, launchTime:1635350400000, pricePrecision:5, quantityPrecision:0,
          tradeMinQuantity:1,tradeMinUSDT:2,status:1,apiStateOpen:true}]);
      case '/openApi/swap/v3/quote/klines': {
        assert(!request.auth);
        if (this.rejectFrame === q.interval) return venueCode(request, [], 100500);
        const first = Number(q.startTime);
        const end = Number(q.endTime);
        const n = Number(q.limit);
        assert.equal(end - first, n * span[q.interval]);
        assert(end <= this.now);
        return success(Array.from({length:n}, (_, i) => candle(q.interval, first + i * span[q.interval])));
      }
      case '/openApi/account/v1/uid':
        assert(request.auth);
        return success({uid:'123456789'});
      case '/openApi/swap/v3/user/balance':
        assert(request.auth);
        return success([{asset:'USDT',availableMargin:'1.0'}]);
      case '/openApi/swap/v2/trade/leverage':
        assert(request.auth);
        return success({longLeverage:300,shortLeverage:300});
      case '/openApi/swap/v1/positionSide/dual':
        assert(request.auth);
        return success({dualSidePosition:false});
      case '/openApi/swap/v2/user/positions':
        assert(request.auth);
        return success(this.openQuantity ? [{symbol,positionAmt:String(this.openQuantity),
          positionSide:this.openSide,positionId:'888',avgPrice:'0.06'}] : []);
      case '/openApi/swap/v2/trade/openOrders':
        assert(request.auth);
        return success({orders:Array.from(this.orders.values()).filter(o => o.status === 'NEW' || o.status === 'PARTIALLYFILLED')});
      case '/openApi/swap/v2/trade/batchOrders': {
        assert(request.auth && request.method === 'POST');
        const orders = JSON.parse(q.batchOrders);
        assert.equal(orders.length,3);
        assert(orders.every(o => o.type === 'LIMIT' && o.timeInForce === 'GTC'));
        assert.equal(new Set(orders.map(o => o.clientOrderId)).size,3);
        this.batches.push(orders);
        const accepted = [];
        const failed = [];
        for (const [i, order] of orders.entries()) {
          if (this.mode === 'reject' && i === 1) failed.push({clientOrderId:order.clientOrderId,code:101001});
          else accepted.push(this.order(order));
        }
        if (this.mode === 'lost') return {id:request.id,outcome:'unknown'};
        return success({orders:accepted,errors:failed});
      }
      case '/openApi/swap/v2/trade/order': {
        assert(request.auth);
        if (request.method === 'POST') {
          assert(['STOP_MARKET','TAKE_PROFIT_MARKET'].includes(q.type));
          assert.equal(q.reduceOnly,'true');
          assert.equal(q.clientOrderId,undefined);
          assert(Number(q.quantity) <= this.openQuantity);
          return success({order:this.order(q)});
        }
        const order = q.clientOrderId ? this.orders.get(q.clientOrderId)
          : [...this.orders.values()].find(row => row.orderID === q.orderId);
        if (!order) return venueCode(request, {}, 109421);
        if (request.method === 'DELETE') {
          assert(['NEW','PARTIALLYFILLED'].includes(order.status), 'Cancellation targeted terminal order');
          if (this.lateFill && order.type === 'LIMIT') {
            this.fill(order.clientOrderId,this.lateFill);
            this.lateFill = 0;
          }
          order.status = 'CANCELLED';
        } else assert.equal(request.method,'GET');
        return success({order});
      }
      default: assert.fail('Unexpected offline call: ' + url.pathname);
    }
  }
}

function drain(venue, output, execution) {
  const firstCall = venue.calls.length;
  for (let steps = 0; output.requests.length; steps++) {
    assert(steps < 50,'Cycle continuation budget exceeded');
    const request = output.requests[0];
    assert.equal(output.requests.length,1);
    const result = venue.answer(request);
    output = invoke(request.continuation, output, venue.now, execution, {result});
  }
  return {output, calls:venue.calls.slice(firstCall)};
}

function cycle(venue, output, execution) {
  venue.now += 5000;
  return drain(venue, invoke('first_sweep_cycle',output,venue.now,execution),execution);
}

function init(venue) {
  let output = invoke('open',null,venue.now);
  output = drain(venue,invoke('connect',output,venue.now,{}, {settings}),{}).output;
  assert.equal(output.state.engine.account.symbol,symbol,JSON.stringify(output.view));
  const schedule = output.view.schedule;
  assert.equal(schedule.interval_seconds,5);
  assert(output.view.actions.some(action => action.id === 'start_first_sweep'));
  const execution = {running:true,runner_generation:gen,scope:schedule};
  output = invoke('start_first_sweep',output,venue.now,{...execution,preparing_start:true},{settings});
  return {output,execution};
}

function warmed(venue) {
  let {output,execution} = init(venue);
  let quotes = 0;
  for (let i=0; i<125; ++i) {
    const tick = cycle(venue,output,execution);
    output = tick.output;
    const quote = tick.calls.findIndex(r=>r.path.includes('bookTicker'));
    const history = tick.calls.findIndex(r=>r.path.endsWith('klines'));
    assert(quote >= 0 && (history < 0 || quote < history));
    quotes++;
    const review = output.state.first_sweep.review;
    if (review.frames['4h'].calculation.last_open !== null
        && review.frames['30m'].calculation.last_open !== null
        && output.state.first_sweep.watched !== null
        && review.frames['30m'].buyside.length > 0) {
      assert.equal(venue.batches.length,0);
      return {output,execution,quotes};
    }
  }
  assert.fail('Market snapshots did not warm: ' + JSON.stringify(output.view));
}

function waitUntil(venue, output, execution, predicate) {
  for (let i = 0; i < 20; ++i) {
    const result = cycle(venue,output,execution);
    output = result.output;
    if (predicate(output)) return output;
  }
  assert.fail('Worksheet did not reach expected state: ' + JSON.stringify(output.view));
}

function cross(venue, output, execution, buy, sequence) {
  const watch = output.state.first_sweep.watched;
  assert(watch && watch[0].buy === buy, JSON.stringify(watch));
  const line = watch[0].line;
  venue.ask = +((buy ? line - 0.00002 : line + 0.00004).toFixed(5));
  venue.bid = +(venue.ask-0.00002).toFixed(5);
  const tick = cycle(venue,output,execution);
  assert.equal(venue.batches.length,sequence,JSON.stringify(tick.output.view));
  assert(tick.calls.every(r => !r.path.endsWith('klines')), 'Activation waited for history');
  const elapsed = tick.calls.find(r => r.method === 'POST').now - tick.calls.find(r=>r.path.includes('bookTicker')).now;
  assert(elapsed < 15000);
  return {...tick,elapsed};
}

const venue = new Venue();
venue.rejectFrame = '15m';
const {output:loaded,execution,quotes} = warmed(venue);
let {output,elapsed:firstDelay} = cross(venue,loaded,execution,true,1);
const first = output.state.first_sweep.managed.ladder;
assert.equal(first.target.timeframe,'30m');
assert.equal(new Set(first.legs.map(l=>l.price)).size,3);
assert(first.legs.every(l=>l.price < first.zone.line && l.price > first.stop));
assert(first.legs.every(l=>l.price*l.quantity >= 2));
assert(first.legs.reduce((risk,l)=>risk + (l.price-first.stop)*l.quantity,0) <= 0.2);
assert(first.legs.reduce((notional,l)=>notional+l.price*l.quantity,0) <= 300);
venue.fill(first.legs[0].id,30);
output = waitUntil(venue,output,execution,out=>out.state.first_sweep.managed.protection.length === 1);
const p1 = output.state.first_sweep.managed.protection[0];
assert.equal(p1.stop.quantity,30);
assert.equal(p1.take.quantity,30);
assert.equal(p1.stop.status,'Open');
assert.equal(p1.take.status,'Open');
venue.fill(p1.stop.exchange_id,30);
output = waitUntil(venue,output,execution,out=>out.state.first_sweep.managed === null);
assert.match(output.view.details,/closed · SL/);
assert.equal(venue.openQuantity,0);
assert.equal(venue.batches.length,1);

venue.bid = 0.06400;
venue.ask = 0.06402;
output = waitUntil(venue,output,execution,out=>out.state.first_sweep.watched?.[0]?.buy === false);
let secondDelay;
({output,elapsed:secondDelay} = cross(venue,output,execution,false,2));
const second = output.state.first_sweep.managed.ladder;
assert(first.legs.every(l=>!second.legs.some(m=>m.id===l.id)));
venue.fill(second.legs[0].id,second.legs[0].quantity);
output = waitUntil(venue,output,execution,out=>out.state.first_sweep.managed.protection.length === 1);
const p2 = output.state.first_sweep.managed.protection[0];
assert.equal(p2.take.quantity,second.legs[0].quantity);
venue.fill(p2.take.exchange_id,p2.take.quantity);
output = waitUntil(venue,output,execution,out=>out.state.first_sweep.managed === null);
assert.match(output.view.details,/closed · TP/);
assert.equal(venue.openQuantity,0);
assert.equal(venue.batches.length,2);

const reject = new Venue();
const rejectedSetup = warmed(reject);
reject.mode = 'reject';
let rejected = cross(reject,rejectedSetup.output,rejectedSetup.execution,true,1).output;
assert.equal(rejected.state.first_sweep.managed.ladder.legs[1].status,'Rejected');
rejected = waitUntil(reject,rejected,rejectedSetup.execution,out=>out.state.first_sweep.managed === null);
assert.equal(reject.batches.length,1);
assert.equal(reject.sent.length,2);

const uncertain = new Venue();
const unknownSetup = warmed(uncertain);
uncertain.mode = 'lost';
const lost = cross(uncertain,unknownSetup.output,unknownSetup.execution,true,1).output;
assert(lost.state.first_sweep.managed.ladder.legs.every(l=>l.status==='Open'));
assert.equal(uncertain.batches.length,1);
let inFlight = invoke('first_sweep_cycle',lost,uncertain.now+5000,unknownSetup.execution);
const changed = {...unknownSetup.execution,runner_generation:'b'.repeat(64)};
const restarted = invoke('first_sweep_cycle',inFlight,uncertain.now+5001,changed);
assert.equal(restarted.requests.length,0);
assert.deepEqual(restarted.state.blocked_symbols,[symbol]);
invoke(inFlight.requests[0].continuation,{...restarted,context:inFlight.context},uncertain.now+5002,
  changed,{result:venueCode(inFlight.requests[0],{})},false);
assert.equal(uncertain.batches.length,1);
assert.equal(uncertain.calls.filter(c=>c.method==='DELETE').length,0);

const slow = new Venue();
const slowSetup = warmed(slow);
slow.delay = 2300;
const slowLine = slowSetup.output.state.first_sweep.watched[0].line;
slow.ask = +(slowLine - 0.00002).toFixed(5);
slow.bid = +(slow.ask - 0.00002).toFixed(5);
const stale = cycle(slow,slowSetup.output,slowSetup.execution);
assert.equal(slow.batches.length,0);
assert.match(stale.output.view.message,/Preflight outlived/);

const switchFrom = new Venue();
const switchSetup = warmed(switchFrom);
const previousContract = cross(switchFrom,switchSetup.output,switchSetup.execution,true,1).output;
const beforeSwitch = Array.from(switchFrom.orders.entries(), ([id,row])=>[id,{...row}]);
const switched = drain(switchFrom,invoke('connect',previousContract,switchFrom.now,{}, {
  settings:{...settings,symbol:'ETH-USDT'},
}),{}).output;
assert.equal(switched.state.engine.account.symbol,'ETH-USDT');
assert.equal(switched.state.first_sweep,undefined);
assert.deepEqual(switched.state.blocked_symbols,[symbol]);
assert.deepEqual(Array.from(switchFrom.orders.entries()),beforeSwitch);
assert.equal(switchFrom.batches.length,1);
assert.equal(switchFrom.calls.filter(c=>c.method==='DELETE').length,0);

const race = new Venue();
const raceSetup = warmed(race);
let raceRun = cross(race,raceSetup.output,raceSetup.execution,true,1).output;
const raceEntry = raceRun.state.first_sweep.managed.ladder.legs[0];
race.fill(raceEntry.id,30);
raceRun = waitUntil(race,raceRun,raceSetup.execution,out=>out.state.first_sweep.managed.protection.length === 1);
const apparentExit = raceRun.state.first_sweep.managed.protection[0].stop;
race.fill(apparentExit.exchange_id,30);
race.lateFill = 2;
raceRun = waitUntil(race,raceRun,raceSetup.execution,out=>out.state.first_sweep.managed?.protection.length === 2);
assert.equal(race.openQuantity,2);
assert.equal(race.batches.length,1);
const residual = raceRun.state.first_sweep.managed.protection[1];
assert.equal(residual.stop.status,'Open');
assert.equal(residual.take.status,'Open');
assert.equal(residual.stop.quantity,2);
assert.equal(residual.take.quantity,2);
race.fill(residual.stop.exchange_id,2);
raceRun = waitUntil(race,raceRun,raceSetup.execution,out=>out.state.first_sweep.managed === null);
assert.match(raceRun.view.details,/SL · Filled 32/);
assert.equal(race.openQuantity,0);
assert.equal(race.batches.length,1);

assert.deepEqual(Object.keys(workspaceViews).sort(), ['blocked','protected','waiting']);
if (tracePath) fs.writeFileSync(tracePath + '.views.json', JSON.stringify(workspaceViews,null,2)+'\n');
console.log(JSON.stringify({symbol, warmQuoteTicks:quotes,
  first:{line:first.zone.line,legs:first.legs.map(l=>[l.price,l.quantity]),stop:first.stop,tp:first.target.price,targetFrame:first.target.timeframe,fill:30,exit:'SL',elapsedMs:firstDelay},
  second:{line:second.zone.line,legs:second.legs.map(l=>[l.price,l.quantity]),stop:second.stop,tp:second.target.price,targetFrame:second.target.timeframe,fill:p2.take.quantity,exit:'TP',elapsedMs:secondDelay},
  batchPartialRejection:'reconciled, accepted orders cancelled, no duplicate batch',
  responseLost:'all three exact client order IDs reconciled, no resubmit',
  lateExecution:'2 DOGE filled during cancellation, protected and reconciled before new entry',
  restart:'old results rejected, prior orders left under manual management',
  instrumentSwitch:'DOGE orders left unchanged when connecting ETH',
  slowPreflight:'blocked without submitting a batch when the crossing timestamp expired',
  verifiedMockOnly:true},null,2));
