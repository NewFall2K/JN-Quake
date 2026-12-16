#!/usr/bin/env python3
"""A stand-in for www.kmoni.bosai.go.jp, for developing and testing JN-Quake offline.

    python3 tools/mock-kmoni.py [port]            # default 8765
    JNQ_KMONI_BASE=http://127.0.0.1:8765 cargo tauri dev

Serves latest.json (the current time, JST) and one real palette GIF per layer/second, with a pixel per station taken from
ui/stations.json. It is quiet for 20 s, then simulates an M7 quake off Noto (propagating at ~3.5 km/s) so the region shake
detector has something to find. Needs Pillow (pip install pillow).
"""
import json, math, os, random, re, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
from PIL import Image

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
STATIONS = []
for s in json.load(open(os.path.join(ROOT, 'ui', 'stations.json'), encoding='utf8')):
    loc, pt = s.get('location') or {}, (s.get('point') or {}).get('center_point') or {}
    if loc.get('latitude') and loc.get('longitude') and pt.get('x') and pt.get('y') and not s.get('is_suspended'):
        STATIONS.append((s['code'], loc['latitude'], loc['longitude'], pt['x'], pt['y']))
W = max(s[3] for s in STATIONS) + 8
H = max(s[4] for s in STATIONS) + 8

# ---- scale position -> colour: invert the same polynomial the decoder uses (sweep the hue, saturation = value = 1) ----
def position_of_hue(h):
    if h > 0.1476:
        p = 280.31*h**6 - 916.05*h**5 + 1142.6*h**4 - 709.95*h**3 + 234.65*h**2 - 40.27*h + 3.2217
    elif h > 0.001:
        p = 151.4*h**4 - 49.32*h**3 + 6.753*h**2 - 2.481*h + 0.9033
    else:
        p = -0.005171 - 0.3282 + 1.2236
    return min(1.0, max(0.0, p))
def hsv_rgb(h, s, v):
    i = int(h*6) % 6; f = h*6 - int(h*6); p, q, t = v*(1-s), v*(1-f*s), v*(1-(1-f)*s)
    return [(v,t,p),(q,v,p),(p,v,t),(p,q,v),(t,p,v),(v,p,q)][i]
TABLE = sorted((position_of_hue(h/2000), tuple(round(c*255) for c in hsv_rgb(h/2000, 1, 1))) for h in range(0, 1600))
LEVELS = 96   # GIFs have <= 256 colours; quantise the scale like the real images effectively do
def colour_for(shindo):
    p = min(1.0, max(0.0, (shindo + 3) / 10)); p = round(p*(LEVELS-1))/(LEVELS-1)
    return min(TABLE, key=lambda e: abs(e[0]-p))[1]

def km(a_lat, a_lon, b_lat, b_lon):
    r = math.pi/180; dl, dn = (b_lat-a_lat)*r, (b_lon-a_lon)*r
    h = math.sin(dl/2)**2 + math.cos(a_lat*r)*math.cos(b_lat*r)*math.sin(dn/2)**2
    return 2*6371*math.asin(min(1, math.sqrt(h)))

EPI = (37.5, 137.2); QUAKE_AT = 20
rnd = random.Random(7)
BASE = [round(-2.2 + rnd.random()*0.9, 1) for _ in STATIONS]
PER = []
for (_c, lat, lon, _x, _y) in STATIONS:
    d = km(EPI[0], EPI[1], lat, lon)
    PER.append((6.2 - 4.5*math.log10((d+20)/40), d/3.5))
START = time.time()

def shindo_at(i, t):
    v = BASE[i] + ((t*7 + i*13) % 5 == 0) * 0.1       # a little sparse flicker
    peak, delay = PER[i]; dt = t - QUAKE_AT - delay
    if dt > 0 and peak > v:
        v = BASE[i] + (peak - BASE[i]) * (min(1, dt/4) if dt < 4+12 else math.exp(-(dt-16)/10))
    return v

def gif_for(t):
    px = {}
    idx = Image.new('P', (W, H), 0)
    palette, ids = [0, 0, 0], {}
    for i, (_c, _la, _lo, x, y) in enumerate(STATIONS):
        c = colour_for(shindo_at(i, t))
        if c not in ids:
            ids[c] = len(ids) + 1; palette += list(c)
        idx.putpixel((x, y), ids[c])
    palette += [0]*(768 - len(palette)); idx.putpalette(palette)
    out = BytesIO(); idx.save(out, 'GIF', transparency=0); return out.getvalue()

JST = 9*3600
def stamp(t): return time.strftime('%Y/%m/%d %H:%M:%S', time.gmtime(START + int(t) + JST))

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def send(self, code, ctype, body):
        self.send_response(code); self.send_header('Content-Type', ctype); self.send_header('Content-Length', str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_GET(self):
        now = time.time() - START
        if self.path.startswith('/webservice/server/pros/latest.json'):
            return self.send(200, 'application/json', json.dumps({'latest_time': stamp(now)}).encode())
        m = re.match(r'/data/map_img/RealTimeImg/(\w+)/(\d{8})/(\d{14})\.\w+\.gif', self.path)
        if m:
            y, mo, d, hh, mi, ss = (int(m.group(3)[a:b]) for a, b in ((0,4),(4,6),(6,8),(8,10),(10,12),(12,14)))
            t = int(time.mktime((y, mo, d, hh, mi, ss, 0, 0, 0)) - time.timezone - JST - START)
            return self.send(200, 'image/gif', gif_for(t))
        self.send(404, 'text/plain', b'not found')

if __name__ == '__main__':
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8765
    print(f'mock K-MONI on http://127.0.0.1:{port}  ({len(STATIONS)} stations, {W}x{H}px, quake at t={QUAKE_AT}s)', flush=True)
    ThreadingHTTPServer(('127.0.0.1', port), Handler).serve_forever()
