"""Rewrite an mp4 so each track's chunks sit in one contiguous block.

Independent of mp4doctor's parser on purpose: this walks the boxes itself and
physically relocates chunk payloads, patching stco in place. Produces the
pathological layout ffmpeg will not emit (all video, then all audio).
"""
import struct
import sys


def boxes(buf, start, end):
    pos = start
    while pos + 8 <= end:
        size = struct.unpack(">I", buf[pos:pos + 4])[0]
        typ = buf[pos + 4:pos + 8].decode("latin-1")
        hdr = 8
        if size == 1:
            size = struct.unpack(">Q", buf[pos + 8:pos + 16])[0]
            hdr = 16
        elif size == 0:
            size = end - pos
        yield typ, pos, pos + hdr, pos + size
        pos += size


def find(buf, s, e, name):
    for typ, _o, bs, be in boxes(buf, s, e):
        if typ == name:
            return bs, be
    return None


def descend(buf, s, e, *names):
    span = (s, e)
    for n in names:
        span = find(buf, span[0], span[1], n)
        if span is None:
            return None
    return span


src, dst = sys.argv[1], sys.argv[2]
buf = bytearray(open(src, "rb").read())
moov_o = moov_bs = moov_be = None
mdat_o = mdat_bs = mdat_be = None
for typ, o, bs, be in boxes(buf, 0, len(buf)):
    if typ == "moov":
        moov_o, moov_bs, moov_be = o, bs, be
    if typ == "mdat":
        mdat_o, mdat_bs, mdat_be = o, bs, be

traks = []
for typ, o, bs, be in boxes(buf, moov_bs, moov_be):
    if typ != "trak":
        continue
    stbl = descend(buf, bs, be, "mdia", "minf", "stbl")
    stsc = find(buf, stbl[0], stbl[1], "stsc")
    stsz = find(buf, stbl[0], stbl[1], "stsz")
    stco = find(buf, stbl[0], stbl[1], "stco")
    n = struct.unpack(">I", buf[stco[0] + 4:stco[0] + 8])[0]
    offs = list(struct.unpack(">%dI" % n, buf[stco[0] + 8:stco[0] + 8 + 4 * n]))
    ns = struct.unpack(">I", buf[stsc[0] + 4:stsc[0] + 8])[0]
    ents = [struct.unpack(">III", buf[stsc[0] + 8 + 12 * i:stsc[0] + 20 + 12 * i]) for i in range(ns)]
    per = []
    for i, (first, cnt, _d) in enumerate(ents):
        last = ents[i + 1][0] - 1 if i + 1 < len(ents) else n
        per += [cnt] * (last - first + 1)
    fixed = struct.unpack(">I", buf[stsz[0] + 4:stsz[0] + 8])[0]
    cnt = struct.unpack(">I", buf[stsz[0] + 8:stsz[0] + 12])[0]
    if fixed:
        sizes = [fixed] * cnt
    else:
        sizes = list(struct.unpack(">%dI" % cnt, buf[stsz[0] + 12:stsz[0] + 12 + 4 * cnt]))
    chunk_bytes = []
    si = 0
    for c in range(n):
        chunk_bytes.append(sum(sizes[si:si + per[c]]))
        si += per[c]
    traks.append({"stco": stco[0], "offs": offs, "sizes": chunk_bytes})

# Rebuild the mdat payload: every track's chunks as one contiguous block.
payload = bytearray()
new_offs = []
for t in traks:
    starts = []
    for off, size in zip(t["offs"], t["sizes"]):
        starts.append(len(payload))
        payload += buf[off:off + size]
    new_offs.append(starts)

out = bytearray()
out += buf[0:moov_o]                       # ftyp (and anything before moov)
out += buf[moov_o:moov_be]                 # moov, patched below
mdat_start = len(out)
out += struct.pack(">I", len(payload) + 8) + b"mdat"
body_at = len(out)
out += payload

moov_shift = len(out[0:moov_o])            # moov keeps its position
for t, starts in zip(traks, new_offs):
    at = t["stco"] - moov_o + moov_shift + 8
    for i, s in enumerate(starts):
        struct.pack_into(">I", out, at + 4 * i, body_at + s)

open(dst, "wb").write(out)
print("wrote %s: %d bytes, %d tracks, mdat at 0x%x" % (dst, len(out), len(traks), mdat_start))
