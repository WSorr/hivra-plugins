'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
process.env.JACK_LIVE_WIRE = '1';
const {Venue, venueCode} = require('./mock-venue.cjs');

let wasmModule;
const STEP = 300_000;
const ANCHOR = Math.floor(1796190300000 / STEP) * STEP;

class ProductVenue extends Venue {
  constructor(buy, depthVolume) {
    super(ANCHOR, 'DOGE-USDT');
    this.buy = buy;
    this.depthVolume = depthVolume;
    this.profileFailure = false;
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
    if (frame === '1m') {
      assert(request.background && !request.auth);
      const start = +url.searchParams.get('startTime');
      const end = +url.searchParams.get('endTime');
      assert(end <= this.now - 15_000);
      this.calls.push({method:'GET',path:url.pathname,interval:frame,background:true});
      return venueCode(request,Array.from({length:(end-start)/60_000},(_,i) => ({
        time:start+i*60_000,open:0.062,high:0.062,low:0.062,close:0.062,volume:0,
      })));
    }
    assert.equal(frame, instrument === 'ETH-USDT' ? '15m' : '5m');
    const step = frame === '5m' ? STEP : 3 * STEP;
    const anchor = frame === '5m' ? ANCHOR : Math.floor(this.now / step) * step;
    const start = Number(url.searchParams.get('startTime'));
    const limit = Number(url.searchParams.get('limit'));
    const end = Number(url.searchParams.get('endTime'));
    assert.equal(end, start + step * limit);
    assert(end <= this.now);
    this.calls.push({method:'GET',path:url.pathname,interval:frame,background:!!request.background});
    if (!request.background && this.profileFailure) {
      return {id:request.id,outcome:'response',status:429,body:'{}'};
    }
    return venueCode(request, Array.from({length:limit}, (_,i) => {
      const time = start + i * step;
      const offset = (time - anchor) / step;
      let [open,high,low,close] = [0.063,0.0636,0.0624,0.063];
      if (instrument === 'DOGE-USDT' && this.lowerBuyZone) {
        if ([-118,-98,-78].includes(offset)) low = 0.057;
        if ([-108,-88,-68].includes(offset)) high = 0.0639;
      }
      if ([-58,-38,-18].includes(offset)) low = 0.06;
      if (instrument === 'DOGE-USDT' && this.depthVolume) {
        if (offset === -38) low = 0.0596;
        if (offset === -18) low = 0.05898;
      }
      if ([-48,-28,-8].includes(offset)) high = 0.0648;
      if (!this.buy && instrument === 'DOGE-USDT') {
        [open,high,low,close] = [0.1248-open,0.1248-low,0.1248-high,0.1248-close];
      }
      return {time,open,high,low,close,volume:10000};
    }));
  }
}

class PostStopVenue extends ProductVenue {
  constructor() {
    super(true,false);
    this.lowerBuyZone = true;
    this.dualSidePosition = true;
    this.linkMatches = false;
  }

  answer(request) {
    const reply = super.answer(request);
    if (request.method !== 'GET' || !new URL(request.url).pathname.endsWith('/trade/order')) return reply;
    const order = JSON.parse(reply.body).data?.order;
    if (!order?.closePosition || order.status !== 'FILLED') return reply;
    const {orderID, ...fill} = order;
    // BingX returns the filled child when queried by the original stop ID.
    const orderId = String(BigInt(orderID)+100n);
    const triggerOrderId = this.linkMatches ? orderID : String(BigInt(orderID)+1n);
    const body = JSON.stringify({code:0,data:{order:{...fill,orderId,triggerOrderId,
      reduceOnly:true,closePosition:''}}}).replace(/"(orderId|triggerOrderId)":"(\d+)"/g,'"$1":$2');
    return {...reply,body};
  }

  fireStop() {
    const stop = [...this.orders.values()].find(o=>o.closePosition);
    assert.equal(stop?.status,'NEW');
    assert(this.openQuantity>0);
    this.moveBook(+stop.stopPrice-0.00005,+stop.stopPrice-0.00003);
    assert.equal(stop.status,'FILLED');
    assert.equal(this.openQuantity,0);
    return stop;
  }

  linkStopWithResidualOrder() {
    assert(!this.linkMatches);
    this.linkMatches = true;
    this.residual = {symbol:this.symbol,orderID:'90100000000000000',type:'LIMIT',status:'NEW'};
    this.orders.set(this.residual.orderID,this.residual);
  }

  replaceResidualWithPosition() {
    assert.equal(this.residual.status,'NEW');
    this.residual.status = 'CANCELLED'; // The owner clears the remaining order.
    this.openQuantity = 12;
    this.openSide = 'SHORT';
  }
}

