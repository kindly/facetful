# attribute wasm code bytes to components using the name section
import sys,re,collections
b=open(sys.argv[1],'rb').read(); p=8
def leb(p):
    r=s=0
    while 1:
        c=b[p]; p+=1; r|=(c&127)<<s; s+=7
        if c<128: return r,p
imp=0; sizes=[]; names={}; secs=collections.Counter()
while p<len(b):
    i=b[p]; n,q=leb(p+1); e=q+n
    if i==2:
        c,q=leb(q)
        for _ in range(c):
            l,q=leb(q); q+=l; l,q=leb(q); q+=l; k=b[q]; q+=1
            if k==0: imp+=1; _,q=leb(q)
            elif k==3: q+=1; _,q=leb(q)
            elif k==4: q+=1; _,q=leb(q)
            else:
                if k==1: q+=1
                f=b[q]; _,q=leb(q+1); 
                if f&1: _,q=leb(q)
    if i==10:
        c,q=leb(q)
        for _ in range(c): l,q=leb(q); sizes.append(l); q+=l
    nm=''
    if i==0:
        l,q=leb(q); nm=b[q:q+l].decode(); q+=l
        if nm=='name':
            while q<e:
                t=b[q]; l,q=leb(q+1); z=q+l
                if t==1:
                    c,q=leb(q)
                    for _ in range(c): x,q=leb(q); l,q=leb(q); names[x]=b[q:q+l].decode('utf8','replace'); q+=l
                q=z
    secs[(i,nm)]+=n; p=e
print({str(k):v for k,v in secs.items() if v>20000}); json=[(names.get(k+imp,'?'),v) for k,v in enumerate(sizes)]
tot=sum(sizes)
import pickle; pickle.dump(json,open(sys.argv[1]+'.pkl','wb'))
print('functions',len(sizes),'code',tot)
c=collections.Counter()
for n,v in json:
    m=re.match(r'(?:non-virtual thunk to |virtual thunk to )?(?:[\w:<>*& ]+? )??((?:\w+::)*[\w~]+)',n); 
    c[n.split('(')[0].split('<')[0][:70]]+=v
for k,v in c.most_common(70): print(f'{v/1024:8.0f} KB {v/tot*100:5.1f}%  {k}')
