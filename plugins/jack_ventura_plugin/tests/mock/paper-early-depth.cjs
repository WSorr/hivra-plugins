'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {createHash} = require('node:crypto');

const [zip, dataDirectory, output] = process.argv.slice(2);
assert(zip && dataDirectory && output, 'Pass the Paper ZIP, candle fixture directory and output JSON');
const read = (file) => JSON.parse(fs.readFileSync(path.join(dataDirectory, file), 'utf8'));
const unzip = (name) => execFileSync('unzip', ['-p', zip, name], {maxBuffer: 4 * 1024 * 1024});
const manifest = JSON.parse(unzip('plugin/manifest.json'));
const id = 'hivra.contract.jack-ventura-paper-early-depth.v1';
assert.equal(manifest.plugin_id, id);
const moduleBytes = unzip(manifest.runtime.module_path);
const moduleWasm = new WebAssembly.Module(moduleBytes);
assert.deepEqual(WebAssembly.Module.imports(moduleWasm), []);
const byTime = (file) => new Map(read(file).map(c => [c.time, c]));
const quarters = byTime('15m-warmup.json');
const minutes = byTime('1m.json');
const contract = {...read('contract.json'), apiStateOpen: 'true'};
const symbol = 'S-USDT';
const interval = 900_000;
const minute = 60_000;
const tick = 0.00001;
const ms = (time) => Date.parse('2026-12-11T' + time + ':00+03:00');
const msk = (time) => time == null ? null : new Date(time + 3 * 3600_000).toISOString().replace('Z', '+03:00');
const decimal = (n) => Number(n.toFixed(5));

function workspace() {
  const wasm = new WebAssembly.Instance(moduleWasm).exports;
  assert.equal(wasm.hivra_plugin_abi_version(), 2);
  const generation = 'b'.repeat(64);
  const calls = [];
  let state = null, context = null, view, scope, now = ms('09:00'), bid, ask;
  let execution = {};
  function invoke(action, settings, result) {
    const bytes = Buffer.from(JSON.stringify({
      schema_version: 1, api_version: 2, plugin_id: id, host_method: 'workspace',
      action, state, context, settings, result, execution, observed_at_ms: now,
    }));
    const ptr = wasm.hivra_alloc_v1(bytes.length);
    assert(ptr);
    new Uint8Array(wasm.memory.buffer, ptr, bytes.length).set(bytes);
    let packed;
    try { packed = wasm.hivra_evaluate_v1(ptr, bytes.length); }
    finally { wasm.hivra_dealloc_v1(ptr, bytes.length); }
    assert(packed > 0n);
    const resultPtr = Number(packed >> 32n);
    const length = Number(packed & 0xFFFFFFFFn);
    try { return JSON.parse(Buffer.from(wasm.memory.buffer, resultPtr, length)); }
    finally { wasm.hivra_dealloc_v1(resultPtr, length); }
  }
  function answer(request) {
    assert.equal(request.kind, 'http.request');
    assert.equal(request.method, 'GET');
    assert(!request.auth && !request.credential && !request.body);
    const url = new URL(request.url);
    assert.equal(url.origin, 'https://open-api.bingx.com');
    const q = url.searchParams;
    calls.push({at: now, path: url.pathname, id: request.id});
    let data;
    switch (url.pathname) {
      case '/openApi/swap/v2/server/time':
        data = {serverTime: now};
        break;
      case '/openApi/swap/v2/quote/contracts':
        assert.equal(q.get('symbol'), symbol);
        data = [contract];
        break;
      case '/openApi/swap/v2/quote/bookTicker':
        assert.equal(q.get('symbol'), symbol);
        data = {book_ticker: {symbol, bid_price: bid, ask_price: ask,
          bid_qty: 5000, ask_qty: 5000, time: now}};
        break;
      case '/openApi/swap/v3/quote/klines': {
        assert.equal(q.get('symbol'), symbol);
        assert.equal(q.get('interval'), '15m');
        const start = Number(q.get('startTime'));
        const end = Number(q.get('endTime'));
        assert(end <= now - 15_000, 'No current or future candles may enter the replay');
        if (request.id === 'profile') {
          assert(end <= state.draft.zone.known_ms, 'Profile requests may not include sweep candles');
        }
        data = [];
        for (let t = start; t < end; t += interval) {
          const row = quarters.get(t);
          assert(row, 'Candle fixture missing ' + msk(t));
          data.push(row);
        }
        assert.equal(data.length, Number(q.get('limit')));
        break;
      }
      default:
        assert.fail('Unexpected capability request: ' + request.url);
    }
    const body = JSON.stringify({code: 0, data});
    assert(Buffer.byteLength(body) <= request.max_response_bytes);
    return {id: request.id, outcome: 'response', status: 200, body};
  }
  function drive(action, settings) {
    let env = invoke(action, settings);
    for (let i = 0; ; ++i) {
      assert(i < 12, 'Unbounded Paper continuation');
      assert.equal(env.status, 'executed', env.error_message);
      ({state, context, view} = env.result);
      const request = env.result.requests[0];
      if (!request) return view;
      assert.equal(env.result.requests.length, 1);
      if (state.entry && state.entry.last_quote.at < now) {
        assert.equal(request.id, 'book', 'Confirmed orders may advance without a candle response');
      }
      env = invoke(request.continuation, undefined, answer(request));
    }
  }
  function observe(at, bidValue, askValue) {
    now = at;
    bid = bidValue;
    ask = askValue;
    drive(scope.action);
  }
  function start(at) {
    now = at;
    scope = drive('open').schedule;
    assert.equal(scope.start_action, 'start_early_depth_paper');
    assert.deepEqual(scope.access.network, [{origin: 'https://open-api.bingx.com', methods: ['GET'], credential: null}]);
    execution = {runner_generation: 'a'.repeat(64), preparing_start: true};
    drive(scope.start_action, {symbol, timeframe: '15m', detection_length: 8, margin: 6.9, notional: 30});
    execution = {runner_generation: generation, running: true, scope};
  }
  return {start, observe, calls, state: () => state, view: () => view, open: () => drive('open')};
}

