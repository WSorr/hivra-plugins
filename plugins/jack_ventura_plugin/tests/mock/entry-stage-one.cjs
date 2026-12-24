'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const {Venue, symbol, origin, armedZone } = require('./mock-venue.cjs');
const modulePath = process.argv[2];
assert(modulePath, 'Pass the mock WASM module');
const wasm = new WebAssembly.Instance(new WebAssembly.Module(fs.readFileSync(modulePath))).exports;
const pluginId = process.env.JACK_PLUGIN_ID ?? 'hivra.contract.jack-ventura-first-sweep-mock.v1';
const venue = new Venue();
venue.rejectFrame = '15m';
const entryOnly = process.env.JACK_ENTRY_ONLY === '1';

let invocation = 0;
function invoke(action, current, now, execution = {}, more = {}) {
  if (!more.result) invocation++;
  const input = Buffer.from(JSON.stringify({
    api_version: 2, schema_version: 1, host_method: 'workspace',
    plugin_id: pluginId, action, state: current?.state ?? null,
    context: current?.context ?? null, observed_at_ms: now, ...more,
    execution: {...(more.execution ?? execution), invocation_id:invocation.toString(16).padStart(64,'0')},
  }));
  const ptr = wasm.hivra_alloc_v1(input.length);
  assert(ptr);
  new Uint8Array(wasm.memory.buffer, ptr, input.length).set(input);
  let packed;
  try { packed = wasm.hivra_evaluate_v1(ptr, input.length); }
  finally { wasm.hivra_dealloc_v1(ptr, input.length); }
  assert(packed > 0n);
  const out = Number(packed >> 32n);
  const size = Number(packed & 0xffffffffn);
  const result = JSON.parse(Buffer.from(wasm.memory.buffer, out, size).toString());
  wasm.hivra_dealloc_v1(out, size);
  assert.equal(result.status, 'executed', JSON.stringify(result));
  return result.result;
}

function drain(output, execution) {
  for (let steps = 0; output.requests.length; steps++) {
    assert(steps < 150, 'Continuation budget exceeded');
    const request = output.requests[0];
    assert.equal(output.requests.length, 1);
    const result = request.background ? venue.background(request) : venue.answer(request);
    output = invoke(request.continuation, output, venue.now, execution, {result});
  }
  return output;
}

const settings = {
  symbol, timeframes:'5m', detection_length:7, margin:6.9,
  entry_margin:1, stop_percent:20,
  entry_mode: pluginId.includes('entry-v2-sandbox')
    ? 'First Sweep (Market + 2 limits)' : 'First Sweep (3 limits)', zone_timeframe:'4h',
};
let output = invoke('open', null, venue.now);
output = drain(invoke('connect', output, venue.now, {}, {settings}), {});
assert(output.view.schedule.access.network.every(rule => rule.origin === origin));
const execution = {running:true, continuing:true, scope:output.view.schedule};
output = invoke('start_first_sweep', output, venue.now,
  {...execution, continuing:false, preparing_start:true}, {settings});

