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
def write_png(path,w,h,rgba):
    raw=bytearray()
    for y in range(h):
        raw.append(0); raw+=rgba[y*w*4:(y+1)*w*4]
    def chunk(t,d): return struct.pack('>I',len(d))+t+d+struct.pack('>I',zlib.crc32(t+d)&0xffffffff)
    open(path,'wb').write(b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',w,h,8,6,0,0,0))+chunk(b'IDAT',zlib.compress(bytes(raw),6))+chunk(b'IEND',b''))
def crop(src,dst,x0,y0,cw,ch,scale):
    w,h,img=read_png(src)
    out=bytearray()
    for y in range(ch*scale):
        for x in range(cw*scale):
            sx=x0+x//scale; sy=y0+y//scale
            o=(sy*w+sx)*4
            out+=img[o:o+4]
    write_png(dst,cw*scale,ch*scale,out)
crop('/tmp/cap/software.png','/tmp/cap/crop-sw-btn.png',920,44,110,28,6)
crop('/tmp/cap/glow.png','/tmp/cap/crop-gl-btn.png',920,44,110,28,6)
crop('/tmp/cap/software.png','/tmp/cap/crop-sw-txt.png',166,26,180,16,6)
crop('/tmp/cap/glow.png','/tmp/cap/crop-gl-txt.png',166,26,180,16,6)
print("crops written")
