# Site screenshots

The pictures in `site/img/` are real captures of the installed program. They show a home folder
that these scripts generate, so there is nothing personal in them.

1. Build the demo home. This takes about a minute and needs Python with NumPy and Pillow, ffmpeg,
   openmpt123, and the fonts Adwaita Sans and Noto Serif Display. The script makes a new temporary
   folder for it and prints where that is.

   ```sh
   sh scripts/site-screenshots/make-demo-home.sh
   ```

2. On a computer with GNOME where nobody works, such as a virtual machine, add a user `demo`. Copy
   what is in the folder into `/home/demo`, with the dates; the files have to belong to `demo`. Give
   the user a screen of at least 1600 × 1013 pixels, dark appearance and the accent color orange.
   Install the package with mpv, libopenmpt and ffmpeg.

3. Take all pictures there, or only those you name (`hero`, `inspect-3d`, …):

   ```sh
   python3 shots.py OUT [NAME…]
   ```

4. Convert them:

   ```sh
   magick OUT/hero.png -quality 90 site/img/hero.webp
   ```

The steps for each picture are in `SHOTS` in `shots.py`. The program carries them out itself
(`FILESPACE_COMMANDS` and `FILESPACE_SCREENSHOT`).
