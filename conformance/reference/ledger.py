"""SQLite semantic oracle for a fixed graph. Single owner, one host database, trusted test actors."""
from pathlib import Path
import sqlite3,json,sys
sys.path.insert(0,str(Path(__file__).resolve().parent))
from graph import plan,load,item
SCHEMA="""
CREATE TABLE IF NOT EXISTS cfg(body PRIMARY KEY);
CREATE TABLE IF NOT EXISTS m(id PRIMARY KEY, gen, v, state, last, paused, turn);
CREATE TABLE IF NOT EXISTS outq(id, n, src, body, PRIMARY KEY(id,n));
CREATE TABLE IF NOT EXISTS hubs(h PRIMARY KEY, head);
CREATE TABLE IF NOT EXISTS rec(id,n,body,PRIMARY KEY(id,n));
CREATE TABLE IF NOT EXISTS stream(h,seq,id,n,src,PRIMARY KEY(h,seq));
CREATE TABLE IF NOT EXISTS subs(h,port,pos,PRIMARY KEY(h,port));
CREATE TABLE IF NOT EXISTS inbox(h,port,seq,id,n,src,PRIMARY KEY(h,port,seq));
CREATE TABLE IF NOT EXISTS consumed(port PRIMARY KEY,h);
CREATE TABLE IF NOT EXISTS emits(id,n,PRIMARY KEY(id,n));
CREATE TABLE IF NOT EXISTS fuel(comp PRIMARY KEY, remaining);
"""
def enc(x):
    return json.dumps(x,allow_nan=False,sort_keys=True,ensure_ascii=False,separators=(',',':'))
class Fail(Exception):pass
def require(ok,code):
    if not ok:raise Fail(code)
def trip(step,at):
    if at==step:raise Fail('injected')
