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
def blueness(img,w,x,y):
    o=(y*w+x)*4; r,g,b=img[o],img[o+1],img[o+2]; return b-(r+g)//2
for tag,p in (("sw","/tmp/cap/scale-sw-1.5.png"),("glow","/tmp/cap/scale-glow-1.5.png")):
    w,h,img=read_png(p)
    xs=[];ys=[]
    for y in range(300,700):
        for x in range(400,1280):
            if blueness(img,w,x,y)>25: xs.append(x); ys.append(y)
    if xs:
        print(f"{tag}: blue-ish pixels {len(xs)} bbox=({min(xs)},{min(ys)})-({max(xs)},{max(ys)})")
    else:
        print(f"{tag}: no blue pixels")
# sample specific rows across the blue box edge
w,h,a=read_png("/tmp/cap/scale-sw-1.5.png"); _,_,c=read_png("/tmp/cap/scale-glow-1.5.png")
print("\nrow y=640 samples x=470..500 and 640..680 (sw vs glow):")
for x in list(range(470,500,4))+list(range(640,680,8)):
    o=(640*w+x)*4
    print(f"  x={x}: sw=({a[o]},{a[o+1]},{a[o+2]}) glow=({c[o]},{c[o+1]},{c[o+2]})")
