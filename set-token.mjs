// Reads a media-user-token on stdin, stores it as a cookie in the service's Chrome, reloads, reports sign-in state.
let t='';for await(const c of process.stdin)t+=c;
t=t.trim().replace(/^media-user-token=/,'').replace(/^"|"$/g,'');
if(t.length<50||/[\s;]/.test(t)){console.error('That does not look like a complete token; nothing changed.');process.exit(1)}
let l;try{l=await(await fetch('http://127.0.0.1:9223/json/list')).json()}catch{console.error('Chrome is not reachable. Is the apple-music-mqtt service running?');process.exit(1)}
const p=l.find(x=>x.type==='page'&&x.url.startsWith('https://music.apple.com/'));
if(!p){console.error('No Apple Music page found; nothing changed.');process.exit(1)}
const w=new WebSocket(p.webSocketDebuggerUrl);await new Promise((r,j)=>{w.onopen=r;w.onerror=()=>j(new Error('DevTools connection failed'))});
let n=0;const q=new Map();
w.onmessage=e=>{const m=JSON.parse(e.data);if(q.has(m.id)){q.get(m.id)(m);q.delete(m.id)}};
const call=(method,params={})=>new Promise((r,j)=>{const id=++n;const k=setTimeout(()=>j(new Error(method+' timed out')),10000);q.set(id,m=>{clearTimeout(k);m.error?j(new Error(method+' failed: '+m.error.message)):r(m.result)});w.send(JSON.stringify({id,method,params}))});
const r=await call('Network.setCookie',{name:'media-user-token',value:t,domain:'.music.apple.com',path:'/',secure:true,expires:Math.floor(Date.now()/1000)+180*86400});
if(!r.success){console.error('Chrome refused the cookie.');process.exit(1)}
await call('Page.reload');
let ok=false;
for(let i=0;i<20&&!ok;i++){await new Promise(r=>setTimeout(r,1500));
 try{const v=await call('Runtime.evaluate',{returnByValue:true,awaitPromise:true,expression:`(async()=>{const m=window.MusicKit&&MusicKit.getInstance();if(!m||!m.isAuthorized)return false;const r=await m.api.music('/v1/me/library/albums',{limit:1});return Array.isArray(r.data.data)})()`});ok=v.result.value===true}catch{}}
console.log(ok?'Signed in: Apple accepted the token and the library is readable.':'Token was set, but the library is not readable. Not signed in.');
w.close();process.exit(ok?0:2);
