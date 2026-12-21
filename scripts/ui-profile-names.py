"""Keep useful Chrome profile labels, not tens of MB of generic type names."""
import base64
import hashlib
import re
import sys
from pathlib import Path


def read(data, pos):
    value = 0
    for shift in range(0, 35, 7):
        byte = data[pos]
        pos += 1
        value |= (byte & 127) << shift
        if byte < 128:
            return value, pos
    raise ValueError('invalid wasm length')


def leb(n):
    return bytes([n]) if n < 128 else bytes([128 | (n & 127)]) + leb(n >> 7)


def sized(data):
    return leb(len(data)) + data


def functions(data, pos):
    count, pos = read(data, pos)
    names = bytearray(leb(count))
    for _ in range(count):
        index, pos = read(data, pos)
        length, pos = read(data, pos)
        name = re.sub(r'\[[0-9a-f]{16}\]', '', data[pos:pos+length].decode())
        # Preserve both the defining path and the method/closure suffix.
        if len(name) > 112:
            name = name[:68] + '…' + name[-40:]
        names.extend(leb(index) + sized(name.encode()))
        pos += length
    return b'\x00' + sized(b'\x04name\x01' + sized(names))


def compact(data):
    pos = 8
    while pos < len(data):
        start = pos
        length, pos = read(data, pos + 1)
        end = pos + length
        if data[start] == 0 and data.startswith(b'\x04name', pos):
            pos += 5
            while pos < end:
                kind = data[pos]
                length, pos = read(data, pos + 1)
                if kind == 1:
                    return data[:start] + functions(data, pos) + data[end:]
                pos += length
        pos = end
    raise ValueError('release wasm missing function names')


def integrity(data):
    return 'sha384-' + base64.b64encode(hashlib.sha384(data).digest()).decode()


if __name__ == '__main__':
    dist = Path(sys.argv[1])
    wasm, = dist.glob('*_bg.wasm')
    original = wasm.read_bytes()
    output = compact(original)
    index = dist / 'index.html'
    html = index.read_text()
    if integrity(original) not in html:
        raise ValueError('unexpected Trunk wasm preload integrity')
    index.write_text(html.replace(integrity(original), integrity(output)))
    wasm.write_bytes(output)
