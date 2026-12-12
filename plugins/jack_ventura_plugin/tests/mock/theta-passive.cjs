'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {gunzipSync} = require('node:zlib');
const {venueCode} = require('./mock-venue.cjs');
const source = JSON.parse(gunzipSync(fs.readFileSync(path.join(__dirname,
  '../fixtures/THETA-USDT-5m-20261209.json.gz'))));
const span = 300000;

// Only candles and contract/book geometry are recorded. The clock, transport
// delays, exchange order receipts and the later move to the limit are simulated.
function configure(venue, {slow = true, recheck = 'outside', hedge = true} = {}) {
  const stats = {pages:0, closed:0, checks:0, books:0, latency:0};
  venue.now = source.end_exclusive_ms + 30000;
  venue.delay = 0;
  venue.dualSidePosition = hedge;
  venue.moveBook(0.1152, 0.1155);
  const answer = venue.answer.bind(venue);
  let preflight = null;
  venue.answer = req => {
    const url = new URL(req.url);
    if (url.pathname.endsWith('/quote/klines')) {
      assert(req.background && req.method === 'GET' && !req.auth);
      assert.equal(url.searchParams.get('symbol'), source.symbol);
      assert.equal(url.searchParams.get('interval'), '5m');
      const start = Number(url.searchParams.get('startTime')), n = Number(url.searchParams.get('limit'));
      const i = (start - source.first_open_ms) / span;
      assert(Number.isInteger(i) && i >= 0 && i+n <= source.data.length);
      assert.equal(Number(url.searchParams.get('endTime')), start+n*span);
      assert(start+n*span <= venue.now);
      const rows = source.data.slice(i,i+n).map(([open,high,low,close,volume],j) =>
        ({time:start+j*span,open,high,low,close,volume}));
      stats.pages++; stats.closed += n;
      return venueCode(req,rows.reverse());
    }
    if (url.pathname.endsWith('/quote/contracts')) {
      return venueCode(req,[{symbol:source.symbol, launchTime:1634313600000, status:1,
        apiStateOpen:'true',pricePrecision:4,quantityPrecision:1,tradeMinQuantity:17.4,tradeMinUSDT:2}]);
    }
    if (url.pathname.endsWith('/user/positions') && !venue.sent.length) {
      preflight = venue.now;
      stats.checks++;
    }
    if (preflight !== null && req.auth && req.method === 'GET' && slow) venue.now += 3200;
    if (preflight !== null && url.pathname.endsWith('/quote/bookTicker')) {
      stats.books++;
      if (recheck === 'old-account') venue.now += 61000;
      stats.latency = venue.now - preflight;
      preflight = null;
      if (recheck === 'inside') venue.moveBook(0.1171,0.1172);
      if (recheck === 'stale') return venueCode(req,{book_ticker:{symbol:source.symbol,
        bid_price:venue.bid,ask_price:venue.ask,time:venue.now-16001}});
    }
    return answer(req);
  };
  return stats;
}

function coldStart(session, hybrid, options) {
  let stats;
  const s = session({mode:hybrid,tf:'5m',instrument:source.symbol,fixture:venue => {
    stats=configure(venue, options);
  }});
  for (let i=0; i<200 && stats.books===0; i++) s.tick(100);
  assert(stats.pages > 1 && stats.closed >= 5000, 'Start must reconstruct the zones from public candles');
  assert(s.frame().buyside.some(z => z.line===0.1165 && z.top < 0.1166 && !z.sweep));
  assert(s.frame().buyside.some(z => z.line===0.1169 && z.top > 0.1170 && !z.sweep));
  return {s,stats};
}

function tests({session, hybrid, test}) {
  for (const slow of [false,true]) test('THETA cold Hybrid Start selects a tradable tick with '+(slow?'slow':'fast')+' preflight', () => {
    const {s,stats}=coldStart(session,hybrid,{slow});
    assert.equal(s.venue.sent.length,1,s.view().message);
    if (slow) assert(stats.latency>15000);
    const [order]=s.venue.orders.values();
    assert.deepEqual([order.side,order.positionSide,order.type,order.timeInForce,order.price,order.status],
      ['SELL','SHORT','LIMIT','PostOnly','0.1170','NEW']);
    assert.equal(s.state().stage_one.zone.line,0.1169);
    s.reload(); s.tick(); s.venue.moveBook(0.1170,0.1171); s.tick(); s.reload(); s.tick();
    assert.equal(s.venue.sent.length,1);
    assert.equal(order.status,'FILLED');
    assert(s.venue.openQuantity>0 && s.venue.openSide==='SHORT');
    console.log('THETA_COLD_START '+JSON.stringify({slow,...stats,price:order.price,qty:order.executedQty,
      direction:order.positionSide,status:order.status,submissions:s.venue.sent.length}));
  });
  for(const [recheck,reason] of [['inside',/left the entry side/],['stale',/Fresh BingX bid and ask/],
    ['old-account',/fresh flat-position check/]]) test('THETA cold Start refuses preflight: '+recheck, () => {
    const {s}=coldStart(session,hybrid,{recheck});
    assert.equal(s.venue.sent.length,0);
    assert.match(s.view().message,reason);
  });
  test('One limit keeps its own midpoint and one-way mode after a slow THETA preflight', () => {
    const {s}=coldStart(session,'One limit',{hedge:false});
    const [order]=s.venue.orders.values();
    assert.deepEqual([order.side,order.positionSide,order.price,order.timeInForce],['SELL','BOTH','0.1172','GTC']);
  });
  test('A sub-tick BUY zone stays unused and does not starve a newly confirmed deeper BUY', () => {
    let stats;
    const s=session({mode:hybrid,tf:'5m',instrument:source.symbol,fixture:venue=>{stats=configure(venue,{slow:false});}});
    const at=source.end_exclusive_ms-span;
    const zone=(line,bottom,origin)=>({line,bottom,top:line+0.0001,origin_ms:origin,first_known_ms:at,revised_ms:at,touched:false,sweep:null});
    s.state().review.listing_ms=1634313600000;
    s.frame().calculation.last_open=at;
    s.frame().sellside=[zone(0.1151,0.11505,at-2*span)];
    s.tick();
    assert.match(s.view().message,/none of 1 eligible 5m zones contains a tradable entry tick/);
    assert.equal(stats.checks,0);
    assert.equal(s.venue.sent.length,0);
    s.frame().sellside.push(zone(0.1149,0.1145,at-span));
    s.tick();
    const [order]=s.venue.orders.values();
    assert.deepEqual([order.side,order.positionSide,order.price],['BUY','LONG','0.1148']);
  });
}

module.exports = {configure,coldStart,tests};
