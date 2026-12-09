'use strict';

const assert = require('node:assert/strict');
const episode = require('../fixtures/LINK-USDT-5m-line-contact.json');

module.exports = ({session, venueCode, test}) => {
  function fixture(buy = false, trace = false, mode) {
    const s = session({tf:'5m', instrument:episode.symbol, trace, mode, fixture(venue) {
      venue.now = episode.before[0].at - 7000;
      venue.delay = 0;
      const answer = venue.answer.bind(venue);
      venue.answer = req => {
        if (new URL(req.url).pathname.endsWith('/quote/contracts')) {
          return venueCode(req, [{symbol:episode.symbol, launchTime:episode.listing_ms,
            status:1, apiStateOpen:'true', ...episode.contract}]);
        }
        return answer(req);
      };
    }});
    s.state().review.listing_ms = episode.listing_ms;
    const span = 300000;
    s.frame().calculation.last_open = Math.floor(episode.inside.at / span) * span - span;
    s.frame()[buy ? 'sellside' : 'buyside'] = [{...episode.zone, touched:false, sweep:null}];
    function tick(q) {
      assert(q.at >= s.venue.now);
      s.venue.now = q.at;
      s.venue.bid = q.bid;
      s.venue.ask = q.ask;
      s.tick(0);
    }
    return {s, tick, orders:() => [...s.venue.orders.values()]};
  }
  const line = episode.zone.line;
  assert.equal(episode.outside, null);
  assert(episode.before.every(q => q.bid === line));
  function verify(s, orders, anchor, inside, buy) {
    const sent = orders();
    assert.deepEqual(sent.map(o => o.type), ['MARKET', 'LIMIT', 'LIMIT']);
    assert(sent.every(o => o.symbol === episode.symbol && o.side === (buy ? 'BUY' : 'SELL')));
    const [market, first, second] = sent;
    assert(market.status === 'FILLED' && Number(market.executedQty) > 0);
    assert.equal(Number(market.avgPrice), buy ? inside.ask : inside.bid);
    assert.equal(s.venue.openSide, buy ? 'LONG' : 'SHORT');
    assert.equal(s.venue.openQuantity, Number(market.executedQty));
    assert.deepEqual([first, second].map(o => Number(o.price)), buy ? [7.112, 7.040] : [7.256, 7.328]);
    assert([first, second].every(o => o.status === 'NEW'));
    const decision = s.state().entry_journal.decisions.at(-1);
    assert.equal(decision.outside, null, 'Never report a contact as a strictly outside quote');
    assert.deepEqual(decision.line_contact, anchor);
    assert.deepEqual(decision.inside, inside);
    s.tick(); s.tick();
    assert.equal(s.venue.sent.length, 3, 'No duplicates on subsequent cycles');
    return sent;
  }
  test('recorded LINK/5m bid on line then inside sends exactly one SELL group', () => {
    const {s, tick, orders} = fixture(false, 'first-sweep-link');
    for (const q of episode.before) { tick(q); assert.equal(orders().length, 0); }
    tick(episode.inside);
    const sent = verify(s, orders, episode.before.at(-1), episode.inside, false);
    console.log(JSON.stringify({fixture:'LINK-USDT/5m', venue:'in-memory', trigger:episode.inside,
      orders:sent.map(o => ({side:o.side, type:o.type, status:o.status, price:o.price,
        avgPrice:o.avgPrice, quantity:o.origQty, filled:o.executedQty}))}));
  });
  test('continuous boundary observations retain arming for longer than 15s', () => {
    const {s, tick, orders} = fixture();
    tick({at:episode.before[0].at - 5000, bid:7.183, ask:7.184});
    for (const q of episode.before) { tick(q); assert.equal(orders().length, 0); }
    tick(episode.inside);
    verify(s, orders, episode.before.at(-1), episode.inside, false);
  });
  test('mirrored sellside ask on line then inside sends exactly one BUY group', () => {
    const {s, tick, orders} = fixture(true);
    const reflect = q => ({at:q.at, ask:+(2 * line - q.bid).toFixed(3), bid:+(2 * line - q.ask).toFixed(3)});
    for (const q of episode.before) { tick(reflect(q)); assert.equal(orders().length, 0); }
    const inside = reflect(episode.inside);
    tick(inside);
    verify(s, orders, reflect(episode.before.at(-1)), inside, true);
  });
  test('first seen inside, retreat to line, re-entry does not trade until a real outside reset', () => {
    const {s, tick, orders} = fixture();
    tick({...episode.inside, at:episode.before[0].at});
    tick(episode.before[1]); tick(episode.before[2]); tick(episode.inside);
    assert.equal(orders().length, 0);
    tick({at:episode.inside.at + 1000, bid:7.183, ask:7.184});
    tick({...episode.inside, at:episode.inside.at + 2000});
    assert.deepEqual(orders().map(o => o.type), ['MARKET', 'LIMIT', 'LIMIT']);
  });
  test('a gap on the line cannot bridge into a new entry', () => {
    const {tick, orders} = fixture();
    const t = episode.before[0].at;
    tick(episode.before[0]);
    tick({...episode.before[1], at:t + 15001});
    tick({...episode.inside, at:t + 16001});
    assert.equal(orders().length, 0);
  });
  test('One limit is a different entry: recorded LINK book never reached the resting order', () => {
    const onlyTrace = fixture(false, false, 'One limit');
    for (const q of [...episode.before, episode.inside]) onlyTrace.tick(q);
    assert.equal(onlyTrace.orders().length, 0, 'No outside sample in the recorded book');
    const {tick, orders} = fixture(false, false, 'One limit');
    tick({at:episode.before[0].at - 1000, bid:7.174, ask:7.175}); // Separate, synthetic pre-arm.
    for (const q of [...episode.before, episode.inside]) { assert(q.ask < 7.190); tick(q); }
    assert.deepEqual(orders().map(o => [o.type, Number(o.price), o.status, Number(o.executedQty)]),
      [['LIMIT', 7.190, 'NEW', 0]]);
  });
  test('a zero-fill visit cannot rearm from a return to the line alone', () => {
    const {s, tick, orders} = fixture();
    const fill = s.venue.fill.bind(s.venue);
    s.venue.fill = (id, qty) => {
      const order = s.venue.orders.get(id);
      if (order.type === 'MARKET') order.status = 'CANCELLED';
      else fill(id, qty);
    };
    for (const q of episode.before) tick(q);
    tick(episode.inside);
    for (let i = 0; i < 6; i++) s.tick(1000);
    assert.deepEqual(orders().map(o => [o.type, Number(o.executedQty)]), [['MARKET', 0]]);
    s.venue.fill = fill;
    tick({...episode.before[0], at:s.venue.now + 1000});
    tick({...episode.inside, at:s.venue.now + 1000});
    assert.equal(orders().length, 1, 'No false re-entry after terminal reconciliation');
    tick({at:s.venue.now + 1000, bid:7.183, ask:7.184});
    tick({...episode.inside, at:s.venue.now + 1000});
    assert.deepEqual(orders().map(o => o.type), ['MARKET', 'MARKET', 'LIMIT', 'LIMIT']);
  });
};
