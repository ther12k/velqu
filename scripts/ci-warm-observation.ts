// One-run external CI observer, not for merge. Response validation is included in timings.
import {writeFileSync,readFileSync} from 'node:fs';
const portListener = Bun.listen({hostname:'127.0.0.1',port:0,socket:{data(){}, open(){}}});
const port=portListener.port; portListener.stop(true);
const bin='target/release/velqu-runtime', pack='examples/proof/dist/app.qpack';
const child=Bun.spawn([bin,'--pack',pack,'--host','127.0.0.1','--port',String(port),'--log','off'],{stdout:'pipe',stderr:'inherit'});
const watchdog=setTimeout(()=>{child.kill(9);process.exit(2)},60000);
try {
 const decoder=new TextDecoder(); let line=''; const reader=child.stdout.getReader();
 while(!line.includes('\n')) { const {done,value}=await reader.read();if(done || line.length>65536) throw Error('no ready');line+=decoder.decode(value); }
 const ready=JSON.parse(line.split('\n')[0]); const source=await Bun.file(pack).json();
 if(ready.event!=='ready'||ready.addr!==`127.0.0.1:${port}`||ready.routesSha256!==source.integrity.routesSha256||ready.bundleSha256!==source.integrity.bundleSha256)throw Error('bad identity');
 const rss=()=>Number(readFileSync(`/proc/${child.pid}/status`,'utf8').match(/VmRSS:\s+(\d+) kB/)![1]);
 for(const [id,path,expected] of [['hello.get','/hello/Rafi',{message:'Hello Rafi'}],['users.get','/users/usr_1',{id:'usr_1',name:'Ada',email:'ada@example.org'}],['async.timer','/async?ms=10',{waited:10}]] as const){
  const route=source.routes.find((r:any)=>r.id===id); if(!route||route.nativeLiveness!==null)throw Error('not handler');
  const opts={redirect:'error' as const,headers:id==='users.get'?{authorization:'Bearer q-demo-token'}:{}};
  const url=`http://127.0.0.1:${port}${path}`;
  async function serve(){const res=await fetch(url,opts);const body=await res.json();if(res.status!==200||!Bun.deepEquals(body,expected))throw Error(`invalid ${id}: ${res.status} ${JSON.stringify(body)}`)}
  for(let i=0;i<50;i++)await serve();
  const samples:number[]=[];const start=performance.now(),deadline=start+3000;
  await Promise.all(Array.from({length:10},async()=>{while(performance.now()<deadline){const t0=performance.now();await serve();samples.push(Math.round((performance.now()-t0)*10000)/10)}}));
  const elapsedMs=performance.now()-start, vmRssKiB=rss();if(!samples.length||!(vmRssKiB>0)||child.exitCode!==null)throw Error('no valid cells');
  writeFileSync(`../out/${id}.raw-us.json`,JSON.stringify(samples));samples.sort((a,b)=>a-b);
  const pct=(p:number)=>samples[Math.ceil(p*samples.length/100)-1];
  console.log(JSON.stringify({id,path,concurrency:10,elapsedMs,n:samples.length,rps:Math.round(samples.length*1000/elapsedMs),p50Us:pct(50),p95Us:pct(95),p99Us:pct(99),errors:0,vmRssKiB}));
 }
}finally{clearTimeout(watchdog);child.kill(9);await child.exited;}
