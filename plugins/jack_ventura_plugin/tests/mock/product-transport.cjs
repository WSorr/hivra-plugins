'use strict';

(async () => {
  const assert = require('node:assert/strict');
  const readline = require('node:readline');
  const {ProductVenue,ANCHOR,STEP} = require('./product.cjs');
  const venue = new ProductVenue(true,true);

  for await (const line of readline.createInterface({input:process.stdin})) {
    try {
      const input = JSON.parse(line);
      let value;
      switch (input.op) {
        case 'status':
          value = {now:venue.now,orders:[...venue.orders.values()],sent:venue.sent,quantity:venue.openQuantity};
          break;
        case 'advance':
          venue.now += 5000;
          value = venue.now;
          break;
        case 'breach':
          venue.moveBook(0.05895,0.05897);
          venue.now = ANCHOR + STEP + 20_000;
          value = venue.now;
          break;
        case 'reclaim':
          venue.moveBook(0.06029,0.06031);
          venue.now = ANCHOR + 2 * STEP + 20_000;
          value = venue.now;
          break;
        case 'request': {
          const url = new URL(input.url);
          assert.equal(url.origin,'https://open-api.bingx.com');
          if (input.method !== 'GET') {
            assert.equal(input.method,'POST');
            assert(url.pathname.endsWith('/trade/order'));
            assert.equal(url.searchParams.get('type'),'LIMIT');
            assert.equal(url.searchParams.get('timeInForce'),'PostOnly');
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
