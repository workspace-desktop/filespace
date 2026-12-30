# Roadmap

Ideas for after the first release. Nothing here holds up the alpha, and the order isn't fixed.

## Colored stars

A star can have a color, like the tags in Finder on macOS. Click the star for the usual one, right-click it to
pick a color. The sidebar lists starred files by color.

- Workspace's file picker has a list of stars of its own and shows ours beside it. First, both should use
  [its file](https://github.com/workspace-desktop/workspace/blob/develop/docs/stars.md), so that a star is the same in
  both. That format has a place for the color already.
- Stars from before keep their place and get the usual color.

## Tags, for example one per project

Files and folders can have any number of tags, such as `project: filespace`. A tag in the sidebar shows everything
that has it, wherever it is.

- People tag in the window, scripts and agents with a command.
- Tags are kept in a database (SQLite), so that a tag with thousands of files opens at once.
- A file keeps its tags when it is moved or renamed, also by another program. To decide: how a file is recognized
  again. Its path changes, its number on the drive (inode) changes when it moves to another drive or an editor saves
  by replacing it, and attributes on the file (`user.xdg.tags`, which Dolphin uses) don't exist on every drive and can
  get lost in the same ways. It probably takes two of them together.
- To decide: whether tags also go onto the file as `user.xdg.tags`, so that Dolphin shows them too.
- The database never owns files: if it is lost, only the tags are.

Worth a look: [Hyperplane](https://codeberg.org/kramo/hyperplane), a file manager for GNOME that works with
categories instead of folders. (It hasn't been developed since March 2026.) It stores them as real folders
(`Pictures/Art/Animals/`), so tagging a file moves it. Here the files should stay where they are.

## Show what is happening in the folder itself

Copying, moving, deleting and emptying the trash show their progress in a small window in the corner. Nicer would be to
see it where it happens as well, in the folder:

- A file that is being deleted fades out, and one that is being copied fills up.
- A slim bar in the folder says what is going on, with the time that is left and a button to cancel.
- It has to stay calm with thousands of files, and follow the desktop's setting for less motion.

## Blur behind the window

The glass of the Workspace theme with a real blur of what is behind the window.

## Windows

A version for Windows. More than a third of the source files use things that only exist on Linux and other Unix systems.