function historical(s, start, end) {
  for (let t = start; t <= end; t += 5000) {
    if (s.state().entry && t % minute !== 0) continue;
    const completed = minutes.get(t - t % minute - minute);
    assert(completed, 'No observed minute at ' + msk(t));
    const price = Number(s.state().entry ? completed.low : completed.close);
    s.observe(t, decimal(price - tick), s.state().entry ? price : decimal(price + tick));
  }
}

function checkLadder(s) {
  const state = s.state().entry;
  const legs = [state.first, ...state.add_ons];
  assert(legs.every(l => l.placed_at < l.finished_at && l.filled === l.units));
  assert(legs.slice(1).every(l => l.placed_at === state.first.finished_at),
    'Add-ons must be placed on the observation that finishes L1');
  assert(legs.reduce((sum, l) => sum + l.price * l.units * state.step, 0) <= 30.0);
  assert.deepEqual(legs.map(l => l.price), [0.02417, 0.02409, 0.02399]);
  assert.equal(legs[0].finished_at, ms('10:27'));
  assert.equal(legs[1].finished_at, ms('10:42'));
  assert.equal(legs[2].finished_at, ms('10:49'));
  assert(state.add_ons.every(l => l.placed_at < ms('11:45')));
  const priced = s.calls.filter(x => x.id === 'profile');
  assert.equal(priced.length, 3);
  assert(Math.max(...priced.map(e => e.at)) <= state.first.placed_at);
}

function report(s, name, mark, note) {
  const e = s.state().entry;
  const legs = [e.first, ...e.add_ons].filter(Boolean);
  const size = legs.reduce((sum, l) => sum + l.filled * e.step, 0);
  const average = legs.reduce((sum, l) => sum + l.price * l.filled * e.step, 0) / size;
  return {name, zone: {line: e.zone.line, far: e.zone.far, known: msk(e.zone.known_ms)},
    legs: legs.map(l => ({price: l.price, quantity: l.units * e.step, filled: l.filled * e.step,
      placed: msk(l.placed_at), simulatedFillObservation: msk(l.finished_at)})),
    mark, average, grossMarkReturnPercent: 100 * (mark / average - 1),
    publicReads: s.calls.length, closedHistoryReads: s.calls.filter(c=>c.id === 'history').length,
    profileReads: s.calls.filter(c => c.id === 'profile').length, undefinedAddOns: e.add_ons.filter(l => !l).length, note};
}

const real = workspace();
real.start(ms('09:00'));
historical(real, ms('09:00'), ms('12:55'));
const mark = Number(minutes.get(ms('12:54')).close);
real.observe(ms('12:55') + 1000, decimal(mark - tick), decimal(mark + tick));
checkLadder(real);
assert(real.view().rows.every(row => row.at(-1) === 'Filled'));
const persisted = JSON.stringify(real.state().entry);
real.open();
real.observe(ms('12:55') + 1000, decimal(mark - tick), decimal(mark + tick));
assert.equal(JSON.stringify(real.state().entry), persisted, 'Repeated quote and reopen cannot duplicate legs');
const realResult = report(real, 'S-USDT 15m recorded market', mark,
  'Public 15m candles and minute price ranges; synthetic executable quotes, not real exchange fills.');

const down = workspace();
down.start(ms('09:00'));
historical(down, ms('09:00'), ms('10:49'));
for (const [time, price] of [['11:00', 0.02378], ['11:15', 0.02368], ['11:30', 0.02355], ['11:45', 0.02350]]) {
  assert(price < down.state().entry.zone.line);
  down.observe(ms(time), decimal(price - tick), decimal(price + tick));
}
checkLadder(down);
assert(down.view().message.includes('-2.42%'));
const downResult = report(down, 'Sweep without reclaim', 0.02350,
  'Same recorded path until L3 observation; then a synthetic continuation below the line. No exits assumed.');

const upper = workspace();
const upperStart = ms('09:43') + 30_000;
upper.start(upperStart);
historical(upper, upperStart, ms('12:55'));
upper.observe(ms('12:55') + 1000, decimal(mark - tick), decimal(mark + tick));
const upperEntry = upper.state().entry;
assert.equal(upperEntry.zone.line, 0.02431);
const firstBreach = [...quarters.values()].find(c => c.time >= upperEntry.zone.known_ms
  && Number(c.low) < upperEntry.zone.far);
assert(firstBreach);
assert([...quarters.values()].filter(c => c.time >= firstBreach.time)
  .every(c => Number(c.close) <= upperEntry.zone.line));
assert.equal(upperEntry.add_ons[1], null, 'No invented price when the deeper half has no historical volume');
assert(upperEntry.first.finished_at && upperEntry.add_ons[0].finished_at);
const upperResult = report(upper, 'S-USDT upper zone, no closed reclaim', mark,
  'The other zone has no volume in the deepest two bands. Only one add-on is eligible.');

const zipSha256 = createHash('sha256').update(fs.readFileSync(zip)).digest('hex');
const result = {package: manifest.release_version, zipSha256, profile: 'candles from pivot anchor to confirmed zone',
  scenarios: [realResult, downResult, upperResult]};
fs.writeFileSync(output, JSON.stringify(result, null, 2) + '\n');
console.log(JSON.stringify(result, null, 2));