class Ledger:
    def __init__(self,file,g,depth=2):
        self.db=sqlite3.connect(file,isolation_level='IMMEDIATE')
        self.db.execute('pragma synchronous=full')
        self.db.executescript(SCHEMA)
        self.g=load(enc(g));self.depth=depth
        self.route,edges,budgets=plan(self.g)
        self.fuel={}
        for part in budgets:
            for src,dst in edges:
                if src.split('.')[0] in part and dst.split('.')[0] in part:self.fuel[src]=enc(part)
        with self.db:
            ref=enc([self.g,depth])
            prior=self.one('select body from cfg')
            if prior:require(prior[0]==ref,'graph mismatch')
            else:
                self.sql('insert into cfg values(?)',ref)
                for k in self.g['ports']:self.sql('insert into m values(?,1,0,NULL,NULL,0,?)',k,'')
                for h,v in self.g['hubs'].items():
                    self.sql('insert into hubs values(?,0)',h)
                    for dst in v['to']:self.sql('insert into subs values(?,?,0)',h,dst)
                for part,limit in budgets.items():self.sql('insert into fuel values(?,?)',enc(part),limit)
    def sql(self,q,*v):return self.db.execute(q,v)
    def one(self,q,*v):return self.sql(q,*v).fetchone()
    def close(self):self.db.close()
    def meta(self,i):return self.one('select gen,v,state,paused,turn from m where id=?',i)
    def restart(self,i):
        with self.db:self.sql('update m set gen=gen+1 where id=?',i)
        return self.meta(i)[0]
    def pause(self,i,b):
        with self.db:self.sql('update m set paused=? where id=?',int(b),i)
    def peek(self,i,h,port):
        require(port.split('.')[0]==i,'owner')
        return self.one('select q.seq,q.id,q.n,q.src,r.body from inbox q join rec r using(id,n) where h=? and port=? order by seq limit 1',h,port)
    def local(self,i,gen,n,state,take=None,send=None,at=None):
        # A confirmed local operation advances the private version by exactly one.
        # take=(hub,port,seq), send=(own_output,record). No network I/O here.
        op=enc([state,take,send]);load(op)
        with self.db:
            self.sql('begin immediate')
            actual,v,_,_,_=self.meta(i)
            require(gen==actual,'fenced')
            if n==v and n>0:
                require(self.one('select last from m where id=?',i)[0]==op,'conflict')
                return 'duplicate'
            require(type(n)==int and n==v+1,'version')
            if take is not None:
                h,p,seq=take
                r=self.peek(i,h,p);require(r and r[0]==seq,'not head')
                self.sql('delete from inbox where h=? and port=? and seq=?',h,p,seq)
                self.sql('insert or replace into consumed values(?,?)',p,h)
            trip('take',at)
            if send is not None:
                src,val=send
                require(src in self.route and src.split('.')[0]==i,'no route')
                require(self.one('select count(*) from outq where src=?',src)[0]<self.depth,'would block')
                self.sql('insert into outq values(?,?,?,?)',i,n,src,enc(item(val)))
                self.sql('insert into emits values(?,?)',i,n)
            self.sql('delete from emits where id=? and n<=?',i,n-64)
            trip('stage',at)
            self.sql('update m set v=?,state=?,last=? where id=?',n,enc(state),op,i)
            self.gc()
            trip('local',at)
        return 'ok'
    def gc(self):
        self.sql('delete from rec where not exists(select 1 from stream s where s.id=rec.id and s.n=rec.n) and not exists(select 1 from inbox i where i.id=rec.id and i.n=rec.n)')
    def room(self,h):
        return self.one('select head-(select min(pos) from subs where h=?) from hubs where h=?',h,h)[0]<self.g['hubs'][h]['capacity']
    def options(self,i):
        if self.meta(i)[3]:return []
        r=[]
        for src, in self.sql('select distinct src from outq where id=?',i):
            k=self.fuel.get(src)
            if k and self.one('select remaining from fuel where comp=?',k)[0]<=0:continue
            if all(self.room(h) for h in self.route[src]):r.append('T/'+src)
        for h,p,pos,head in self.sql('select s.h,s.port,s.pos,j.head from subs s join hubs j on s.h=j.h'):
            if p.split('.')[0]!=i or pos>=head:continue
            if self.one('select count(*) from inbox where h=? and port=?',h,p)[0]<self.depth:
                r.append('R/'+h+'/'+p)
        return sorted(r)
    def step(self,i,gen,at=None):
        # One short exchange. No transaction held across calls into a participant.
        with self.db:
            self.sql('begin immediate')
            g,_,_,paused,last=self.meta(i)
            require(g==gen,'fenced')
            if paused:return 'paused'
            moves=self.options(i)
            if not moves:return 'idle'
            choice=next((m for m in moves if m>last),moves[0])
            match choice.split('/'):
                case ['T',src]:
                    n,body=self.one('select n,body from outq where src=? order by n limit 1',src)
                    self.sql('insert into rec values(?,?,?)',i,n,body)
                    if src in self.fuel:self.sql('update fuel set remaining=remaining-1 where comp=?',self.fuel[src])
                    for h in self.route[src]:
                        self.sql('update hubs set head=head+1 where h=?',h)
                        self.sql('insert into stream select h,head,?,?,? from hubs where h=?',i,n,src,h)
                        trip('fanout',at)
                    self.sql('delete from outq where id=? and n=?',i,n)
                case ['R',h,p]:
                    pos=self.one('select pos from subs where h=? and port=?',h,p)[0]
                    self.sql('insert into inbox select h,?,seq,id,n,src from stream where h=? and seq=?',p,h,pos+1)
                    trip('move',at)
                    self.sql('update subs set pos=pos+1 where h=? and port=?',h,p)
                    self.sql('delete from stream where h=? and seq<=(select min(pos) from subs where h=?)',h,h)
            self.sql('update m set turn=? where id=?',choice,i)
            trip('exchange',at)
        return choice
    def audit(self):
        assert self.one('pragma integrity_check')[0]=='ok'
        for h,head in self.sql('select h,head from hubs'):
            floor=self.one('select min(pos) from subs where h=?',h)[0]
            rows=[r[0] for r in self.sql('select seq from stream where h=? order by seq',h)]
            assert rows==list(range(floor+1,head+1))
            assert len(rows)<=self.g['hubs'][h]['capacity']
        for h,p,pos in self.sql('select h,port,pos from subs'):
            seq=[r[0] for r in self.sql('select seq from inbox where h=? and port=? order by seq',h,p)]
            assert seq==list(range(pos-len(seq)+1,pos+1)) and len(seq)<=self.depth
        for table in ('stream','inbox'):
            assert not self.one('select * from '+table+' s left join rec r using(id,n) where r.id is null')
        assert not self.one('select * from fuel where remaining<0')
        assert not self.one('select src,count(*) from outq group by src having count(*)>?',self.depth)
        return True
