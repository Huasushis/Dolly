"""Reference for one non-preemptive resource. Opaque IDs and integer ticks."""
from dataclasses import dataclass
from fractions import Fraction
@dataclass
class Slot:
    share:int=1
    v:Fraction=Fraction(0)
    pending:bool=False
    allowed:bool=True
    after:int=0
    due:int|None=None

class Arbiter:
    def __init__(self,shares):
        if any(type(w)!=int or w<=0 for w in shares.values()):raise ValueError('share')
        self.q={k:Slot(w) for k,w in shares.items()}
        self.time=0;self.floor=Fraction(0);self.busy=None;self.serial=0
    def request(self,k):
        self.q[k].pending=True
    def allow(self,k,b):
        self.q[k].allowed=b
    def limit(self,k,until):
        self.q[k].after=until
    def timer(self,k,due):
        self.q[k].due=due
    def advance(self,now):
        if now<self.time:raise ValueError('clock reversal')
        self.time=now
        for a in self.q.values():
            if a.due is not None and a.due<=now:
                a.due=None;a.pending=True
    def ready(self):
        return sorted(k for k,t in self.q.items() if t.pending and t.allowed and self.time>=t.after)
    def grant(self,now):
        self.advance(now)
        if self.busy is not None:raise RuntimeError('occupied')
        r=self.ready()
        if not r:return None
        for i in r:self.q[i].v=max(self.q[i].v,self.floor)
        k=min(r,key=lambda i:(self.q[i].v,i))
        self.q[k].pending=False
        self.serial+=1
        self.busy=(k,self.serial,now)
        return self.busy
    def finish(self,ticket,end,again=False):
        if ticket is None or ticket!=self.busy:raise ValueError('stale')
        k,_,start=ticket
        self.advance(end)
        x=self.q[k];x.v+=Fraction(max(1,end-start),x.share)
        x.pending|=again
        self.busy=None
        self.floor=max(self.floor,min([x.v]+[max(self.floor,self.q[j].v) for j in self.ready()]))

