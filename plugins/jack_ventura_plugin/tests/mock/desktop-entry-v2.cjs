'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const {join} = require('node:path');
const {Venue, HOUR, origin, armedZone } = require('./mock-venue.cjs');
const pluginId = process.env.JACK_PLUGIN_ID ?? 'hivra.contract.jack-ventura-first-sweep-mock.v1';

const [profile, journal, portText] = process.argv.slice(2);
assert(profile && journal && Number(portText));
assert(!fs.existsSync(journal), 'Use a fresh audit journal');
const venue = new Venue(Math.floor(Date.now() / (4 * HOUR)) * 4 * HOUR);
venue.delay = 0;
venue.rejectFrame = '15m';
let stage = 'warming';
let generation;
let firstIds;
let quoteCount = 0;

function audit(event) {
  fs.appendFileSync(journal, JSON.stringify({at:Date.now(), ...event}) + '\n');
}

function checkpoint() {
  const root = join(profile, 'Library/Application Support/Hivra/capsules');
  if (!fs.existsSync(root)) return null;
  const bindingFile = '/var/lib/hivra-workspace/runner.json';
  if (!fs.existsSync(bindingFile)) return null;
  const binding = JSON.parse(fs.readFileSync(bindingFile));
  for (const owner of [binding.owner].filter(name=>/^[a-f0-9]{64}$/.test(name))) {
    const file = join(root,owner,'plugin_state',pluginId,'workspace.v1.json');
    if (fs.existsSync(file)) return JSON.parse(fs.readFileSync(file));
  }
  return null;
}

