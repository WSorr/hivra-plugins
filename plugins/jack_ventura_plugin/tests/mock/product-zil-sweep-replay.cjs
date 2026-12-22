'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {createHash} = require('node:crypto');
const {execFileSync} = require('node:child_process');
const {gunzipSync} = require('node:zlib');
const {loadWasm, workspace} = require('./product.cjs');
const {Venue, venueCode} = require('./mock-venue.cjs');

const [zip, output] = process.argv.slice(2);
assert(zip && output, 'Pass the exact Jack ZIP and a result JSON path');
const loaded = f => execFileSync('unzip',['-p',zip,f],{maxBuffer:4*1024*1024});
const manifest = JSON.parse(loaded('plugin/manifest.json'));
assert.equal(manifest.plugin_id,'hivra.contract.jack-ventura.v1');
const wasmPath = output+'.wasm';
fs.writeFileSync(wasmPath,loaded('plugin/module.wasm'));
loadWasm(wasmPath);

const tape = JSON.parse(gunzipSync(fs.readFileSync(
  path.join(__dirname,'../fixtures/ZIL-USDT-15m-sweep-20261218.json.gz'))));
const index = rows => new Map(rows.map(row=>[row.time,row]));
const quarters = index(tape.quarters);
const minutes = index([...tape.placement,...tape.incident]);
const symbol = tape.contract.symbol;
const minute = 60_000;
const before = h => Date.parse('2026-12-17T'+h+'+03:00');
const after = h => Date.parse('2026-12-18T'+h+'+03:00');
const local = ms => new Date(ms+3*3600_000).toISOString().replace('Z','+03:00');
const firstFill = after('08:43:15');
const stopAt = after('09:16:30');
const rounded = value => +value.toFixed(7);
const completed = t => +minutes.get(Math.floor(t/minute)*minute-minute).close;

class RecordedVenue extends Venue {
  constructor({missing, delay, loseStop, stopRace}) {
    super(before('22:15:28'),symbol);
    this.now = before('22:15:28');
    this.dualSidePosition = true;
    this.loseProtectionReply = loseStop;
    this.sweepDelay = delay;
    this.missing = missing;
    this.windows = [];
    this.accepted = [];
    this.stopRace = stopRace;
    this.racedAt = null;
    this.addOnQuoteSeen = false;
    this.addOnTakeSeen = false;
  }

  background(request) {
    const url = new URL(request.url);
    this.historyDelay = url.searchParams.get('interval')==='1m' ? this.sweepDelay : 0;
    return super.background(request);
  }

  triggerExitBeforeAddOn(type = 'STOP_MARKET') {
    const closing = [...this.orders.values()].find(o => o.type === type);
    assert.equal(closing?.status,'NEW');
    assert.equal(this.singleLimits.length,1);
    assert(this.openQuantity>0);
    this.racedAt=this.now;
    if (type === 'STOP_MARKET') this.moveBook(0.0008849,0.0008850);
    else this.moveBook(0.0006078,0.0006079);
    assert.equal(closing.status,'FILLED');
    assert.equal(this.openQuantity,0);
    // Price returns to where a stale add-on would qualify as passive.
    this.moveBook(0.0008805,0.0008806);
  }

  answer(request) {
    const url = new URL(request.url);
    const q = url.searchParams;
    const stopOnlyRace = this.stopRace === 'sl-after-stop-snapshot';
    if (stopOnlyRace && url.pathname.endsWith('/quote/ticker')) {
      // The trade price is temporarily unavailable, so TP cannot be armed.
      return venueCode(request, {}, 100500);
    }
    if (this.stopRace && this.racedAt===null && this.windows.length) {
      if (url.pathname.endsWith(this.stopRace)) this.triggerExitBeforeAddOn();
      if (url.pathname.endsWith('/quote/bookTicker')) this.addOnQuoteSeen=true;
      if (this.stopRace==='after-add-on-position' && this.addOnQuoteSeen &&
          url.pathname.endsWith('/user/positions')) {
        const reply=super.answer(request);
        this.triggerExitBeforeAddOn();
        return reply;
      }
      if ((stopOnlyRace || this.stopRace === 'tp-after-stop-snapshot') && this.addOnQuoteSeen &&
          request.method === 'GET' && url.pathname.endsWith('/trade/order')) {
        const order = [...this.orders.values()].find(o => o.orderID === q.get('orderId'));
        if (order?.type === 'TAKE_PROFIT_MARKET') this.addOnTakeSeen = true;
        if ((stopOnlyRace || this.addOnTakeSeen) && order?.type === 'STOP_MARKET') {
          const reply = super.answer(request);
          this.triggerExitBeforeAddOn(stopOnlyRace ? 'STOP_MARKET' : 'TAKE_PROFIT_MARKET');
          return reply;
        }
      }
    }
    if (url.pathname==='/openApi/swap/v3/quote/klines') {
      assert(!request.auth && request.method==='GET' && q.get('symbol')===symbol);
      const interval = q.get('interval');
      const map = interval==='1m' ? minutes : quarters;
      const span = (interval==='1m' ? 1 : 15)*minute;
      const start = +q.get('startTime'), end = +q.get('endTime');
      assert.equal(end-start,span * +q.get('limit'));
      assert(end<=this.now);
      if (interval==='1m') {
        assert(request.background && end<=this.now-15_000);
        assert(start>=Math.floor(firstFill/minute)*minute);
        this.windows.push({start,end,at:this.now});
        if (this.missing && this.windows.length===1) return venueCode(request,[]);
      } else {
        assert.equal(interval,'15m');
        if (!request.background) assert(end<=this.now-15_000);
      }
      const candles = [];
      for (let t=start;t<end;t+=span) {
        assert(map.has(t),'Missing recorded '+interval+' candle at '+local(t));
        candles.push(map.get(t));
      }
      this.now += this.delay;
      return venueCode(request,candles);
    }
    const data = {
      '/openApi/swap/v2/quote/contracts': [tape.contract],
      '/openApi/swap/v2/trade/leverage': {longLeverage:25,shortLeverage:25},
      '/openApi/swap/v3/user/balance': [{asset:'USDT',availableMargin:'10'}],
    }[url.pathname];
    if (data!==undefined) {
      this.now += this.delay;
      return venueCode(request,data);
    }
    return super.answer(request);
  }

