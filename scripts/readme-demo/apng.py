"""Joins PNG frames into an animated PNG without re-encoding them. Usage: apng.py frames.json out.png"""
import json, struct, sys, zlib

def chunks(path):
    data = open(path, 'rb').read()
    assert data[:8] == b'\x89PNG\r\n\x1a\n', path
    i = 8
    while i < len(data):
        n, = struct.unpack('>I', data[i:i + 4]); typ = data[i + 4:i + 8]
        yield typ, data[i + 8:i + 8 + n]
        i += 12 + n

def chunk(typ, body):
    return struct.pack('>I', len(body)) + typ + body + struct.pack('>I', zlib.crc32(typ + body) & 0xffffffff)

frames = json.load(open(sys.argv[1]))
parsed = []
for path, ms in frames:
    cs = list(chunks(path))
    ihdr = next(b for t, b in cs if t == b'IHDR')
    parsed.append((ihdr, b''.join(b for t, b in cs if t == b'IDAT'), ms))
ihdr0 = parsed[0][0]
assert all(p[0] == ihdr0 for p in parsed), 'frames differ in size or format'
w, h = struct.unpack('>II', ihdr0[:8])
out = [b'\x89PNG\r\n\x1a\n', chunk(b'IHDR', ihdr0), chunk(b'acTL', struct.pack('>II', len(parsed), 0))]
seq = 0
for k, (_, idat, ms) in enumerate(parsed):
    out.append(chunk(b'fcTL', struct.pack('>IIIIIHHBB', seq, w, h, 0, 0, ms, 1000, 0, 0))); seq += 1
    if k == 0:
        out.append(chunk(b'IDAT', idat))
    else:
        out.append(chunk(b'fdAT', struct.pack('>I', seq) + idat)); seq += 1
out.append(chunk(b'IEND', b''))
open(sys.argv[2], 'wb').write(b''.join(out))
print(f'{len(parsed)} frames, {w}x{h}, {sum(p[2] for p in parsed) / 1000:.1f} s')
