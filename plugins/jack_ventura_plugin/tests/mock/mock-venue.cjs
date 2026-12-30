'use strict';

const assert = require('node:assert/strict');
const HOUR = 3600000;
const defaultAnchor = Math.floor(1796190300000 / (4 * HOUR)) * 4 * HOUR;
const symbol = 'DOGE-USDT';
const liveWire = process.env.JACK_LIVE_WIRE === '1';
const origin = process.env.JACK_VENUE_ORIGIN ?? (liveWire ? 'https://open-api.bingx.com' : 'https://bingx-mock.invalid');
assert(['https://open-api.bingx.com','https://bingx-mock.invalid'].includes(origin));
const span = {'4h':4*HOUR,'15m':HOUR/4,'30m':HOUR/2,'1h':HOUR,'1d':24*HOUR};
const venueCode = (request, data, code = 0) => ({
  id: request.id, outcome: 'response', status: 200, body: JSON.stringify({code, data}),
});

function candle(frame, time, anchor, dailyEntry = false) {
  const offset = (time - Math.floor(anchor / span[frame]) * span[frame]) / span[frame];
  const highPivots = [-48, -28, -8];
  const lowPivots = [-58, -38, -18];
  let [o, h, l, c] = [105, 106, 104, 105];
  if (frame === '4h' || (frame === '1d' && dailyEntry)) {
    const buyLine = frame === '1d' ? 98 : 100;
    const sellLine = frame === '1d' ? 110 : 108;
    if (lowPivots.includes(offset)) l = buyLine + (offset === -38 ? 0.3 : offset === -18 ? 0.2 : 0);
    if (highPivots.includes(offset)) h = sellLine + (offset === -28 ? 0.3 : offset === -8 ? 0.2 : 0);
  } else {
    const target = {'15m': 114, '30m': 111, '1h': 112, '1d': 113}[frame];
    if (lowPivots.includes(offset)) h = target + (offset === -38 ? 0.3 : offset === -18 ? 0.2 : 0);
    if (highPivots.includes(offset)) l = 101.5;
  }
  return {time, open:(o*0.0006).toFixed(7), high:(h*0.0006).toFixed(7),
    low:(l*0.0006).toFixed(7), close:(c*0.0006).toFixed(7), volume:'10000'};
}

class Venue {
  constructor(marketAnchor = defaultAnchor, instrument = symbol) {
    this.anchor = marketAnchor;
    this.symbol = instrument;
    this.now = this.anchor + 60000;
    this.orders = new Map();
    this.batches = [];
    this.singleLimits = [];
    this.sent = [];
    this.bid = 0.06051;
    this.ask = 0.06053;
    this.lastTrade = null;
    this.openQuantity = 0;
    this.openSide = 'LONG';
    this.dualSidePosition = false;
    this.mode = 'normal';
    this.calls = [];
    this.delay = 180;
    this.rejectFrame = null;
    this.backgroundSlot = null;
    this.historyDelay = 0;
    this.dailyEntry = false;
    this.contracts = [instrument];
  }

  order(fields) {
    assert(!fields.clientOrderId || !this.orders.has(fields.clientOrderId), 'An order ID was sent twice');
    const positionClose = fields.closePosition === 'true';
    if ([true, 'true'].includes(this.dualSidePosition)) {
      assert.equal(fields.positionSide, (fields.side === 'BUY') !== positionClose ? 'LONG' : 'SHORT');
      if (positionClose) assert(['STOP_MARKET','TAKE_PROFIT_MARKET'].includes(fields.type));
      else {
        assert.equal(fields.type,'LIMIT');
        assert.equal(fields.timeInForce,'PostOnly');
      }
      assert.equal(fields.reduceOnly, undefined);
    } else {
      assert.equal(fields.positionSide, 'BOTH');
    }
    const order = {
      symbol:fields.symbol ?? this.symbol, clientOrderId:fields.clientOrderId ?? '', positionSide:fields.positionSide, side:fields.side,
      orderID:liveWire ? String(90071992547409930n + BigInt(this.orders.size)) : String(1000 + this.orders.size), type:fields.type, price:fields.price ?? '0',
      timeInForce:fields.timeInForce,
      stopPrice:fields.stopPrice ?? '0', reduceOnly:fields.reduceOnly === 'true',
      ...(positionClose ? {closePosition:true,workingType:fields.workingType} : {}),
      origQty:fields.quantity, executedQty:'0', avgPrice:'0', status:'NEW',
    };
    this.orders.set(order.clientOrderId || order.orderID, order);
    this.sent.push(order.clientOrderId || order.orderID);
    return order;
  }

