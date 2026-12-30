#!/usr/bin/env python3
"""Native font inspector checks; uses system fonts and an isolated profile."""
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import zlib

root = Path(tempfile.mkdtemp(prefix='filespace-font-check-'))
files = root / 'files'
files.mkdir()
for source, name in [('/usr/share/fonts/liberation/LiberationSerif-Regular.ttf', 'serif.ttf'),
                     ('/usr/share/fonts/gsfonts/URWBookman-LightItalic.otf', 'italic.otf'),
                     ('/usr/share/fonts/OTF/PowerlineSymbols.otf', 'symbols.otf')]:
    shutil.copyfile(source, files / name)
# Produce a WOFF1 container independently of the Rust decoder.
sfnt = (files / 'serif.ttf').read_bytes()
n = struct.unpack_from('>H', sfnt, 4)[0]
out = bytearray(44 + 20*n)
out[:4] = b'wOFF'
out[4:8] = sfnt[:4]
struct.pack_into('>H', out, 12, n)
total = 12 + 16*n
for i in range(n):
    tag, checksum, offset, length = struct.unpack_from('>4sIII', sfnt, 12 + 16*i)
    raw = sfnt[offset:offset+length]
    packed = zlib.compress(raw)
    if len(packed) >= length:
        packed = raw
    struct.pack_into('>4sIIII', out, 44+20*i, tag, len(out), len(packed), length, checksum)
    out.extend(packed)
    out.extend(bytes((-len(out)) % 4))
    total += (length+3) & ~3
struct.pack_into('>I', out, 8, len(out))
struct.pack_into('>I', out, 16, total)
(files / 'web.woff').write_bytes(out)
(files / 'broken.woff').write_bytes(b'wOFF' + bytes(60))
profile = root / 'profile'
profile.mkdir()
(profile / 'config.json').write_text(json.dumps({'show_inspector': True, 'show_sidebar': True}))
for name in ['serif.ttf', 'italic.otf', 'symbols.otf', 'web.woff', 'broken.woff']:
    report = root / (name + '.json')
    env = dict(os.environ, FILESPACE_CONFIG_DIR=str(profile), FILESPACE_COMMANDS='',
               FILESPACE_COMMANDS_JSON=json.dumps([f'select:{name}', 'wait_ms:1800', f'report:{report}']),
               FILESPACE_SCREENSHOT=str(root / (name + '.png')), FILESPACE_EXIT='1', WINIT_UNIX_BACKEND='x11')
    env.pop('WAYLAND_DISPLAY', None)
    with (root / (name + '.log')).open('w') as log:
        subprocess.run(['target/release/filespace', str(files)], env=env, stdout=log, stderr=log, check=True, timeout=40)
    result = json.loads(report.read_text())
    assert result['preview'] == ('unsupported' if name == 'broken.woff' else 'font'), result
print(f'PASS: TTF, italic OTF, symbol OTF, compressed WOFF, malformed WOFF. Evidence: {root}')
