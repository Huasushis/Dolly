// A second client implementation. It imports no host libraries.
const fs=require('node:fs')
const cfg=JSON.parse(fs.readFileSync(Number(process.env.DOLLY_CONFIG_FD),'utf8'))
let serial=0
function read(n){
  if(n>1048576 || n<=0) throw Error('size')
  const b=Buffer.alloc(n)
  for(let t=0;t<n;){
    let k=fs.readSync(0,b,t,n-t)
    if(!k) throw Error('EOF')
    t+=k
  }
  return b
}
function rpc(op,p={}){
  const b=Buffer.from(JSON.stringify({id:++serial,op,p}))
  const header=Buffer.alloc(4)
  header.writeUInt32BE(b.length)
  for(const data of [header,b]){
    for(let i=0;i<data.length;) i+=fs.writeSync(1,data,i,data.length-i)
  }
  const r=JSON.parse(read(read(4).readUInt32BE()))
  if(r.id!==serial || !r.ok) throw Error('invalid reply')
  return r.ok
}
const h=rpc('hello',{major:1,minor:0,features:[],in:{},out:{v:['json']}})
for(;;){
  const x=rpc('get')
  if(x.v>=cfg.goal) break
  if(!x.writable.includes('v')){
    rpc('wait',{seen:x.clock,timeoutMs:3000})
    continue
  }
  const v=(x.state??0)+cfg.values.step
  rpc('apply',{gen:h.gen,rev:h.rev,n:x.v+1,state:v,send:{out:'v',value:{data:{v}}}})
}
rpc('bye')
