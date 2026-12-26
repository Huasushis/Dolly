"""Bundled independent endpoint. Each process owns its private loop and data."""
import os,sys,struct,json,asyncio,re,secrets
from pathlib import Path

async def lookup(cfg):
    # The timeout covers resolution, connect, send and read. Read-only sample.
    async with asyncio.timeout(cfg['timeout_ms']/1000):
        if 'path' in cfg:
            r,w=await asyncio.open_unix_connection(cfg['path'],limit=64)
        else:
            r,w=await asyncio.open_connection(cfg['host'],cfg['port'],limit=64)
        try:
            w.write(b'SCALE/1\n')
            await w.drain()
            line=await r.readline()
            if not re.fullmatch(rb'SCALE/1 [1-9][0-9]{0,3}\n',line):raise ValueError('protocol')
            n=int(line.split()[1])
            if n>1000:raise ValueError('range')
            return n
        finally:w.close()

def rpc(op,**p):
    global serial
    serial+=1
    b=json.dumps(dict(id=serial,op=op,p=p),separators=(',',':')).encode()
    sys.stdout.buffer.write(struct.pack('>I',len(b))+b)
    sys.stdout.buffer.flush()
    n,=struct.unpack('>I',sys.stdin.buffer.read(4))
    if n>1048576 or n==0:raise ValueError('size')
    r=json.loads(sys.stdin.buffer.read(n))
    if r['id']!=serial or 'error' in r:raise ValueError('rpc')
    return r['ok']

def run(c):
    file=Path('marker')
    if not file.exists():
        with file.open('x') as f:f.write(secrets.token_hex(16))
    producer=c['package']=='meter'
    ports={'in':{} if producer else {'x':['json']},'out':{'v':['json']} if producer else {}}
    hello=rpc('hello',major=1,minor=0,features=[],**ports)
    knobs=c['values']
    while True:
        state=rpc('get')
        if state['v']>=c['goal']:break
        n=state['v']+1
        prev=state['state'] or 0
        params=dict(n=n,gen=hello['gen'],rev=hello['rev'])
        if producer:
            if 'v' not in state['writable']:
                rpc('wait',seen=state['clock'],timeoutMs=3000)
                continue
            val=prev+knobs['step']
            params.update(state=val,send={'out':'v','value':{'data':{'v':val}}})
        else:
            if 'x' not in state['ready']:
                rpc('wait',seen=state['clock'],timeoutMs=3000)
                continue
            head=rpc('peek',**{'in':'x'})
            factor=knobs['factor']
            if 'scale' in c['services']:
                try:factor=asyncio.run(lookup(c['services']['scale']))
                except Exception:raise SystemExit(42)
            params.update(state=prev+(head['data']['v']*factor if knobs['enabled'] else 0),
                          take=head['token'])
        ack=rpc('apply',**params)
        if ack['v']!=n:raise ValueError('position')
    rpc('bye')

if __name__=='__main__':
    serial=0
    with os.fdopen(int(os.environ['DOLLY_CONFIG_FD']),'rb') as f:snapshot=json.load(f)
    run(snapshot)

