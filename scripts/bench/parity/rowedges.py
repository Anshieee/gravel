import zlib, struct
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
def edges(p,y=57,minrun=6):
    w,h,img=read_png(p); res=[]; cur=None; start=0
    for x in range(w):
        o=(y*w+x)*4; c=(img[o],img[o+1],img[o+2])
        if c!=cur:
            if cur is not None and x-start>=minrun: res.append((start,x-1,cur))
            cur=c; start=x
    return res
for tag,p in (("glow033",'/tmp/cap/glow033.png'),("glow034",'/tmp/cap/glow034.png'),("sw034",'/tmp/cap/sw034.png')):
    print(f"== {tag} y=57 runs>=6px ==")
    print("   " + " | ".join(f"{a}-{b}:{c[0]}" for a,b,c in edges(p)))