function advance() {
  if (stage === 'done' || stage === 'error') return;
  const state = checkpoint();
  const runner = state?.first_sweep;
  if (!runner?.generation) return;
  if (state.engine.settings.entry_mode === undefined) return;
  if (!generation) {
    generation = runner.generation;
    assert.equal(state.engine.settings.symbol,'DOGE-USDT');
    assert.equal(state.engine.settings.entry_mode,pluginId.includes('entry-v2-sandbox')
      ? 'First Sweep (Market + 2 limits)' : 'First Sweep (3 limits)');
    assert.equal(state.engine.settings.zone_timeframe,'4h');
    audit({event:'start',generation,settings:state.engine.settings});
  }
  assert.equal(runner.generation,generation,'Only one Start is permitted');
  const watched = armedZone(runner);
  const plan = runner.stage_one;
  switch (stage) {
    case 'warming':
      if (!watched?.buy) return;
      assert.equal(venue.sent.length,0);
      venue.ask = +((watched.line - 0.00002).toFixed(5));
      venue.bid = +(venue.ask - 0.00002).toFixed(5);
      stage = 'crossed-buy';
      audit({event:'crossing',side:'BUY',line:watched.line,ask:venue.ask,quoteCount});
      return;
    case 'crossed-buy':
      if (!plan || plan.orders[2].leg.status === 'Planned' || plan.stops[0]?.status !== 'Open' || plan.takes[0]?.status !== 'Open') return;
      assert.deepEqual(plan.orders.map(row=>row.kind),['MARKET','LIMIT','LIMIT']);
      assert.equal(venue.sent.length,5);
      firstIds = plan.orders.map(row=>row.leg.id);
      assert.equal(plan.stops[0].quantity,plan.orders[0].leg.filled);
      assert.equal(plan.takes[0].quantity,plan.orders[0].leg.filled);
      audit({event:'first-protected',entries:plan.orders,stops:plan.stops,takes:plan.takes,target:plan.target});
      venue.fill(firstIds[1],10);
      stage = 'partial-buy';
      return;
    case 'partial-buy':
      if (!plan || plan.stops.length !== 2 || plan.takes.length !== 2 || plan.stops.some(row=>row.status !== 'Open') || plan.takes.some(row=>row.status !== 'Open')) return;
      assert.equal(plan.stops.reduce((sum,row)=>sum+row.quantity,0),venue.openQuantity);
      assert.equal(plan.takes.reduce((sum,row)=>sum+row.quantity,0),venue.openQuantity);
      audit({event:'partial-protected',quantity:venue.openQuantity,entries:plan.orders,stops:plan.stops,takes:plan.takes});
      for (const stop of plan.stops) venue.fill(stop.exchange_id ?? stop.id,stop.quantity);
      stage = 'closing-buy';
      return;
    case 'closing-buy':
      if (plan) return;
      assert.match(runner.last_closed,/SL/);
      assert.equal(venue.openQuantity,0);
      assert.equal([...venue.orders.values()].filter(row=>['NEW','PARTIALLYFILLED'].includes(row.status)).length,0);
      audit({event:'first-closed',result:runner.last_closed});
      venue.bid = 0.06400;
      venue.ask = 0.06402;
      stage = 'warming-sell';
      return;
    case 'warming-sell':
      if (watched?.buy !== false) return;
      venue.ask = +((watched.line + 0.00004).toFixed(5));
      venue.bid = +(venue.ask - 0.00002).toFixed(5);
      audit({event:'crossing',side:'SELL',line:watched.line,ask:venue.ask,quoteCount});
      stage = 'crossed-sell';
      return;
    case 'crossed-sell':
      if (!plan || plan.orders[2].leg.status === 'Planned' || plan.stops[0]?.status !== 'Open' || plan.takes[0]?.status !== 'Open') return;
      assert.equal(venue.sent.length,12);
      assert.deepEqual(plan.orders.map(row=>row.kind),['MARKET','LIMIT','LIMIT']);
      assert.equal(plan.stops[0].quantity,plan.orders[0].leg.filled);
      assert.equal(plan.takes[0].quantity,plan.orders[0].leg.filled);
      audit({event:'second-protected',entries:plan.orders,stops:plan.stops,takes:plan.takes,target:plan.target});
      venue.fill(plan.takes[0].exchange_id ?? plan.takes[0].id,plan.takes[0].quantity);
      stage = 'closing-sell';
      return;
    case 'closing-sell':
      if (plan) return;
      assert.match(runner.last_closed,/TP/);
      assert.equal(venue.openQuantity,0);
      assert.equal([...venue.orders.values()].filter(row=>['NEW','PARTIALLYFILLED'].includes(row.status)).length,0);
      stage = 'done';
      audit({event:'done',generation,result:runner.last_closed,orders:[...venue.orders.values()]});
      return;
  }
}

setInterval(() => {
  try { advance(); }
  catch (error) { stage = 'error'; audit({event:'error',message:error.stack}); process.exitCode = 1; }
},250);

http.createServer(async (req,res) => {
  try {
    if (req.method === 'GET' && req.url === '/stage') {
      res.setHeader('content-type','application/json');
      res.end(JSON.stringify({stage,generation,quoteCount,sent:venue.sent.length}));
      return;
    }
    assert.equal(req.method,'POST');
    assert.equal(req.url,'/exchange');
    let body = '';
    for await (const chunk of req) body += chunk;
    const {method,path,query,signed} = JSON.parse(body);
    const target = new URL(path,origin);
    assert.equal(target.origin,origin);
    target.search = new URLSearchParams(query);
    venue.now = Date.now();
    const result = venue.answer({url:target.href,method,auth:signed});
    if (path.endsWith('/bookTicker')) quoteCount++;
    audit({event:'exchange',stage,method,path,interval:query.interval??null,
      clientOrderId:query.clientOrderId??null,orderId:query.orderId??null,
      type:query.type??null,quantity:query.quantity??null,
      status:result.status??null});
    res.setHeader('content-type','application/json');
    res.end(JSON.stringify({status:result.status,body:result.body}));
  } catch (error) {
    stage = 'error'; audit({event:'error',message:error.stack});
    res.writeHead(500).end('Isolated venue error');
    process.exitCode = 1;
  }
}).listen(Number(portText),'0.0.0.0',()=>audit({event:'listening',port:Number(portText)}));
