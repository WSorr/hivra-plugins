'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const {join} = require('node:path');
const {setTimeout: delay} = require('node:timers/promises');
const {Venue, HOUR, origin, armedZone } = require('./mock-venue.cjs');

const [profile, auditFile, portText, scenario] = process.argv.slice(2);
assert(profile && auditFile && Number(portText), 'Pass the isolated profile, audit file, and port');
assert(scenario === undefined || ['early-4h', 'restart-buy', 'manual-close'].includes(scenario),
  'Unknown desktop scenario');
const manualClose = scenario === 'manual-close';
const restartBuy = scenario === 'restart-buy' || manualClose;
const earlyTarget = scenario !== undefined;
assert(!fs.existsSync(auditFile), 'Use a fresh audit file');
const venue = new Venue(Math.floor(Date.now() / (4 * HOUR)) * 4 * HOUR);
venue.delay = 0;
venue.rejectFrame = '15m';
const delayed = new Set();
const controlPath = '/openApi/swap/v2/quote/bookTicker';
const pluginId = 'hivra.contract.jack-ventura-first-sweep-mock.v1';
let stage = 'warming';
let first, second, generation, entryReady, firstTargetReady, buyTakeId;
let workspace, restartBefore, restartQuoteMark, restartGeneration, handoffRevision, manualTerminal;
let quoteCount = 0;

function audit(event) {
  fs.appendFileSync(auditFile, JSON.stringify({at: Date.now(), ...event}) + '\n');
}

