#!/usr/bin/env python3
"""Check GPUI inspector sizing and zoom with an isolated config and generated image."""
import argparse
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import time
import zlib


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=Path('target/release/filespace-gpui'))
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix='filespace-inspector-check-'))
    files = root / 'files'
    files.mkdir()
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
    pixels = (b'\0' + bytes([80, 120, 180]) * 1200) * 600
    (files / 'wide.png').write_bytes(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', 1200, 600, 8, 2, 0, 0, 0)) + chunk(b'IDAT', zlib.compress(pixels)) + chunk(b'IEND', b''))
    (root / 'config.json').write_text(json.dumps({'show_inspector': True, 'show_sidebar': True, 'sidebar_width': 480, 'inspector_size': 900}))
    before, after = root / 'fit.json', root / 'zoom.json'
    steps = ['ViewGrid', 'resize:824x600', 'select:wide.png', 'wait:50', f'report:{before}', 'image-wheel:240', 'wait:25', f'report:{after}']
    env = dict(os.environ, FILESPACE_CONFIG_DIR=str(root), FILESPACE_COMMANDS='', FILESPACE_COMMANDS_JSON=json.dumps(steps))
    with (root / 'app.log').open('w') as log:
        proc = subprocess.Popen([str(args.binary.resolve()), str(files)], env=env, stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + 30
            while not after.exists():
                if proc.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError(f'App failed or timed out; see {root}')
                time.sleep(.1)
            a, b = json.loads(before.read_text()), json.loads(after.read_text())
            assert min(a['panel_widths']) >= 319, a
            assert a['image']['fit'] and a['image']['dimensions'] == [1200., 600.], a
            assert not b['image']['fit'], b
            assert b['image']['zoom'] > a['image']['bounds'][2] / 1200., b
            assert min(b['panel_widths']) >= 319, b
            print(f'PASS: file area preserved and fit-to-zoom transition correct. Reports: {root}')
        finally:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == '__main__':
    main()
