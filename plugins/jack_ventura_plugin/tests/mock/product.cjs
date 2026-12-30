'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
process.env.JACK_LIVE_WIRE = '1';
const {Venue, venueCode} = require('./mock-venue.cjs');

let wasmModule;
const STEP = 300_000;
const ANCHOR = Math.floor(1796190300000 / STEP) * STEP;
const LONG_ENTRY_PRICES = [0.06000, 0.05952, 0.05888];
const SHORT_ENTRY_PRICES = [0.06480, 0.06528, 0.06592];

// Account-wide BingX inventory, including fields outside the strategy's scope.
function otherOrders(count) {
  const symbols = ['BTC-USDT', 'BNB-USDT', 'SOL-USDT', 'AVAX-USDT', 'ZIL-USDT'];
  return Array.from({length: count}, (_, i) => ({
    symbol: symbols[i % symbols.length], orderId: String(8000000000000000000n + BigInt(i)),
    clientOrderId: 'manual-limit-' + i, status: 'NEW', type: 'LIMIT', side: 'BUY',
    positionSide: 'LONG', price: '12.34500000', origQty: '100.00000000',
    executedQty: '0.00000000', avgPrice: '0.00000000', cumQuote: '0.00000000',
    timeInForce: 'GTC', stopPrice: '0.00000000', reduceOnly: false, closePosition: false,
    time: ANCHOR - i, updateTime: ANCHOR, workingType: 'MARK_PRICE', postOnly: false,
    leverage: '10', marginType: 'ISOLATED', profit: '0.00000000', commission: '0.00000000',
    stopLoss: '', takeProfit: '', triggerOrderId: '', positionID: '', orderType: 'LIMIT',
    trailingStopRate: '0.00000000', trailingStopDistance: '0.00000000', activationPrice: '0.00000000',
    guaranteedStop: false, priceRate: '0.00000000', priceProtect: false, onlyOnePosition: false,
    orderIdStr: String(8000000000000000000n + BigInt(i)), currency: 'USDT', fee: '0.00000000',
    isTrigger: false, stopGuaranteed: false, triggerOrderType: '',
  }));
}

class ProductVenue extends Venue {
  constructor(buy, depthVolume) {
    super(ANCHOR, 'DOGE-USDT');
    this.buy = buy;
    this.depthVolume = depthVolume;
    this.profileFailure = false;
    this.contracts = ['DOGE-USDT', 'ETH-USDT'];
    this.otherOrders = otherOrders(20);
    this.bid = buy ? 0.06058 : 0.06420;
    this.ask = this.bid + 0.00002;
  }

  get orderWrites() {
    return this.calls.filter(call => call.method === 'POST' && call.path.endsWith('/trade/order'));
  }

  get takeWrites() {
    return this.orderWrites.filter(call => call.orderType === 'TAKE_PROFIT_MARKET');
  }

  fillFirst() {
    if (this.buy) this.moveBook(0.05988, 0.05990);
    else this.moveBook(0.06490, 0.06492);
  }

