"""Semantic reference. Small configurations. No transport or scheduling dependencies."""
import re,json,math
ID=re.compile(r'[A-Za-z][A-Za-z0-9_-]{0,62}\Z')
def need(ok,why):
    if not ok:raise ValueError(why)
def name(x):return type(x)==str and ID.fullmatch(x)
def unique(v):
    return type(v)==list and all(type(x)==str for x in v) and len(set(v))==len(v)
def fields(t,k):
    need(type(t)==dict and set(t)==set(k.split()),'shape')
def load(s):
    def unique_keys(pairs):
        need(len(pairs)==len(dict(pairs)),'duplicate key')
        return dict(pairs)
    def bad(v):raise ValueError('nonfinite')
    def chk(x):
        if isinstance(x,str):x.encode('utf-8')
        if type(x)==int:need(abs(x)<2**53,'integer range')
        if type(x)==float:need(math.isfinite(x),'nonfinite')
        if type(x)==list:
            for v in x:chk(v)
        if type(x)==dict:
            for k,v in x.items():chk(k);chk(v)
    result=json.loads(s,object_pairs_hook=unique_keys,parse_constant=bad)
    chk(result);return result
def item(v):
    need(type(v)==dict and {'data'}<=set(v)<= {'data','type','alt'},'map')
    d=v['data'];t=v.get('type',{});a=v.get('alt',{})
    need(all(type(i)==dict for i in [d,t,a]) and d and all(isinstance(k,str) and k for k in d),'keys')
    need((set(t)|set(a))<=set(d),'orphan')
    need(all(type(z)==str and z for z in [*t.values(),*a.values()]),'format')
    for k,x in d.items():
        if t.get(k)=='text':need(type(x)==str,'text')
    return v
def visible(v,caps):
    item(v);result={}
    for k,x in v['data'].items():
        f=v.get('type',{}).get(k,'text' if isinstance(x,str) else 'json')
        result[k]={}
        if f in caps:result[k]['original']=x
        if 'text' in caps and k in v.get('alt',{}):result[k]['alt']=v['alt'][k]
    return result
def components(adj):
    # Deliberately simple independent oracle for small test graphs.
    reach={}
    for a in adj:
        stack=list(adj[a]);seen=set()
        while stack:
            b=stack.pop()
            if b not in seen:seen.add(b);stack.extend(adj[b])
        reach[a]=seen
    return {tuple(sorted(v for v in adj if v in reach[u] and u in reach[v])) for u in adj if u in reach[u]}
def plan(g):
    fields(g,'rev ports hubs feedback')
    ports,hubs=g['ports'],g['hubs']
    need(type(g['rev'])==int and g['rev']>0,'rev')
    need(type(ports)==type(hubs)==dict and type(g['feedback'])==list,'shape')
    side={'in':set(),'out':set()};adj={k:set() for k in ports}
    for k,d in ports.items():
        need(name(k),'id');fields(d,'in out')
        for direction,z in d.items():
            need(unique(z) and all(name(j) for j in z),'port')
            side[direction].update(k+'.'+j for j in z)
    paths={};routes={}
    for h,d in sorted(hubs.items()):
        need(name(h),'hub');fields(d,'from to capacity')
        need(type(d['capacity'])==int and d['capacity']>0,'capacity')
        for key,s in [('from','out'),('to','in')]:
            z=d[key];need(unique(z) and z and set(z)<=side[s],'end')
        for u in d['from']:
            routes.setdefault(u,[]).append(h)
            for v in d['to']:
                need((u,v) not in paths,'ambiguous pair')
                paths[u,v]=h;adj[u.split('.')[0]].add(v.split('.')[0])
    cyc=components(adj);caps={}
    for r in g['feedback']:
        fields(r,'members budget')
        need(unique(r['members']) and r['members'] and type(r['budget'])==int and r['budget']>0,'feedback')
        part=tuple(sorted(r['members']))
        need(part not in caps,'duplicate component')
        caps[part]=r['budget']
    need(set(caps)==cyc,'unacknowledged or stale feedback')
    return routes,paths,caps
def describe(g):
    _,paths,caps=plan(g)
    return {'bindings':sum(len(h['from'])+len(h['to']) for h in g['hubs'].values()),
      'paths':[list(pair)+[h] for pair,h in sorted(paths.items())],
      'cycles':[list(c) for c in sorted(caps)]}
if __name__=='__main__':
    import sys
    from pathlib import Path
    print(json.dumps(describe(load(Path(sys.argv[1]).read_text())),indent=2))