function workspace(venue, preferences = {}) {
  const wasm = new WebAssembly.Instance(wasmModule).exports;
  assert.equal(wasm.hivra_plugin_abi_version(), 2);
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
        if (url.searchParams.get('type') === 'STOP_MARKET') {
          assert.equal(url.searchParams.get('closePosition'),'true');
          assert.equal(url.searchParams.get('workingType'),'CONTRACT_PRICE');
          for (const key of ['clientOrderId','reduceOnly','takeProfit','stopLoss','timeInForce']) {
            assert(!url.searchParams.has(key));
          }
        } else {
          assert.equal(url.searchParams.get('type'),'LIMIT');
          assert.equal(url.searchParams.get('timeInForce'),'PostOnly');
          for (const key of ['stopLoss','takeProfit','reduceOnly','stopPrice','closePosition']) {
            assert(!url.searchParams.has(key));
          }
        }
      }
      const result = request.background ? venue.background(request) : venue.answer(request);
      output = call(request.continuation, {result});
    }
  }
  const confirm = (symbol = venue.symbol) => ({
    ...Object.fromEntries(view.fields.map(field => [field.id,field.value])),
    zone_timeframe:'5m',entry_margin:1,...preferences,symbol,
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

function proveSweep(buy, depthVolume = true, profileFailure = false) {
  const venue = new ProductVenue(buy,depthVolume);
  venue.dualSidePosition = !buy;
  venue.profileFailure = profileFailure;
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
  const prepriced = s.state().first_sweep.stage_one.hybrid.FrozenDepth?.selection.slots;
  if (depthVolume && !profileFailure) {
    assert(prepriced?.every(slot => slot.Limit?.price), JSON.stringify(prepriced));
  }
  venue.fill(id, Math.floor(Number(initial.origQty) / 2));
  s.run();
  assert.equal(initial.status,'PARTIALLYFILLED');
  assert.equal(venue.singleLimits.length,1,'Partial L1 fill must not activate either add-on');
  const stop = [...venue.orders.values()].find(o=>o.closePosition);
  assert(stop,'A confirmed partial fill is already protected');
  assert.equal(stop.side,buy?'SELL':'BUY');
  assert.equal(stop.positionSide,buy?'BOTH':'SHORT');
  assert.equal(+stop.origQty,+initial.executedQty);
  const plan = s.state().first_sweep.stage_one;
  const rawTrigger = plan.zone.far * (buy ? .999 : 1.001) * 100000;
  assert.equal(+stop.stopPrice, (buy ? Math.floor(rawTrigger) : Math.ceil(rawTrigger))/100000);
  assert.match(s.view().message,/partially filled/);
  if (buy) venue.moveBook(0.05988,0.05990);
  else venue.moveBook(0.06490,0.06492);
  assert.equal(initial.status,'FILLED');
  const calls = venue.calls.length;
  venue.mode = 'lost';
  s.run();
  venue.mode = 'normal';
  if (depthVolume && !profileFailure) {
    assert(!venue.calls.slice(calls).some(call=>call.path.endsWith('/quote/klines')));
    assert.equal(venue.singleLimits.length,3,'Both add-ons must post on the cycle that observes full L1 fill');
    assert.equal(venue.calls.slice(calls).filter(call=>call.path.endsWith('/quote/bookTicker')).length,1);
    const [l1,l2,l3] = venue.singleLimits.map(id=>venue.orders.get(id));
    assert([l2,l3].every(o=>o.side===l1.side && o.status==='NEW'));
    assert([l1,l2,l3].every(o=>o.positionSide===(buy?'BOTH':'SHORT')));
    assert(buy ? +l1.price>+l2.price && +l2.price>+l3.price : +l1.price<+l2.price && +l2.price<+l3.price);
    assert.deepEqual([l2,l3].map(o=>+o.price),prepriced.map(slot=>slot.Limit.price));
    assert([l1,l2,l3].reduce((sum,o)=>sum+o.price*o.origQty/300,0)<=1+1e-10);
    if (buy) venue.moveBook(+l3.price-0.00003,+l3.price-0.00001);
    else venue.moveBook(+l3.price+0.00001,+l3.price+0.00003);
    assert([l1,l2,l3].every(o=>o.status==='FILLED'));
    for(let i=0;i<6;i++) s.run();
    assert.equal(venue.singleLimits.length,3,'Lost placement receipts must not duplicate either add-on');
    console.log(JSON.stringify({direction:l1.side,prices:[l1,l2,l3].map(o=>+o.price),exchangeIds:[l1,l2,l3].map(o=>o.orderID)}));
  } else {
    assert.equal(venue.singleLimits.length,1);
    assert.match(s.view().details_title,/^Entry orders/);
    assert.match(s.view().details,/closed 1m sweep volume/);
  }
  const sent = venue.sent.length;
  const before = JSON.stringify([...venue.orders]);
  s.stop();
  s.advance('open');
  assert(s.view().actions.some(a=>a.id==='start_jack'));
  assert(s.view().fields.some(f=>f.id==='symbol'));
  s.start('DOGE-USDT', 'e');
  for (let i=0;i<3;i++) s.run();
  assert.match(s.view().message,/An earlier order still requires manual management/);
  assert.equal(venue.sent.length,sent,'Start on the same contract cannot adopt old exposure');
  s.start('ETH-USDT','c');
  assert.match(s.view().summary,/ETH-USDT/);
  assert.doesNotMatch(s.view().message,/DOGE-USDT|Earlier assignments/);
  assert.equal(venue.sent.length,sent);
  assert.equal(JSON.stringify([...venue.orders]),before);
  console.log('PASS',buy?'BUY':'SELL',depthVolume && !profileFailure
    ? 'full fill posts both frozen limits on one quote; no duplicates; switch leaves orders untouched'
    : 'L1 protected; fallback waits for closed sweep volume');
}

function proveAlreadyPassed() {
  const venue = new ProductVenue(true,true);
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s,()=>venue.sent.length===1,150);
  const [shallow,deep] = s.state().first_sweep.stage_one.hybrid.FrozenDepth.selection.slots
    .map(slot=>slot.Limit.price);
  const ask = (shallow + deep)/2;
  venue.moveBook(ask-0.00002,ask);
  s.run();
  assert.deepEqual(venue.singleLimits.map(id=>+venue.orders.get(id).price),[0.06,deep]);
  assert.match(s.view().details,/price reached the passive limit/);
  console.log('PASS already crossed add-on is skipped without repricing; sibling remains passive');
}

function provePendingLimitKeepsHistoryCurrent() {
  const venue = new ProductVenue(true,true);
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s,()=>venue.sent.length===1,150);
  const first = venue.orders.get(venue.sent[0]);
  const before = JSON.stringify(first);
  const calls = venue.calls.length;
  venue.now = ANCHOR+STEP+15_000;
  waitForCycles(s,()=>s.state().first_sweep.review.frames['5m'].calculation.last_open===ANCHOR,4);
  assert.equal(venue.calls.slice(calls).filter(c=>c.background && c.interval==='5m').length,1);
  assert.equal(venue.sent.length,1);
  assert.equal(JSON.stringify(first),before);

  const subsequentCalls = venue.calls.length;
  for(let i=0;i<4;i++) s.run();
  assert(!venue.calls.slice(subsequentCalls).some(c=>c.path.endsWith('/quote/klines')));
  console.log('PASS closed candle advances while the first limit rests; accepted order is unchanged');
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

function proveNextEntryAfterLinkedStop() {
  const venue = new PostStopVenue();
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s,()=>venue.singleLimits.length===1,150);
  const revision = s.state().assignment_revision;
  assert(revision>0);
  const first = venue.orders.get(venue.singleLimits[0]);
  assert.equal(+first.price,0.06);
  venue.fill(first.clientOrderId,+first.origQty);
  s.run();
  const stop = venue.fireStop();

  s.run();
  assert.equal(s.state().first_sweep.stage_one.zone_stop.order.status,'Open','An unrelated child cannot close the owned stop');
  venue.linkStopWithResidualOrder();
  s.run();
  const reconciled = s.state().first_sweep.stage_one.zone_stop.order;
  assert.equal(reconciled.status,'Filled','The original stop must reconcile through its filled child');
  assert.equal(reconciled.exchange_id,stop.orderID);
  assert.equal(venue.singleLimits.length,1,'An outstanding order must block a new setup');
  assert.equal(venue.residual.status,'NEW','Jack must not change an unrelated order');
  venue.replaceResidualWithPosition();
  for(let i=0;i<3;i++) s.run();
  assert.equal(venue.singleLimits.length,1,'An existing position must block a new setup');
  venue.openQuantity = 0;

  waitForCycles(s,()=>venue.singleLimits.length===2,12);
  const next = venue.orders.get(venue.singleLimits[1]);
  assert.deepEqual([next.status,next.side,+next.price,next.timeInForce],['NEW','BUY',0.057,'PostOnly']);
  assert.notEqual(next.orderID,first.orderID);
  assert.equal(s.state().assignment_revision,revision,'The next entry needs no Start or restart');
  assert.match(s.state().first_sweep.last_closed,/Stop loss filled/);
  for(let i=0;i<4;i++) s.run();
  assert.equal(venue.singleLimits.length,2,'Next entry must not be duplicated');
  assert(s.view().details.includes(next.orderID),'Show the accepted order ID to the owner');
  assert.equal(venue.residual.status,'CANCELLED');
  console.log('PASS next 5m limit accepted after linked SL fill and exchange clearance, without restart',
    JSON.stringify({stop:+stop.stopPrice,nextPrice:+next.price,nextOrderId:next.orderID}));
}

function loadWasm(modulePath) {
  wasmModule = new WebAssembly.Module(fs.readFileSync(modulePath));
  assert.deepEqual(WebAssembly.Module.imports(wasmModule), []);
}

module.exports = {ProductVenue, PostStopVenue, ANCHOR, STEP, loadWasm, workspace, waitForCycles};

if (require.main === module) {
  const modulePath = process.argv[2];
  assert(modulePath, 'Pass the module from the exact packaged ZIP');
  loadWasm(modulePath);
  proveSweep(true);
  proveSweep(false);
  proveSweep(true,false);
  proveSweep(true,true,true);
  proveAlreadyPassed();
  provePendingLimitKeepsHistoryCurrent();
  proveRestartAndSameContractClear();
  proveNextEntryAfterLinkedStop();
}
