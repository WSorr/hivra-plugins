'use strict';
const assert=require('node:assert/strict'), path=require('node:path');
process.env.JACK_LIVE_WIRE='1';
const dir=path.join(__dirname,'../mock');
const {Venue}=require(path.join(dir,'mock-venue.cjs'));
const {configure}=require(path.join(dir,'theta-passive.cjs'));
const venue=new Venue(undefined,'THETA-USDT'), stats=configure(venue,{slow:true});
require('node:readline').createInterface({input:process.stdin,terminal:false}).on('line',line=>{
 try{
  const c=JSON.parse(line);let value;
  if(c.kind==='reset') value={now:venue.now,settings:{symbol:'THETA-USDT',zone_timeframe:'5m',timeframes:'5m',entry_mode:'Hybrid (1 + 2 limits)',entry_margin:1,detection_length:7,margin:6.9}};
  else if(c.kind==='advance'){venue.now=Math.max(c.now,venue.now);if(c.hit)venue.moveBook(.1170,.1171);value=venue.now;}
  else if(c.kind==='http'){
    const url=new URL(c.url);assert.equal(url.origin,'https://open-api.bingx.com');
    assert(c.method==='GET'||(c.method==='POST'&&url.pathname.endsWith('/trade/order')));
    const r=venue.answer({id:'local-mock',method:c.method,url:c.url,background:url.pathname.endsWith('/quote/klines'),auth:c.signed?{}:undefined});
    value={now:venue.now,status:r.status,body:r.body};
  }else if(c.kind==='status')value={stats,sent:venue.sent.length,orders:Array.from(venue.orders.values()),openQty:venue.openQuantity,side:venue.openSide};
  else assert.fail(c.kind);
  process.stdout.write(JSON.stringify({value})+'\n');
 }catch(e){process.stdout.write(JSON.stringify({error:e.stack})+'\n');}
});