  fill(id, quantity) {
    const order = this.orders.get(id) ?? [...this.orders.values()].find(row => row.orderID === id);
    assert(order);
    assert(['NEW','PARTIALLYFILLED'].includes(order.status));
    const total = Number(order.executedQty) + quantity;
    assert(total <= Number(order.origQty));
    const price = Number(order.price) || Number(order.stopPrice) ||
      (order.side === 'BUY' ? this.ask : this.bid);
    order.avgPrice = String(
      (Number(order.executedQty) * Number(order.avgPrice) + quantity * price) / total);
    order.executedQty = String(total);
    order.status = total === Number(order.origQty) ? 'FILLED' : 'PARTIALLYFILLED';
    order.updateTime = this.now;
    if (order.reduceOnly) this.openQuantity -= quantity;
    else {
      this.openQuantity += quantity;
      this.openSide = order.side === 'BUY' ? 'LONG' : 'SHORT';
    }
    assert(this.openQuantity >= 0);
  }

  moveBook(bid, ask, tradePrice) {
    assert(bid > 0 && ask >= bid);
    if (tradePrice !== undefined) assert(tradePrice >= bid && tradePrice <= ask);
    this.bid = bid;
    this.ask = ask;
    this.lastTrade = tradePrice ?? null;
    for (const order of this.orders.values()) {
      if (order.timeInForce !== 'PostOnly' || !['NEW', 'PARTIALLYFILLED'].includes(order.status)) continue;
      const price = Number(order.price);
      if (order.side === 'BUY' ? ask <= price : bid >= price) {
        this.fill(order.clientOrderId, Number(order.origQty) - Number(order.executedQty));
      }
    }
    for (const order of this.orders.values()) {
      if (!order.closePosition || order.status !== 'NEW' || this.openQuantity === 0) continue;
      const direction = order.side === 'SELL' ? 'LONG' : 'SHORT';
      assert.equal(direction, this.openSide);
      const takeProfit = order.type === 'TAKE_PROFIT_MARKET';
      const price = tradePrice ?? (order.side === 'SELL' ? bid : ask);
      const rising = (order.side === 'SELL') === takeProfit;
      if (rising ? price >= +order.stopPrice : price <= +order.stopPrice) {
        order.executedQty = String(this.openQuantity);
        order.avgPrice = String(price);
        order.status = 'FILLED';
        order.updateTime = this.now;
        this.openQuantity = 0;
      }
    }
  }

  background(request) {
    assert(request.background && request.method === 'GET' && !request.auth);
    if (!this.backgroundSlot) {
      this.backgroundSlot = {
        url: request.url,
        readyAt: this.now + this.historyDelay,
        result: this.answer(request),
      };
      return {id:request.id,outcome:'pending'};
    }
    const slot = this.backgroundSlot;
    assert.equal(slot.url,request.url);
    if (this.now < slot.readyAt) return {id:request.id,outcome:'pending'};
    this.backgroundSlot = null;
    return {...slot.result,id:request.id};
  }

