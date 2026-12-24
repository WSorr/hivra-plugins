'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const modulePath = process.argv[2];
const tracePath = process.argv[3];
if (tracePath) fs.writeFileSync(tracePath, '');
const workspaceViews = {};
assert(modulePath, 'Pass the First Sweep WASM path');
const wasm = new WebAssembly.Instance(new WebAssembly.Module(fs.readFileSync(modulePath))).exports;
assert.equal(wasm.hivra_plugin_abi_version(), 2);

const {Venue, symbol, venueCode, origin, liveWire, armedZone } = require('./mock-venue.cjs');
const pluginId = liveWire ? 'hivra.contract.jack-ventura.v1' : 'hivra.contract.jack-ventura-first-sweep-mock.v1';
let invocation = 0;
const settings = {symbol, timeframes: '5m', detection_length: 7, margin: 6.9, entry_margin: 1, stop_percent: 20};

function invoke(action, current, now, execution = {}, more = {}, accept = true) {
  if (!more.result) invocation++;
  const input = Buffer.from(JSON.stringify({
    api_version: 2, schema_version: 1, host_method: 'workspace',
    plugin_id: pluginId, action, state: current?.state ?? null,
    context: current?.context ?? null, observed_at_ms: now, ...more,
    execution: {...execution, invocation_id:invocation.toString(16).padStart(64,'0')},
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
  if (view?.message?.includes('Blocked · no usable confirmed 4H zone snapshot is available.')) workspaceViews.blocked ??= view;
  if (view?.message?.includes('Waiting for the first fresh crossing')) workspaceViews.waiting ??= view;
  if (view?.message?.includes('Confirmed protection · stop quantity 30 · take-profit quantity 30.')) {
    workspaceViews.protected ??= view;
  }

  assert.equal(result.status, accept ? 'executed' : 'rejected', JSON.stringify(result));
  return result.result;
}


function drain(venue, output, execution, stopAfterBatch = false) {
  const firstCall = venue.calls.length;
  for (let steps = 0; output.requests.length; steps++) {
    assert(steps < 50,'Cycle continuation budget exceeded');
    const request = output.requests[0];
    assert.match(request.id, /^[a-z][a-z0-9_.-]{0,63}$/, 'Hivra host request ID');
    assert.equal(output.requests.length,1);
    const result = request.background ? venue.background(request) : venue.answer(request);
    output = invoke(request.continuation, output, venue.now, execution, {result});
    if (stopAfterBatch && request.method === 'POST' && request.url.includes('/batchOrders?')) break;
  }
  return {output, calls:venue.calls.slice(firstCall)};
}

function cycle(venue, output, execution) {
  venue.now += 5000;
  return drain(venue, invoke('first_sweep_cycle',output,venue.now,execution),execution);
}

if (liveWire) {
  const venue = new Venue();
  const selected = {symbol:'ETH-USDT', entry_mode:'One limit', zone_timeframe:'1d'};
  const oldSettings = {...settings, entry_mode:'First Sweep (3 limits)', zone_timeframe:'4h'};
  const initial = init(venue, {...oldSettings, symbol:'ETH-USDT'});
  const saved = invoke('stop', initial.output, venue.now, initial.execution);
  const open = invoke('open', saved, venue.now, {revoked:true, running:false});
  workspaceViews.savedStart = open.view;
  const start = open.view.actions.find(action => action.id === 'start_first_sweep');
  assert(start);
  const nextExecution = {...initial.execution, continuing:true};
  const authorize = {...nextExecution, continuing:false, preparing_start:true};
  if (start.settings === false) {
    invoke(start.id, open, venue.now, authorize, {settings:oldSettings}, false);
    assert.fail('Saved Start falls back to the old DOGE/4H grant for an ETH account');
  }
  for (const id of Object.keys(selected)) {
    assert(open.view.fields.some(field => field.id === id), `Missing Start field: ${id}`);
  }
  const accepted = invoke(start.id, open, venue.now, authorize, {settings:selected});
  const first = cycle(venue, accepted, nextExecution);
  workspaceViews.savedStartCycle = first.output.view;
  for (const [key, value] of Object.entries(selected)) {
    assert.equal(first.output.state.engine.settings[key], value);
  }
  assert(first.calls.some(call => call.path.includes('bookTicker') && call.method === 'GET'));
  assert(accepted.requests.length === 0);
  console.log('PASS: saved Start submits the chosen instrument, mode and timeframe into the first cycle');

  {
  const staleSettingsVenue = new Venue();
  staleSettingsVenue.contracts = ['DOGE-USDT', 'ETH-USDT'];
  const previousSettings = {
    ...settings,
    symbol: 'DOGE-USDT',
    entry_mode: 'First Sweep (3 limits)',
    zone_timeframe: '4h',
  };
  const previous = init(staleSettingsVenue, previousSettings);
  const stopped = invoke('stop', previous.output, staleSettingsVenue.now, previous.execution);
  const assigned = invoke('open', stopped, staleSettingsVenue.now, {
    ...previous.execution,
    running: false,
  });
  const selected = {
    symbol: 'ETH-USDT',
    entry_mode: 'One limit',
    zone_timeframe: '1d',
  };
  const nextExecution = {
    ...previous.execution,
    enabled: true,
    running: true,
    continuing:true,
  };
  const start = assigned.view.actions.find(action => action.id === 'start_first_sweep');
  assert(start);
  const pendingStart = invoke(start.id, assigned, staleSettingsVenue.now,
    {...nextExecution, continuing:false, preparing_start:true}, {settings:selected});
  assert.deepEqual(pendingStart.requests, []);
  const firstCycle = invoke('first_sweep_cycle', pendingStart, staleSettingsVenue.now, nextExecution);
  assert.equal(firstCycle.requests.length, 1);
  assert.equal(firstCycle.requests[0].method, 'GET');
  assert.equal(new URL(firstCycle.requests[0].url).pathname,
    '/openApi/swap/v2/quote/contracts');
  assert.equal(new URL(firstCycle.requests[0].url).searchParams.get('symbol'), 'ETH-USDT');
  assert.equal(staleSettingsVenue.batches.length, 0);
  const refreshedStart = drain(staleSettingsVenue, firstCycle, nextExecution).output;
  assert.equal(refreshedStart.state.engine.settings.symbol, 'ETH-USDT');
  assert.equal(refreshedStart.state.engine.settings.entry_mode, 'One limit');
  assert.equal(refreshedStart.state.engine.settings.zone_timeframe, '1d');
  assert.equal(refreshedStart.state.engine.account.symbol, 'ETH-USDT');
  assert.equal(refreshedStart.state.new_entries, true);
  assert.equal(staleSettingsVenue.batches.length, 0);
  const firstEthCycle = cycle(staleSettingsVenue, refreshedStart, nextExecution);
  assert(firstEthCycle.calls.some(call => call.path.includes('bookTicker') && call.method === 'GET'));
  assert(firstEthCycle.calls.filter(call => call.path.endsWith('klines'))
    .every(call => call.interval === '1d'));
  assert.equal(firstEthCycle.output.state.engine.settings.symbol, 'ETH-USDT');
  assert.equal(staleSettingsVenue.batches.length, 0);
  console.log('PASS: Start refreshes a changed contract before arming and preserves the selected ETH/1D config');
  }
}

function init(venue, proposed = settings) {
  let output = invoke('open',null,venue.now);
  output = drain(venue,invoke('connect',output,venue.now,{}, {settings:proposed}),{}).output;
  assert.equal(output.state.engine.account.symbol,proposed.symbol,JSON.stringify(output.view));
  const schedule = output.view.schedule;
  assert.equal(schedule.interval_seconds,5);
  assert(schedule.access.network.every(rule=>rule.origin===origin));
  if (liveWire) assert(!output.view.fields.some(field=>field.id==='timeframes'));
  assert(output.view.actions.some(action => action.id === 'start_first_sweep'));
  const execution = {running:true,continuing:true,scope:schedule};
  output = invoke('start_first_sweep',output,venue.now,{...execution,continuing:false,preparing_start:true},{settings:proposed});
  return {output,execution};
}

function warmed(venue) {
  let {output,execution} = init(venue);
  const target = venue.rejectFrame === '15m' ? '30m' : '15m';
  let quotes = 0;
  for (let i=0; i<40; ++i) {
    const tick = cycle(venue,output,execution);
    output = tick.output;
    const quote = tick.calls.findIndex(r=>r.path.includes('bookTicker'));
    const history = tick.calls.findIndex(r=>r.path.endsWith('klines'));
    assert(quote >= 0 && (history < 0 || quote < history));
    quotes++;
    if (output.state.first_sweep.note.includes(`${target} target ready`)) {
      const firstRequests = venue.calls.filter(call => call.interval !== null);
      const lastRequired = firstRequests.findLastIndex(call => call.interval === target);
      assert(lastRequired >= 0);
      const priority = [...new Set(firstRequests.slice(0, lastRequired + 1)
        .map(call => call.interval))];
      assert.deepEqual(priority, target === '15m' ? ['4h', '15m'] : ['4h', '15m', '30m']);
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
  const watch = armedZone(output.state.first_sweep, buy);
  assert(watch && watch.buy === buy, JSON.stringify(watch));
  const line = watch.line;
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
assert(venue.calls.some(call => call.interval === '1h'), 'Background history did not start');
assert(!venue.calls.some(call => call.interval === '1d'), 'Daily history delayed the first plan');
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
const currentView = invoke('open',output,venue.now,execution);
assert.equal(currentView.view.rows.length,3);
const reopened = invoke('open',output,venue.now,{...execution,continuing:false});
assert.match(reopened.view.message,/orders, position, and SL\/TP remain under manual management/);
assert.deepEqual(reopened.view.rows,[]);
assert.deepEqual(reopened.requests,[]);
assert.deepEqual(reopened.state,output.state);

venue.fill(p1.stop.exchange_id,30);
output = waitUntil(venue,output,execution,out=>out.state.first_sweep.managed === null);
assert.match(output.view.details,/closed · SL/);
assert.equal(venue.openQuantity,0);
assert.equal(venue.batches.length,1);

venue.bid = 0.06400;
venue.ask = 0.06402;
output = waitUntil(venue,output,execution,out=>armedZone(out.state.first_sweep, false));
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

const early = new Venue();
early.rejectFrame = '15m';
const earlyStart = init(early);
const earlyReady = waitUntil(early,earlyStart.output,earlyStart.execution,
  out=>out.state.first_sweep.note.includes('4h target ready'));
assert.equal(earlyReady.state.first_sweep.review.frames['30m'].calculation.last_open,null);
const earlyBatch = cross(early,earlyReady,earlyStart.execution,true,1).output;
const earlyTarget = earlyBatch.state.first_sweep.managed.ladder.target;
assert.equal(earlyTarget.timeframe,'4h');
const withMoreHistory = waitUntil(early,earlyBatch,earlyStart.execution,
  out=>out.state.first_sweep.review.frames['30m'].buyside.length > 0);
assert.deepEqual(withMoreHistory.state.first_sweep.managed.ladder.target,earlyTarget);
assert.equal(early.batches.length,1);

const reject = new Venue();
const rejectedSetup = warmed(reject);
reject.mode = 'reject';
let rejected = cross(reject,rejectedSetup.output,rejectedSetup.execution,true,1).output;
assert.equal(rejected.state.first_sweep.managed.ladder.target.timeframe,'15m');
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
const changed = {...unknownSetup.execution,continuing:false};
const restarted = invoke('first_sweep_cycle',inFlight,uncertain.now+5001,changed);
assert.equal(restarted.requests.length,0);
assert.deepEqual(restarted.state.blocked_symbols,[symbol]);
invoke(inFlight.requests[0].continuation,{...restarted,context:inFlight.context},uncertain.now+5002,
  changed,{result:venueCode(inFlight.requests[0],{})},false);
assert.equal(uncertain.batches.length,1);
assert.equal(uncertain.calls.filter(c=>c.method==='DELETE').length,0);

const manual = new Venue();
const manualSetup = warmed(manual);
let manualActive = cross(manual,manualSetup.output,manualSetup.execution,true,1).output;
manual.fill(manualActive.state.first_sweep.managed.ladder.legs[0].id,30);
manualActive = waitUntil(manual,manualActive,manualSetup.execution,
  x=>x.state.first_sweep.managed.protection.some(p=>p.stop.status==='Open' && p.take.status==='Open'));
const takingOver = {...manualSetup.execution,continuing:false};
let manualState = invoke('first_sweep_cycle',manualActive,manual.now,takingOver);
assert.deepEqual(manualState.state.blocked_symbols,[symbol]);
assert.deepEqual(manualState.requests,[]);
const check = {running:false,enabled:true,continuing:false};
const verify = (mock, state) =>
  drain(mock,invoke('check_manual_close',state,mock.now,check),check);
const inspectBlocked = out => {
  assert.deepEqual(out.state.blocked_symbols,[symbol]);
  assert(!out.view.actions.some(action=>action.id==='start_first_sweep'));
};
inspectBlocked(verify(manual,manualState).output);
const legacyBlocked=structuredClone(manualState);
delete legacyBlocked.state.first_sweep_manual;
const legacyCheck=verify(manual,legacyBlocked);
inspectBlocked(legacyCheck.output);
assert.equal(legacyCheck.calls.length,0);
const oldOrders = [...manual.orders.values()];
for (const order of oldOrders) order.status='CANCELLED';
inspectBlocked(verify(manual,manualState).output); // Position only.
manual.openQuantity=0;
const conditional = oldOrders.find(order=>order.type==='TAKE_PROFIT_MARKET');
conditional.status='NEW';
inspectBlocked(verify(manual,manualState).output); // Conditional order only.
conditional.status='CANCELLED';
for (const error of ['stale','incomplete','without-conditionals','other-account']) {
  manual.evidence=error;
  inspectBlocked(verify(manual,manualState).output);
}
manual.evidence=null;
invoke('start_first_sweep',manualState,manual.now,
  {...takingOver,continuing:false,preparing_start:true},{settings},false);
const manualVerified = verify(manual,manualState);
assert(manualVerified.calls.every(call=>call.method==='GET' && call.signed));
assert.deepEqual(manualVerified.output.state.blocked_symbols,[]);
assert.equal(manualVerified.output.state.new_entries,false);
assert(manualVerified.output.view.actions.some(action=>action.id==='start_first_sweep'));
assert.equal(manual.batches.length,1);
const newStart=invoke('start_first_sweep',manualVerified.output,manual.now,
  {...takingOver,continuing:false,preparing_start:true},{settings});
takingOver.continuing = true;
manual.backgroundSlot = null;
assert.equal(newStart.state.assignment_revision,manualState.state.assignment_revision+1);
assert.deepEqual(newStart.requests,[]);
assert.equal(manual.batches.length,1);
manual.bid=0.06051;
manual.ask=0.06053;
const newOutside=waitUntil(manual,newStart,takingOver,out=>armedZone(out.state.first_sweep, true));
let newTrade=cross(manual,newOutside,takingOver,true,2).output;
for(let i=0;i<4;i++) newTrade=cycle(manual,newTrade,takingOver).output;
assert.equal(manual.batches.length,2);
assert.equal(new Set(manual.batches.flat().map(order=>order.clientOrderId)).size,6);
assert(oldOrders.every(order=>order.status==='CANCELLED'));

const unresolvedVenue=new Venue();
const unresolvedSetup=warmed(unresolvedVenue);
const unresolvedLine=armedZone(unresolvedSetup.output.state.first_sweep, true).line;
unresolvedVenue.ask=+(unresolvedLine - 0.00002).toFixed(5);
unresolvedVenue.bid=+(unresolvedVenue.ask - 0.00002).toFixed(5);
unresolvedVenue.mode='lost';
const interrupted=drain(unresolvedVenue,invoke('first_sweep_cycle',unresolvedSetup.output,
  unresolvedVenue.now,unresolvedSetup.execution),unresolvedSetup.execution,true).output;
assert(interrupted.state.first_sweep.managed.ladder.legs.every(leg=>leg.status==='DeliveryUnknown'));
const unresolvedState=invoke('first_sweep_cycle',interrupted,unresolvedVenue.now,changed);
const unresolvedIds=unresolvedState.state.first_sweep_manual[symbol].unresolved.map(order=>order.leg.id);
assert.equal(unresolvedIds.length,3);
for(const order of unresolvedVenue.orders.values()) order.status='CANCELLED';
const missing=unresolvedVenue.orders.get(unresolvedIds[0]);
unresolvedVenue.orders.delete(unresolvedIds[0]);
const missingResult=verify(unresolvedVenue,unresolvedState);
inspectBlocked(missingResult.output);
assert(missingResult.calls.some(call=>call.path.endsWith('/trade/order')));
assert(!missingResult.calls.some(call=>call.path.endsWith('/openOrders')));
unresolvedVenue.orders.set(unresolvedIds[0],missing);
const exact=verify(unresolvedVenue,unresolvedState);
assert.equal(exact.calls.filter(call=>call.path.endsWith('/trade/order')).length,3);
assert(exact.calls.every(call=>call.method==='GET'));
assert.deepEqual(exact.output.state.blocked_symbols,[]);
assert.equal(unresolvedVenue.batches.length,1);

const slow = new Venue();
const slowSetup = warmed(slow);
slow.delay = 2300;
const slowLine = armedZone(slowSetup.output.state.first_sweep, true).line;
slow.ask = +(slowLine - 0.00002).toFixed(5);
slow.bid = +(slow.ask - 0.00002).toFixed(5);
const stale = cycle(slow,slowSetup.output,slowSetup.execution);
assert.equal(slow.batches.length,0);
assert.match(stale.output.view.message,/The entry evidence expired during preflight/);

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

{
  const productSwitch = new Venue();
  const running = warmed(productSwitch);
  let old = cross(productSwitch,running.output,running.execution,true,1).output;
  productSwitch.fill(old.state.first_sweep.managed.ladder.legs[0].id,30);
  old = waitUntil(productSwitch,old,running.execution,out=>out.state.first_sweep.managed.protection.length===1);
  assert(old.view.fields.some(field=>field.id==='symbol' && field.value===symbol));
  workspaceViews.runningInstrument = old.view;
  const oldOrders = Array.from(productSwitch.orders, ([id,row])=>[id,{...row}]);
  const oldRevision = old.state.assignment_revision;
  const reviewAction = 'prepare_first_sweep_instrument';
  const switchAction = output=>output.view.actions.find(action=>action.id.startsWith('switch_first_sweep_'))?.id;
  const cancelAction = 'cancel_first_sweep_instrument';
  const reviewSettings = {settings:{symbol:'ETH-USDT'}};
  const pending = invoke(reviewAction,old,productSwitch.now,running.execution,reviewSettings);
  assert.equal(pending.requests[0].method,'GET');
  assert.equal(new URL(pending.requests[0].url).searchParams.get('symbol'),'ETH-USDT');
  const reviewed = drain(productSwitch,pending,running.execution).output;
  assert.equal(reviewed.state.engine.settings.symbol,symbol);
  assert.equal(reviewed.state.assignment_revision,oldRevision);
  assert.deepEqual(reviewed.state.first_sweep.managed,old.state.first_sweep.managed);
  assert.deepEqual(Array.from(productSwitch.orders),oldOrders);
  assert(reviewed.view.actions.some(action=>action.id===switchAction(reviewed) && action.host==='workspace.start'));
  assert.match(reviewed.view.message,/Next assignment: ETH-USDT/);
  assert.match(reviewed.view.message,/remain under manual management/);
  workspaceViews.reviewInstrument = reviewed.view;
  const canceled = invoke(cancelAction,reviewed,productSwitch.now,running.execution);
  assert(!switchAction(canceled));
  assert.equal(canceled.state.engine.settings.symbol,symbol);
  assert.deepEqual(canceled.state.first_sweep.managed,old.state.first_sweep.managed);
  invoke(switchAction(reviewed),reviewed,productSwitch.now,running.execution,{},false);
  const prepared = drain(productSwitch,invoke(reviewAction,canceled,productSwitch.now,running.execution,reviewSettings),running.execution).output;
  const nextExecution = {...running.execution,continuing:true};
  const newContract = invoke(switchAction(prepared),prepared,productSwitch.now,{...nextExecution,continuing:false,preparing_start:true});
  assert.equal(newContract.state.engine.account.symbol,'ETH-USDT');
  assert.equal(newContract.state.engine.settings.symbol,'ETH-USDT');
  assert.equal(newContract.state.assignment_revision,oldRevision+1);
  assert.equal(newContract.state.first_sweep.managed,null);
  assert.deepEqual(newContract.state.blocked_symbols,[symbol]);
  assert.match(newContract.view.message,/Earlier assignments remain under manual management: DOGE-USDT/);
  assert.deepEqual(newContract.requests,[]);
  assert.deepEqual(Array.from(productSwitch.orders),oldOrders);
  assert.equal(productSwitch.openQuantity,30);
  assert.equal(productSwitch.batches.length,1);
  workspaceViews.switchedInstrument = newContract.view;

  productSwitch.backgroundSlot = null; // Replace the executor's transport cache.
  productSwitch.bid = 0.06051;
  productSwitch.ask = 0.06053;
  let liveEth = newContract;
  for (let i=0; i<40 && !liveEth.state.first_sweep.note.includes('15m target ready'); i++) {
    liveEth = cycle(productSwitch,liveEth,nextExecution).output;
  }
  assert.match(liveEth.state.first_sweep.note,/15m target ready/);
  const openedEth = cross(productSwitch,liveEth,nextExecution,true,2).output;
  assert.equal(openedEth.state.engine.settings.symbol,'ETH-USDT');
  assert(productSwitch.batches[1].every(order=>order.symbol==='ETH-USDT'));
  assert.equal(new Set([...productSwitch.batches[0],...productSwitch.batches[1]].map(order=>order.clientOrderId)).size,6);
  assert.deepEqual(oldOrders.map(([id])=>[id,productSwitch.orders.get(id)]),oldOrders);
  assert.equal(productSwitch.openQuantity,30);
  assert.equal(productSwitch.calls.filter(call=>call.method==='DELETE').length,0);

  const allOrders = Array.from(productSwitch.orders, ([id,row])=>[id,{...row}]);
  const reviewedReturn = drain(productSwitch,invoke(reviewAction,openedEth,productSwitch.now,nextExecution,{
    settings:{symbol},
  }),nextExecution).output;
  const returnExecution = {...running.execution,continuing:true};
  invoke(switchAction(prepared),reviewedReturn,productSwitch.now,{...returnExecution,continuing:false,preparing_start:true},{},false);
  const returned = invoke(switchAction(reviewedReturn),reviewedReturn,productSwitch.now,{...returnExecution,continuing:false,preparing_start:true});
  assert.equal(returned.state.engine.settings.symbol,symbol);
  assert.equal(returned.state.new_entries,false);
  assert(returned.view.actions.some(action=>action.id==='check_manual_close'));
  assert.deepEqual(cycle(productSwitch,returned,returnExecution).calls,[]);
  const manualAccess = {...returnExecution, enabled:true};
  const checkedReturn = drain(productSwitch,invoke('check_manual_close',returned,productSwitch.now,manualAccess),manualAccess);
  assert(checkedReturn.calls.length>0 && checkedReturn.calls.every(call=>call.method==='GET'));
  assert.equal(checkedReturn.output.state.new_entries,false);
  assert(checkedReturn.output.state.blocked_symbols.includes(symbol));
  assert.deepEqual(Array.from(productSwitch.orders),allOrders);
  assert.equal(productSwitch.batches.length,2);
  console.log('PASS: owner-approved instrument change preserves prior orders and arms exactly one fresh ladder on the new contract');
}

{
  const dual = new Venue();
  dual.dailyEntry = true;
  const singleSettings = {...settings, symbol:'ETH-USDT', entry_mode:'One limit', zone_timeframe:'4h'};
  const firstAssignment = init(dual, singleSettings);
  const initialQuote = dual.ask;
  const resting = waitUntil(dual,firstAssignment.output,firstAssignment.execution,
    out=>out.state.first_sweep.managed?.ladder.legs[0].status==='Open');
  const prior = resting.state.first_sweep.managed.ladder;
  assert.equal(prior.legs.length,1);
  assert.equal(dual.singleLimits.length,1);
  assert.equal(dual.batches.length,0);
  assert(initialQuote > prior.zone.line && prior.legs[0].price < prior.zone.line);
  const earlier = structuredClone(dual.orders.get(dual.singleLimits[0]));
  const prepareDescription = resting.view.actions.find(action=>action.label==='Restart…');
  const draft = {symbol, entry_mode:'First Sweep (3 limits)', zone_timeframe:'1d'};
  const prepared = drain(dual,invoke(prepareDescription.id,resting,dual.now,firstAssignment.execution,
    {settings:draft}),firstAssignment.execution).output;
  assert.equal(prepared.state.engine.settings.symbol,'ETH-USDT');
  assert.equal(prepared.state.engine.settings.zone_timeframe,'4h');
  assert.deepEqual(dual.orders.get(earlier.clientOrderId),earlier);
  const next = {...firstAssignment.execution,continuing:true};
  const restart = prepared.view.actions.find(action=>action.label==='Confirm Restart: DOGE-USDT');
  let runningDaily = invoke(restart.id,prepared,dual.now,{...next,continuing:false,preparing_start:true});
  assert.deepEqual(runningDaily.requests,[]);
  assert.match(runningDaily.view.summary,/DOGE-USDT · 1D First Sweep/);
  assert.deepEqual(runningDaily.state.blocked_symbols,['ETH-USDT']);
  const firstDailyCall = dual.calls.length;
  dual.backgroundSlot = null;
  for (let i=0; i<40 && !runningDaily.state.first_sweep.note.includes('15m target ready'); i++) {
    runningDaily = cycle(dual,runningDaily,next).output;
  }
  const dailyLine = armedZone(runningDaily.state.first_sweep, true).line;
  assert.equal(dailyLine,0.0588);
  const historyCalls = dual.calls.slice(firstDailyCall).filter(call=>call.interval);
  assert.equal(historyCalls[0].interval,'1d');
  const day = 24 * 3600000;
  assert.equal(runningDaily.state.first_sweep.review.frames['1d'].calculation.last_open,
    Math.floor(dual.now/day)*day-day);
  dual.bid=0.05996;
  dual.ask=0.05998;
  runningDaily = cycle(dual,runningDaily,next).output;
  assert.equal(dual.batches.length,0,'The 4H crossing must not activate a daily assignment');
  assert.equal(armedZone(runningDaily.state.first_sweep, true).line,dailyLine);
  let dailyBuy = cross(dual,runningDaily,next,true,1).output;
  const entry = dailyBuy.state.first_sweep.managed.ladder.legs[0];
  dual.fill(entry.id,30);
  dailyBuy = waitUntil(dual,dailyBuy,next,out=>out.state.first_sweep.managed.protection.length===1);
  const stop = dailyBuy.state.first_sweep.managed.protection[0].stop;
  assert.equal(stop.quantity,30);
  dual.fill(stop.exchange_id,30);
  let nextCross = waitUntil(dual,dailyBuy,next,out=>out.state.first_sweep.managed===null);
  assert.match(nextCross.state.first_sweep.last_closed,/closed · SL/);
  dual.bid=0.06400;
  dual.ask=0.06402;
  nextCross = waitUntil(dual,nextCross,next,out=>armedZone(out.state.first_sweep, false));
  let dailySell = cross(dual,nextCross,next,false,2).output;
  const sellLeg = dailySell.state.first_sweep.managed.ladder.legs[0];
  dual.fill(sellLeg.id,sellLeg.quantity);
  dailySell = waitUntil(dual,dailySell,next,out=>out.state.first_sweep.managed.protection.length===1);
  const take = dailySell.state.first_sweep.managed.protection[0].take;
  dual.fill(take.exchange_id,sellLeg.quantity);
  const finished = waitUntil(dual,dailySell,next,out=>out.state.first_sweep.managed===null);
  assert.match(finished.state.first_sweep.last_closed,/closed · TP/);
  assert.equal(finished.state.first_sweep.order_seed, runningDaily.state.first_sweep.order_seed);
  assert.equal(dual.openQuantity,0);
  assert(![...dual.orders.values()].some(row=>row.symbol===symbol && ['NEW','PARTIALLYFILLED'].includes(row.status)));
  assert.deepEqual(dual.orders.get(earlier.clientOrderId),earlier);
  console.log('PASS: One limit 4H rested before crossing; 1D First Sweep ignored the 4H line and completed both DOGE ladders after one Restart');
}

{
  const sameSymbol = new Venue();
  const initial = init(sameSymbol, {...settings, entry_mode:'One limit', zone_timeframe:'4h'});
  const resting = waitUntil(sameSymbol,initial.output,initial.execution,
    out=>out.state.first_sweep.managed?.ladder.legs[0].status==='Open');
  const id = sameSymbol.singleLimits[0];
  const retained = structuredClone(sameSymbol.orders.get(id));
  const prepared = drain(sameSymbol,invoke('prepare_first_sweep_instrument',resting,sameSymbol.now,initial.execution,
    {settings:{symbol, entry_mode:'First Sweep (3 limits)', zone_timeframe:'1d'}}),initial.execution).output;
  const execution = {...initial.execution, continuing:true, enabled:true};
  const restart = prepared.view.actions.find(action=>action.label==='Confirm Restart: DOGE-USDT');
  const blocked = invoke(restart.id,prepared,sameSymbol.now,{...execution,continuing:false,preparing_start:true});
  assert.equal(blocked.state.engine.settings.zone_timeframe,'1d');
  assert.equal(blocked.state.new_entries,false);
  assert.deepEqual(blocked.state.blocked_symbols,[symbol]);
  const check = state=>drain(sameSymbol,invoke('check_manual_close',state,sameSymbol.now,execution),execution);
  const stillOpen = check(blocked);
  assert(stillOpen.calls.every(call=>call.method==='GET'));
  assert.deepEqual(sameSymbol.orders.get(id),retained);
  assert.deepEqual(stillOpen.output.state.blocked_symbols,[symbol]);
  sameSymbol.orders.get(id).status='CANCELLED'; // The mock owner cancels it.
  const cleared = check(stillOpen.output);
  assert(cleared.calls.every(call=>call.method==='GET'));
  assert.deepEqual(cleared.output.state.blocked_symbols,[]);
  assert.equal(cleared.output.state.new_entries,false);
  assert(cleared.output.view.actions.some(action=>action.id==='start_first_sweep'));
  assert.equal(sameSymbol.singleLimits.length,1);
  assert.equal(sameSymbol.batches.length,0);
  console.log('PASS: changing mode and timeframe on the same contract requires a fresh read-only manual clearance before Start');
}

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
const originalStop = raceRun.state.first_sweep.managed.protection[0].stop;
const exactReads = () => race.calls.filter(call => call.method === 'GET' &&
  call.path === '/openApi/swap/v2/trade/order' &&
  call.orderId === originalStop.exchange_id).length;
assert.equal(originalStop.status,'Filled');
assert.equal(originalStop.terminal_confirmed,true);
const originalStopReads = exactReads();
assert(originalStopReads > 0);
race.fill(residual.stop.exchange_id,2);
raceRun = waitUntil(race,raceRun,raceSetup.execution,out=>out.state.first_sweep.managed === null);
assert.match(raceRun.view.details,/SL · Filled 32/);
assert.equal(race.openQuantity,0);
assert.equal(race.batches.length,1);
assert.equal(exactReads(),originalStopReads,'Do not re-read a confirmed terminal stop');

if (liveWire) {
  const unknownProtection = new Venue();
  const setup = warmed(unknownProtection);
  const started = cross(unknownProtection,setup.output,setup.execution,true,1).output;
  unknownProtection.fill(started.state.first_sweep.managed.ladder.legs[0].id,30);
  unknownProtection.loseProtectionReply = true;
  let unknown = waitUntil(unknownProtection,started,setup.execution,
    out=>out.view.message.includes('protection delivery is unconfirmed'));
  unknownProtection.loseProtectionReply = false;
  for (let i=0; i<4; i++) unknown=cycle(unknownProtection,unknown,setup.execution).output;
  const protection = unknown.state.first_sweep.managed.protection[0];
  assert.equal(protection.stop.status,'DeliveryUnknown');
  assert.equal(protection.stop.exchange_id,null);
  assert.equal(protection.take.status,'Planned');
  assert.equal(unknownProtection.sent.length,4,'Unknown protection must not be sent again');
  assert.equal(unknownProtection.batches.length,1);
  assert.match(unknown.view.message,/Verify SL\/TP on BingX/);
}

assert.deepEqual(Object.keys(workspaceViews).sort(), [
  'blocked','protected','reviewInstrument','runningInstrument',...(liveWire ? ['savedStart','savedStartCycle'] : []),'switchedInstrument','waiting',
]);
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
  productionEndpointContract:liveWire, verifiedMockOnly:true},null,2));
