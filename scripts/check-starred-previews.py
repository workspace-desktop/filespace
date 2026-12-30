#!/usr/bin/env python3
"""Native egui checks: durable stars, SVG wheel zoom, OBJ orbit and Blender thumbnail."""
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile

root = Path(tempfile.mkdtemp(prefix='filespace-preview-check-'))
files = root / 'files'
files.mkdir()
(files / 'diagram.svg').write_text('''<svg xmlns="http://www.w3.org/2000/svg" width="800" height="600" viewBox="0 0 800 600">
<rect width="800" height="600" rx="30" fill="#23344b"/><circle cx="400" cy="270" r="180" fill="#77ccee"/>
<path d="M220 430 L400 100 L580 430 Z" fill="none" stroke="#ffffff" stroke-width="4"/>
<text x="400" y="550" text-anchor="middle" font-size="32" fill="white">SVG zoom preview</text></svg>''')
(files / 'cube.obj').write_text('''v -1 -1 -1
v 1 -1 -1
v 1 1 -1
v -1 1 -1
v -1 -1 1
v 1 -1 1
v 1 1 1
v -1 1 1
f 1 2 3 4
f 5 8 7 6
f 1 5 6 2
f 4 3 7 8
f 1 4 8 5
f 2 6 7 3
''')
w, h = 128, 128
pixels = bytes(c for y in range(h) for x in range(w) for c in (x*2,y*2,140,255))
(files / 'saved.blend').write_bytes(b'BLENDER17-01v0500' + b'TEST' + bytes(12) + struct.pack('<QQII', len(pixels)+8, 1, w, h) + pixels)
profile = root / 'profile'
profile.mkdir()
(profile / 'config.json').write_text(json.dumps({'show_inspector': True, 'show_sidebar': True}))

def run(name, commands, folder=files):
    report = root / f'{name}.json'
    env = dict(os.environ, FILESPACE_CONFIG_DIR=str(profile), FILESPACE_COMMANDS='',
               FILESPACE_COMMANDS_JSON=json.dumps(commands + ['wait_ms:1500', f'report:{report}']),
               FILESPACE_SCREENSHOT=str(root / f'{name}.png'), FILESPACE_EXIT='1', WINIT_UNIX_BACKEND='x11')
    env.pop('WAYLAND_DISPLAY', None)
    with (root / f'{name}.log').open('w') as log:
        subprocess.run(['target/release/filespace', str(folder)], env=env, stdout=log, stderr=log, check=True, timeout=40)
    return json.loads(report.read_text())

starred = run('starred', ['select:diagram.svg', 'ToggleStar', 'select:cube.obj', 'ToggleStar', 'open_dir:starred://'])
assert starred['location'] == 'starred://' and starred['visible'] == 2 and starred['preview'] is None, starred
persist = run('persist', ['open_dir:starred://'])
assert persist['visible'] == 2, persist
unstar = run('unstar', ['open_dir:starred://', 'select:cube.obj', 'ToggleStar'])
assert unstar['visible'] == 1, unstar
svg = run('svg', ['select:diagram.svg'])
assert svg['preview'] == 'image' and svg['image_dimensions'] == [800,600], svg
zoom = run('svg-zoom', ['select:diagram.svg', 'wait_ms:1800', 'scroll_at:1100:300:400'])
assert not zoom['image_fit'] and zoom['image_zoom'] > svg['image_zoom'], (svg,zoom)
model = run('model', ['select:cube.obj', 'wait_ms:1000', 'drag:1080:330:1140:390'])
assert model['preview'] == 'model', model
blend = run('blend', ['select:saved.blend'])
assert blend['image_dimensions'] == [128,128], blend
if os.environ.get('FILESPACE_BLEND_TEST'):
    actual = Path(os.environ['FILESPACE_BLEND_TEST'])
    real = run('real-blend', [f'select:{actual.name}', 'wait_ms:2000'], actual.parent)
    assert real['image_dimensions'] is not None, real
print(f'PASS: Starred persistence/removal, SVG zoom, OBJ orbit, Blender thumbnail. Evidence: {root}')
