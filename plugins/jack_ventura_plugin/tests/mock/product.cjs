'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
process.env.JACK_LIVE_WIRE = '1';
const {Venue, venueCode} = require('./mock-venue.cjs');

let wasmModule;
const STEP = 300_000;
const ANCHOR = Math.floor(1796190300000 / STEP) * STEP;
const sellTrade = [0.0604, 0.06075, 0.05755, 0.05980];
const reclaimTrade = [0.0598, 0.06055, 0.05898, 0.06030];

class ProductVenue extends Venue {
  constructor(buy, elevated) {
    super(ANCHOR, 'DOGE-USDT');
    this.buy = buy;
    this.elevated = elevated;
    this.contracts = ['DOGE-USDT', 'ETH-USDT'];
    this.bid = buy ? 0.06058 : 0.06420;
    this.ask = this.bid + 0.00002;
  }

  answer(request) {
    const url = new URL(request.url);
    if (!url.pathname.endsWith('/quote/klines')) return super.answer(request);
    assert.equal(request.method, 'GET');
    const instrument = url.searchParams.get('symbol');
    const frame = url.searchParams.get('interval');
    assert.equal(frame, instrument === 'ETH-USDT' ? '15m' : '5m');
    const step = frame === '5m' ? STEP : 3 * STEP;
    const anchor = frame === '5m' ? ANCHOR : Math.floor(this.now / step) * step;
    const start = Number(url.searchParams.get('startTime'));
    const limit = Number(url.searchParams.get('limit'));
    const end = Number(url.searchParams.get('endTime'));
    assert.equal(end, start + step * limit);
    assert(end <= this.now);
    this.calls.push({method:'GET',path:url.pathname,interval:frame});
    return venueCode(request, Array.from({length:limit}, (_,i) => {
      const time = start + i * step;
      const offset = (time - anchor) / step;
      let [open,high,low,close] = [0.063,0.0636,0.0624,0.063];
      let volume = 10000;
      if ([-58,-38,-18].includes(offset)) low = 0.06;
      if ([-48,-28,-8].includes(offset)) high = 0.0648;
      if (instrument === 'DOGE-USDT' && [0,1].includes(offset)) {
        [open,high,low,close] = offset === 0 ? sellTrade : reclaimTrade;
        if (!this.buy) [open,high,low,close] = [0.1248-open,0.1248-low,0.1248-high,0.1248-close];
        volume = this.elevated ? (offset === 0 ? 42000 : 18000) : 10000;
      }
      return {time,open,high,low,close,volume};
    }));
  }
}