function state() {
  try {
    const dir = join(profile, 'Library/Application Support/Hivra/capsules');
    for (const owner of fs.readdirSync(dir).filter(name => /^[a-f0-9]{64}$/.test(name))) {
      const file = join(dir, owner, 'plugin_state', pluginId, 'workspace.v1.json');
      if (fs.existsSync(file)) {
        workspace = file;
        return JSON.parse(fs.readFileSync(file, 'utf8'));
      }
    }
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
  return null;
}

function advance() {
  if (stage === 'done') return;
  const checkpoint = state();
  const runner = checkpoint?.first_sweep;
  if (!runner?.generation) return;
  if (!generation) {
    generation = runner.generation;
    audit({event:'start', generation});
  }
  if (!restartBuy) {
    assert.equal(runner.generation, generation, 'A second runner generation would invalidate acceptance');
  } else if (restartGeneration) {
    assert.equal(runner.generation, restartGeneration, 'Unexpected third runner generation');
  }
  const watched = armedZone(runner);
  if (watched && !entryReady) {
    entryReady = true;
    audit({event:'entry-zone-ready', line:watched.line});
  }
  const ready = runner.note.match(/(15m|30m|1h|4h|1d) target ready at ([0-9]+\.[0-9]+)/);
  if (ready && !firstTargetReady) {
    firstTargetReady = true;
    audit({event:'first-target-ready', timeframe:ready[1], price:Number(ready[2])});
  }
  const managed = runner.managed;
  const shield = managed?.protection.find(item => item.stop.status === 'Open' && item.take.status === 'Open');
  switch (stage) {
    case 'warming':
      if (!watched?.buy || ready?.[1] !== (earlyTarget ? '4h' : '30m')) return;
      if (!earlyTarget && !delayed.has('1h')) return;
      if (earlyTarget) assert.equal(runner.review.frames['30m'].calculation.last_open, null);
      assert.equal(venue.batches.length, 0);
      venue.ask = +((watched.line - 0.00002).toFixed(5));
      venue.bid = +(venue.ask - 0.00002).toFixed(5);
      stage = 'crossed-buy';
      audit({event:'crossing', side:'BUY', line:watched.line, ask:venue.ask, bid:venue.bid, generation});
      break;
    case 'crossed-buy':
      if (venue.batches.length !== 1 || !managed) return;
      first = structuredClone(managed.ladder);
      assert.equal(first.target.timeframe, earlyTarget ? '4h' : '30m');
      if (earlyTarget) assert.equal(runner.review.frames['30m'].calculation.last_open, null);
      venue.fill(first.legs[0].id,30);
      stage = 'partial';
      audit({event:'entry-fill', side:'BUY', quantity:30, plan:first});
      break;
    case 'partial':
      if (!shield || shield.stop.quantity !== 30 || shield.take.quantity !== 30) return;
      stage = 'protected';
      audit({event:'protection', side:'BUY', quantity:30, shield});
      if (restartBuy) {
        assert.equal(venue.batches.length, 1);
        assert.equal(venue.openQuantity, 30);
        assert.equal(venue.orders.size, 5);
        restartBefore = structuredClone([...venue.orders.values()]);
        stage = 'await-restart';
        audit({event:'restart-before', generation, revision:checkpoint.assignment_revision,
          openQuantity:venue.openQuantity, orders:restartBefore});
      } else if (earlyTarget) {
        buyTakeId = shield.take.exchange_id;
      } else {
        setTimeout(() => stopBuy(shield), 12000);
      }
      break;
    case 'await-restart':
      if (runner.generation === generation) return;
      assert.equal(managed,null);
      assert(checkpoint.blocked_symbols.includes('DOGE-USDT'));
      assert.match(runner.note,/manual management/);
      restartGeneration = runner.generation;
      handoffRevision = checkpoint.assignment_revision;
      assert.deepEqual([...venue.orders.values()],restartBefore);
      audit({event:'restart-handoff', priorGeneration:generation, generation:restartGeneration,
        revision:checkpoint.assignment_revision, blocked:checkpoint.blocked_symbols, note:runner.note});
      venue.bid = 0.06051;
      venue.ask = 0.06053;
      restartQuoteMark = quoteCount;
      stage = 'restart-outside';
      break;
    case 'restart-outside':
      if (quoteCount < restartQuoteMark + 2) return;
      venue.ask = +((first.zone.line - 0.00002).toFixed(5));
      venue.bid = +(venue.ask - 0.00002).toFixed(5);
      audit({event:'restart-recross', line:first.zone.line, ask:venue.ask, bid:venue.bid});
      restartQuoteMark = quoteCount;
      stage = 'restart-recrossed';
      break;
    case 'restart-recrossed':
      if (quoteCount < restartQuoteMark + 4) return;
      assert.equal(managed,null);
      assert(checkpoint.blocked_symbols.includes('DOGE-USDT'));
      assert.equal(venue.openQuantity,30);
      assert.equal(venue.batches.length,1);
      assert.deepEqual([...venue.orders.values()],restartBefore);
      stage = 'done';
      audit({event:'restart-done', generation:restartGeneration, quoteCount,
        openQuantity:venue.openQuantity, batchCount:venue.batches.length, orders:[...venue.orders.values()]});
      if (manualClose) stage = 'await-manual-close';
      break;
    case 'manual-flat':
      if (checkpoint.blocked_symbols.includes('DOGE-USDT')) return;
      assert.equal(checkpoint.new_entries,false);
      assert.equal(checkpoint.assignment_revision,handoffRevision);
      assert.equal(venue.batches.length,1);
      stage = 'await-new-start';
      audit({event:'manual-close-verified', revision:checkpoint.assignment_revision,
        note:runner.note});
      break;
    case 'await-new-start':
      if (checkpoint.assignment_revision === handoffRevision) return;
      assert.equal(checkpoint.assignment_revision,handoffRevision+1);
      assert.equal(checkpoint.new_entries,true);
      assert.equal(venue.batches.length,1);
      stage = 'new-start-outside';
      audit({event:'new-start', revision:checkpoint.assignment_revision,generation:runner.generation});
      break;
    case 'new-start-outside':
      if (!watched?.buy) return;
      venue.ask = +((watched.line - 0.00002).toFixed(5));
      venue.bid = +(venue.ask - 0.00002).toFixed(5);
      stage = 'new-start-crossed';
      audit({event:'new-start-crossing', line:watched.line, ask:venue.ask, bid:venue.bid});
      break;
    case 'new-start-crossed':
      if (venue.batches.length!==2 || !managed
          || !managed.ladder.legs.every(leg=>leg.status==='Open')) return;
      const newIds = managed.ladder.legs.map(leg=>leg.id);
      assert.equal(new Set(newIds).size,3);
      assert(newIds.every(id=>!manualTerminal.some(order=>order.clientOrderId===id)));
      restartQuoteMark = quoteCount;
      stage = 'new-ladder-open';
      audit({event:'new-ladder', legs:managed.ladder.legs, target:managed.ladder.target});
      break;
    case 'new-ladder-open':
      if (quoteCount < restartQuoteMark + 4) return;
      assert.equal(venue.batches.length,2);
      assert.equal(venue.openQuantity,0);
      assert.deepEqual([...venue.orders.values()].slice(0,manualTerminal.length),manualTerminal);
      assert.equal([...venue.orders.values()].filter(o=>o.status==='NEW').length,3);
      stage = 'done';
      audit({event:'manual-reentry-done', batchCount:venue.batches.length, orders:[...venue.orders.values()]});
      break;
    case 'protected': {
      if (!earlyTarget) return;
      assert.deepEqual(managed.ladder.target, first.target);
      assert.equal(shield?.take.exchange_id, buyTakeId);
      const frame = runner.review.frames['30m'];
      const span = 30 * 60 * 1000;
      const expected = Math.floor(Date.now() / span) * span - span;
      if (frame.calculation.last_open !== expected) return;
      const zone = frame.buyside.find(candidate =>
        !candidate.touched && candidate.sweep === null && candidate.bottom > venue.ask);
      if (!zone) return;
      const take = [...venue.orders.values()].find(order => order.orderID === buyTakeId);
      assert.equal(take.status, 'NEW');
      assert.equal(Number(take.stopPrice), first.target.price);
      assert.equal(Number(take.origQty), 30);
      const buyTakeOrders = [...venue.orders.values()].filter(order =>
        order.type === 'TAKE_PROFIT_MARKET' && order.side === 'SELL');
      assert.equal(buyTakeOrders.length, 1, 'The mock venue received a replacement BUY take-profit');
      audit({event:'target-stability', original:first.target, current:managed.ladder.target,
        available30m:zone.line, lastClosed30m:expected, exchangeTake:take});
      stage = 'target-verified';
      setTimeout(() => stopBuy(shield), 18000);
      break;
    }
    case 'sweeping-buy':
      if (managed || !runner.last_closed?.includes('closed · SL')) return;
      assert.equal(venue.openQuantity,0);
      assert(venue.batches[0].every(o=>venue.orders.get(o.clientOrderId).status === 'CANCELLED'));
      audit({event:'ladder-clean', side:'BUY', result:runner.last_closed});
      venue.bid = 0.06400;
      venue.ask = 0.06402;
      stage = 'outside-sell';
      break;
    case 'outside-sell':
      if (watched?.buy !== false || ready?.[1] !== '30m') return;
      venue.ask = +((watched.line + 0.00004).toFixed(5));
      venue.bid = +(venue.ask - 0.00002).toFixed(5);
      stage = 'crossed-sell';
      audit({event:'crossing', side:'SELL', line:watched.line, ask:venue.ask, bid:venue.bid, generation});
      break;
    case 'crossed-sell':
      if (venue.batches.length !== 2 || !managed) return;
      second = structuredClone(managed.ladder);
      assert.equal(second.target.timeframe, '30m');
      venue.fill(second.legs[0].id,second.legs[0].quantity);
      stage = 'filled-sell';
      audit({event:'entry-fill', side:'SELL', quantity:second.legs[0].quantity, plan:second});
      break;
    case 'filled-sell':
      if (!shield || shield.stop.quantity !== second.legs[0].quantity || shield.take.quantity !== second.legs[0].quantity) return;
      stage = 'protected-sell';
      audit({event:'protection', side:'SELL', quantity:shield.take.quantity, shield});
      setTimeout(() => {
        venue.fill(shield.take.exchange_id,shield.take.quantity);
        stage = 'sweeping-sell';
        audit({event:'exit-fill', side:'SELL', quantity:shield.take.quantity, exit:'TP'});
      }, 8000);
      break;
    case 'sweeping-sell':
      if (managed || !runner.last_closed?.includes('closed · TP')) return;
      assert.equal(venue.openQuantity,0);
      assert.equal(venue.batches.length,2);
      assert([...venue.orders.values()].every(o=>!['NEW','PARTIALLYFILLED'].includes(o.status)));
      stage = 'done';
      audit({event:'done', generation, quoteCount, result:runner.last_closed, orders:[...venue.orders.values()]});
      break;
  }
}

function stopBuy(shield) {
  venue.fill(shield.stop.exchange_id,30);
  stage = 'sweeping-buy';
  audit({event:'exit-fill', side:'BUY', quantity:30, exit:'SL'});
}

setInterval(advance,250);
http.createServer(async (req,res) => {
  try {
    if (req.method === 'GET' && req.url === '/stage') {
      res.end(JSON.stringify({stage, quoteCount, generation, delayed:[...delayed], workspace}));
      return;
    }
    if (req.method==='POST' && req.url==='/owner/close' && manualClose && stage==='await-manual-close') {
      const close = venue.order({type:'MARKET', quantity:String(venue.openQuantity),
        reduceOnly:'true', side:'SELL', positionSide:'BOTH'});
      venue.fill(close.orderID,Number(close.origQty));
      for (const order of venue.orders.values()) {
        if (['NEW','PARTIALLYFILLED'].includes(order.status)) order.status = 'CANCELLED';
      }
      assert.equal(venue.openQuantity,0);
      manualTerminal=structuredClone([...venue.orders.values()]);
      stage='manual-flat';
      audit({event:'manual-flat', actor:'mock-owner', openQuantity:venue.openQuantity,
        openOrders:[], orders:manualTerminal});
      venue.bid=0.06051;
      venue.ask=0.06053;
      res.end(JSON.stringify({openQuantity:0,openOrders:0}));
      return;
    }
    assert.equal(req.method,'POST');
    assert.equal(req.url,'/exchange');
    let body = '';
    for await (const chunk of req) body += chunk;
    const {method, path, query, signed} = JSON.parse(body);
    const target = new URL(path, origin);
    assert.equal(target.origin, origin);
    target.search = new URLSearchParams(query);
    const interval = query.interval ?? null;
    const slow = path.endsWith('/klines') && ['4h','15m','1h'].includes(interval) && !delayed.has(interval);
    if (slow) delayed.add(interval);
    const started = Date.now();
    if (path === controlPath) quoteCount++;
    audit({event:'request', method, path, interval, delayed:slow, signed, stage});
    venue.now = started;
    // Snapshot the response at request time, then delay only its delivery.
    const result = venue.answer({url:target.href, method, auth:signed});
    if (slow) await delay(12000);
    audit({event:'response', method, path, interval, delayed:slow, started, durationMs:Date.now()-started});
    res.setHeader('content-type','application/json');
    res.end(JSON.stringify({status:result.status, body:result.body}));
  } catch (error) {
    audit({event:'error', message:error.message});
    res.writeHead(500).end('Mock fixture request failed');
    process.exitCode = 1;
  }
}).listen(Number(portText), '127.0.0.1', () => audit({event:'listening',port:Number(portText)}));
