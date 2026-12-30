#!/usr/bin/env python3
"""Capture native egui source-control UI with an isolated Git fixture/profile."""
import json
import os
from pathlib import Path
import subprocess
import tempfile

root = Path(tempfile.mkdtemp(prefix='filespace-source-control-'))
repo = root / 'example-repo'
repo.mkdir()
def git(*args):
    subprocess.run(['git', *args], cwd=repo, check=True, capture_output=True)
git('init', '-b', 'feature/inspector')
(repo / 'notes.txt').write_text('original\n')
git('add', '.')
git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
    '-c', 'commit.gpgsign=false', 'commit', '-m', 'Initial')
(repo / 'notes.txt').write_text('edited\n')
(repo / 'new.txt').write_text('untracked\n')
for enabled in [True, False]:
    profile = root / ('enabled' if enabled else 'disabled')
    profile.mkdir()
    (profile / 'config.json').write_text(json.dumps({
        'vcs_git': enabled, 'show_inspector': True, 'show_sidebar': True,
    }))
    env = dict(os.environ, FILESPACE_CONFIG_DIR=str(profile),
               FILESPACE_COMMANDS_JSON=json.dumps(['select:notes.txt', 'wait_ms:2000']),
               FILESPACE_COMMANDS='', FILESPACE_SCREENSHOT=str(profile / 'window.png'),
               FILESPACE_EXIT='1', WINIT_UNIX_BACKEND='x11')
    env.pop('WAYLAND_DISPLAY', None)
    with (profile / 'app.log').open('w') as log:
        subprocess.run(['target/release/filespace', str(repo)], env=env,
                       stdout=log, stderr=log, check=True, timeout=30)
print(root)
