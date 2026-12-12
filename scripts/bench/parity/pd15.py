import zlib, struct
from collections import deque
def read_png(p):
    d=open(p,'rb').read(); i=8; idat=b''; w=h=None
    while i<len(d):
        ln=struct.unpack('>I',d[i:i+4])[0]; typ=d[i+4:i+8]; data=d[i+8:i+8+ln]
        if typ==b'IHDR': w,h=struct.unpack('>II',data[:8])
        elif typ==b'IDAT': idat+=data
        i+=12+ln
    raw=zlib.decompress(idat); stride=w*4; out=bytearray()
    for y in range(h):
        off=y*(stride+1); out+=raw[off+1:off+1+stride]
    return w,h,bytes(out)
w,h,a=read_png('/tmp/cap/scale-sw-1.5.png')
_,_,c=read_png('/tmp/cap/scale-glow-1.5.png')
mask=bytearray(w*h); diffs=[]
for y in range(h):
    for x in range(w):
        o=(y*w+x)*4
        d=max(abs(a[o]-c[o]),abs(a[o+1]-c[o+1]),abs(a[o+2]-c[o+2]))
        if d>2: mask[y*w+x]=1
        if d: diffs.append((d,x,y))
diffs.sort(reverse=True)
print("TOP 20 DIFFERING PIXELS (x,y | software RGB | glow RGB | maxdiff)")
for d,x,y in diffs[:20]:
    o=(y*w+x)*4
    print(f"  ({x:4d},{y:3d}) | ({a[o]:3d},{a[o+1]:3d},{a[o+2]:3d}) | ({c[o]:3d},{c[o+1]:3d},{c[o+2]:3d}) | {d}")
# connected components over mask>2
seen=bytearray(w*h); comps=[]
for idx in range(w*h):
    if mask[idx] and not seen[idx]:
        q=deque([idx]); seen[idx]=1; n=0; xs=[]; ys=[]
        while q:
            cur=q.popleft(); n+=1
            cy,cx=divmod(cur,w); xs.append(cx); ys.append(cy)
            for nb in (cur-1 if cx>0 else -1, cur+1 if cx<w-1 else -1, cur-w if cy>0 else -1, cur+w if cy<h-1 else -1):
                if nb>=0 and mask[nb] and not seen[nb]:
                    seen[nb]=1; q.append(nb)
        comps.append((n, min(xs),min(ys),max(xs),max(ys)))
comps.sort(reverse=True)
print(f"\nCOMPONENTS over tolerance: {len(comps)}; sizes: ", [c[0] for c in comps[:10]])
print("largest 10 (size, bbox):")
for n,x0,y0,x1,y1 in comps[:10]:
    print(f"  size={n:6d} bbox=({x0},{y0})-({x1},{y1}) w={x1-x0+1} h={y1-y0+1}")
big=sum(c[0] for c in comps if c[0]>=50)
print(f"\npixels in components >=50 px: {big}  ({100.0*big/(w*h):.2f}% of frame)")
print(f"pixels in components <50 px: {sum(c[0] for c in comps if c[0]<50)}")
