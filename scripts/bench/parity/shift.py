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
w,h,a=read_png('/tmp/cap/software.png')
_,_,c=read_png('/tmp/cap/glow.png')
def count_over(dx,dy,thr=2,step=1):
    n=0
    for y in range(max(0,-dy), min(h,h-dy), step):
        for x in range(max(0,-dx), min(w,w-dx), step):
            o=(y*w+x)*4; o2=((y+dy)*w+(x+dx))*4
            if max(abs(a[o]-c[o2]),abs(a[o+1]-c[o2+1]),abs(a[o+2]-c[o2+2]))>thr: n+=1
    return n
print("offset (dx,dy): pixels over 2/255")
best=None
for dy in (-2,-1,0,1,2):
    for dx in (-2,-1,0,1,2):
        n=count_over(dx,dy,step=2)
        print(f"  ({dx:+d},{dy:+d}) -> {n}")
        if best is None or n<best[0]: best=(n,dx,dy)
print("best:",best)