  order(fields) {
    const order = super.order(fields);
    this.accepted.push({id:order.orderID, at:this.now, type:order.type,
      price:+order.price, trigger:+order.stopPrice, quantity:+order.origQty});
    return order;
  }
}

function proveCleanupAfterStop(v, w, expectTake) {
  const take = [...v.orders.values()].find(order => order.type === 'TAKE_PROFIT_MARKET');
  if (expectTake) assert(take, 'Settled L1 with verified 15m candles must arm the opposite-zone TP');
  const priorWrites = v.accepted.length;
  for (let i=0;i<5 && w.state().first_sweep.stage_one;i++) w.run();
  assert.equal(v.accepted.length,priorWrites);
  if (take) {
    assert.equal(+take.stopPrice,0.000608,'The recorded 15m opposite liquidity line');
    assert.equal(take.status,'CANCELLED');
    assert.equal(v.calls.filter(call=>call.method==='DELETE' && call.orderId===take.orderID).length,1);
  }
}

function run({missing=false, delay=0, loseStop=false, partial=false, stopRace=null}={}) {
  const v = new RecordedVenue({missing,delay,loseStop,stopRace});
  const w = workspace(v,{zone_timeframe:'15m',detection_length:8,margin:6.9,entry_margin:3});
  w.advance('open');
  w.start(symbol);
  for (let i=0;i<220 && v.singleLimits.length===0;i++) {
    v.bid=rounded(completed(v.now)-0.0000001);
    v.ask=rounded(v.bid+0.0000001);
    w.run();
  }
  assert.equal(v.singleLimits.length,1,w.view().message);
  const first = v.orders.get(v.singleLimits[0]);
  const entry = w.state().first_sweep.stage_one;
  assert.equal(entry.zone.origin_ms,Date.parse('2026-12-02T00:30:00+03:00'));
  assert.equal(entry.zone.known_ms,Date.parse('2026-12-02T20:45:00+03:00'));
  assert.equal(entry.zone.far,0.0008833917862279697);
  assert.equal(+first.price,0.0008810);
  assert.equal(+first.origQty,28376);
  assert.equal(first.side,'SELL');
  assert.equal(entry.hybrid,'WaitingForClosedSweep');
  assert.equal(entry.zone_stop.order,null,'No stop or volume fallback before the fill');
  assert.equal(v.windows.length,0);

  let waited = false;
  let stop;
  for (let t=after('08:42:50');t<=stopAt;t+=5000) {
    let bid = completed(t);
    if (t===firstFill) bid=0.0008811;
    if (t===after('08:43:20')) bid=0.0008821;
    if (t>=after('09:04:55') && t<=after('09:05:20')) bid=0.0008833;
    if (t>after('09:05:20') && t<after('09:06:00')) bid=0.0008785;
    if (t===after('09:16:25')) bid=0.0008831;
    if (t===stopAt) bid=0.0008849;
    v.now=t;
    if (partial && t===firstFill) {
      v.fill(first.clientOrderId, Math.floor(+first.origQty/2));
      v.bid=bid;
      v.ask=rounded(bid+0.0000001);
    } else {
      v.moveBook(bid,rounded(bid+0.0000001));
    }
    v.now=t-5000;
    v.addOnQuoteSeen = false;
    v.addOnTakeSeen = false;
    w.run();
    if (t===firstFill) {
      stop=[...v.orders.values()].find(o=>o.closePosition);
      assert(stop,'Confirmed first fill must post the stop on the same reconciliation cycle');
      assert.equal(stop.side,'BUY');
      assert.equal(stop.positionSide,'SHORT');
      assert.equal(+stop.stopPrice,0.0008843);
      assert.equal(+stop.origQty,+first.executedQty);
      assert.equal(v.windows.length,0,'The open 1m candle cannot supply add-on prices');
      if (loseStop) assert.match(w.view().details,/SL delivery .*unconfirmed|SL delivery not confirmed/);
      if (partial) {
        assert(!v.calls.some(call=>call.method==='POST' && call.orderType==='TAKE_PROFIT_MARKET'),
          'A partial L1 fill must not submit TP');
      }
    }
    if (w.view().details.includes('Waiting for a passive quote')) waited = true;
    if (t===after('09:05:00')) w.advance('open');
    if (v.racedAt!==null) break;
  }

  if (stopRace) {
    const takeRace = stopRace === 'tp-after-stop-snapshot';
    const exit = takeRace ? 'TP' : 'SL';
    assert(v.racedAt!==null,`${exit} must execute during add-on preflight`);
    const newLimits = () => v.calls.filter(call => call.method === 'POST' &&
      call.orderType === 'LIMIT' && call.now >= v.racedAt);
    assert.equal(newLimits().length,0,`${exit} during ${stopRace} must not allow a new LIMIT`);
    if (takeRace) {
      for (let i=0;i<6 && w.state().first_sweep.stage_one;i++) w.run();
      assert.equal(stop.status,'CANCELLED');
      assert.equal(v.calls.filter(call=>call.method==='DELETE' && call.orderId===stop.orderID).length,1);
    } else {
      proveCleanupAfterStop(v, w, false);
    }
    assert.equal(newLimits().length,0);
    assert.equal(v.openQuantity,0);
    assert.equal(w.state().first_sweep.stage_one ?? null,null,'The stopped setup must be retired');
    assert.match(w.view().details,takeRace ? /Take profit filled/ : /Stop loss filled/);
    return takeRace
      ? {stopRace,tpFilledAt:local(v.racedAt),limitsAfterTake:newLimits().length}
      : {stopRace,slFilledAt:local(v.racedAt),limitsAfterStop:newLimits().length};
  }

  const limits = v.singleLimits.map(id=>v.orders.get(id));
  assert.equal(v.accepted.filter(event=>event.type==='STOP_MARKET').length,1);
  assert.equal(v.openQuantity,0);
  assert.equal(stop.status,'FILLED');
  assert.equal(+stop.executedQty,limits.reduce((sum,o)=>sum+ +o.executedQty,0));
  assert(limits.every(o=>o.status==='FILLED' && o.timeInForce==='PostOnly'));
  assert(limits.reduce((sum,o)=>sum+ +o.price*+o.origQty,0)<=75);
  if (delay || loseStop) {
    assert.equal(limits.length,1);
  } else {
    assert.deepEqual(limits.map(o=>+o.price),[0.000881,0.0008817,0.0008827]);
    assert(waited,'A swept level must wait unchanged until it can rest passively');
  }
  if (missing) assert.deepEqual(
    v.windows.slice(0,2).map(({start,end})=>[start,end]),
    [v.windows[0],v.windows[0]].map(({start,end})=>[start,end]),
  );
  if (!loseStop) {
    proveCleanupAfterStop(v, w, !delay && !partial);
    assert.equal(w.state().first_sweep.stage_one ?? null,null,'No stale entry after the SL');
    assert.match(w.view().details,/Stop loss filled/);
  } else {
    assert(!v.calls.some(call=>call.method==='POST' && call.orderType==='TAKE_PROFIT_MARKET'),
      'An unverified SL must block even an attempted TP');
    assert.equal(w.state().first_sweep.stage_one ?? null,null,'Flatness and empty orders settle the prior trade');
    assert.match(w.view().details,/Position closed/);
  }
  if (delay) {
    assert(w.state().first_sweep.finished_sweep_read,'The old public read still owns the slot');
    v.backgroundSlot.readyAt=v.now;
    const beforeDrain=v.accepted.length;
    w.run();
    assert(!w.state().first_sweep.finished_sweep_read);
    assert.equal(v.accepted.length,beforeDrain);
  }
  return {missing,delay,loseStop,partial, stop:+stop.stopPrice, exit:+stop.avgPrice,
    closedQuantity:+stop.executedQty, waited, limits:limits.map(o=>+o.price),
    accepted:v.accepted.map(o=>({...o,at:local(o.at)})),
    firstVolumeRead:v.windows.length ? local(v.windows[0].at) : null};
}

const results = [run(),run({missing:true,partial:true}),run({delay:60*minute}),run({loseStop:true}),
  run({stopRace:'/trade/openOrders'}),run({stopRace:'/quote/bookTicker'}),
  run({stopRace:'after-add-on-position'}),run({stopRace:'sl-after-stop-snapshot'}),
  run({stopRace:'tp-after-stop-snapshot'})];
const proof = {symbol,timeframe:'15m',version:manifest.release_version,
  sha256:createHash('sha256').update(fs.readFileSync(zip)).digest('hex'),
  mode:'Recorded public candles; synthetic book, accepted orders and executions; no network',
  results};
fs.writeFileSync(output,JSON.stringify(proof,null,2)+'\n');
console.log('PASS ZIL 15m: fill and volume cases plus no new limit after an SL or TP during add-on preflight.');
