'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {createHash} = require('node:crypto');
const {execFileSync} = require('node:child_process');
const {loadWasm, workspace} = require('./product.cjs');
const {Venue, venueCode} = require('./mock-venue.cjs');

const [zip, inputDir, output] = process.argv.slice(2);
assert(zip && inputDir && output, 'Pass the live candidate ZIP, recording directory and result path');
const load = name => JSON.parse(fs.readFileSync(path.join(inputDir,name),'utf8'));
const quarters = new Map(load('15m-warmup.json').map(c=>[c.time,c]));
const minutes = new Map(load('1m.json').map(c=>[c.time,c]));
const contract = {...load('contract.json'),apiStateOpen:'true'};
const version = JSON.parse(execFileSync('unzip',['-p',zip,'plugin/manifest.json'])).release_version;
const wasm = execFileSync('unzip',['-p',zip,'plugin/module.wasm'],{maxBuffer:4*1024*1024});
const payload = path.join(path.dirname(output),'recorded-replay-module.wasm');
fs.writeFileSync(payload,wasm);
loadWasm(payload);

const span = 900_000;
const minute = 60_000;
const tick = 0.00001;
const local = ms => new Date(ms + 3*3600_000).toISOString().replace('Z','+03:00');
const time = hhmm => Date.parse('2026-12-11T'+hhmm+':00+03:00');
const known = Date.parse('2026-12-09T23:00:00+03:00');
const round = value => +value.toFixed(5);

class RecordedVenue extends Venue {
  constructor() {
    super(time('09:00'),'S-USDT');
    this.now = time('09:00');
    this.events = [];
  }

  answer(request) {
    const url = new URL(request.url);
    const q = url.searchParams;
    switch (url.pathname) {
      case '/openApi/swap/v3/quote/klines': {
        assert(!request.auth);
        assert.equal(q.get('symbol'),'S-USDT');
        assert.equal(q.get('interval'),'15m');
        const from = +q.get('startTime');
        const until = +q.get('endTime');
        const requestedAt = this.now;
        this.calls.push({method:'GET',path:url.pathname,now:requestedAt,until,profile:!request.background});
        assert(until <= requestedAt);
        if (!request.background) assert(until <= known,'Profile must end at or before zone confirmation');
        const candles = [];
        for(let i=from;i<until;i+=span) {
          assert(quarters.has(i),'Missing 15m recorded candle '+local(i));
          candles.push(quarters.get(i));
        }
        assert.equal(candles.length,+q.get('limit'));
        this.now += this.delay;
        return venueCode(request,candles);
      }
      case '/openApi/swap/v2/quote/contracts':
        this.now += this.delay;
        return venueCode(request,[contract]);
      case '/openApi/swap/v2/trade/leverage':
        assert(request.auth);
        this.now += this.delay;
        return venueCode(request,{longLeverage:30,shortLeverage:30});
      default:
        return super.answer(request);
    }
  }

  order(fields) {
    const order = super.order(fields);
    order.placed = this.now;
    this.events.push({kind:order.type==='STOP_MARKET'?'mock_stop':'mock_acceptance',type:order.type,
      at:local(this.now),price:+order.price,trigger:+order.stopPrice,
      quantity:+order.origQty,id:order.orderID});
    return order;
  }

  observeMinute(candle, observedAt) {
    const preEntry = this.singleLimits.length === 0;
    const price = +(preEntry ? candle.close : candle.low);
    this.bid = round(price-tick);
    this.ask = preEntry ? round(price+tick) : price;
    for (const order of this.orders.values()) {
      if (order.type === 'LIMIT' && order.status === 'NEW' && order.placed <= candle.time && +order.price > +candle.low) {
        assert.equal(order.side,'BUY');
        this.fill(order.clientOrderId,+order.origQty);
        this.events.push({kind:'mock_fill',at:local(observedAt),price:+order.price,quantity:+order.origQty,id:order.orderID});
      }
    }
  }
}

