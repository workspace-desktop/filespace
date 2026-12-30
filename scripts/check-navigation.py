#!/usr/bin/env python3
"""Check egui location editing and Recent in an isolated home and profile."""
import json
import os
from pathlib import Path
import subprocess
import tempfile

root = Path(tempfile.mkdtemp(prefix='filespace-navigation-'))
home = root / 'home'
(home / 'Documents').mkdir(parents=True)
(home / 'Documents' / 'one.txt').write_text('one')
(home / 'two.txt').write_text('two')
(home / '.hidden').write_text('hidden')
binary = Path('target/release/filespace').resolve()

def run(name, commands, popup=False):
    profile = root / name
    profile.mkdir()
    (profile / 'config.json').write_text(json.dumps({
        'breadcrumb_popup': popup, 'show_hidden': False, 'show_inspector': False,
        'show_sidebar': True, 'sidebar_width': 200,
    }))
    report = profile / 'report.json'
    env = dict(os.environ, HOME=str(home), FILESPACE_CONFIG_DIR=str(profile),
               FILESPACE_COMMANDS_JSON=json.dumps(commands + ['wait:15', f'report:{report}']),
               FILESPACE_COMMANDS='', FILESPACE_SCREENSHOT=str(profile / 'window.png'), FILESPACE_EXIT='1',
               WINIT_UNIX_BACKEND='x11')
    env.pop('WAYLAND_DISPLAY', None)
    with (profile / 'app.log').open('w') as log:
        subprocess.run([str(binary), str(home)], env=env, stdout=log, stderr=log, timeout=45, check=True)
    return json.loads(report.read_text())

inline = run('inline', ['GoTo'])
assert inline['location_edit'] == str(home) and not inline['goto_popup'], inline
entered = run('entered', ['GoTo', 'wait:5', 'text:~/Documents', 'key:Enter'])
assert entered['location'] == str(home / 'Documents') and entered['location_edit'] is None, entered
cancelled = run('cancelled', ['GoTo', 'wait:5', 'text:/invalid', 'key:Escape'])
assert cancelled['location'] == str(home) and cancelled['location_edit'] is None, cancelled
popup = run('popup', ['GoTo'], popup=True)
assert popup['goto_popup'] and popup['location_edit'] is None, popup
recent = run('recent', ['open_dir:recent://', 'GoHome', 'GoBack'])
assert recent['location'] == 'recent://' and recent['visible'] == 2, recent
print(f'PASS: inline entry, Enter, Escape, popup preference, Recent and history. Evidence: {root}')
