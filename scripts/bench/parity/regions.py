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
def px(img,x,y):
    o=(y*w+x)*4; return (img[o],img[o+1],img[o+2])
print("SAMPLE POINTS inside the largest differing components:")
for (x,y) in [(950,57),(740,57),(360,78),(455,33),(578,58),(307,35)]:
    print(f"  ({x},{y}) software={px(a,x,y)} glow={px(c,x,y)}")
print("\nASCII map of Connect button region x=930..980, y=48..66 (S=software-only ink, G=glow-only ink, #=both, .=same)")
for y in range(48,67,1):
    row=""
    for x in range(930,981,1):
        d=max(abs(a[(y*w+x)*4+k]-c[(y*w+x)*4+k]) for k in range(3))
        sa=sum(px(a,x,y)); sc=sum(px(c,x,y))
        if d<=2: row+="."
        elif sa>sc+30: row+="S"
        elif sc>sa+30: row+="G"
        else: row+="+"
    print(f"  y={y}: {row}")
print("\nSame for text row 'Not connected' x=166..340, y=27..42")
for y in range(27,43,1):
    row=""
    for x in range(166,341,1):
        d=max(abs(a[(y*w+x)*4+k]-c[(y*w+x)*4+k]) for k in range(3))
        sa=sum(px(a,x,y)); sc=sum(px(c,x,y))
        if d<=2: row+="."
        elif sa>sc+30: row+="S"
        elif sc>sa+30: row+="G"
        else: row+="+"
    print(f"  y={y}: {row}")
