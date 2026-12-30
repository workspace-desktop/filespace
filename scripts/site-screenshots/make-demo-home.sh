#!/bin/sh
# Builds the home folder that the website's pictures show. All of it is generated, nothing in
# it belongs to anybody. usage: make-demo-home.sh NEW_FOLDER
set -eu
here=$(cd "$(dirname "$0")" && pwd)
# This overwrites files and changes their dates, so never do that in a folder that is there already.
mkdir "$1"
home=$(cd "$1" && pwd)
export PYTHONDONTWRITEBYTECODE=1
cd "$here"
python3 pictures.py "$home"
python3 files.py "$home"
python3 module.py "$home/Music/Polar Night.mod"
python3 video.py "$home" "$home/Music/Polar Night.mod"
python3 dates.py "$home"