function workspace(venue) {
  const wasm = new WebAssembly.Instance(wasmModule).exports;
  let state = null, context = null, view, execution = {};
  function call(action, more = {}) {
    const input = {
      api_version:2, schema_version:1, host_method:'workspace',
      plugin_id:'hivra.contract.jack-ventura.v1', action, observed_at_ms:venue.now,
      execution, state, context, ...more,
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
    try { return JSON.parse(Buffer.from(wasm.memory.buffer,out,size).toString()); }
    finally { wasm.hivra_dealloc_v1(out,size); }
  }
  function advance(action, more) {
    let output = call(action, more);
    for (let i=0;;i++) {
      assert(i<100);
      assert.equal(output.status,'executed',output.error_message);
      ({state,context,view} = output.result);
      if (!output.result.requests.length) return view;
      const [request] = output.result.requests;
      if (request.method !== 'GET') {
        assert.equal(action, 'jack_limit_cycle');
        assert.equal(request.method, 'POST');
        const url = new URL(request.url);
        assert(url.pathname.endsWith('/trade/order'));
        assert.equal(url.searchParams.get('type'),'LIMIT');
        assert.equal(url.searchParams.get('timeInForce'),'PostOnly');
        for (const key of ['stopLoss','takeProfit','reduceOnly','stopPrice']) assert(!url.searchParams.has(key));
      }
      const result = request.background ? venue.background(request) : venue.answer(request);
      output = call(request.continuation, {result});
    }
  }
  const confirm = (symbol = 'DOGE-USDT') => ({
    ...Object.fromEntries(view.fields.map(field => [field.id,field.value])),
    symbol,zone_timeframe:'5m',entry_margin:1,
  });
  const start = (symbol, generation = 'b') => {
    const settings = confirm(symbol);
    const next = {enabled:true,running:true,runner_generation:generation.repeat(64),scope:view.schedule};
    // VPS setup prepares the assignment in a separate process from the worker.
    advance('start_jack',{settings,execution:{...next,runner_generation:'a'.repeat(64),preparing_start:true}});
    execution = next;
    return advance('open');
  };
  return {
    call, advance, start, view:()=>view, state:()=>state, confirm,
    run(){ venue.now += 5000; return advance('jack_limit_cycle'); },
    stop(){ execution = {...execution,enabled:false,running:false,revoked:true}; return advance('open'); },
    processRestart(){ execution = {...execution,runner_generation:'f'.repeat(64)}; },
  };
}

function waitForCycles(s, predicate, limit) {
  for (let i=0; i<limit; i++) {
    if (predicate()) return;
    s.run();
  }
  assert(predicate(), JSON.stringify({message:s.view().message,details:s.view().details}));
}

function proveSweep(buy, elevated = true) {
  const venue = new ProductVenue(buy,elevated);
  const s = workspace(venue);
  let view = s.advance('open');
  assert.deepEqual(view.fields.map(f=>f.id),['symbol','zone_timeframe','entry_margin','detection_length','margin']);
  assert(view.fields.every(f=>!f.change_notice),'A fresh workspace has no previous assignment to warn about');
  assert.deepEqual(view.actions.map(a=>a.id),['start_jack']);
  assert.equal(venue.calls.length,0);
  for (const action of ['connect','entry_modes','start_first_sweep','observe','place_entry']) {
    assert.equal(s.call(action).status,'rejected',action);
  }
  assert.equal(s.call('start_jack',{settings:s.confirm()}).status,'rejected');
  s.start();
  assert(s.view().actions.some(a=>a.host==='workspace.stop'));
  assert.match(s.view().fields.find(f=>f.id==='symbol').change_notice,/DOGE-USDT.*manual management/);
  assert(s.view().fields.filter(f=>f.id!=='symbol').every(f=>!f.change_notice));
  venue.mode = 'lost';
  waitForCycles(s, () => venue.sent.length===1,150);
  const id = venue.sent[0];
  const initial = venue.orders.get(id);
  assert.equal(initial.side,buy?'BUY':'SELL');
  assert.equal(Number(initial.price),buy?0.06:0.0648);
  assert.equal(initial.status,'NEW');
  venue.mode = 'normal';
  for(let i=0;i<5;i++) { s.advance('open'); s.run(); }
  assert.equal(venue.sent.length,1);
  assert(s.view().details.includes(initial.orderID), 'Recovered exact exchange identity');
  if (buy) venue.moveBook(0.05895,0.05897);
  else venue.moveBook(0.06583,0.06585);
  assert.equal(initial.status,'FILLED');
  venue.now = ANCHOR + STEP + 20_000;
  for(let i=0;i<10;i++) s.run();
  assert.equal(venue.sent.length,1,'One closed breach with no reclaim must not send an add-on');
  assert.match(s.view().details,/closed reclaim/);
  if (buy) venue.moveBook(0.06029,0.06031);
  else venue.moveBook(0.06449,0.06451);
  venue.now = ANCHOR + 2 * STEP + 20_000;
  if (elevated) {
    waitForCycles(s, () => venue.sent.length===3,30);
    const [l1,l2,l3] = [...venue.orders.values()];
    assert([l2,l3].every(o=>o.side===l1.side && o.status==='NEW'));
    assert(buy ? +l1.price>+l2.price && +l2.price>+l3.price : +l1.price<+l2.price && +l2.price<+l3.price);
    assert([l2,l3].every(o=> buy ? +o.price>0.05755 : +o.price<0.1248-0.05755));
    assert([...venue.orders.values()].reduce((sum,o)=>sum+o.price*o.origQty/300,0)<=1+1e-10);
    if (buy) venue.moveBook(0.05760,0.05762);
    else venue.moveBook(0.06715,0.06717);
    assert([...venue.orders.values()].every(o=>o.status==='FILLED'));
    for(let i=0;i<6;i++) s.run();
    console.log(JSON.stringify({direction:l1.side,prices:[l1,l2,l3].map(o=>+o.price),exchangeIds:[l1,l2,l3].map(o=>o.orderID)}));
  } else {
    waitForCycles(s,()=>s.view().details.includes('Sweep volume did not qualify'),30);
    assert.equal(venue.sent.length,1);
    assert.match(s.view().details_title,/^Entry orders/);
    assert.match(s.view().details,/Hybrid add-ons skipped/);
    assert.doesNotMatch(s.view().message,/Hybrid add-ons skipped/);
  }
  const sent = venue.sent.length;
  const before = JSON.stringify([...venue.orders]);
  s.stop();
  s.advance('open');
  assert(s.view().actions.some(a=>a.id==='start_jack'));
  assert(s.view().fields.some(f=>f.id==='symbol'));
  s.start('DOGE-USDT', 'e');
  for (let i=0;i<3;i++) s.run();
  assert.match(s.view().message,/A position remains open on this contract/);
  assert.equal(venue.sent.length,sent,'Start on the same contract cannot adopt old exposure');
  s.start('ETH-USDT','c');
  assert.match(s.view().summary,/ETH-USDT/);
  assert.doesNotMatch(s.view().message,/DOGE-USDT|Earlier assignments/);
  assert.equal(venue.sent.length,sent);
  assert.equal(JSON.stringify([...venue.orders]),before);
  console.log('PASS',buy?'BUY':'SELL',elevated?'three passive orders and switch':'L1 only without elevated volume');
}

function proveRestartAndSameContractClear() {
  const venue = new ProductVenue(true,true);
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s,()=>venue.sent.length===1,150);
  const first = venue.orders.get(venue.sent[0]);
  const firstBefore = JSON.stringify(first);
  s.processRestart();
  for(let i=0;i<5;i++) s.run();
  assert.equal(venue.sent.length,1);
  assert.equal(JSON.stringify(first),firstBefore);
  assert.match(s.view().message,/remain manual/);

  s.start('DOGE-USDT','f');
  s.run();
  assert.match(s.view().message,/earlier order still requires manual management/i);
  assert.equal(venue.sent.length,1);
  // An owner action at the exchange, never a request sent by Jack.
  first.status = 'CANCELLED';
  const cleared = JSON.stringify(first);
  waitForCycles(s,()=>venue.sent.length===2,150);
  assert.notEqual(venue.sent[1],venue.sent[0]);
  assert.equal(JSON.stringify(first),cleared);
  console.log('PASS process restart preserves the old order; a fresh Start can trade the same contract after clearance');
}

module.exports = {ProductVenue, ANCHOR, STEP};

if (require.main === module) {
  const modulePath = process.argv[2];
  assert(modulePath, 'Pass the module from the exact packaged ZIP');
  wasmModule = new WebAssembly.Module(fs.readFileSync(modulePath));
  assert.deepEqual(WebAssembly.Module.imports(wasmModule), []);
  proveSweep(true);
  proveSweep(false);
  proveSweep(true,false);
  proveRestartAndSameContractClear();
}
