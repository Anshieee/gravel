#!/usr/bin/env python3
"""Loopback-only Responses test endpoint for the Gravel image send path.

Run with an empty fixture directory, then use its `project` directory as a
Gravel project. Point an isolated CODEX_HOME config's custom Responses model
provider at http://127.0.0.1:<port>/v1 with requires_openai_auth=false. Select
fixture-stripes.png in the desktop paperclip menu. No hosted model is called.
"""

import argparse
import base64, hashlib, json, pathlib, struct, zlib, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
args = argparse.ArgumentParser(description=__doc__)
args.add_argument('fixture_dir', type=pathlib.Path)
args.add_argument('--port', type=int, default=54752)
R = args.parse_args()
P = R.fixture_dir / 'project'
P.mkdir(parents=True, exist_ok=True)
def chunk(typ,data):
    return struct.pack('>I',len(data))+typ+data+struct.pack('>I',zlib.crc32(typ+data))
w,h=360,180
pixels=bytearray()
for y in range(h):
    pixels.append(0)
    for x in range(w):
        c=(240,100,56) if x < 120 else (23,142,125) if x < 240 else (51,78,166)
        if (x-180)**2+(y-90)**2 < 29**2: c=(251,230,151)
        if not (3 < x < w-4 and 3 < y < h-4): c=(31,36,49)
        pixels+=bytes(c)
img=b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR',struct.pack('>IIBBBBB',w,h,8,2,0,0,0))+chunk(b'IDAT',zlib.compress(pixels))+chunk(b'IEND',b'')
(P/'fixture-stripes.png').write_bytes(img)
EXPECTED=hashlib.sha256(img).hexdigest()
print('Fixture SHA256', EXPECTED, flush=True)

def collect(obj):
    if isinstance(obj,dict):
        if obj.get('type')=='input_image':
            yield obj
        for value in obj.values(): yield from collect(value)
    elif isinstance(obj,list):
        for value in obj: yield from collect(value)

class Fixture(BaseHTTPRequestHandler):
    def do_GET(self):
        data=json.dumps({'object':'list','data':[{'id':'gpt-5.4','object':'model','created':0,'owned_by':'local'}]}).encode()
        self.send_response(200); self.send_header('Content-Type','application/json'); self.send_header('Content-Length',str(len(data))); self.end_headers(); self.wfile.write(data)
    def do_POST(self):
        data=self.rfile.read(int(self.headers.get('Content-Length','0')))
        if self.path != '/v1/responses':
            self.send_error(404); return
        body=json.loads(data)
        entries=[]
        for item in collect(body):
            url=item.get('image_url') or ''
            if isinstance(url,str) and url.startswith('data:'):
                entries.append({'mime':url.split(';',1)[0][5:],'sha256':hashlib.sha256(base64.b64decode(url.split(',',1)[1],validate=True)).hexdigest()})
        print(json.dumps({'path':self.path,'model':body.get('model'),'typed_images':entries,'matches_fixture':any(e['sha256']==EXPECTED for e in entries)}),flush=True)
        if any(e['sha256']==EXPECTED for e in entries):
            text='Local test endpoint received the exact PNG as a typed image.'
        elif entries:
            text='Local test endpoint received a typed image other than the fixture PNG.'
        else:
            text='Local test endpoint did not receive a typed image.'
        t=int(time.time()*1000); ident=f'resp_{t}'; mid=f'msg_{t}'
        item={'id':mid,'type':'message','role':'assistant','status':'completed','content':[{'type':'output_text','text':text,'annotations':[]}]}
        base={'id':ident,'object':'response','created_at':t//1000,'model':'gpt-5.4','status':'completed','output':[item],'usage':{'input_tokens':42,'output_tokens':13,'total_tokens':55,'input_tokens_details':{'cached_tokens':0},'output_tokens_details':{'reasoning_tokens':0}}}
        evs=[('response.created',{'response':dict(base,status='in_progress',output=[])}),('response.output_item.added',{'output_index':0,'item':dict(item,status='in_progress',content=[])}),('response.output_text.delta',{'item_id':mid,'output_index':0,'content_index':0,'delta':text}),('response.output_item.done',{'output_index':0,'item':item}),('response.completed',{'response':base})]
        out=b''.join(f'event: {k}\ndata: {json.dumps(dict(v,type=k))}\n\n'.encode() for k,v in evs)
        self.send_response(200); self.send_header('Content-Type','text/event-stream'); self.send_header('Content-Length',str(len(out))); self.end_headers(); self.wfile.write(out)
ThreadingHTTPServer(('127.0.0.1', R.port), Fixture).serve_forever()
