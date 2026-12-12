import zlib, struct, sys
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
def runs(p,y,x0,x1):
    w,h,img=read_png(p); out=[]; cur=None; start=None
    for x in range(x0,x1):
        o=(y*w+x)*4; c=(img[o],img[o+1],img[o+2])
        if c!=cur:
            if cur is not None: out.append((start,x-1,cur))
            cur=c; start=x
    out.append((start,x1-1,cur))
    return [r for r in out if r[1]-r[0]>=3]
for tag,p in (("software",'/tmp/cap/software.png'),("glow033",'/tmp/cap/glow.png')):
    print(f"== {tag} row y=57, x=680..1030 (long runs only) ==")
    for a,b,c in runs(p,57,680,1030):
        print(f"   x {a:4d}-{b:4d} len {b-a+1:4d} rgb {c}")