  answer(request) {
    const url = new URL(request.url);
    assert.equal(url.origin, origin);
    assert(!request.body && typeof request.method === 'string');
    this.calls.push({method:request.method, path:url.pathname, now:this.now,
      signed:!!request.auth, interval:url.searchParams.get('interval'),
      orderId:url.searchParams.get('orderId'), orderType:url.searchParams.get('type'),
      trigger:url.searchParams.get('stopPrice')});
    this.now += this.evidence === 'stale' && liveWire && request.auth ? 6001 : this.delay;
    const q = Object.fromEntries(url.searchParams);
    const success = data => {
      const result = venueCode(request, data);
      if (liveWire) return result;
      const envelope = JSON.parse(result.body);
      envelope.observedAt = this.now - (this.evidence === 'stale' ? 60000 : 0);
      if (['/openApi/swap/v2/user/positions','/openApi/swap/v2/trade/openOrders'].includes(url.pathname)) {
        envelope.symbol = q.symbol;
        envelope.complete = this.evidence !== 'incomplete';
      }
      result.body = JSON.stringify(envelope);
      return result;
    };
    switch (url.pathname) {
      case '/openApi/swap/v2/server/time':
        assert(!request.auth);
        return success({serverTime:this.now});
      case '/openApi/swap/v2/quote/bookTicker':
        assert(!request.auth);
        return success({book_ticker:{symbol:q.symbol ?? this.symbol,bid_price:this.bid,ask_price:this.ask,time:this.now}});
      case '/openApi/swap/v2/quote/ticker':
        assert(!request.auth && request.method === 'GET');
        return success({symbol:q.symbol ?? this.symbol,bidPrice:String(this.bid),askPrice:String(this.ask),
          lastPrice:String(this.lastTrade ?? (this.bid + this.ask) / 2),closeTime:this.now});
      case '/openApi/swap/v2/quote/contracts':
        assert(!request.auth);
        return success((q.symbol ? [q.symbol] : this.contracts).map(contract=>({symbol:contract,
          launchTime:1635350400000, pricePrecision:5, quantityPrecision:0,
          tradeMinQuantity:1,tradeMinUSDT:2,status:1,apiStateOpen:'true'})));
      case '/openApi/swap/v3/quote/klines': {
        assert(!request.auth);
        if (this.rejectFrame === q.interval) return venueCode(request, [], 100500);
        const first = Number(q.startTime);
        const end = Number(q.endTime);
        const n = Number(q.limit);
        assert.equal(end - first, n * span[q.interval]);
        assert(end <= this.now);
        return success(Array.from({length:n}, (_, i) => candle(q.interval, first + i * span[q.interval], this.anchor, this.dailyEntry)));
      }
      case '/openApi/account/v1/uid':
        assert(request.auth);
        return success({uid:this.evidence === 'other-account' ? '123456780' : '123456789'});
      case '/openApi/swap/v3/user/balance':
        assert(request.auth);
        return success([{asset:'USDT',availableMargin:'1.0'}]);
      case '/openApi/swap/v2/trade/leverage':
        assert(request.auth);
        return success({longLeverage:300,shortLeverage:300});
      case '/openApi/swap/v1/positionSide/dual':
        assert(request.auth && request.method === 'GET');
        return success({dualSidePosition:this.dualSidePosition});
      case '/openApi/swap/v2/user/positions':
        assert(request.auth);
        return success(this.openQuantity && (!q.symbol || q.symbol === this.symbol) ? [{symbol:this.symbol,positionAmt:String(this.openQuantity),
          positionSide:this.openSide,positionId:'888',avgPrice:'0.06'}] : []);
      case '/openApi/swap/v2/trade/openOrders':
        assert(request.auth);
        const orders = Array.from(this.orders.values()).filter(o =>
          (!q.symbol || o.symbol === q.symbol) && ['NEW', 'PARTIALLYFILLED'].includes(o.status));
        if (liveWire) {
          if (this.evidence === 'incomplete') return success({orders:null});
          if (this.evidence === 'without-conditionals') return success([{symbol:'ETH-USDT'}]);
          if (this.otherOrders) {
            return success({orders: [...this.otherOrders, ...orders], hasMore: this.evidence === 'paged'});
          }
          return success(orders);
        }
        return success({
          includesConditional: this.evidence !== 'without-conditionals',
          orders,
        });
      case '/openApi/swap/v2/trade/batchOrders': {
        assert(request.auth && request.method === 'POST');
        const orders = JSON.parse(q.batchOrders);
        assert.equal(orders.length,3);
        assert(orders.every(o => o.type === 'LIMIT' && o.timeInForce === 'GTC'));
        assert.equal(new Set(orders.map(o => o.clientOrderId)).size,3);
        this.batches.push(orders);
        const accepted = [];
        const failed = [];
        for (const [i, order] of orders.entries()) {
          if (this.mode === 'reject' && i === 1) failed.push({clientOrderId:order.clientOrderId,code:101001});
          else accepted.push(this.order(order));
        }
        if (this.mode === 'lost') return {id:request.id,outcome:'unknown'};
        return success({orders:accepted,errors:failed});
      }
      case '/openApi/swap/v2/trade/order': {
        assert(request.auth);
        if (request.method === 'POST') {
          if (q.type === 'MARKET') {
            assert.equal(q.price, undefined);
            assert.equal(q.timeInForce, undefined);
            assert.match(q.clientOrderId, /^[0-9a-f]{40}$/);
            const order = this.order(q);
            this.fill(order.clientOrderId, Number(q.quantity));
            return this.mode === 'lost' ? {id:request.id,outcome:'unknown'} : success({order});
          }
          if (q.type === 'LIMIT') {
            assert(['GTC', 'PostOnly'].includes(q.timeInForce));
            if (q.timeInForce === 'PostOnly') {
              const price = Number(q.price);
              assert(q.side === 'BUY' ? price < this.ask : price > this.bid, 'Post-only limit must rest');
            }
            const order = this.order(q);
            this.singleLimits.push(order.clientOrderId);
            return this.mode === 'lost' ? {id:request.id,outcome:'unknown'} : success({order});
          }
          assert(['STOP_MARKET','TAKE_PROFIT_MARKET'].includes(q.type));
          if (q.closePosition === 'true') {
            assert(liveWire);
            assert.equal(q.reduceOnly,undefined);
            assert.equal(q.workingType,'CONTRACT_PRICE');
            assert.equal(+q.quantity,this.openQuantity);
            if (q.type === 'TAKE_PROFIT_MARKET' &&
                !(q.side === 'SELL'
                  ? +q.stopPrice > Math.max(this.ask, this.lastTrade ?? this.ask)
                  : +q.stopPrice < Math.min(this.bid, this.lastTrade ?? this.bid))) {
              return venueCode(request, {}, 100500);
            }
          } else assert.equal(q.reduceOnly,'true');
          if (liveWire) assert.equal(q.clientOrderId,undefined);
          else assert.match(q.clientOrderId, /^[0-9a-f]{40}$/);
          assert(Number(q.quantity) <= this.openQuantity);
          const order = this.order(q);
          if (this.loseProtectionReply) return {id:request.id,outcome:'unknown'};
          if (!liveWire) return success({order});
          const {executedQty, reduceOnly, ...receipt} = order;
          return success({order:{...receipt,workingType:q.workingType}});

        }
        const order = q.clientOrderId ? this.orders.get(q.clientOrderId)
          : [...this.orders.values()].find(row => row.orderID === q.orderId);
        if (!order) return venueCode(request, {}, 109421);
        if (request.method === 'DELETE') {
          assert(['NEW','PARTIALLYFILLED'].includes(order.status), 'Cancellation targeted terminal order');
          if (this.lateFill && order.type === 'LIMIT') {
            this.fill(order.clientOrderId,this.lateFill);
            this.lateFill = 0;
          }
          order.status = 'CANCELLED';
        } else assert.equal(request.method,'GET');
        return success({order});
      }
      default: assert.fail('Unexpected offline call: ' + url.pathname);
    }
  }
}

function armedZone(runner, buy) {
  const saved = runner.zone_watches ?? (runner.watched ? [runner.watched] : []);
  const watches = Array.isArray(saved) ? saved : saved.watches.map(
    ([buy, origin_ms, known_ms, line, far, index, entered]) => [
      {buy, origin_ms, known_ms, line, far}, {previous:saved.quotes[index], entered},
    ]
  );
  const quote = runner.last_quote;
  const distance = zone => Math.abs(zone.line - (zone.buy ? quote?.ask : quote?.bid));
  return watches
    .filter(([zone, watch]) => (buy === undefined || zone.buy === buy) &&
      (!quote || (watch.previous && !watch.entered &&
        (zone.buy ? watch.previous.ask > zone.line : watch.previous.bid < zone.line))))
    .map(([zone]) => zone)
    .sort((a, b) => distance(a) - distance(b) || a.origin_ms - b.origin_ms)[0];
}

module.exports = {Venue, symbol, venueCode, defaultAnchor, HOUR, origin, liveWire, armedZone};
