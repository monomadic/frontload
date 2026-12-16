"""Shift every stco entry by a delta without moving the media — i.e. exactly the
bug you get from resizing a box inside moov and forgetting to patch offsets."""
import struct, sys

def boxes(buf, s, e):
    p = s
    while p + 8 <= e:
        sz = struct.unpack(">I", buf[p:p+4])[0]; t = buf[p+4:p+8].decode("latin1")
        h = 8
        if sz == 1: sz = struct.unpack(">Q", buf[p+8:p+16])[0]; h = 16
        elif sz == 0: sz = e - p
        if sz < h or p + sz > e: return
        yield t, p, p + h, p + sz
        p += sz

def find(buf, s, e, name):
    for t, _o, bs, be in boxes(buf, s, e):
        if t == name: return bs, be
    return None

def descend(buf, s, e, *names):
    span = (s, e)
    for n in names:
        span = find(buf, span[0], span[1], n)
        if span is None: return None
    return span

src, dst, mode = sys.argv[1], sys.argv[2], sys.argv[3]
delta = int(sys.argv[4]) if len(sys.argv) > 4 else 0
buf = bytearray(open(src, "rb").read())
moov = find(buf, 0, len(buf), "moov")
patched = 0
for t, o, bs, be in boxes(buf, moov[0], moov[1]):
    if t != "trak": continue
    stbl = descend(buf, bs, be, "mdia", "minf", "stbl")
    stco = find(buf, stbl[0], stbl[1], "stco")
    if stco is None: continue
    n = struct.unpack(">I", buf[stco[0]+4:stco[0]+8])[0]
    for i in range(n):
        at = stco[0] + 8 + 4*i
        v = struct.unpack(">I", buf[at:at+4])[0]
        if mode == "shift":
            struct.pack_into(">I", buf, at, max(0, v + delta))
            patched += 1
        elif mode == "one" and i == n // 2:
            struct.pack_into(">I", buf, at, v + delta)
            patched += 1
open(dst, "wb").write(buf)
print("patched %d chunk offsets by %+d" % (patched, delta))