for (let i=0; i<35 && !armedZone(output.state.first_sweep); i++) {
  venue.now += 5000;
  output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
}
const watched = armedZone(output.state.first_sweep, true);
assert(watched && watched.buy, JSON.stringify(output.view));
assert.equal(venue.sent.length, 0, 'No order before the first crossing');
const rejectedFrame = output.state.first_sweep.review.frames['15m'];
if (entryOnly) {
  assert.equal(rejectedFrame, undefined, 'Entry-only uses only the selected entry timeframe');
} else {
  assert.equal(rejectedFrame.calculation.last_open, null);
}
const line = watched.line;
if (process.env.JACK_STAGE_ONE_CANDLE_LAG === '1') {
  const span = 4 * 3600000;
  const lastOpen = output.state.first_sweep.review.frames['4h'].calculation.last_open;
  venue.now = lastOpen + 2 * span + 1000;
  venue.historyDelay = 60000;
  venue.now += 5000;
  output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
  assert(armedZone(output.state.first_sweep, true), 'Confirmed zone must remain watched while one candle loads');
  assert.equal(output.state.first_sweep.review.frames['4h'].calculation.last_open, lastOpen);
  assert.equal(venue.sent.length, 0);
}
venue.ask = +(line - 0.00002).toFixed(5);
venue.bid = +(venue.ask - 0.00002).toFixed(5);
if (process.env.JACK_STAGE_ONE_LOST === '1') venue.mode = 'lost';
if (process.env.JACK_STAGE_ONE_LOST_PROTECTION === '1') venue.loseProtectionReply = true;
venue.now += 5000;
output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
const plan = output.state.first_sweep.stage_one;
assert(plan, JSON.stringify(output.view));
assert.deepEqual(plan.orders.map(o=>o.kind), ['MARKET','LIMIT','LIMIT']);
if (entryOnly) {
  assert.equal(venue.sent.length, 3, 'Only three entry orders may be sent');
  assert.deepEqual([...venue.orders.values()].map(o=>o.type), ['MARKET','LIMIT','LIMIT']);
  assert(plan.orders[0].leg.filled > 0, 'Market entry must be confirmed');
  assert.equal(plan.stops.length, 0, 'Entry stage must not place SL');
  assert.equal(plan.takes.length, 0, 'Entry stage must not place TP');
  assert.match(output.view.message, /manual|entry/i);
  const ids = plan.orders.map(o=>o.leg.id);
  const totalNotional = plan.orders.reduce((sum,o)=>sum+o.leg.quantity*o.leg.price,0);
  assert(totalNotional <= 300.00001, `One 1 USDT margin cap at 300x was exceeded: ${totalNotional}`);
  for (let i=0; i<3; i++) {
    venue.now += 5000;
    output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
  }
  assert.deepEqual(output.state.first_sweep.stage_one.orders.map(o=>o.leg.id), ids);
  assert.equal(venue.sent.length, 3, 'Repeated cycles must not duplicate entries or place protection');
  console.log(`PASS: one crossing placed MARKET + 2 LIMIT under one margin cap; market filled; no duplicate, SL or TP; notional=${totalNotional.toFixed(5)}`);
  process.exit(0);
}
if (process.env.JACK_STAGE_ONE_LOST_PROTECTION === '1') {
  assert.equal(venue.sent.length, 4, 'No TP may follow an unverified stop');
  assert.equal(plan.stops[0].status, 'DeliveryUnknown');
  for (let i=0; i<3; i++) {
    venue.now += 5000;
    output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
  }
  assert.equal(venue.sent.length, 4, 'A lost conditional reply must not be sent twice');
  assert.match(output.view.message, /manage the position manually|unverified/i);
  console.log('PASS: unverified conditional protection blocks duplicates and later mutations');
  process.exit(0);
}
assert.equal(venue.sent.length, 5, JSON.stringify(output.view));
assert.deepEqual([...venue.orders.values()].map(o=>o.type), ['MARKET','LIMIT','LIMIT','STOP_MARKET','TAKE_PROFIT_MARKET']);
assert(plan.orders[0].leg.filled > 0);
assert.equal(plan.stops.length, 1);
assert.equal(plan.stops[0].quantity, plan.orders[0].leg.filled);
assert.equal(plan.stops[0].status, 'Open');
assert(plan.target, 'TP is selected after the market fill');
assert.equal(plan.takes.length, 1);
assert.equal(plan.takes[0].quantity, plan.orders[0].leg.filled);
const fixedTarget = plan.target.price;
assert.equal(Number(plan.orders[1].leg.price.toFixed(5)), Number((line*0.99).toFixed(5)));
assert.equal(Number(plan.orders[2].leg.price.toFixed(5)), Number((line*0.98).toFixed(5)));
const ids = plan.orders.map(o=>o.leg.id);
venue.now += 5000;
output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
assert.deepEqual(output.state.first_sweep.stage_one.orders.map(o=>o.leg.id), ids);
assert.equal(venue.sent.length, 5, 'A repeated cycle must not duplicate orders');
assert.equal(output.state.first_sweep.stage_one.target.price, fixedTarget);
venue.fill(ids[1], 10);
venue.now += 5000;
output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
const protectedPlan = output.state.first_sweep.stage_one;
assert.equal(protectedPlan.stops.length, 2);
assert.equal(protectedPlan.takes.length, 2);
assert.equal(protectedPlan.target.price, fixedTarget);
assert.equal(protectedPlan.stops.reduce((sum, leg)=>sum+leg.quantity, 0), venue.openQuantity);
assert.equal(protectedPlan.takes.reduce((sum, leg)=>sum+leg.quantity, 0), venue.openQuantity);
assert.equal(venue.sent.length, 7, 'Only incremental protection may be added after a partial fill');
if (process.env.JACK_STAGE_ONE_PARTIAL_EXIT === '1') {
  venue.fill(protectedPlan.stops[0].id, 1);
  venue.now += 5000;
  output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
  const active = output.state.first_sweep.stage_one;
  const takeOpen = active.takes.filter(leg=>['Open','Partial'].includes(leg.status))
    .reduce((sum,leg)=>sum+leg.quantity-leg.filled,0);
  const stopOpen = active.stops.filter(leg=>['Open','Partial'].includes(leg.status))
    .reduce((sum,leg)=>sum+leg.quantity-leg.filled,0);
  assert.equal(stopOpen, venue.openQuantity, 'SL must cover only the remaining position');
  assert.equal(takeOpen, venue.openQuantity, 'TP must cover only the remaining position');
  console.log('PASS: partial SL exit updates TP coverage');
  process.exit(0);
}
if (process.env.JACK_STAGE_ONE_EXIT === '1') {
  for (const stop of protectedPlan.stops) venue.fill(stop.id, stop.quantity);
  if (process.env.JACK_STAGE_ONE_LATE === '1') venue.lateFill = 10;
  for (let i=0; i<20 && output.state.first_sweep.stage_one; i++) {
    venue.now += 5000;
    output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
    if (venue.openQuantity > 0 && output.state.first_sweep.stage_one?.stops.length > 2) {
      const newStop = output.state.first_sweep.stage_one.stops.at(-1);
      if (venue.orders.get(newStop.id).status === 'NEW') venue.fill(newStop.id, venue.openQuantity);
    }
  }
  assert.equal(venue.openQuantity, 0);
  assert.equal(output.state.first_sweep.stage_one, undefined, JSON.stringify(output.view));
  assert.equal([...venue.orders.values()].filter(o=>['NEW','PARTIALLYFILLED'].includes(o.status)).length, 0);
  assert.match(output.state.first_sweep.last_closed, /SL/);
  if (process.env.JACK_STAGE_ONE_LATE === '1') {
    assert(protectedPlan.stops.length >= 2);
    console.log('PASS: late fill during cancel reopened position, new stop covered it, final flat state confirmed');
    process.exit(0);
  }
  for (let i=0; i<10 && !armedZone(output.state.first_sweep); i++) {
    venue.now += 5000;
    output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
  }
  const second = armedZone(output.state.first_sweep);
  assert(second, 'A separate unconsumed zone must arm after SL');
  const secondLine = second.line;
  venue.ask = second.buy ? secondLine - 0.00002 : secondLine + 0.00004;
  venue.bid = second.buy ? venue.ask - 0.00002 : secondLine + 0.00002;
  venue.now += 5000;
  output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
  assert.equal(venue.sent.length, 12, 'Second crossing must create three entries, SL, and TP');
  const secondPlan = output.state.first_sweep.stage_one;
  assert(secondPlan, 'Second trade must be active in the same assignment');
  venue.fill(secondPlan.takes[0].id, secondPlan.takes[0].quantity);
  for (let i=0; i<12 && output.state.first_sweep.stage_one; i++) {
    venue.now += 5000;
    output = drain(invoke('first_sweep_cycle', output, venue.now, execution), execution);
  }
  assert.equal(venue.openQuantity, 0);
  assert.equal(output.state.first_sweep.stage_one, undefined, JSON.stringify(output.view));
  assert.match(output.state.first_sweep.last_closed, /TP/);
  assert.equal([...venue.orders.values()].filter(o=>['NEW','PARTIALLYFILLED'].includes(o.status)).length, 0);
  console.log('PASS: two staged trades in one Start: partial entry → SL, then new crossing → TP; residual orders cancelled');
  process.exit(0);
}
const restarted = {...execution, continuing:true, reconcile:true};
venue.now += 5000;
output = drain(invoke('first_sweep_cycle', output, venue.now, restarted), restarted);
assert.equal(venue.sent.length, 7, 'Restart must not mutate old orders');
assert(!output.state.blocked_symbols.includes(symbol));
assert(output.state.first_sweep.stage_one);
assert.doesNotMatch(output.view.message, /manual management/i);
console.log(`PASS: MARKET and two limits, exact reconciliation, no duplicate, confirmed resume after replacement; lost replies=${venue.mode === 'lost'}`);