  fillAddOns() {
    if (this.buy) this.moveBook(0.05885, 0.05887);
    else this.moveBook(0.06593, 0.06595);
    return this.openQuantity;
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
    const anchor = frame === '5m' ? this.anchor : Math.floor(this.now / step) * step;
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
        if ([-108,-88,-68].includes(offset)) high = this.outerOppositeLine;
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
  constructor(buy = true, withTakeZone = false) {
    super(buy,true);
    this.lowerBuyZone = true;
    this.outerOppositeLine = withTakeZone ? 0.0700 : 0.0639;
    this.dualSidePosition = true;
    this.linkMatches = false;
  }

  fillFirstPartially() {
    const first = this.orders.get(this.singleLimits[0]);
    this.fill(first.clientOrderId, this.buy ? 833 : 771);
  }

  answer(request) {
    const reply = super.answer(request);
    const url = new URL(request.url);
    if (url.pathname.endsWith('/user/positions') && this.openQuantity) {
      const rows = JSON.parse(reply.body).data;
      const filled = this.singleLimits.map(id => this.orders.get(id)).filter(o => +o.executedQty);
      const volume = filled.reduce((sum,o) => sum + +o.executedQty,0);
      if (volume) for (const row of rows) {
        row.avgPrice = String(filled.reduce((sum,o) => sum + o.executedQty * o.avgPrice,0) / volume);
      }
      return venueCode(request,rows);
    }
    if (!url.pathname.endsWith('/trade/order')) return reply;
    if (request.method === 'POST' && this.loseTakeReply && url.searchParams.get('type') === 'TAKE_PROFIT_MARKET') {
      return {id:request.id,outcome:'unknown'};
    }
    if (request.method !== 'GET') return reply;
    const order = JSON.parse(reply.body).data?.order;
    if (!order?.closePosition || order.status !== 'FILLED') return reply;
    const {orderID, ...fill} = order;
    // Exercise a linked closing fill when queried by the original conditional ID.
    const orderId = String(BigInt(orderID)+100n);
    const triggerOrderId = this.linkMatches ? orderID : String(BigInt(orderID)+1n);
    const body = JSON.stringify({code:0,data:{order:{...fill,orderId,triggerOrderId,
      reduceOnly:true,closePosition:''}}}).replace(/"(orderId|triggerOrderId)":"(\d+)"/g,'"$1":$2');
    return {...reply,body};
  }

  fireClose(type) {
    const order = [...this.orders.values()].find(o=>o.type===type);
    assert.equal(order?.status,'NEW');
    assert(this.openQuantity>0);
    const take = type === 'TAKE_PROFIT_MARKET';
    const line = this.buy ? (take ? 6480 : 5833) : (take ? 6000 : 6648);
    const before = line + (this.buy === take ? -1 : 1);
    const bid = (line - 2) / 100000;
    const ask = (line + 2) / 100000;
    const quantity = this.openQuantity;
    // Both trades use the same book. The tape is fixed independently of stopPrice.
    this.moveBook(bid, ask, before / 100000);
    assert.equal(order.status, 'NEW', 'The trade one tick before the trigger must leave the order working');
    assert.equal(this.openQuantity, quantity);
    this.moveBook(bid, ask, line / 100000);
    assert.equal(order.status, 'FILLED', 'The trade at the expected trigger must fill the order');
    assert.equal(this.openQuantity,0);
    return order;
  }

  clearClosingOrder(type) {
    const order = [...this.orders.values()].find(o=>o.type===type);
    assert.equal(order?.status,'NEW');
    order.status = 'CANCELLED'; // The owner clears the remaining conditional order.
  }

  amendShortStop(price) {
    const stop = [...this.orders.values()].find(order => order.type === 'STOP_MARKET');
    assert.equal(stop?.status, 'NEW');
    assert.equal(this.openSide, 'SHORT');
    assert(this.openQuantity > 0 && price > this.ask);
    stop.stopPrice = price.toFixed(5);
    stop.updateTime = this.now;
    return stop;
  }

  placeManualShortExit(price, quantity = this.openQuantity) {
    assert.equal(this.openSide, 'SHORT');
    assert(quantity > 0 && quantity <= this.openQuantity && price < this.ask);
    const id = String(91000000000000000n + BigInt(this.orders.size));
    const order = {
      symbol: this.symbol, orderID: id, clientOrderId: `owner-exit-${id}`,
      type: 'LIMIT', side: 'BUY', positionSide: 'SHORT', price: price.toFixed(5),
      timeInForce: 'PostOnly', reduceOnly: true, closePosition: false, status: 'NEW',
      origQty: String(quantity), executedQty: '0', avgPrice: '0',
    };
    assert(!this.orders.has(order.clientOrderId));
    this.orders.set(order.clientOrderId, order);
    return order;
  }

  approachNextSetup() {
    if (this.buy) this.moveBook(0.05828, 0.05830);
    else this.moveBook(0.06650, 0.06652);
  }

  linkCloseWithResidualOrder() {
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

class PartialProfileVenue extends ProductVenue {
  constructor(deepSweep) {
    super(false, true);
    this.dualSidePosition = true;
    this.deepSweep = deepSweep;
  }

  answer(request) {
    const url = new URL(request.url);
    const frame = url.searchParams.get('interval');
    const reply = super.answer(request);
    if (frame === '5m') {
      const {data: bars} = JSON.parse(reply.body);
      for (const bar of bars) {
        if (bar.time === ANCHOR - 18 * STEP) bar.volume = 0;
      }
      return venueCode(request, bars);
    }
    if (frame === '1m') {
      const {data: bars} = JSON.parse(reply.body);
      return venueCode(request, bars.map(bar => ({
        ...bar, open: 0.0649, close: 0.0649, low: 0.0649,
        high: this.deepSweep ? 0.06615 : 0.06540, volume: 10000,
      })));
    }
    return reply;
  }
}

function workspace(venue, preferences = {}, {
  legacyAccess = false, pluginId = 'hivra.contract.jack-ventura.v1',
} = {}) {
  const wasm = new WebAssembly.Instance(wasmModule).exports;
  assert.equal(wasm.hivra_plugin_abi_version(), 2);
  let state = null, context = null, view, execution = {};
  let invocation = 0;
  function call(action, more = {}) {
    const input = {
      api_version:2, schema_version:1, host_method:'workspace',
      plugin_id:pluginId, action, observed_at_ms:venue.now,
      state, context, ...more,
      execution:{...(more.execution ?? execution), invocation_id:invocation.toString(16).padStart(64,'0')},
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
    invocation++;
    let output = call(action, more);
    for (let i=0;;i++) {
      assert(i<100);
      assert.equal(output.status,'executed',output.error_message);
      ({state,context,view} = output.result);
      if (!output.result.requests.length) return view;
      const [request] = output.result.requests;
      if (request.method !== 'GET') {
        assert.equal(action, execution.scope.action);
        const url = new URL(request.url);
        assert(url.pathname.endsWith('/trade/order'));
        assert(!venue.otherOrders?.some(order => order.orderId === url.searchParams.get('orderId')));
        if (request.method === 'DELETE') {
          assert.match(url.searchParams.get('orderId'), /^\d+$/);
          assert(!url.searchParams.has('clientOrderId'));
          assert(execution.scope.access.network.some(rule => rule.methods.includes('DELETE')));
        } else if (['STOP_MARKET','TAKE_PROFIT_MARKET'].includes(url.searchParams.get('type'))) {
          assert.equal(request.method, 'POST');
          assert.equal(url.searchParams.get('closePosition'),'true');
          assert.equal(url.searchParams.get('workingType'),'CONTRACT_PRICE');
          for (const key of ['clientOrderId','reduceOnly','takeProfit','stopLoss','timeInForce']) {
            assert(!url.searchParams.has(key));
          }
        } else {
          assert.equal(request.method, 'POST');
          assert.equal(url.searchParams.get('type'),'LIMIT');
          assert.equal(url.searchParams.get('timeInForce'),'PostOnly');
          for (const key of ['stopLoss','takeProfit','reduceOnly','stopPrice','closePosition']) {
            assert(!url.searchParams.has(key));
          }
        }
      }
      let result = request.background ? venue.background(request) : venue.answer(request);
      if (result.body && Buffer.byteLength(result.body) > (request.max_response_bytes ?? 24 * 1024)) {
        result = {id: request.id, outcome: 'unknown', error: 'transport_unavailable'};
      }
      output = call(request.continuation, {result});
    }
  }
  const confirm = (symbol = venue.symbol) => ({
    ...Object.fromEntries(view.fields.map(field => [field.id,field.value])),
    zone_timeframe:'5m',entry_margin:1,...preferences,symbol,
  });
  const start = symbol => {
    const settings = confirm(symbol);
    const scope = structuredClone(view.schedule);
    if (legacyAccess) {
      for (const rule of scope.access.network) rule.methods = rule.methods.filter(method => method !== 'DELETE');
    }
    const startAction = view.actions.find(action => action.host === 'workspace.start')?.id;
    assert(startAction);
    const next = {
      enabled:true, running:true, continuing:true,
      scope:{...scope, start_action:startAction},
    };
    advance(startAction,{settings,execution:{...next,continuing:false,preparing_start:true}});
    execution = next;
    return advance('open');
  };
  return {
    call, advance, start, view:()=>view, state:()=>state, confirm,
    run(){
      venue.now += 5000;
      const result = advance(view.schedule.action);
      delete execution.reconcile;
      return result;
    },
    stop(){ execution = {...execution,enabled:false,running:false,revoked:true,continuing:false}; return advance('open'); },
    processRestart(continuing = true) {
      execution = {...execution, continuing, reconcile:true};
      venue.backgroundSlot = null;
    },
  };
}

function waitForCycles(s, predicate, limit) {
  for (let i=0; i<limit; i++) {
    if (predicate()) return;
    s.run();
  }
  assert(predicate(), JSON.stringify({message:s.view().message,details:s.view().details}));
}

function proveMissingFarBand(deepSweep, movedStop = false) {
  const venue = new PartialProfileVenue(deepSweep);
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s, () => venue.singleLimits.length === 1, 150);
  venue.fillFirst();
  s.run();
  assert.deepEqual(venue.singleLimits.map(id => +venue.orders.get(id).price), [0.06480, 0.06528]);
  assert(!venue.calls.some(call => call.interval === '1m'), 'The confirmed near entry need not wait for sweep data');
  const near = venue.orders.get(venue.singleLimits[1]);
  const first = venue.orders.get(venue.singleLimits[0]);
  assert.match(s.view().details, /Add-on 3 · Waiting for sweep volume/);

  if (movedStop) {
    const stop = [...venue.orders.values()].find(order => order.type === 'STOP_MARKET');
    const original = +stop.stopPrice;
    const writes = venue.orderWrites.length;
    stop.stopPrice = '0.06500';
    stop.closePosition = false;
    venue.now += 120_000;
    for (let cycle = 0; cycle < 6; cycle++) s.run();
    assert.equal(venue.orderWrites.length, writes);
    assert.match(s.view().details, /SL verification blocked/);
    assert(s.view().details.includes(`expected ${original.toFixed(8)}, BingX reports 0.06500000`));
    assert(!s.view().details.includes('SL working at'));
    console.log('PASS an amended quantity-only stop still blocks writes');
    return;
  }

  venue.moveBook(0.06531, 0.06533);
  assert.equal(near.status, 'FILLED');
  if (deepSweep) {
    waitForCycles(s, () => venue.singleLimits.length === 3, 30);
    const far = venue.orders.get(venue.singleLimits[2]);
    assert.equal(+far.price, 0.06592);
    assert.equal(far.positionSide, 'SHORT');
    const slotCap = (300 - first.price * first.origQty) / 2;
    assert(near.price * near.origQty <= slotCap && far.price * far.origQty <= slotCap);
    for (let cycle = 0; cycle < 4; cycle++) s.run();
    assert.equal(venue.singleLimits.length, 3, 'The independently recovered far slot is posted once');
  } else {
    venue.now += 3_720_000;
    waitForCycles(s, () => /Add-on 3 · No estimated volume in this pair/.test(s.view().details), 12);
    assert.equal(venue.singleLimits.length, 2, 'Near-only volume cannot create a far order');
  }
  assert.equal(+near.price, 0.06528, 'The original near price remains fixed');
  console.log(`PASS a near-only pre-entry profile ${deepSweep ? 'recovers the far limit from deep closed candles' : 'leaves the far slot empty without deep closed volume'}`);
}

function proveSweep(buy, depthVolume = true, profileFailure = false) {
  const venue = new ProductVenue(buy,depthVolume);
  venue.dualSidePosition = !buy;
  venue.profileFailure = profileFailure;
  const s = workspace(venue);
  let view = s.advance('open');
  assert.deepEqual(view.fields.map(f=>f.id),['symbol','zone_timeframe','entry_margin','zone_stop_percent','detection_length','margin']);
  assert.deepEqual(view.fields.find(f=>f.id==='zone_stop_percent'), {
    id:'zone_stop_percent', label:'Stop loss beyond zone (%)', type:'number', value:0.1,
  });
  assert(view.fields.every(f=>!f.change_notice),'A fresh workspace has no previous assignment to warn about');
  assert.deepEqual(view.actions.map(a=>a.id),['start_jack']);
  assert.match(view.schedule.description,/whole-position take profit at the nearest confirmed untouched opposite liquidity line/);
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
  venue.fill(id, Math.floor(Number(initial.origQty) / 2));
  s.run();
  assert.equal(initial.status,'PARTIALLYFILLED');
  assert.equal(venue.singleLimits.length,1,'Partial L1 fill must not activate either add-on');
  const stop = [...venue.orders.values()].find(o=>o.closePosition);
  assert(stop,'A confirmed partial fill is already protected');
  assert.equal(stop.side,buy?'SELL':'BUY');
  assert.equal(stop.positionSide,buy?'BOTH':'SHORT');
  assert.equal(+stop.origQty,+initial.executedQty);
  assert.equal(+stop.stopPrice, buy ? (depthVolume ? 0.05833 : 0.05891) : 0.06647);
  assert.match(s.view().message,/partially filled/);
  venue.fillFirst();
  assert.equal(initial.status,'FILLED');
  const calls = venue.calls.length;
  venue.mode = 'lost';
  s.run();
  venue.mode = 'normal';
  if (depthVolume && !profileFailure) {
    assert(!venue.calls.slice(calls).some(call=>call.path.endsWith('/quote/klines')));
    assert.equal(venue.singleLimits.length,3,'Both add-ons must post on the cycle that observes full L1 fill');
    const newCalls = venue.calls.slice(calls);
    const lastAddOn = newCalls.findLastIndex(call => call.method === 'POST' && call.orderType === 'LIMIT');
    const entryCalls = newCalls.slice(0, lastAddOn + 1);
    assert.equal(entryCalls.filter(call=>call.path.endsWith('/quote/bookTicker')).length,1);
    const [l1,l2,l3] = venue.singleLimits.map(id=>venue.orders.get(id));
    assert([l2,l3].every(o=>o.side===l1.side && o.status==='NEW'));
    assert([l1,l2,l3].every(o=>o.positionSide===(buy?'BOTH':'SHORT')));
    assert.deepEqual([l1,l2,l3].map(o=>+o.price), buy ? LONG_ENTRY_PRICES : SHORT_ENTRY_PRICES);
    assert([l1,l2,l3].reduce((sum,o)=>sum+o.price*o.origQty/300,0)<=1+1e-10);
    venue.fillAddOns();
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
  s.start('DOGE-USDT');
  for (let i=0;i<3;i++) s.run();
  assert.match(s.view().message,/An earlier order still requires manual management/);
  assert.equal(venue.sent.length,sent,'Start on the same contract cannot adopt old exposure');
  s.start('ETH-USDT');
  assert.match(s.view().summary,/ETH-USDT/);
  assert.doesNotMatch(s.view().message,/DOGE-USDT|Earlier assignments/);
  assert.equal(venue.sent.length,sent);
  assert.equal(JSON.stringify([...venue.orders]),before);
  console.log('PASS',buy?'BUY':'SELL',depthVolume && !profileFailure
    ? 'full fill posts both frozen limits on one quote; no duplicates; switch leaves orders untouched'
    : 'L1 protected; fallback waits for closed sweep volume');
}

function proveCrossedAddOnWaits(buy) {
  const venue = new ProductVenue(buy,true);
  const [first, near, far] = buy ? LONG_ENTRY_PRICES : SHORT_ENTRY_PRICES;
  const s = workspace(venue);
  s.advance('open');
  s.start();
  const limits = () => venue.singleLimits.map(id => +venue.orders.get(id).price);
  waitForCycles(s, () => limits().length === 1, 150);
  if (buy) venue.moveBook(0.05950, 0.05952);
  else venue.moveBook(0.06528, 0.06530);
  s.run();
  assert.deepEqual(limits(), [first, far], 'An equal bid or ask must withhold only the crossed add-on');
  const waitingDetails = s.view().details;
  s.run();
  assert.deepEqual(limits(), [first, far], 'The crossed add-on must not be sent on an unchanged book');
  if (buy) venue.moveBook(0.05978, 0.05980);
  else venue.moveBook(0.06500, 0.06502);
  s.run();
  assert.deepEqual(limits(), [first, far, near], 'The crossed add-on must rest at its original price after the retreat');
  assert.match(waitingDetails, /Waiting for a passive quote at the frozen add-on price/);
  for (let i=0; i<3; i++) s.run();
  assert.deepEqual(limits(), [first, far, near]);
  console.log('PASS', buy ? 'BUY' : 'SELL', 'crossed add-on waits for a passive quote without delaying its sibling');
}

function proveDeferredAddOnsEndOnStop() {
  const venue = new PostStopVenue(false,true);
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s, () => venue.singleLimits.length === 1, 150);
  const first = venue.orders.get(venue.singleLimits[0]);
  venue.moveBook(0.06593, 0.06595);
  s.run();
  assert.equal(first.status, 'FILLED');
  assert.equal(venue.singleLimits.length, 1, 'Neither limit is passive while the book is through both prices');
  assert.equal(venue.takeWrites.length, 1, 'Waiting add-ons must not delay TP');

  venue.fireClose('STOP_MARKET');
  venue.moveBook(0.06500, 0.06502);
  for (let i=0; i<3; i++) s.run();
  assert.equal(venue.singleLimits.length, 1, 'A retreat after the stop must place neither add-on');
  venue.linkCloseWithResidualOrder();
  venue.residual.status = 'CANCELLED';
  const take = [...venue.orders.values()].find(order => order.type === 'TAKE_PROFIT_MARKET');
  waitForCycles(s, () => !s.state().first_sweep.stage_one, 8);
  assert.equal(take.status, 'CANCELLED');
  venue.approachNextSetup();
  waitForCycles(s, () => venue.singleLimits.length === 2, 15);
  const next = venue.orders.get(venue.singleLimits[1]);
  assert.equal(+next.price, 0.06780, 'The next limit must belong to the next setup');
  assert(s.view().details.includes(next.orderID));
  assert.match(s.view().details, /Stop loss filled/);
  for (const [number, price] of [[2, '0.06528000'], [3, '0.06592000']]) {
    const outcome = s.view().details.split('\n').find(line => line.includes(`Previous add-on ${number} at ${price}`));
    assert.match(outcome ?? '', /Not sent.*waiting for a passive quote.*stop executed/i);
  }
  console.log('PASS SL clears both deferred add-ons and their reasons stay visible after the next entry');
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
  const atRestart = venue.calls.length;
  s.processRestart();
  for(let i=0;i<5;i++) s.run();
  assert.equal(venue.sent.length,1);
  assert.equal(JSON.stringify(first),firstBefore);
  assert.doesNotMatch(s.view().message,/remain manual/);
  assert(venue.calls.slice(atRestart).some(call => call.path.endsWith('/trade/order') && call.orderId === first.orderID));
  const reads = venue.calls.length;
  s.processRestart(false);
  s.run();
  assert.equal(venue.calls.length,reads);
  assert.match(s.view().message,/saved Start could not be confirmed/);

  s.start('DOGE-USDT');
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

function proveNextEntryAfterLinkedClose(take = false, buy = true) {
  const venue = new PostStopVenue(buy, take);
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s,()=>venue.singleLimits.length===1,150);
  const revision = s.state().assignment_revision;
  assert(revision>0);
  const first = venue.orders.get(venue.singleLimits[0]);
  assert.equal(+first.price,buy ? 0.06 : 0.0648);
  venue.fillFirstPartially();
  s.run();
  assert.equal(first.status, 'PARTIALLYFILLED');
  assert.equal(venue.singleLimits.length, 1, 'A partial fill only arms protection');
  const protection = [...venue.orders.values()].find(order => order.closePosition);
  assert.equal(protection?.status, 'NEW');
  assert.equal(protection.origQty, first.executedQty);
  assert.deepEqual(venue.orderWrites.map(call => call.orderType), ['LIMIT', 'STOP_MARKET'],
    'The first partial fill arms only the SL');

  venue.fillFirst();
  s.run();
  assert.equal(first.status, 'FILLED');
  const entries = venue.singleLimits.map(id => venue.orders.get(id));
  assert.equal(entries.length, 3, 'A confirmed full fill places both eligible add-ons');
  assert(entries.slice(1).every(order => order.status === 'NEW' && order.timeInForce === 'PostOnly'));
  assert.deepEqual(entries.map(order => +order.price), buy ? LONG_ENTRY_PRICES : SHORT_ENTRY_PRICES);

  const type = take ? 'TAKE_PROFIT_MARKET' : 'STOP_MARKET';
  let target;
  if (take) {
    waitForCycles(s, () => venue.takeWrites.length > 0, 6);
    // The tape contains a second untouched level at 0.07000 for longs and 0.05480 for shorts.
    const expected = buy ? 0.06480 : 0.06000;
    assert.deepEqual(venue.takeWrites.map(call => +call.trigger), [expected],
      'Use the nearest untouched opposite line');
    target = [...venue.orders.values()].find(order => order.type === type);
    assert(target, 'The venue must accept the requested TP');
    assert.equal(target.side, buy ? 'SELL' : 'BUY');
    assert.equal(target.positionSide, buy ? 'LONG' : 'SHORT');
    assert.equal(target.origQty, first.origQty);
    assert.match(s.view().details,/TP working.*5m opposite zone/);
    assert(s.view().details.includes(target.orderID));
  }

  const position = venue.fillAddOns();
  assert(entries.every(order => order.status === 'FILLED'));
  const filled = entries.reduce((sum, order) => sum + Number(order.executedQty), 0);
  assert(position > Number(first.executedQty), 'Add-ons must increase the open position');
  assert.equal(position, filled);
  waitForCycles(
    s,
    () => entries.every(order => s.view().details.split('\n').some(line =>
      line.includes(order.orderID) && line.includes(`${order.executedQty} filled`))),
    6,
  );
  if (!take) {
    assert.equal(venue.takeWrites.length, 0, 'A touched opposite zone must not trigger a write');
  }
  const writes = take ? 5 : 4;
  assert.equal(venue.orderWrites.length, writes, 'Reconciliation preserves the original closing orders and entries');

  const closed = venue.fireClose(type);
  assert.equal(closed.orderID, (take ? target : protection).orderID);
  assert.equal(Number(closed.executedQty), position, 'The same trigger closes the whole filled position');
  assert(+closed.executedQty > +closed.origQty, 'The trigger covers fills made after submission');
  s.run();
  assert.match(s.view().message, /receipt does not match the owned position and trigger/,
    'The workspace must reject an unrelated closing receipt');
  assert.equal(venue.orderWrites.length, writes, 'An unverified closing fill blocks the next entry');
  venue.linkCloseWithResidualOrder();
  const beforeLookup = venue.calls.length;
  s.run();
  assert(venue.calls.slice(beforeLookup).some(call => call.method === 'GET' && call.orderId === closed.orderID));
  assert(s.view().details.includes(`${take ? 'TP' : 'SL'} executed quantity ${position}`),
    'The workspace must confirm the full exit through the correctly linked receipt');
  assert.equal(venue.orderWrites.length, writes, 'An outstanding order must block a new setup');
  assert.equal(venue.residual.status,'NEW','Jack must not change an unrelated order');
  venue.replaceResidualWithPosition();
  for(let i=0;i<3;i++) s.run();
  assert.equal(venue.orderWrites.length, writes, 'An existing position must block a new setup');
  venue.openQuantity = 0;
  if (take) {
    waitForCycles(s, () => protection.status === 'CANCELLED', 6);
    assert.equal(venue.orderWrites.length, writes, 'Jack clears the previous SL before a new entry');
    assert.deepEqual(venue.calls.filter(call => call.method === 'DELETE').map(call => call.orderId),
      [protection.orderID]);
    venue.approachNextSetup();
  }

  s.run();
  assert.match(s.view().details,take ? /Take profit filled/ : /Stop loss filled/);
  assert.equal(venue.orderWrites.length, writes);
  waitForCycles(s,()=>venue.singleLimits.length===4,12);
  const next = venue.orders.get(venue.singleLimits[3]);
  assert.deepEqual([next.status,next.side,+next.price,next.timeInForce],
    ['NEW',buy ? 'BUY' : 'SELL',buy ? 0.057 : 0.0678,'PostOnly']);
  assert.notEqual(next.orderID,first.orderID);
  assert.equal(s.state().assignment_revision,revision,'The next entry needs no Start or restart');
  for(let i=0;i<4;i++) s.run();
  assert.equal(venue.orderWrites.length, writes + 1, 'Next entry must not be duplicated');
  assert(s.view().details.includes(next.orderID),'Show the accepted order ID to the owner');
  assert.equal(venue.residual.status,'CANCELLED');
  console.log('PASS linked closing order covers L1 and both add-ons; one next 5m limit follows clearance',
    JSON.stringify({type,buy,closedQuantity:position,trigger:+closed.stopPrice,nextPrice:+next.price,nextOrderId:next.orderID}));
}

function proveProfitStop({buy, takeExit, lateFill = false, firstAdd = false, ownerTake = false, replace = false}) {
  const venue = new PostStopVenue(buy, true);
  const s = workspace(venue);
  s.advance('open');
  s.start();
  const revision = s.state().assignment_revision;
  waitForCycles(s, () => venue.singleLimits.length === 1, 150);
  if (ownerTake) {
    // Place a separate TP on BingX immediately after both add-ons were accepted.
    const answer = venue.answer.bind(venue);
    venue.answer = request => {
      const result = answer(request);
      if (venue.singleLimits.length === 3) {
        venue.answer = answer;
        venue.order({type:'TAKE_PROFIT_MARKET',side:buy?'SELL':'BUY',
          positionSide:buy?'LONG':'SHORT',stopPrice:buy?'0.06400':'0.06100',
          workingType:'CONTRACT_PRICE',closePosition:'true',quantity:String(venue.openQuantity)});
      }
      return result;
    };
  }
  venue.fillFirst();
  waitForCycles(s, () => venue.singleLimits.length === 3 && (ownerTake || venue.takeWrites.length === 1), 12);
  const [first, near, far] = venue.singleLimits.map(id => venue.orders.get(id));
  let stop = [...venue.orders.values()].find(o => o.type === 'STOP_MARKET');
  const take = [...venue.orders.values()].find(o => o.type === 'TAKE_PROFIT_MARKET');
  if (firstAdd) venue.fill(near.clientOrderId, +near.origQty);
  venue.moveBook(0.06249, 0.06251, 0.06250);
  // A tighter stop still on the risk side must preserve resting add-ons.
  stop.stopPrice = buy ? '0.05910' : '0.06620';
  s.run();
  assert.equal(far.status, 'NEW');
  assert.match(s.view().details, /SL working/);
  const writes = venue.orderWrites.length;
  const before = venue.openQuantity;
  // After the first short add-on the average is above L1. A stop between
  // those two prices is already on the profit side of the actual position.
  const trigger = buy ? 0.06100 : firstAdd ? 0.06500 : 0.06400;
  if (firstAdd) {
    const average = (+first.avgPrice * first.executedQty + +near.avgPrice * near.executedQty) / before;
    assert(+first.avgPrice < trigger && trigger < average);
  }
  const target = buy ? 0.06400 : 0.06100;
  if (replace) {
    // Cancel/replace can span polls. Owner orders never count as plugin writes.
    const original = stop;
    const amended = () => venue.order({type:'STOP_MARKET',side:original.side,
      positionSide:original.positionSide,stopPrice:trigger.toFixed(5),workingType:'CONTRACT_PRICE',
      closePosition:'true',quantity:String(venue.openQuantity)});
    const deletes = () => venue.calls.filter(call => call.method === 'DELETE');
    original.status = 'CANCELED';
    s.run();
    assert.equal(deletes().length,0);
    assert.equal(venue.orderWrites.length,writes);
    stop = amended();
    assert.notEqual(stop.orderID,original.orderID);
    stop.positionId = '999';
    s.run();
    assert.equal(deletes().length,0,'A stop for a different position cannot retire add-ons');
    if (buy) delete stop.positionId; // Regular hedge mode can omit it.
    else stop.positionId = '888';
    stop.closePosition = false;
    s.run();
    assert.equal(deletes().length,0,'Quantity-only protection is insufficient');
    stop.closePosition = true;
    venue.evidence = 'paged';
    s.run();
    assert.equal(deletes().length,0,'A partial inventory cannot establish uniqueness');
    venue.evidence = undefined;
    const other = amended();
    s.run();
    assert.equal(deletes().length,0,'Two potential replacements must hold reconciliation');
    other.status = 'CANCELLED';

    // A book snapshot alone cannot authorize an edit. Return a different
    // trigger on the exact read once, then let both receipts converge.
    const answer = venue.answer.bind(venue);
    let queried = false;
    venue.answer = request => {
      const url = new URL(request.url);
      if (request.method === 'GET' && url.searchParams.get('orderId') === stop.orderID) {
        queried = true;
        venue.answer = answer;
        return venueCode(request,{order:{...stop,stopPrice:(trigger+0.00010).toFixed(5)}});
      }
      return answer(request);
    };
    s.run();
    assert(queried);
    assert.equal(deletes().length,0,'A changing replacement cannot authorize a cancellation');
    assert.equal(venue.orderWrites.length,writes);
    s.processRestart();
  } else {
    stop.stopPrice = trigger.toFixed(5);
  }
  take.stopPrice = target.toFixed(5);
  if (lateFill) venue.lateFill = Math.floor(+near.origQty / 3);
  if (firstAdd) {
    const answer = venue.answer.bind(venue);
    venue.answer = request => {
      const result = answer(request);
      if (request.method === 'DELETE') {
        venue.answer = answer;
        return {id:request.id,outcome:'unknown'};
      }
      return result;
    };
  }
  const late = venue.lateFill || 0;
  s.run();
  s.processRestart();
  waitForCycles(s, () => far.status === 'CANCELLED', 12);
  const cancelled = () => venue.calls.filter(call => call.method === 'DELETE').map(call => call.orderId);
  assert.deepEqual(cancelled(), firstAdd ? [far.orderID] : [near.orderID, far.orderID]);
  if (replace) {
    // Replace again while the remaining position is still open.
    const previous = stop;
    previous.status = 'CANCELLED';
    stop = venue.order({type:'STOP_MARKET',side:previous.side,
      positionSide:previous.positionSide,stopPrice:trigger.toFixed(5),workingType:'CONTRACT_PRICE',
      closePosition:'true',quantity:String(venue.openQuantity)});
    assert.notEqual(previous.orderID,stop.orderID);
    waitForCycles(s, () => s.view().details.includes(stop.orderID), 6);
  }
  assert.equal(venue.openQuantity, before + late);
  assert.equal(s.state().first_sweep.stage_one.add_ons_closed,true);
  assert.deepEqual(venue.otherOrders,otherOrders(20));
  assert.equal(near.status, firstAdd ? 'FILLED' : 'CANCELLED');
  assert.equal(stop.status, 'NEW');
  assert.equal(take.status, 'NEW');
  for (let i=0; i<5; i++) s.run();
  assert(s.view().details.includes(trigger.toFixed(8)));
  if (!ownerTake) assert(s.view().details.includes(target.toFixed(8)));
  assert.equal(venue.orderWrites.length, writes);
  assert.equal(venue.takeWrites.length, ownerTake ? 0 : 1);
  venue.linkMatches = true;
  const price = takeExit ? target : trigger;
  venue.moveBook(price - 0.00001, price + 0.00001, price);
  const executed = takeExit ? take : stop;
  assert.equal(executed.status,'FILLED');
  assert.equal(+executed.executedQty,before + late);
  assert.equal(venue.openQuantity,0);
  if (takeExit && replace) {
    for (let poll=0; poll<4; poll++) s.run();
    assert.equal(stop.status,'NEW','Jack cannot cancel an owner replacement');
    assert.equal(venue.singleLimits.length,3);
    stop.status = 'CANCELLED'; // The venue clears the remaining position SL.
  }
  waitForCycles(s, () => !s.state().first_sweep.stage_one, 14);
  assert.deepEqual(cancelled(), [...(firstAdd ? [far.orderID] : [near.orderID,far.orderID]),
    ...(takeExit && replace ? [] : [(takeExit ? stop : take).orderID])]);
  assert.equal(venue.orderWrites.length, writes);
  venue.approachNextSetup();
  waitForCycles(s, () => venue.singleLimits.length === 4, 16);
  for (let i=0; i<4; i++) s.run();
  assert.equal(s.state().assignment_revision,revision);
  assert.equal(venue.orderWrites.length,writes+1);
  assert.equal([...venue.orders.values()].filter(o => o.status === 'NEW').length,1);
  const next = venue.orders.get(venue.singleLimits[3]);
  assert.deepEqual([next.status,next.side,+next.price],['NEW',buy?'BUY':'SELL',buy?0.057:0.0678]);
  assert.notEqual(next.orderID,first.orderID);
  console.log('PASS profit stop', {buy,takeExit,replace,firstAdd,ownerTake,late,closed:+executed.executedQty,next:next.price});
}

function proveNextEntryAfterManualLimitExit(partial) {
  const venue = new PostStopVenue(false, true);
  const s = workspace(venue, {zone_stop_percent: 0.25});
  assert.doesNotMatch(s.advance('open').summary, /Entry margin/);
  s.start();
  assert.match(s.view().summary, /Entry margin 1 USDT\nStop loss beyond zone 0\.25%/);
  const revision = s.state().assignment_revision;
  waitForCycles(s, () => venue.singleLimits.length === 1, 150);
  venue.fillFirst();
  waitForCycles(s, () => venue.singleLimits.length === 3 && venue.takeWrites.length === 1, 12);
  const stop = [...venue.orders.values()].find(order => order.type === 'STOP_MARKET');
  const take = [...venue.orders.values()].find(order => order.type === 'TAKE_PROFIT_MARKET');
  const [, near, far] = venue.singleLimits.map(id => venue.orders.get(id));
  assert.equal(stop.stopPrice, '0.06658', 'Round 0.25% beyond the fixture far edge to the next tick');
  if (partial) venue.fill(near.clientOrderId, Math.floor(Number(near.origQty) / 2));
  else venue.fillAddOns();
  const quantity = venue.openQuantity;
  waitForCycles(s, () => s.state().first_sweep.stage_one.confirmed_position?.quantity === quantity, 6);
  assert.equal(s.view().fields.find(field => field.id === 'zone_stop_percent').value, 0.25);
  const writes = venue.orderWrites.length;
  venue.amendShortStop(0.06610);
  s.run();
  assert.match(s.view().details, /SL working at 0.06610000/);
  assert.equal(venue.orderWrites.length, writes);

  const closedQuantity = partial ? Math.floor(quantity / 2) : quantity;
  const exit = venue.placeManualShortExit(0.06400, closedQuantity);
  venue.moveBook(0.06401, 0.06402);
  assert.equal(exit.status, 'NEW');
  assert.equal(venue.openQuantity, quantity);
  venue.moveBook(0.06398, 0.06400);
  assert.equal(exit.status, 'FILLED');
  assert.equal(+exit.executedQty, closedQuantity);
  assert.equal(venue.openQuantity, quantity - closedQuantity);
  if (partial) {
    waitForCycles(s, () => near.status === 'CANCELLED' && far.status === 'CANCELLED', 8);
    assert.equal(venue.openQuantity, quantity - closedQuantity);
    assert.match(s.view().message, /Exit (in progress|reconciliation)/);
    assert.equal(stop.status, 'NEW');
    assert.equal(take.status, 'NEW');
    assert.equal(venue.orderWrites.length, writes);
    const remainder = venue.placeManualShortExit(0.06395);
    venue.moveBook(0.06393, 0.06395);
    assert.equal(remainder.status, 'FILLED');
  }
  assert.equal(venue.openQuantity, 0);
  waitForCycles(s, () => !s.state().first_sweep.stage_one, 12);
  assert.equal(stop.status, 'CANCELLED');
  assert.equal(take.status, 'CANCELLED');
  assert.deepEqual(venue.calls.filter(call => call.method === 'DELETE').map(call => call.orderId),
    [...(partial ? [near.orderID, far.orderID] : []), stop.orderID, take.orderID]);
  assert.match(s.view().details, /Position closed/);
  assert.equal(venue.orderWrites.length, writes);
  venue.approachNextSetup();
  waitForCycles(s, () => venue.singleLimits.length === 4, 12);
  const next = venue.orders.get(venue.singleLimits[3]);
  assert.deepEqual([next.status, next.side, next.price, next.timeInForce], ['NEW', 'SELL', '0.06780', 'PostOnly']);
  assert.notEqual(next.orderID, venue.orders.get(venue.singleLimits[0]).orderID);
  assert.equal(s.state().assignment_revision, revision);
  for (let i = 0; i < 4; i++) s.run();
  assert.equal(venue.orderWrites.length, writes + 1);
  assert(s.view().details.includes(next.orderID));
  console.log(`PASS ${partial ? 'partial then full' : 'full'} manual exit clears Jack orders and allows one next entry`);
}

function proveStopAfterOneAddOn({lateFill = false, legacyAccess = false, omitOpenOrders = false} = {}) {
  const venue = new PostStopVenue(false, true);
  const s = workspace(venue, {}, {legacyAccess});
  s.advance('open');
  s.start();
  const revision = s.state().assignment_revision;
  waitForCycles(s, () => venue.singleLimits.length === 1, 150);
  venue.fillFirst();
  waitForCycles(s, () => venue.singleLimits.length === 3 && venue.takeWrites.length === 1, 12);
  const [first, near, far] = venue.singleLimits.map(id => venue.orders.get(id));
  venue.moveBook(0.06531, 0.06533);
  assert.equal(near.status, 'FILLED');
  assert.equal(far.status, 'NEW');
  const quantity = Number(first.executedQty) + Number(near.executedQty);
  assert.equal(venue.openQuantity, quantity);

  const stop = venue.amendShortStop(0.06550);
  const take = [...venue.orders.values()].find(order => order.type === 'TAKE_PROFIT_MARKET');
  venue.moveBook(0.06548, 0.06550, 0.06549);
  s.run();
  assert.equal(stop.status, 'NEW');
  assert.match(s.view().details, /SL working at 0.06550000/);
  const writes = venue.orderWrites.length;
  venue.linkMatches = true;
  venue.moveBook(0.06549, 0.06551, 0.06550);
  assert.equal(stop.status, 'FILLED');
  assert.equal(+stop.executedQty, quantity);
  assert.equal(venue.openQuantity, 0);
  assert.equal(far.status, 'NEW');
  assert.equal(take.status, 'NEW');

  if (omitOpenOrders) {
    const answer = venue.answer.bind(venue);
    venue.answer = request => {
      const actual = answer(request);
      return new URL(request.url).pathname.endsWith('/trade/openOrders')
        ? venueCode(request, []) : actual;
    };
    s.run();
    assert(s.state().first_sweep.stage_one, 'The empty inventory contradicts exact open receipts');
    assert.match(s.view().message, /open-order list disagree/);
    assert.equal(venue.calls.filter(call => call.method === 'DELETE').length, 0);
    venue.answer = answer;
  }
  if (legacyAccess) {
    s.run();
    assert.match(s.view().message, /Start did not grant cancellation/);
    assert.equal(far.status, 'NEW');
    assert.equal(take.status, 'NEW');
    assert.equal(venue.orderWrites.length, writes);
    far.status = 'CANCELLED';
    venue.clearClosingOrder('TAKE_PROFIT_MARKET');
  }
  if (lateFill) {
    venue.lateFill = Math.floor(Number(far.origQty) / 3);
    waitForCycles(s, () => far.status === 'CANCELLED', 6);
    assert(Number(far.executedQty) > 0);
    assert.equal(venue.openQuantity, Number(far.executedQty));
    for (let cycle = 0; cycle < 4; cycle++) s.run();
    assert.equal(take.status, 'NEW');
    assert.equal(venue.orderWrites.length, writes);
    assert.match(s.view().message, /position \d+ remains/);
    const exit = venue.placeManualShortExit(0.06400);
    venue.moveBook(0.06398, 0.06400);
    assert.equal(exit.status, 'FILLED');
  }
  waitForCycles(s, () => !s.state().first_sweep.stage_one, 12);
  assert.equal(far.status, 'CANCELLED');
  assert.equal(take.status, 'CANCELLED');
  assert.deepEqual(venue.calls.filter(call => call.method === 'DELETE').map(call => call.orderId),
    legacyAccess ? [] : [far.orderID, take.orderID]);
  assert.match(s.view().details, /Stop loss filled/);
  assert.equal(venue.orderWrites.length, writes);
  venue.approachNextSetup();
  waitForCycles(s, () => venue.singleLimits.length === 4, 12);
  for (let cycle = 0; cycle < 4; cycle++) s.run();
  assert.equal(s.state().assignment_revision, revision);
  assert.equal(venue.orderWrites.length, writes + 1);
  console.log(`PASS amended stop after one add-on resumes once${lateFill ? ' after the late fill is flat' : legacyAccess ? ' after clearance under the old read/place grant' : ' after clearing the remaining add-on and TP'}`);
}

function proveNextEntryAfterUnconfirmedAddOn(accepted) {
  const venue = new PostStopVenue(false, true);
  const answer = venue.answer.bind(venue);
  let addOnId;
  let addOnSubmissions = 0;
  venue.answer = request => {
    const url = new URL(request.url);
    if (url.pathname.endsWith('/trade/order')) {
      const clientId = url.searchParams.get('clientOrderId');
      if (request.method === 'POST' && url.searchParams.get('type') === 'LIMIT'
          && (clientId === addOnId || (addOnId === undefined && venue.singleLimits.length === 1))) {
        addOnId = clientId;
        addOnSubmissions++;
        if (accepted) {
          answer(request);
          return {id: request.id, outcome: 'unknown'};
        }
        venue.calls.push({method: 'POST', path: url.pathname, orderType: 'LIMIT'});
        return venueCode(request, {}, 101204);
      }
      if (request.method === 'GET' && clientId === addOnId) {
        venue.calls.push({method: 'GET', path: url.pathname, clientOrderId: clientId});
        return venueCode(request, {}, 109421);
      }
      if (accepted && addOnId && request.method === 'DELETE'
          && url.searchParams.get('orderId') === venue.orders.get(addOnId).orderID) {
        answer(request);
        return {id: request.id, outcome: 'unknown'};
      }
    }
    return answer(request);
  };

  const surface = workspace(venue);
  surface.advance('open');
  surface.start();
  const revision = surface.state().assignment_revision;
  waitForCycles(surface, () => venue.singleLimits.length === 1, 150);
  const entryId = venue.singleLimits[0];
  venue.fillFirstPartially();
  surface.run();
  venue.fillFirst();
  waitForCycles(surface, () => addOnId !== undefined, 12);
  assert.equal(surface.state().first_sweep.stage_one.orders[1].leg.status, 'DeliveryUnknown');
  const writes = venue.orderWrites.length;

  const beforePositionRead = venue.calls.length;
  surface.run();
  assert(venue.calls.slice(beforePositionRead).some(call => call.path.endsWith('/user/positions')),
    'An unavailable add-on must not block reading the current position');
  assert.equal(venue.orderWrites.length, writes);

  if (accepted) {
    const exit = venue.placeManualShortExit(0.06400);
    venue.moveBook(0.06398, 0.06400);
    assert.equal(exit.status, 'FILLED');
    assert.equal(venue.openQuantity, 0);
    assert.equal(venue.orders.get(addOnId).status, 'NEW');
  } else {
    venue.linkMatches = true;
    venue.fireClose('STOP_MARKET');
  }
  assert.equal(venue.openQuantity, 0);
  venue.evidence = 'incomplete';
  surface.run();
  assert(surface.state().first_sweep.stage_one, 'An incomplete inventory must never clear the setup');
  assert.equal(venue.orderWrites.length, writes);
  assert.equal(venue.calls.filter(call => call.method === 'DELETE').length, 0);
  venue.evidence = undefined;

  waitForCycles(surface, () => !surface.state().first_sweep.stage_one, 8);
  if (accepted) {
    assert.equal(venue.orders.get(addOnId).status, 'CANCELLED');
    assert.equal(venue.calls.filter(call => call.method === 'DELETE'
      && call.orderId === venue.orders.get(addOnId).orderID).length, 1);
  }
  assert.match(surface.view().details, accepted ? /Position closed/ : /Stop loss filled/);
  assert.match(surface.view().details, /Previous add-on 2.*Delivery unconfirmed/);
  assert.equal(venue.orderWrites.length, writes);
  venue.approachNextSetup();
  waitForCycles(surface, () => venue.orderWrites.length > writes, 12);
  const nextId = venue.singleLimits.at(-1);
  assert.notEqual(nextId, entryId);
  assert.notEqual(nextId, addOnId);
  const next = venue.orders.get(nextId);
  assert.deepEqual([next.status, next.side, next.price], ['NEW', 'SELL', '0.06780']);
  assert.equal(surface.state().assignment_revision, revision);
  for (let cycle = 0; cycle < 4; cycle++) surface.run();
  assert.equal(addOnSubmissions, 1, 'Never repeat the unknown submission');
  assert.equal(venue.orderWrites.length, writes + 1, 'Place the next entry exactly once');
  console.log(`PASS ${accepted ? 'cancelled add-on with a lost receipt' : 'rejected add-on'} allows one next entry after clearance`);
}

function proveTakeAfterPriceJump() {
  const cases = [
    {bid: 0.06481, ask: 0.06483, expected: [0.07000]},
    {bid: 0.07001, ask: 0.07003, expected: []},
    {bid: 0.06250, ask: 0.06252, lastTrade: 0.06482, expected: [0.07000]},
  ];
  for (const {bid, ask, lastTrade, expected} of cases) {
    const venue = new PostStopVenue(true, true);
    const s = workspace(venue);
    s.advance('open');
    s.start();
    waitForCycles(s, () => venue.singleLimits.length === 1, 150);
    venue.fillFirst();
    if (lastTrade !== undefined) {
      // The book retreated after the last trade crossed the nearer zone.
      venue.moveBook(0.06481, 0.06483, lastTrade);
      venue.bid = bid;
      venue.ask = ask;
    } else {
      venue.moveBook(bid, ask);
    }
    for (let i=0;i<4;i++) s.run();
    assert.deepEqual(venue.takeWrites.map(call => +call.trigger), expected,
      'A crossed zone stays ineligible when the book retreats behind the last trade');
    const orders = [...venue.orders.values()];
    assert.equal(orders.find(order => order.type === 'STOP_MARKET')?.status, 'NEW');
    if (expected.length) {
      const take = orders.find(order => order.type === 'TAKE_PROFIT_MARKET');
      assert.equal(take?.status, 'NEW');
      assert(s.view().details.includes(take.orderID));
    } else {
      assert.match(s.view().message, /TP waiting for an untouched 5m opposite zone/);
    }
  }
  console.log('PASS price jumps skip crossed targets while the SL stays working');
}

function proveTakeRechecksPositionAndStop() {
  for (const change of ['position closed', 'stop cancelled']) {
    const venue = new PostStopVenue(true, true);
    const answer = venue.answer.bind(venue);
    let sawTicker = false;
    let applied = false;
    venue.answer = request => {
      const reply = answer(request);
      const path = new URL(request.url).pathname;
      if (path.endsWith('/quote/ticker')) {
        sawTicker = true;
        if (change === 'position closed') {
          venue.openQuantity = 0; // A manual close reaches BingX during the ticker read.
          applied = true;
        }
      } else if (sawTicker && !applied && path.endsWith('/user/positions')) {
        venue.clearClosingOrder('STOP_MARKET'); // The cancellation follows the position snapshot.
        applied = true;
      }
      return reply;
    };
    const s = workspace(venue);
    s.advance('open');
    s.start();
    waitForCycles(s, () => venue.singleLimits.length === 1, 150);
    venue.fillFirst();
    waitForCycles(s, () => applied, 6);
    assert.equal(venue.singleLimits.length, 3, 'The fixture must exercise the complete preflight');
    assert.equal(venue.takeWrites.length, 0, `TP must wait after ${change}`);
    assert.match(s.view().message,
      change === 'position closed' ? /position changed during TP checks/ : /SL is no longer working/i);
    for (let i=0;i<3;i++) s.run();
    assert.equal(venue.takeWrites.length, 0, `TP must remain blocked after ${change}`);
  }
  console.log('PASS TP rechecks the position and exact SL after finding the target');
}

function proveLostTakeReceipt() {
  const venue = new PostStopVenue(true, true);
  venue.loseTakeReply = true;
  const s = workspace(venue);
  s.advance('open');
  s.start();
  waitForCycles(s, () => venue.singleLimits.length === 1, 150);
  venue.fillFirst();
  waitForCycles(s, () => venue.takeWrites.length > 0, 8);
  const writes = venue.orderWrites.length;
  for (let i=0;i<4;i++) { s.advance('open'); s.run(); }
  assert.equal(venue.takeWrites.length, 1, 'Unknown TP delivery must never be resubmitted');
  assert.match(s.view().details,/TP delivery .* is unverified/);
  const owned = [...venue.orders.values()].filter(order => order.type === 'TAKE_PROFIT_MARKET');
  assert.equal(owned.length, 1);
  venue.openQuantity = 0; // A manual close leaves the unidentified conditional order live.
  for (let i=0;i<5;i++) s.run();
  assert.equal(owned[0].status, 'NEW');
  assert.equal(venue.orderWrites.length, writes, 'A remaining unidentified TP blocks a new setup');
  assert(!venue.calls.some(call => call.method === 'DELETE' && call.orderId === owned[0].orderID));
  venue.clearClosingOrder('TAKE_PROFIT_MARKET');
  waitForCycles(s, () => !s.state().first_sweep.stage_one, 8);
  venue.approachNextSetup();
  waitForCycles(s, () => venue.orderWrites.length === writes + 1, 15);
  assert.equal(venue.takeWrites.length, 1, 'No TP was resubmitted');
  console.log('PASS unidentified TP holds re-entry while open; a verified empty inventory releases the next setup');
}

function proveInventoryRecovery(venue, surface, entries) {
  const normal = venue.otherOrders;
  assert.equal(normal.length, 20);
  assert(Buffer.byteLength(JSON.stringify(normal)) > 16 * 1024);
  venue.otherOrders = otherOrders(60);
  waitForCycles(surface, () => /Service response unavailable/.test(surface.view().message), 150);
  assert.equal(venue.orderWrites.length, 0, 'An oversized reply is not proof of an empty account');
  venue.otherOrders = normal;
  venue.evidence = 'paged';
  waitForCycles(surface, () => /Incomplete open-order inventory/.test(surface.view().message), 8);
  assert.equal(venue.orderWrites.length, 0, 'A partial list cannot authorize an entry');
  venue.evidence = undefined;
  venue.otherOrders = otherOrders(50); // Escaping and workspace state push the invocation above 64 KiB.
  waitForCycles(surface, () => venue.singleLimits.length === entries, 20);
  const ids = [...venue.singleLimits];
  surface.processRestart();
  for (let i=0; i<5; i++) surface.run();
  assert.deepEqual(venue.singleLimits, ids);
  assert.equal(venue.orderWrites.length, entries);
  console.log('PASS oversized and partial inventories block entry; a complete 50-order inventory recovers without duplicates');
}

function loadWasm(modulePath) {
  wasmModule = new WebAssembly.Module(fs.readFileSync(modulePath));
  assert.deepEqual(WebAssembly.Module.imports(wasmModule), []);
}

module.exports = {ProductVenue, PostStopVenue, ANCHOR, STEP, loadWasm, workspace, waitForCycles, proveInventoryRecovery};

if (require.main === module) {
  const modulePath = process.argv[2];
  assert(modulePath, 'Pass the module from the exact packaged ZIP');
  loadWasm(modulePath);
  const venue = new ProductVenue(true, true);
  const surface = workspace(venue);
  surface.advance('open');
  surface.start();
  proveInventoryRecovery(venue, surface, 1);
  proveSweep(true);
  proveSweep(false);
  proveMissingFarBand(true);
  proveMissingFarBand(false);
  proveMissingFarBand(true, true);
  proveSweep(true,false);
  proveSweep(true,true,true);
  proveCrossedAddOnWaits(true);
  proveCrossedAddOnWaits(false);
  proveDeferredAddOnsEndOnStop();
  provePendingLimitKeepsHistoryCurrent();
  proveRestartAndSameContractClear();
  proveNextEntryAfterLinkedClose();
  proveNextEntryAfterLinkedClose(true);
  proveNextEntryAfterLinkedClose(true, false);
  proveProfitStop({buy:false,takeExit:true});
  proveProfitStop({buy:true,takeExit:false});
  proveProfitStop({buy:false,takeExit:false,firstAdd:true});
  proveProfitStop({buy:true,takeExit:true,lateFill:true});
  proveProfitStop({buy:false,takeExit:true,ownerTake:true});
  proveProfitStop({buy:false,takeExit:false,firstAdd:true,replace:true});
  proveProfitStop({buy:true,takeExit:true,lateFill:true,replace:true});
  proveProfitStop({buy:false,takeExit:true,ownerTake:true,replace:true});
  proveProfitStop({buy:true,takeExit:false,replace:true});
  proveNextEntryAfterManualLimitExit(false);
  proveNextEntryAfterManualLimitExit(true);
  proveStopAfterOneAddOn({omitOpenOrders: true});
  proveStopAfterOneAddOn({lateFill: true});
  proveStopAfterOneAddOn({legacyAccess: true});
  proveNextEntryAfterUnconfirmedAddOn(false);
  proveNextEntryAfterUnconfirmedAddOn(true);
  proveTakeAfterPriceJump();
  proveTakeRechecksPositionAndStop();
  proveLostTakeReceipt();
}
