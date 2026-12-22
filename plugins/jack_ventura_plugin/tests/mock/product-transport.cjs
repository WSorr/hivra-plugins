'use strict';

(async () => {
  const assert = require('node:assert/strict');
  const readline = require('node:readline');
  const {ProductVenue, PostStopVenue} = require('./product.cjs');
  const linkedTake = process.argv[2] === '--linked-take';
  const linkedClose = linkedTake || process.argv[2] === '--linked-stop';
  const venue = linkedClose ? new PostStopVenue(true, linkedTake) : new ProductVenue(true,true);

  for await (const line of readline.createInterface({input:process.stdin})) {
    try {
      const input = JSON.parse(line);
      let value;
      switch (input.op) {
        case 'status':
          value = {now:venue.now,orders:[...venue.orders.values()],sent:venue.sent,quantity:venue.openQuantity,
            writeCount:venue.orderWrites.length,
            cancelled:venue.calls.filter(call=>call.method==='DELETE').map(call=>call.orderId),
            historyReads:venue.calls.filter(call=>call.path.endsWith('/quote/klines')).length};
          break;
        case 'advance':
          venue.now += 5000;
          value = venue.now;
          break;
        case 'fill-first-partially':
          assert(linkedClose);
          venue.fillFirstPartially();
          value = venue.now;
          break;
        case 'fill-first':
          venue.fillFirst();
          value = venue.now;
          break;
        case 'move-book':
          venue.moveBook(input.bid, input.ask);
          value = venue.now;
          break;
        case 'fill-add-ons':
          assert(linkedClose);
          value = venue.fillAddOns();
          break;
        case 'fill-close':
          assert(linkedClose);
          value = venue.fireClose(linkedTake ? 'TAKE_PROFIT_MARKET' : 'STOP_MARKET');
          break;
        case 'link-close-with-residual':
          assert(linkedClose);
          venue.linkCloseWithResidualOrder();
          value = venue.residual.orderID;
          break;
        case 'replace-residual-with-position':
          assert(linkedClose);
          venue.replaceResidualWithPosition();
          value = venue.openQuantity;
          break;
        case 'clear-position':
          assert(linkedClose && venue.openQuantity>0);
          venue.openQuantity=0;
          value = venue.openQuantity;
          break;
        case 'approach-next-setup':
          assert(linkedTake && venue.openQuantity===0);
          venue.approachNextSetup();
          value = venue.now;
          break;
        case 'request': {
          const url = new URL(input.url);
          assert.equal(url.origin,'https://open-api.bingx.com');
          if (input.method !== 'GET') {
            assert(url.pathname.endsWith('/trade/order'));
            if (input.method === 'DELETE') {
              assert.match(url.searchParams.get('orderId'), /^\d+$/);
              assert(input.signed);
            } else if (['STOP_MARKET','TAKE_PROFIT_MARKET'].includes(url.searchParams.get('type'))) {
              assert.equal(input.method,'POST');
              assert.equal(url.searchParams.get('closePosition'),'true');
              assert(!url.searchParams.has('clientOrderId'));
              assert(!url.searchParams.has('reduceOnly'));
            } else {
              assert.equal(input.method,'POST');
              assert.equal(url.searchParams.get('type'),'LIMIT');
              assert.equal(url.searchParams.get('timeInForce'),'PostOnly');
            }
          }
          const {status,body} = venue.answer({id:'transport',method:input.method,url:input.url,
            auth:input.signed ? {} : undefined});
          value = {status,body,now:venue.now};
          break;
        }
        default: assert.fail('Unexpected offline transport command');
      }
      process.stdout.write(JSON.stringify({value})+'\n');
    } catch (error) {
      process.stdout.write(JSON.stringify({error:error.message})+'\n');
    }
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
