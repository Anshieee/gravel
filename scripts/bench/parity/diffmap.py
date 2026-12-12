import zlib, struct
def read_png(p):
    d=open(p,'rb').read(); i=8; idat=b''; w=h=None
    while i<len(d):
        ln=struct.unpack('>I',d[i:i+4])[0]; typ=d[i+4:i+8]; data=d[i+8:i+8+ln]
        if typ==b'IHDR': w,h=struct.unpack('>II',data[:8])
        elif typ==b'IDAT': idat+=data
        i+=12+ln
    raw=zlib.decompress(idat); stride=w*4
    out=bytearray()
    for y in range(h):
        off=y*(stride+1)
        out+=raw[off+1:off+1+stride]
    return w,h,bytes(out)
w,h,a=read_png('/tmp/cap/software.png')
_,_,c=read_png('/tmp/cap/glow.png')
BW,BH=64,40
blocks={}
maxd=0
for y in range(h):
    for x in range(w):
        o=(y*w+x)*4
        d=max(abs(a[o]-c[o]),abs(a[o+1]-c[o+1]),abs(a[o+2]-c[o+2]))
        if d:
            blocks[(x//BW,y//BH)]=blocks.get((x//BW,y//BH),0)+1
            if d>maxd: maxd=d
print("max channel diff:",maxd)
for (bx,by),n in sorted(blocks.items(), key=lambda kv:-kv[1])[:12]:
    print(f"  cell ({bx},{by}) px=({bx*BW}-{bx*BW+BW},{by*BH}-{by*BH+BH}) differing={n}")
dim=bytearray()
for y in range(h):
    for x in range(w):
        o=(y*w+x)*4
        d=max(abs(a[o]-c[o]),abs(a[o+1]-c[o+1]),abs(a[o+2]-c[o+2]))
        if d>2: dim+=bytes((255,0,0,255))
        elif d>0: dim+=bytes((255,255,0,255))
        else:
            v=a[o]//3
            dim+=bytes((v,v,v,255))
raw=bytearray()
for y in range(h):
    raw.append(0); raw+=dim[y*w*4:(y+1)*w*4]
def chunk(t,dd):
    return struct.pack('>I',len(dd))+t+dd+struct.pack('>I',zlib.crc32(t+dd)&0xffffffff)
open('/tmp/cap/diff.png','wb').write(b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+chunk(b'IDAT',zlib.compress(bytes(raw),6))+chunk(b'IEND',b''))
print("wrote diff.png")