const venue = new RecordedVenue();
const s = workspace(venue,{zone_timeframe:'15m',detection_length:8,margin:6.9});
s.advance('open');
s.start('S-USDT');
let acceptedAtFirstFill;
let capturedProfile;
let sameCycleRequests;
for (let t=time('09:00');t<=time('12:55');t+=5000) {
  if (venue.singleLimits.length && t%minute) continue;
  const bar = minutes.get(t-t%minute-minute);
  assert(bar,'Missing 1m recorded candle '+local(t));
  const firstBefore = venue.orders.get(venue.sent[0])?.status;
  venue.observeMinute(bar,t);
  const firstNow = venue.orders.get(venue.sent[0])?.status;
  const start = venue.calls.length;
  const activation = firstNow==='FILLED' && firstBefore!=='FILLED';
  venue.now = t-5000;
  s.run();
  if (venue.singleLimits.length===1) {
    const plan = s.state().first_sweep.stage_one;
    assert.equal(plan.zone.known_ms,known);
    capturedProfile ??= plan.hybrid.FrozenDepth.selection.slots.map(slot=>slot.Limit.price);
    assert.deepEqual(capturedProfile,[0.02409,0.02399]);
  }
  if (activation) {
    assert.equal(t,time('10:27'));
    assert.equal(venue.singleLimits.length,3,s.view().details);
    const requests = venue.calls.slice(start);
    const lastAddOn = requests.findLastIndex(r => r.method === 'POST' && r.orderType === 'LIMIT');
    const entryRequests = requests.slice(0, lastAddOn + 1);
    assert(!entryRequests.some(r=>r.path.endsWith('/quote/klines')));
    assert.equal(entryRequests.filter(r=>r.path.endsWith('/quote/bookTicker')).length,1);
    assert.deepEqual(entryRequests.filter(r=>r.method==='POST').map(r=>r.orderType),
      ['STOP_MARKET','LIMIT','LIMIT']);
    sameCycleRequests = requests.map(({method,path})=>({method,path}));
    acceptedAtFirstFill = venue.events.filter(e=>e.kind==='mock_acceptance' && e.type==='LIMIT').slice(1);
  }
}

assert(acceptedAtFirstFill && capturedProfile);
const orders = venue.singleLimits.map(id=>venue.orders.get(id));
assert.deepEqual(orders.map(order=>+order.price),[0.02417,0.02409,0.02399]);
assert(orders.every(order=>order.type==='LIMIT' && order.timeInForce==='PostOnly' && order.status==='FILLED'));
assert(orders.reduce((sum,o)=>sum+o.price*o.origQty/30,0)<=1);
assert.equal(orders.length,3);
const stops=[...venue.orders.values()].filter(o=>o.type==='STOP_MARKET');
assert.equal(stops.length,1);
assert.equal(stops[0].status,'NEW');
const takes = [...venue.orders.values()].filter(o=>o.type==='TAKE_PROFIT_MARKET');
assert.deepEqual(takes.map(o=>[o.status,+o.stopPrice]), [['NEW',0.03912]]);
assert.deepEqual(venue.calls.filter(r=>r.method==='POST' && r.orderType==='TAKE_PROFIT_MARKET')
  .map(r=>+r.trigger), [0.03912]);
const profileReads = venue.calls.filter(call=>call.profile);
assert.equal(profileReads.length,3);
assert.equal(profileReads.at(-1).until,known);
assert(venue.calls.every(c=>c.method==='GET' || c.method==='POST'));
const proof = {version,symbol:'S-USDT',timeframe:'15m',zoneConfirmed:local(known),
  artifactSha256:createHash('sha256').update(fs.readFileSync(zip)).digest('hex'),
  mode:'Recorded public candles and synthetic quote/order fills; no network',
  prepriced:capturedProfile,profileReads:profileReads.length,
  addOnsAcceptedOnFirstFill:acceptedAtFirstFill,sameCycleRequests,events:venue.events};
fs.writeFileSync(output,JSON.stringify(proof,null,2)+'\n');
console.log('PASS S-USDT 15m: two same-cycle add-ons, three fills and one opposite-zone TP');
