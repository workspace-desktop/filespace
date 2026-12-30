#!/bin/sh
# Builds the home folder that the website's pictures show. All of it is generated, nothing in
# it belongs to anybody. Says at the end where the folder is.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
# The scripts overwrite files and change their dates, so they only get a folder of their own.
home=$(mktemp -d)
export PYTHONDONTWRITEBYTECODE=1
cd "$here"
python3 pictures.py "$home"
python3 files.py "$home"
python3 module.py "$home/Music/Polar Night.mod"
python3 video.py "$home" "$home/Music/Polar Night.mod"
python3 dates.py "$home"
echo "$home"
