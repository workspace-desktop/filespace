//! Archives through external tools (bsdtar, GNU tar, unzip, zip, 7-Zip, unrar and the
//! single-file decompressors). No archive code lives in-process.
//!
//! * [`extract`] does Nautilus-style "smart" extraction: everything is unpacked into a fresh
//!   hidden temp folder inside the destination, then a single top-level entry is moved out
//!   as-is, while several entries keep the temp folder, renamed after the archive. Names are
//!   made unique ("photos (2)") and nothing existing is ever overwritten.
//! * Archives split into numbered pieces ("photos.zip.001", …) or by RAR ("photos.part1.rar") are
//!   extracted from any of their parts, and those split by Zip (.z01, …) from the .zip. Pieces
//!   are joined in a hidden temp file first and then go the way of any other archive. If someone
//!   who may not read all parts can change one of them, or give its name to another file, everything
//!   stays in the folder named after the archive, and only the user can open that.
//! * [`compress`] runs the tool in the sources' common parent with relative names (clean member
//!   paths), and moves the archive out of a hidden temp folder on success.
//!
//! Safety: archive paths passed to tools are absolute and file operands follow `--`, so names
//! starting with `-` are never parsed as options. Tools run in their default safe modes: bsdtar
//! without `-P` (refuses `..`, absolute paths and extraction through symlinks), GNU tar (strips
//! leading `/`, skips `..` members), unzip without `-:`. Extraction falls back to the next tool
//! only when a tool is missing or reports that it cannot read the archive's format; any other
//! failure (in particular bsdtar refusing an unsafe member) is final, so a weaker tool never
//! gets to extract what a stricter one refused. 7-Zip, which has the weakest path hardening,
//! is not a zip fallback when bsdtar is installed. Tools run in the folder they extract into, so
//! nothing that takes its name gets the files. They are in their own session (no controlling
//! terminal, no input but the archive) so a password prompt fails instead of hanging.
//! Long-running tools are polled and killed (whole process group) when `cancel` is set.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufRead, ErrorKind, Read};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::fs::launch::find_in_path;
use crate::fs::ops::{CHANGED_MSG, rename_noreplace, temp_name};
use crate::fs::ops_ident::{Drive, Ident, LastLook, WriteCheck, access_acl, written};
use crate::fs::templates;

/// Error string returned by [`extract`] / [`compress`] when `cancel` was set.
pub const CANCELED: &str = "Canceled";

/// Formats [`compress`] can create.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    Zip,
    TarGz,
    TarXz,
    TarZst,
    Tar,
    SevenZ,
}

impl ArchiveFormat {
    /// All formats, in menu order.
    pub const ALL: [ArchiveFormat; 6] = [
        ArchiveFormat::Zip,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarXz,
        ArchiveFormat::TarZst,
        ArchiveFormat::Tar,
        ArchiveFormat::SevenZ,
    ];

    /// File extension including the dot, e.g. ".tar.gz".
    pub fn extension(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => ".zip",
            ArchiveFormat::TarGz => ".tar.gz",
            ArchiveFormat::TarXz => ".tar.xz",
            ArchiveFormat::TarZst => ".tar.zst",
            ArchiveFormat::Tar => ".tar",
            ArchiveFormat::SevenZ => ".7z",
        }
    }

    /// Human label for menus, e.g. "Tar archive, gzip (.tar.gz)".
    pub fn label(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "Zip (.zip)",
            ArchiveFormat::TarGz => "Tar, gzip (.tar.gz)",
            ArchiveFormat::TarXz => "Tar, xz (.tar.xz)",
            ArchiveFormat::TarZst => "Tar, zstd (.tar.zst)",
            ArchiveFormat::Tar => "Tar, uncompressed (.tar)",
            ArchiveFormat::SevenZ => "7-Zip (.7z)",
        }
    }

    /// The format whose extension `path` ends with (case-insensitive), if any.
    pub fn from_path(path: &Path) -> Option<ArchiveFormat> {
        let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
        ArchiveFormat::ALL
            .into_iter()
            .find(|f| name.len() > f.extension().len() && name.ends_with(f.extension()))
    }
}

/// External programs found in `$PATH` (absolute paths).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tools {
    pub bsdtar: Option<PathBuf>,
    pub tar: Option<PathBuf>,
    pub unzip: Option<PathBuf>,
    pub zip: Option<PathBuf>,
    /// `7z`, `7zz` or `7za`.
    pub sevenz: Option<PathBuf>,
    pub unrar: Option<PathBuf>,
    pub zstd: Option<PathBuf>,
    pub xz: Option<PathBuf>,
    pub gzip: Option<PathBuf>,
    pub bzip2: Option<PathBuf>,
}

impl Tools {
    fn detect() -> Tools {
        Tools {
            bsdtar: find_in_path("bsdtar"),
            tar: find_in_path("tar"),
            unzip: find_in_path("unzip"),
            zip: find_in_path("zip"),
            sevenz: find_in_path("7z")
                .or_else(|| find_in_path("7zz"))
                .or_else(|| find_in_path("7za")),
            unrar: find_in_path("unrar"),
            zstd: find_in_path("zstd"),
            xz: find_in_path("xz"),
            gzip: find_in_path("gzip"),
            bzip2: find_in_path("bzip2"),
        }
    }

    /// Is `archive` a recognized archive that some installed tool can extract?
    pub fn can_extract(&self, archive: &Path) -> bool {
        kind_of(archive).is_some_and(|(k, _)| {
            let [a, t, x] = ["/a", "/t", "/t/x"].map(Path::new);
            !extract_plans(self, k, a, t, x, false).is_empty()
        })
    }

    /// Is some installed tool able to create `format`?
    pub fn can_compress(&self, format: ArchiveFormat) -> bool {
        !compress_plans(self, format, Path::new("/t"), &[], &[]).is_empty()
    }
}

/// Installed archive tools, detected once per process.
pub fn available_tools() -> &'static Tools {
    static TOOLS: OnceLock<Tools> = OnceLock::new();
    TOOLS.get_or_init(Tools::detect)
}

/// Does the file name look like an archive or a compressed file we can open
/// (zip, tar, tar.gz/tgz, tar.xz/txz, tar.bz2/tbz2, tar.zst, 7z, rar, iso, gz/xz/bz2/zst), or like
/// a part of one ("photos.zip.002")?
pub fn is_archive(path: &Path) -> bool {
    kind_of(path).is_some()
}

/// The archive's file name without its archive extension ("photos.tar.gz" → "photos",
/// "notes.txt.gz" → "notes.txt"); "Archive" if nothing would be left.
pub fn archive_stem(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = match kind_of(path) {
        Some((_, suffix_len)) => &name[..name.len() - suffix_len],
        None => templates::split_name(&name).0,
    };
    if stem.is_empty() {
        "Archive".to_string()
    } else {
        stem.to_string()
    }
}

/// Suggested archive file name (with ".zip") for `sources`; see [`default_archive_stem`].
#[allow(dead_code)] // the Compress dialog edits the stem and shows the extension separately
pub fn default_archive_name(sources: &[PathBuf]) -> String {
    format!(
        "{}{}",
        default_archive_stem(sources),
        ArchiveFormat::Zip.extension()
    )
}

/// Suggested archive name without extension: the item's name for a single folder, the file
/// stem for a single file ("report.pdf" → "report"), the parent folder's name for several
/// items, and "Archive" as a fallback.
pub fn default_archive_stem(sources: &[PathBuf]) -> String {
    let name_of = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
    };
    let stem = match sources {
        [] => None,
        [one] => name_of(one).map(|n| {
            if fs::metadata(one).is_ok_and(|m| m.is_dir()) {
                n
            } else {
                archive_stem(Path::new(&n))
            }
        }),
        [first, ..] => first.parent().and_then(name_of),
    };
    stem.unwrap_or_else(|| "Archive".to_string())
}

/// Extract `archive` into `dest_parent` (see the module docs for the naming rules) and return
/// the created file or folder. On failure or cancellation nothing is left behind. `chosen`: the
/// file that the user chose, if it is known.
pub fn extract(
    archive: &Path,
    chosen: Option<Ident>,
    dest_parent: &Path,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    extract_with(available_tools(), archive, chosen, dest_parent, cancel)
}

fn extract_with(
    tools: &Tools,
    archive: &Path,
    chosen: Option<Ident>,
    dest_parent: &Path,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    let archive = absolute(archive)?;
    let dest_parent = absolute(dest_parent)?;
    let display = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (kind, _) =
        kind_of(&archive).ok_or_else(|| format!("“{display}” is not a supported archive"))?;
    if !fs::metadata(&archive)
        .map_err(|e| format!("“{display}”: {e}"))?
        .is_file()
    {
        return Err(format!("“{display}” is not a file"));
    }
    if !fs::metadata(&dest_parent).is_ok_and(|m| m.is_dir()) {
        return Err(format!("“{}” is not a folder", dest_parent.display()));
    }
    let split = split_set(&archive, chosen)?;
    // Looking for other parts can take long, and nothing holds an archive that isn't split.
    if let Some(chosen) = chosen.filter(|_| split.is_none()) {
        let now = fs::symlink_metadata(&archive).map_err(unreadable)?;
        if !chosen.same_object(&now) {
            return Err(CHANGED_MSG.into());
        }
    }
    let stem = match (&split, rar_part(&display)) {
        // (it is only called like a volume)
        (None, Some((before, number, _))) => format!("{before}{number}"),
        _ => archive_stem(&archive),
    };
    let no_program =
        |install| format!("No program to extract “{display}” was found (install {install})");
    let name = |archive: &Path| {
        let name = archive.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    let incomplete = |archive: &Path| format!("“{}” is not complete", name(archive));
    let damaged = |archive: &Path| format!("“{}” is damaged", name(archive));
    let failed = |e: io::Error| {
        // (only the functions in here say this)
        if e.kind() == ErrorKind::Interrupted {
            return CANCELED.into();
        }
        let why = super::ops::io_msg(&e);
        format!("“{display}” could not be extracted: {why}")
    };
    let is_volumes = matches!(split, Some(Split::Volumes(..)));
    // The programs that notice if something is missing, and what they find in there, whatever its name says.
    let choose = |file: Option<&File>| {
        let inside = file.map(|file| kind_inside(file, cancel)).transpose();
        let inside = inside.map_err(failed)?.flatten();
        let kind = inside.unwrap_or(kind);
        // (Filespace itself makes the file if it is only one)
        if !matches!(kind, Kind::Single(_)) && super::devices::is_on_device(&dest_parent) {
            return Err(format!(
                "“{display}” can't be extracted on this device. Extract it on the computer, and copy the folder"
            ));
        }
        let mut tools = tools.clone();
        // bsdtar and unzip read only one volume, and don't mention the others if it ends between two files. And
        // bsdtar doesn't mention that what is in a RAR archive is damaged.
        if inside == Some(Kind::Rar) || is_volumes {
            (tools.bsdtar, tools.unzip) = (None, None);
        }
        if kind == Kind::Rar {
            tools.unrar = tools.unrar.filter(|unrar| is_unrar(unrar));
        }
        let install = match kind {
            Kind::Rar => "unrar from RARLAB, or a 7-Zip that can read RAR",
            Kind::Disc(Image::OddLinks) => {
                return Err(format!(
                    "“{display}” can have links that bsdtar and 7-Zip don't find"
                ));
            }
            Kind::Disc(Image::Links | Image::UdfAndLinks) => "bsdtar/libarchive",
            Kind::Disc(Image::Udf) => "7-Zip",
            _ if is_volumes => "7-Zip",
            _ => "bsdtar/libarchive or 7-Zip",
        };
        let no_path = Path::new("");
        match extract_plans(&tools, kind, &archive, no_path, no_path, false).is_empty() {
            true => Err(no_program(install)),
            false => Ok((tools, kind)),
        }
    };
    let file = super::launch::open_regular_file(&archive).map_err(failed)?;
    let checked = file.metadata().map_err(failed)?;
    // (a piece can start with anything, also with an archive that is in this one)
    let is_piece = matches!(split, Some(Split::Pieces(..)));
    let (tools, kind) = choose((!is_piece).then_some(&file))?;
    let extract = |mut tools: Tools, kind, archive: &Path, files: &[File], private: bool| {
        let file = files.first().unwrap_or(&file);
        // (the volumes; pieces are joined to a copy)
        let mut open = Vec::new();
        for file in files.iter().filter(|_| is_volumes) {
            open.push((file, file.metadata().map_err(failed)?));
        }
        let (mut files_inside, mut has_same) = (0, false);
        // Only the list at the end of a zip has all of its files, and says which ones are links or programs.
        if kind == Kind::Zip && !is_volumes {
            let is_zip =
                split.is_some() || kind_inside(file, cancel).map_err(failed)? == Some(kind);
            let find_all = || find_all_of_zip(file, cancel).map_err(failed);
            match zip_end(file).map_err(failed)? {
                None if is_zip => return Err(incomplete(archive)),
                // (if it is cut behind a zip that is in it, it ends like that one)
                Some(ZipEnd { disk: 0, front, .. })
                    if find_before(file, front, is_zip_file, cancel)
                        .map_err(failed)?
                        .is_some() =>
                {
                    return Err(incomplete(archive));
                }
                None => {}
                Some(_) => {
                    let ([bsdtar, unzip, sevenz], count, same) = find_all()?;
                    (files_inside, has_same) = (count, same);
                    // (7-Zip only gets a zip if there is no bsdtar, see below)
                    tools.sevenz = tools.sevenz.filter(|_| sevenz && tools.bsdtar.is_none());
                    tools.bsdtar = tools.bsdtar.filter(|_| bsdtar);
                    tools.unzip = tools.unzip.filter(|_| unzip);
                    if let (None, None, None) = (&tools.bsdtar, &tools.unzip, &tools.sevenz) {
                        return Err(match (bsdtar, unzip) {
                            (true, _) => no_program("bsdtar/libarchive"),
                            (_, true) => no_program("unzip"),
                            _ => damaged(archive),
                        });
                    }
                }
            }
        }
        let compressed = compression(file).map_err(failed)?;
        // With some of the last parts missing, the programs only see fewer files. And GNU tar doesn't mention that one is
        // cut in the middle of what is in front of a file.
        // (it can also be called ".tar.gz")
        let is_tar = kind == Kind::Tar(Comp::None)
            || matches!(kind, Kind::Tar(_)) && is_tar_header(&start_of(file).map_err(failed)?);
        if is_tar && compressed.is_none() {
            let look = look_at_tar(file, split.is_some(), cancel).map_err(failed)?;
            if look.is_cut {
                return Err(incomplete(archive));
            }
            files_inside = look.files;
        }
        // The checksum of a compressed tar is behind the end of the tar. The programs that extract one stop there, and
        // only see that something is wrong if it isn't far away. bsdtar never compares the checksum of gzip.
        if let Some((name, comp)) = compressed.filter(|_| !matches!(kind, Kind::Single(_))) {
            let program = comp_tool(&tools, comp).ok_or_else(|| no_program(name))?;
            let mut args = vec![s("-d"), s("-c")];
            if comp == Comp::Zst {
                args.push(s("-q"));
            }
            let test = Plan::new(program, &args).stdin(&inside(file));
            // (It can consist of several, one behind the other. Then each of them is fine if the last ones are missing.)
            let is_split = split.is_some();
            let (tested, look) = std::thread::scope(|scope| {
                let (out, to) = io::pipe().map_err(failed)?;
                let look = scope.spawn(move || {
                    let mut out = io::BufReader::with_capacity(64 << 10, out);
                    let look = look_at_tar_stream(&mut out, is_split, cancel);
                    io::copy(&mut out, &mut io::sink()).and(look)
                });
                // (closed here again, or the other end would never see the end)
                let tested = run_with(&test, Some(&File::from(OwnedFd::from(to))), cancel);
                let cut = TarLook {
                    is_cut: true,
                    files: 0,
                };
                Ok::<_, String>((tested, look.join().unwrap_or(Ok(cut))))
            })?;
            tested.map_err(|e| match e {
                ToolErr::Canceled => CANCELED.into(),
                ToolErr::NotRun(e) => e,
                // (none of them unpacks one of zstd that needs more than 128 MB)
                ToolErr::Unsupported(e) | ToolErr::Failed(e) if e.contains(TOO_MUCH) => {
                    format!("“{display}” could not be extracted: {e}")
                }
                ToolErr::Unsupported(e) | ToolErr::Failed(e) => {
                    let or = match e.contains(BEHIND) {
                        true => ", or something else is behind it",
                        false => "",
                    };
                    format!("“{display}” is damaged{or} ({e})")
                }
            })?;
            let look = look.map_err(failed)?;
            if look.is_cut {
                return Err(incomplete(archive));
            }
            files_inside = look.files;
        }
        // What the programs open by its name, and how it was when it was looked at.
        let mut by_name = vec![(archive.to_path_buf(), checked.clone())];
        if kind == Kind::Rar {
            // The programs don't always notice this.
            let is_whole = |path: &Path, rar: &File| match rar_fault(rar, cancel).map_err(failed)? {
                Ok(next) => Ok(next),
                Err(RarFault::Cut) => Err(incomplete(path)),
                Err(RarFault::Damaged) => Err(damaged(path)),
            };
            for rar in files {
                is_whole(archive, rar)?;
            }
            // The names of other volumes than those don't tell that there are more, but the programs look for them.
            // (there can be more of them than files that can be open)
            let mut volume = None;
            while files.is_empty() {
                let (path, _) = &by_name[by_name.len() - 1];
                let next = match is_whole(path, volume.as_ref().unwrap_or(file))? {
                    Next::None => break,
                    next => next_volume(path, next).map_err(failed)?,
                };
                let (path, rar) = next.ok_or_else(|| incomplete(path))?;
                by_name.push((path, rar.metadata().map_err(failed)?));
                volume = Some(rar);
            }
        }
        // `at` is the name of the folder, which is `made` and held open.
        let extract_into = |tools: &Tools, at: &Path, folder: &File, made| {
            // Someone else who may write to `dest_parent` could give its name to a link, so the
            // programs and the result only go through the open folder.
            let out = inside(folder);
            // Whatever the reason is, for example two names that this drive takes for the same.
            let has_all = |all| match all {
                0 => Ok(()),
                all => match files_in(&out, all, cancel) {
                    Ok((count, _)) if count < all => Err(format!(
                        "“{display}” could not be extracted: only {count} of its {all} files came out"
                    )),
                    _ if cancel.load(Ordering::Relaxed) => Err(CANCELED.into()),
                    count => count.map(|_| ()).map_err(failed),
                },
            };
            // For the next program. What is left of the last one would count for that, so then it doesn't run.
            // (everything in this hidden folder is Filespace's own, whoever has put it there)
            let clear = || {
                let _ = super::ops_ident::clear_own_tree(at, made, &|_, _| true);
                files_in(&out, 1, cancel).is_ok_and(|(files, _)| files == 0)
            };
            let run = |kind, all| {
                let mut plans =
                    extract_plans(tools, kind, archive, &out, &out.join(&stem), has_same);
                let mut cannot = None;
                plans.retain_mut(|plan| {
                    plan.files = files.iter().map(AsRawFd::as_raw_fd).collect();
                    // (the parts of a split one are alone in their folder)
                    let input = match files {
                        [] => plan.open_input(archive, file, compressed.map(|(_, comp)| comp)),
                        _ => Ok(()),
                    };
                    input.map_err(|e| cannot = Some(e)).is_ok()
                });
                if plans.is_empty()
                    && let Some(e) = cannot
                {
                    return Err(failed(e));
                }
                run_plans(&plans, cancel, clear, || has_all(all), false)
            };
            // (In UDF, there can be more files than in ISO 9660.)
            let listed = match kind {
                Kind::Disc(image) => iso_files(file, image, cancel).map_err(failed)?,
                _ => Listed {
                    files: files_inside,
                    ..Default::default()
                },
            };
            if listed.is_damaged {
                return Err(damaged(archive));
            }
            if listed.has_layer {
                let why =
                    "the disc has two layers, and only the files of the first one would come out";
                return Err(format!("“{display}” could not be extracted: {why}"));
            }
            let has_more = listed.has_more;
            if has_more && matches!(kind, Kind::Disc(Image::Iso | Image::Links)) {
                let why = "it doesn't have the size of a file of more than 4 GB";
                return Err(format!("“{display}” could not be extracted: {why}"));
            }
            let udf = match kind {
                Kind::Disc(Image::Udf) => udf_files(file).map_err(failed)?,
                _ => None,
            };
            let check = WriteCheck::start(&out).map_err(failed)?;
            match run(kind, listed.files.max(udf.unwrap_or(0))) {
                // 7-Zip can't read the UDF of games for the PlayStation 2. But ISO 9660 has all of their files, too. (Not so
                // on other discs that it can't read: if there are links in UDF, they can be files in ISO 9660.)
                Err(e) if udf.is_some() && !cancel.load(Ordering::Relaxed) => {
                    let iso = iso_files(file, Image::Iso, cancel).map_err(failed)?;
                    let is_all = udf == Some(iso.files) && !iso.is_damaged && !iso.has_more;
                    if !is_all
                        || !is_playstation(file).map_err(failed)?
                        || !has_only_files(file, iso.files, cancel).map_err(failed)?
                        || !clear()
                    {
                        return Err(e);
                    }
                    run(Kind::Disc(Image::Iso), iso.files)?;
                }
                extracted => {
                    extracted?;
                }
            }
            if has_more && kind == Kind::Disc(Image::UdfAndLinks) {
                let count = || files_in(&out, usize::MAX, cancel).map_err(failed);
                let (files, has_links) = count()?;
                if has_links {
                    let why = "bsdtar can't read all files in it, and 7-Zip no links";
                    return Err(format!("“{display}” could not be extracted: {why}"));
                }
                if tools.sevenz.is_none() {
                    return Err(no_program("7-Zip"));
                }
                if !clear() {
                    let why = "what bsdtar has extracted can't be deleted";
                    return Err(format!("“{display}” could not be extracted: {why}"));
                }
                let udf = udf_files(file).map_err(failed)?;
                run(Kind::Disc(Image::Udf), files.max(udf.unwrap_or(0)))?;
            }
            let changed = |name| Err(format!("“{name}” changed while it was being extracted"));
            if files.is_empty() {
                // (the numbers of files that aren't open can change by themselves)
                let drive = Drive::of(archive.parent().unwrap_or(archive));
                let is_other = |was: &fs::Metadata, now: io::Result<fs::Metadata>| match now {
                    // (all of it has been read)
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
                    now => now.map(|now| !drive.is_same(was, &now)).map_err(failed),
                };
                for (path, was) in &by_name {
                    if is_other(was, fs::metadata(path))? {
                        return changed(name(path));
                    }
                }
                if !Ident::of(&checked).unchanged(&file.metadata().map_err(failed)?) {
                    return changed(name(archive));
                }
            }
            for (file, was) in &open {
                if !Ident::of(was).unchanged(&file.metadata().map_err(failed)?) {
                    return changed(name(archive));
                }
            }
            // (`out` may be read-only by now)
            let beside = at.parent().unwrap_or(&dest_parent);
            check.finish(&[beside, &out]).map_err(failed)?;
            if private {
                // (if root runs it, a program also gives the folder the owner that the archive says)
                if folder.metadata().map_err(failed)?.uid() != me() {
                    std::os::unix::fs::chown(&out, Some(me()), None).map_err(failed)?;
                }
                fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).map_err(failed)?;
                if !only_for_user(folder) {
                    return Err(NOT_PRIVATE.into());
                }
            }
            place_extracted(&out, at, made, &dest_parent, &stem, private)
        };
        let made_dir = |p: &Path| super::ops_ident::made_dir(p).map_err(failed);
        // (not called like the archive: this drive may take fewer names than the one that it is on)
        let tmp = make_temp_dir(&dest_parent, "extract", 0o700)?;
        let (folder, made) = made_dir(&tmp)?;
        // (then it could also replace a file to which somebody else has added a link in there)
        if has_same && !only_changed_by_user(&folder) {
            tools.unzip = None;
        }
        let has_none = kind == Kind::Zip
            && [&tools.bsdtar, &tools.unzip, &tools.sevenz]
                .into_iter()
                .all(Option::is_none);
        let result = if private && !only_for_user(&folder) {
            Err(NOT_PRIVATE.into())
        } else if has_none {
            Err(format!(
                "“{display}” has two files with the same name, and others may write to this drive. \
                 Extract it on another one, or install bsdtar/libarchive"
            ))
        } else {
            // Nobody else may add a link in there that a program follows. An archive can change the permissions of
            // the folder that it is extracted into, so that is another one in there.
            let mode = if private { 0o700 } else { 0o777 };
            make_temp_dir(&inside(&folder), "extract", mode).and_then(|at| {
                let (inner, made) = made_dir(&at)?;
                let placed = extract_into(&tools, &at, &inner, made)?;
                let _ = fs::remove_dir(&tmp);
                Ok(placed)
            })
        };
        if result.is_err() {
            remove_temp_dir(&tmp, made, &|_, _| true);
        }
        result
    };
    let Some(split) = &split else {
        return extract(tools, kind, &archive, &[], false);
    };
    let whole = split.whole(&dest_parent, cancel)?;
    // (any piece can have been chosen, and most of them don't tell)
    let (tools, kind) = choose(whole.files.first())?;
    let result = extract(tools, kind, &whole.file, &whole.files, whole.private);
    // (that the last part is missing can't be seen from the names)
    result.map_err(|e| match e.as_str() {
        CANCELED | NOT_PRIVATE => e,
        _ => format!(
            "{}. The last part found is “{}”; are there more?",
            e.replace(&format!("{}/", whole.folder.display()), ""),
            split.last()
        ),
    })
}

/// Create `dest` (made unique if it exists) as a `format` archive of `sources`, which must all
/// be in the same folder. Returns the path actually written.
pub fn compress(
    sources: &[PathBuf],
    dest: &Path,
    format: ArchiveFormat,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    compress_with(available_tools(), sources, dest, format, cancel)
}

fn compress_with(
    tools: &Tools,
    sources: &[PathBuf],
    dest: &Path,
    format: ArchiveFormat,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    if sources.is_empty() {
        return Err("Nothing to compress".into());
    }
    let dest = absolute(dest)?;
    let (Some(dest_dir), Some(dest_name)) = (dest.parent(), dest.file_name()) else {
        return Err(format!("Invalid archive name “{}”", dest.display()));
    };
    if !fs::metadata(dest_dir).is_ok_and(|m| m.is_dir()) {
        return Err(format!("“{}” is not a folder", dest_dir.display()));
    }
    let mut parent: Option<PathBuf> = None;
    let mut names = Vec::with_capacity(sources.len());
    for s in sources {
        let s = absolute(s)?;
        let (Some(p), Some(n)) = (s.parent(), s.file_name()) else {
            return Err(format!("Cannot compress “{}”", s.display()));
        };
        if fs::symlink_metadata(&s).is_err() {
            return Err(format!("“{}” does not exist", n.to_string_lossy()));
        }
        match &parent {
            None => parent = Some(p.to_path_buf()),
            Some(q) if q == p => {}
            Some(_) => return Err("All items to compress must be in the same folder".into()),
        }
        names.push(as_argument(n));
    }
    let parent = parent.unwrap();
    if !tools.can_compress(format) {
        return Err(format!(
            "No program to create {} archives was found",
            format.extension()
        ));
    }
    let (mut items, mut special) = (Vec::new(), Vec::new());
    for source in sources {
        let found = look_at_all(source, cancel)?;
        items.extend(found.0);
        special.extend(found.1);
    }
    let is_odd = |name: &[u8]| std::str::from_utf8(name).is_err();
    let has_odd =
        items.iter().any(|name| is_odd(name)) || special.iter().any(|name| is_odd(name.as_bytes()));
    let mut safe = tools.clone();
    if has_odd {
        if format == ArchiveFormat::SevenZ {
            // bsdtar gives two of them the same name in a .7z, so one would be lost when that is extracted.
            safe.bsdtar = None;
        }
        if !special.is_empty() {
            // 7-Zip 16 reads such names in ways of its own. Two of them can be the same for it then, so that it would
            // leave out a file with a pipe, or it doesn't know the pipe that it was told and waits for it.
            safe.sevenz = None;
        }
        if !safe.can_compress(format) {
            return Err(match special.first() {
                Some(first) => format!(
                    "“{}” is a pipe, a socket or a device, and 7-Zip can't leave it out safely here, because some \
                     names aren't UTF-8. Remove it, or make a .tar.gz archive.",
                    first.to_string_lossy()
                ),
                None => NOT_IN_7Z.into(),
            });
        }
    }
    let tools = &safe;
    let items = Rc::new(items);
    // The archive is made in a folder of its own, which on most drives only the user can change, because 7-Zip
    // opens it by its name. Where the user can't make or use such a folder, the archive has the hidden name.
    let made = make_temp_dir(dest_dir, dest_name, 0o700);
    let own = made.clone().and_then(|tmp| {
        let unusable =
            |e: io::Error| format!("Cannot use a new folder in “{}”: {e}", dest_dir.display());
        let own = super::ops_ident::made_dir(&tmp).map_err(unusable)?;
        // (what the folder around it says about new ones can close it to the user, too)
        let (at, is_usable) = (inside(&own.0), super::trash::writable);
        // (whether new files get its group)
        let has_group = || own.0.metadata().map(|m| m.mode() & 0o2000);
        let mut is_right = is_usable(&at);
        if !is_right && let Ok(group) = has_group() {
            let _ = fs::set_permissions(&at, fs::Permissions::from_mode(0o700 | group));
            is_right = is_usable(&at) && has_group().is_ok_and(|now| now == group);
        }
        if !is_right {
            let _ = fs::remove_dir(&tmp);
            return Err(unusable(ErrorKind::PermissionDenied.into()));
        }
        Ok(own)
    });
    let tmp = made.unwrap_or_else(|_| temp_name(dest_dir, dest_name.as_ref()));
    let archive = own.as_ref().map_or(tmp.clone(), |(folder, _)| {
        inside(folder).join(format!("archive{}", format.extension()))
    });
    let mut plans = compress_plans(tools, format, &archive, &names, &special);
    plans.retain_mut(|plan| {
        plan.cwd = Some(parent.clone());
        plan.items = items.clone();
        let is_open = plan.open_output(&archive);
        if let (false, Ok((folder, _))) = (is_open, &own) {
            plan.files = vec![folder.as_raw_fd()];
        }
        is_open || own.is_ok()
    });
    for (i, plan) in plans.iter_mut().enumerate() {
        plan.check = match plan.tool().as_str() {
            "zip" => Check::Names,
            _ if i > 0 => Check::AreThere,
            _ => Check::Nothing,
        };
    }
    if plans.is_empty()
        && let Err(e) = &own
    {
        return Err(format!(
            "{e}. 7-Zip needs one; choose another format or folder."
        ));
    }
    // On a drive without permissions, others can put something into that folder, too. All that 7-Zip makes there are
    // files with the name of the archive, or with that and “.tmp”. The other programs make nothing by themselves, and
    // `run_tool` removes their output, if it is still that one. A finished archive only goes below, where that is
    // checked.
    let (running, is_finished) = (std::cell::Cell::new(0), std::cell::Cell::new(false));
    let is_ours = |p: &Path, now: &fs::Metadata| {
        let plan = &plans[running.get()];
        let by_itself = plan.stdout.is_none() && plan.started.get();
        let name = archive.file_name().unwrap_or_default().as_bytes();
        let more = p.as_os_str().as_bytes().strip_prefix(name);
        let is_named = more.is_some_and(|more| match more.is_empty() {
            true => !is_finished.get(),
            false => more.starts_with(b".tmp"),
        });
        by_itself && now.is_file() && is_named
    };
    let clear = || {
        let Ok((folder, made)) = &own else {
            return true;
        };
        let _ = super::ops_ident::clear_own_tree(&tmp, *made, &is_ours);
        // (7-Zip would change an archive that is there)
        let is_empty = fs::read_dir(inside(folder)).is_ok_and(|mut items| items.next().is_none());
        // (or no other program runs)
        running.set(running.get() + usize::from(is_empty));
        is_empty
    };
    // (If a program has left something out, that can be gone by now, and the next one wouldn't miss it.)
    let can_go_on = || {
        let (mut items, mut look) = (items.iter(), LastLook::default());
        let is_canceled = || cancel.load(Ordering::Relaxed);
        clear() && !items.any(|item| !is_canceled() && is_gone(&mut look, &parent, item))
    };
    let failed = |e: io::Error| {
        let why = super::ops::io_msg(&e);
        format!("“{}” could not be made: {why}", dest_name.to_string_lossy())
    };
    let folder = archive.parent().unwrap_or(dest_dir);
    let check = WriteCheck::start(folder).map_err(failed);
    // a failed attempt only ever wrote what is ours: any failure may try the next tool
    let result = check.and_then(|check| {
        let made = run_plans(&plans, cancel, can_go_on, || Ok(()), true)?;
        is_finished.set(true);
        let taken = || {
            let name = dest_name.to_string_lossy();
            format!("{name}: {}", super::ops_ident::TAKEN)
        };
        // (7-Zip has made it by itself)
        let made = made.or_else(|| file_at(&archive)).ok_or_else(taken)?;
        let whole = check.finish(&[folder]).map_err(failed);
        let placed = whole.and_then(|()| place_unique(&archive, dest_dir, dest_name, false));
        // (on sshfs, nothing tells whether it still is that one)
        if placed.is_err() && !is_on_sshfs(&archive) && is_still(&archive, made) {
            let _ = fs::remove_file(&archive);
        }
        let placed = placed?;
        // Until now, someone else who may write to the folder can have put something else in its place. (With FUSE,
        // a file can have a number for each of its names.)
        let now = super::ops_ident::look_anew(&placed).map_err(failed)?;
        let is_made = (now.dev(), now.ino()) == made || super::ops_ident::is_fuse(&placed);
        if now.is_file() && is_made {
            return Ok(placed);
        }
        // What is theirs stays there. But a link doesn't get the name: it could lead to a file that only the user can
        // read.
        if now.is_symlink() && rename_noreplace(&placed, &archive).is_ok() {
            let _ = fs::remove_file(&archive);
        }
        Err(taken())
    });
    if let Ok((_, made)) = &own {
        remove_temp_dir(&tmp, *made, &is_ours);
    }
    let left = fs::symlink_metadata(&tmp).is_ok();
    // (errors are about the name that was asked for)
    let name = archive.file_name().unwrap_or(dest_name).to_string_lossy();
    result.map_err(|e| {
        let e = match e.strip_prefix(&*name) {
            Some(why) => format!("{}{why}", dest_name.to_string_lossy()),
            None => e,
        };
        match left && e != CANCELED {
            true => {
                let hidden = tmp.file_name().unwrap_or_default().to_string_lossy();
                let place = own
                    .as_ref()
                    .map_or("under the hidden name", |_| "in the hidden folder");
                format!("{e}. Something is left {place} “{hidden}”")
            }
            false => e,
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Archive kinds

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comp {
    None,
    Gz,
    Xz,
    Bz2,
    Zst,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Tar(Comp),
    Zip,
    SevenZ,
    Rar,
    Iso,
    /// An image of a disc, whatever it is called.
    Disc(Image),
    /// A single compressed file (not a tar).
    Single(Comp),
}

const SUFFIXES: &[(&str, Kind)] = &[
    (".tar.gz", Kind::Tar(Comp::Gz)),
    (".tar.xz", Kind::Tar(Comp::Xz)),
    (".tar.bz2", Kind::Tar(Comp::Bz2)),
    (".tar.zst", Kind::Tar(Comp::Zst)),
    (".tgz", Kind::Tar(Comp::Gz)),
    (".txz", Kind::Tar(Comp::Xz)),
    (".tbz2", Kind::Tar(Comp::Bz2)),
    (".tbz", Kind::Tar(Comp::Bz2)),
    (".tzst", Kind::Tar(Comp::Zst)),
    (".tar", Kind::Tar(Comp::None)),
    (".zip", Kind::Zip),
    (".7z", Kind::SevenZ),
    (".rar", Kind::Rar),
    (".iso", Kind::Iso),
    (".gz", Kind::Single(Comp::Gz)),
    (".xz", Kind::Single(Comp::Xz)),
    (".bz2", Kind::Single(Comp::Bz2)),
    (".zst", Kind::Single(Comp::Zst)),
];

/// Archive kind and the byte length of the matched suffix (with the number of a part).
fn kind_of(path: &Path) -> Option<(Kind, usize)> {
    let name = path.file_name()?;
    if let Some(n) = name.to_str() {
        if let Some((whole, _)) = numbered_part(n) {
            return kind_of_name(whole).map(|(k, len)| (k, len + n.len() - whole.len()));
        }
        if let Some((before, ..)) = rar_part(n) {
            return Some((Kind::Rar, n.len() - before.len() + PART.len()));
        }
    }
    kind_of_name(&name.to_string_lossy())
}

fn kind_of_name(name: &str) -> Option<(Kind, usize)> {
    let name = name.to_ascii_lowercase();
    SUFFIXES
        .iter()
        .find(|(s, _)| name.len() > s.len() && name.ends_with(s))
        .map(|&(s, k)| (k, s.len()))
}

// ---------------------------------------------------------------------------------------------
// Split archives

/// "photos.zip.002" → ("photos.zip", 2): a piece of an archive that was simply cut up, as 7-Zip,
/// HJSplit and `split` do.
pub fn numbered_part(name: &str) -> Option<(&str, u32)> {
    let (whole, digits) = name.rsplit_once('.')?;
    let n = digits.parse().ok()?;
    (format!("{n:03}") == digits && kind_of_name(whole).is_some()).then_some((whole, n))
}

/// "photos.part02.rar" → ("photos.part", "02", ".rar"): a volume written by RAR.
fn rar_part(name: &str) -> Option<(&str, &str, &str)> {
    let lower = name.to_ascii_lowercase();
    let (before, digits) = lower.strip_suffix(".rar")?.rsplit_once(PART)?;
    let number = digits.bytes().all(|b| b.is_ascii_digit()) && digits.bytes().any(|b| b != b'0');
    let (before, rest) = name.split_at(before.len() + PART.len());
    let (digits, after) = rest.split_at(digits.len());
    (number && before.len() > PART.len()).then_some((before, digits, after))
}
const PART: &str = ".part";

/// How many digits the numbers of a set have at least, if this one tells: "12" can be from the one
/// with "1" and from the one with "01".
fn least_digits(number: &str) -> Option<usize> {
    (number.len() == 1 || number.starts_with('0')).then_some(number.len())
}

/// Whether this is an archive by itself that is only called like a volume.
fn is_single(rar: &Path) -> bool {
    let file = super::launch::open_regular_file(rar);
    file.is_ok_and(|file| is_volume(&file, 0) == Some(false))
}

/// The first bytes of this file, or zeros if it is shorter.
fn start_of<const N: usize>(file: &File) -> io::Result<[u8; N]> {
    let mut start = [0; N];
    match file.read_exact_at(&mut start, 0) {
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok([0; N]),
        read => read.map(|()| start),
    }
}

/// Whether a tar starts like this: with its first file, whose name can look like anything else. Not all of them have a
/// mark, but the header has a checksum.
fn is_tar_header(header: &[u8; 512]) -> bool {
    let sum = |bytes: &[u8]| bytes.iter().map(|b| u64::from(*b)).sum::<u64>();
    let expected = sum(header) - sum(&header[148..156]) + 8 * u64::from(b' ');
    octal(&header[148..156]) == Some(expected)
}

/// A number in a tar.
fn octal(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let text = text.trim_matches([' ', '\0']);
    u64::from_str_radix(if text.is_empty() { "0" } else { text }, 8).ok()
}

/// Whether this is one of the kinds that not every program can have, whatever it is called.
fn kind_inside(file: &File, cancel: &AtomicBool) -> io::Result<Option<Kind>> {
    if is_tar_header(&start_of(file)?) {
        return Ok(None);
    }
    let start: [u8; 8] = start_of(file)?;
    let is_one_of = |marks: &[&[u8]]| marks.iter().any(|mark| start.starts_with(mark));
    if is_one_of(&[b"Rar!\x1a\x07\0", b"Rar!\x1a\x07\x01\0"]) {
        return Ok(Some(Kind::Rar));
    }
    // (Volumes start with one of the other two, which stays there if somebody puts them together.)
    if is_one_of(&[b"PK\x03\x04", b"PK\x07\x08PK\x03\x04", b"PK00PK\x03\x04"]) {
        return Ok(Some(Kind::Zip));
    }
    // (what is compressed can look like an image at the place where that says what it is)
    if start.starts_with(b"7z\xbc\xaf\x27\x1c") || compression(file)?.is_some() {
        return Ok(None);
    }
    if let Some(image) = disc_image(file)? {
        return Ok(Some(Kind::Disc(image)));
    }
    // A program can extract what is behind it.
    match is_one_of(&[b"MZ", b"\x7fELF"]) {
        true => kind_in_program(file, cancel),
        false => Ok(None),
    }
}

/// What an image of a disc has, as not every program reads all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Image {
    /// ISO 9660, the file system of the first CDs. It can also have the names of Windows (Joliet).
    Iso,
    /// ISO 9660 with the names and links of Unix (Rock Ridge). 7-Zip makes empty files of the links if there is Joliet,
    /// too, and older versions (Ubuntu 22.04 has one) always do.
    Links,
    /// The same, but the links are behind something else (CD-XA). There, bsdtar makes empty files of them, too.
    OddLinks,
    /// UDF, as in the images of Windows and of DVDs. bsdtar doesn't read it, and doesn't say so: what it finds can be
    /// a note, or a file of more than 4 GB without its end.
    Udf,
    /// UDF and Rock Ridge. Of the links in UDF, 7-Zip makes empty files, or it refuses the image.
    UdfAndLinks,
}

const SECTOR: usize = 2048;

/// Sector `n` of the image of a disc, if it goes that far.
fn sector(image: &File, n: u32) -> io::Result<Option<[u8; SECTOR]>> {
    let mut sector = [0; SECTOR];
    match image.read_exact_at(&mut sector, u64::from(n) * SECTOR as u64) {
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(None),
        read => read.map(|()| Some(sector)),
    }
}

/// The lists of files that an image has.
#[derive(Default)]
struct Lists {
    /// The sector that says where to find the files of ISO 9660.
    iso: Option<[u8; SECTOR]>,
    /// The same for the names of Windows (Joliet).
    joliet: Option<[u8; SECTOR]>,
    /// Whether anything in there says that it is ISO 9660.
    is_iso: bool,
    has_udf: bool,
}

fn lists_of(image: &File) -> io::Result<Lists> {
    let mut lists = Lists::default();
    // After 16 sectors for other things, each one says what it is for.
    for n in 16..256 {
        let Some(sector) = sector(image, n)? else {
            break;
        };
        lists.is_iso |= &sector[1..6] == b"CD001";
        match (sector[0], &sector[1..6]) {
            (1, b"CD001") if lists.iso.is_none() => lists.iso = Some(sector),
            (2, b"CD001") if lists.joliet.is_none() && is_joliet(&sector) => {
                lists.joliet = Some(sector);
            }
            (_, b"CD001") => {}
            (0, b"NSR02" | b"NSR03") if sector[6] == 1 => lists.has_udf = true,
            (0, b"BEA01" | b"BOOT2" | b"CDW02" | b"TEA01") => {}
            // (only this one can be damaged)
            _ if n == 16 => {}
            _ => break,
        }
    }
    // One of the marks above can be damaged. 7-Zip doesn't need them.
    lists.has_udf |= start_of_udf(image)?.is_some();
    Ok(lists)
}

/// UDF starts in this sector, which has a checksum.
fn start_of_udf(image: &File) -> io::Result<Option<[u8; SECTOR]>> {
    let start = sector(image, 256)?;
    Ok(start.filter(|start| has_tag(start, 2) && number(&start[12..]) == 256))
}

/// Whether this sector of UDF says that it is one of these. (That has a checksum.)
fn has_tag(sector: &[u8; SECTOR], kind: u16) -> bool {
    let (tag, sum) = (&sector[..16], sector[4]);
    let expected = tag.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte));
    tag.starts_with(&kind.to_le_bytes()) && expected.wrapping_sub(sum) == sum
}

fn is_joliet(sector: &[u8; SECTOR]) -> bool {
    [b"%/@", b"%/C", b"%/E"].contains(&sector[88..].first_chunk().unwrap_or(&[0; 3]))
}

/// The number in the first 32 bits.
fn number(bytes: &[u8]) -> u32 {
    bytes
        .first_chunk()
        .map_or(0, |bytes| u32::from_le_bytes(*bytes))
}

/// `None`: this isn't an image of a disc.
fn disc_image(file: &File) -> io::Result<Option<Image>> {
    let lists = lists_of(file)?;
    let [start, joliet] = [lists.iso, lists.joliet].map(|list| Some(number(&list?[158..])));
    let top = start.map(|start| sector(file, start));
    let Some(top) = top.transpose()?.flatten() else {
        return Ok(match lists.has_udf {
            true => Some(Image::Udf),
            false => lists.is_iso.then_some(Image::Iso),
        });
    };
    // The first entry of the top folder says whether there is Rock Ridge. bsdtar only looks right behind its name.
    let mark = LINKS;
    let has_links = fields_of(&top).starts_with(mark);
    // (And it reads Joliet if that comes first. There are no links in that.)
    let is_behind = joliet.is_some() && joliet < start;
    if is_behind && has_links || !has_links && top.windows(mark.len()).any(|field| field == mark) {
        return Ok(Some(Image::OddLinks));
    }
    Ok(Some(match (lists.has_udf, has_links) {
        (true, true) => Image::UdfAndLinks,
        (true, false) => Image::Udf,
        (false, true) => Image::Links,
        (false, false) => Image::Iso,
    }))
}

/// How Rock Ridge begins.
const LINKS: &[u8] = b"SP\x07\x01\xbe\xef";

/// What is behind the name of an entry. (That has an even length with the byte before it.)
fn fields_of(entry: &[u8]) -> &[u8] {
    let name = entry.get(32).map_or(0, |len| usize::from(*len));
    entry.get(34 + (name & !1)..).unwrap_or_default()
}

/// What is there twice in an image, or has to fit together, and whether it does.
#[derive(Default)]
struct Checks {
    good: usize,
    bad: usize,
}

impl Checks {
    fn add(&mut self, is_good: bool) {
        match is_good {
            true => self.good += 1,
            false => self.bad += 1,
        }
    }

    /// A number that is there a second time, with its bytes the other way round.
    fn number(&mut self, bytes: &[u8]) -> u32 {
        // (zeros don't tell whether a program writes both of them)
        if bytes[..8] != [0; 8] {
            self.add(is_twice(bytes));
        }
        number(bytes)
    }

    /// (Some programs always write the second one of two numbers wrong, for example.)
    fn is_damaged(&self) -> bool {
        self.bad > 0 && self.bad < self.good
    }
}

/// Whether the file that starts in sector `n` is a whole signature or key of PGP. openSUSE has put them in the place of larger
/// files, and has only changed the first number of the size. The second one still has all sectors of what was there.
fn is_signature(image: &File, n: u32, sizes: &[u8]) -> io::Result<bool> {
    let (size, before) = (number(sizes), number(&sizes[4..]).swap_bytes());
    // (one wrong bit isn't a new number)
    let is_new = size < before && (size ^ before).count_ones() > 1;
    if !is_new || !before.is_multiple_of(SECTOR as u32) {
        return Ok(false);
    }
    let start = sector(image, n)?;
    let text = start.as_ref().and_then(|start| start.get(..size as usize));
    Ok(text.is_some_and(|text| {
        let mut words = text.windows(13);
        text.starts_with(b"-----BEGIN PGP ")
            && words.any(|word| word == b"-----END PGP ")
            && text.ends_with(b"-----\n")
    }))
}

fn is_twice(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && number(bytes) == number(&bytes[4..]).swap_bytes()
}

/// Whether the entry of a file or folder is somewhere in there. (Each one says that it is on the first disc, and one
/// that is empty can be nowhere on that.)
fn has_entry(bytes: &[u8]) -> bool {
    bytes.windows(34).any(|entry| {
        let is_somewhere = number(&entry[2..]) > 0 || entry[28..32] == [1, 0, 0, 1];
        is_somewhere && is_twice(&entry[2..]) && is_twice(&entry[10..])
    })
}

/// Whether Nero has hidden a file of its own in this entry: behind the name of the second one of a folder, up to the end.
/// (Its name can have two bytes for each character.)
fn hides_file(entry: &[u8]) -> bool {
    let names: [&[u8]; 2] = [
        b"\x0e!!MSFFC5.NRI;1\0",
        b"\x1c\0!\0!\0M\0S\0F\0F\0C\x005\0.\0N\0R\0I\0;\x001\0",
    ];
    entry[32..34] == [1, 1]
        && (fields_of(entry).get(32..)).is_some_and(|name| names.contains(&name))
}

/// What the list of files in an image says.
#[derive(Debug, Default, PartialEq)]
struct Listed {
    files: usize,
    /// More is on the disc. The size of a file has only 32 bits in ISO 9660, so a larger one is in several parts. But
    /// genisoimage can also leave out the other bits, and then 4 GB belong to no file.
    has_more: bool,
    /// A second layer has a list of its own, as on large discs for the PlayStation 2. No program looks for that.
    has_layer: bool,
    is_damaged: bool,
}

/// What ISO 9660 has, or Joliet if the programs read that.
fn iso_files(image: &File, kind: Image, cancel: &AtomicBool) -> io::Result<Listed> {
    let lists = lists_of(image)?;
    let Some(iso) = lists.iso else {
        return Ok(Listed {
            is_damaged: lists.is_iso,
            ..Default::default()
        });
    };
    let joliet = lists.joliet.filter(|_| kind == Image::Iso);
    let list = joliet.unwrap_or(iso);
    let has_links = matches!(kind, Image::Links | Image::UdfAndLinks);
    let sectors = |size: u32| size.div_ceil(SECTOR as u32);
    // (Each kind on its own: the places, the sizes, and what Rock Ridge has.)
    let [mut starts, mut sizes, mut fields] = <[Checks; 3]>::default();
    let (mut is_damaged, mut is_blank) = (false, false);
    if !has_links {
        // If its top folder isn't there, or one of these is wrong, all links and names of Rock Ridge would be missing.
        let top = sector(image, starts.number(&iso[158..]))?;
        is_damaged |= top.is_none_or(|top| {
            let same = fields_of(&top).iter().zip(LINKS).filter(|(a, b)| a == b);
            // (or its beginning is gone, but not the permissions of the files)
            let mut fields = top.windows(4);
            let has_rest = fields.any(|field| field == b"PX\x24\x01" || field == b"PX\x2c\x01");
            top[32..34] != [1, 0] || (4..LINKS.len()).contains(&same.count()) || has_rest
        });
    }
    let mut folders = vec![(starts.number(&list[158..]), sizes.number(&list[166..]))];
    let end = starts.number(&iso[80..]);
    // (it is right behind the first one)
    let has_layer = sector(image, end)?.is_some_and(|sector| sector.starts_with(b"\x01CD001"));
    let (mut files, mut places, mut seen) = (0, vec![(end, end)], HashSet::new());
    while let Some((start, size)) = folders.pop() {
        // (at least the folder itself is in there)
        is_damaged |= size == 0;
        // The name of a file whose other parts have to come next.
        let mut more: Option<Vec<u8>> = None;
        for n in start..start.saturating_add(sectors(size)) {
            if cancel.load(Ordering::Relaxed) {
                return Err(ErrorKind::Interrupted.into());
            }
            if !seen.insert(n) {
                break;
            }
            let Some(sector) = sector(image, n)? else {
                break;
            };
            // (the first entry of a folder is the folder itself, and the second one is that which it is in, called 1)
            let second = usize::from(sector[0]);
            is_damaged |= n == start && sector[second + 32..second + 34] != [1, 1];
            let mut entries = &sector[..];
            while let Some(len @ 34..) = entries.first().map(|len| usize::from(*len))
                && let Some(entry) = entries.split_off(..len)
            {
                let start = starts.number(&entry[2..]);
                let start = start.saturating_add(u32::from(entry[1]));
                let mut size = number(&entry[10..]);
                if is_twice(&entry[10..]) || !is_signature(image, start, &entry[10..])? {
                    size = sizes.number(&entry[10..]);
                }
                let is_moved = has_links && is_moved_folder(image, entry, &mut fields)?;
                // This length is wrong if there is another entry in there, or not all of the name. (The fields of Rock Ridge
                // can look like an entry.)
                let is_whole = len > 32 + usize::from(entry[32]);
                let can_have = !has_links && !hides_file(entry);
                is_damaged |= !is_whole || can_have && has_entry(fields_of(entry));
                // (nothing can be where the disc begins)
                is_damaged |= start == 0 && size > 0;
                let name = entry[32..].get(..1 + usize::from(entry[32]));
                is_damaged |= more.is_some_and(|more| name != Some(&more[..]));
                more = name.filter(|_| entry[25] & 0x80 != 0).map(Into::into);
                if entry[25] & 2 != 0 {
                    folders.push((start, size));
                    continue;
                }
                // (4: it belongs to another file, 128: there is more of this one)
                files += usize::from(entry[25] & 0x84 == 0 && !is_moved);
                if size > 0 {
                    places.push((start, start.saturating_add(sectors(size))));
                }
                // One wrong bit makes a file of a folder, and nobody would miss what is in that.
                let can_be_folder = size > 0 && size.is_multiple_of(SECTOR as u32);
                is_damaged |= can_be_folder && is_folder(image, start, entry)?;
            }
            is_blank |= entries.len() == SECTOR;
            // Only zeros are behind the last one. Otherwise, a length is wrong, and it isn't the last one.
            is_damaged |= entries.iter().any(|byte| *byte != 0);
        }
        is_damaged |= more.is_some();
    }
    // Nothing is in a sector of a folder. Nero can leave one like that in Joliet, but it is also what is left of one that can't
    // be read any more. Then ISO 9660 has more files.
    if is_blank {
        let others = joliet.map(|_| iso_files(image, Image::Udf, cancel));
        is_damaged |= others
            .transpose()?
            .is_none_or(|others| others.is_damaged || others.files != files);
    }
    places.sort_unstable();
    let mut end = 0;
    let has_more = places.iter().any(|(start, behind)| {
        let between = start.saturating_sub(end);
        end = end.max(*behind);
        // xorriso can write to an image again, and leaves there what has been replaced. That can be as large, but hardly
        // ever just as large. (Something small can be behind the last file.)
        between >> 21 > 0 && between % (1 << 21) < 1024
    });
    is_damaged |= [starts, sizes, fields].iter().any(Checks::is_damaged);
    Ok(Listed {
        files,
        has_more,
        has_layer,
        is_damaged,
    })
}

/// How many files UDF has, if it says so.
fn udf_files(image: &File) -> io::Result<Option<usize>> {
    // The last one of its descriptors with this number that is where `bytes` say. (After the one with 8, there are no more.)
    let find = |kind: u8, bytes: &[u8]| {
        let (size, start) = (number(bytes), number(&bytes[4..]));
        let mut found = None;
        for n in start..start.saturating_add(size.div_ceil(SECTOR as u32).min(64)) {
            match sector(image, n)? {
                Some(sector) if sector.starts_with(&[kind, 0]) => found = Some(sector),
                Some(sector) if !sector.starts_with(&[8, 0]) => {}
                _ => break,
            }
        }
        Ok::<_, io::Error>(found)
    };
    let Some(start) = start_of_udf(image)? else {
        return Ok(None);
    };
    let volume = find(6, &start[16..])?;
    let state = volume.map(|volume| find(9, &volume[432..])).transpose()?;
    // (behind two numbers for each part of the disc, and the name of the program)
    Ok(state.flatten().and_then(|state| {
        let parts = number(&state[72..]) as usize;
        let files = state.get(parts.checked_mul(8)?.checked_add(112)?..)?;
        (files.len() >= 4).then(|| number(files) as usize)
    }))
}

/// Whether all these files in UDF are ordinary ones. It also counts links. (Each file, link and folder has a sector that says
/// what it is.)
fn has_only_files(image: &File, mut files: usize, cancel: &AtomicBool) -> io::Result<bool> {
    for n in 257.. {
        if files == 0 {
            return Ok(true);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(ErrorKind::Interrupted.into());
        }
        let Some(sector) = sector(image, n)? else {
            break;
        };
        if has_tag(&sector, 261) || has_tag(&sector, 266) {
            match sector[27] {
                4 => {}
                5 => files -= 1,
                _ => break,
            }
        }
    }
    Ok(false)
}

/// Whether the disc says that it is for a PlayStation.
fn is_playstation(image: &File) -> io::Result<bool> {
    let iso = lists_of(image)?.iso;
    Ok(iso.is_some_and(|iso| iso[8..].starts_with(b"PLAYSTATION ")))
}

/// Whether what this entry has in sector `n` is a folder. The first entry of that is the folder itself.
fn is_folder(image: &File, n: u32, entry: &[u8]) -> io::Result<bool> {
    let first = sector(image, n)?;
    Ok(first.is_some_and(|first| first[2..18] == entry[2..18] && first[25] & 2 != 0))
}

/// Looks at the fields of Rock Ridge in an entry, and says whether it isn't a file, but stands for a folder that is
/// somewhere else. (ISO 9660 allows only eight levels, so those that are deeper are moved.)
fn is_moved_folder(image: &File, entry: &[u8], checks: &mut Checks) -> io::Result<bool> {
    let mut more;
    let mut fields = fields_of(entry);
    let (mut is_moved, mut is_link, mut has_target) = (false, false, false);
    let mut has_mode = false;
    // (the fields can go on somewhere else, more than once)
    for _ in 0..32 {
        let mut next = None;
        loop {
            let field = match fields.get(2).map(|len| usize::from(*len)) {
                Some(len @ 4..) => fields.split_off(..len),
                _ => None,
            };
            let Some(field) = field else {
                // (only zeros can be behind the last one)
                checks.add(fields.iter().all(|byte| *byte == 0));
                break;
            };
            // (these always have the same length. If it is wrong, the next ones are missing.)
            let lengths: &[usize] = match &field[..2] {
                b"SP" => &[7],
                b"CE" => &[28],
                b"PX" => &[36, 44],
                b"CL" | b"PL" => &[12],
                b"RE" => &[4],
                b"RR" => &[5],
                _ => &[field.len()],
            };
            if !lengths.contains(&field.len()) {
                checks.add(false);
                continue;
            }
            match &field[..2] {
                b"ST" => break,
                b"CE" => next = Some([4, 12, 20].map(|at| checks.number(&field[at..]))),
                b"PX" => {
                    has_mode = true;
                    is_link = number(&field[4..]) & 0o170_000 == 0o120_000;
                    for both in field[4..].as_chunks::<8>().0 {
                        checks.number(both);
                    }
                }
                b"CL" => is_moved = true,
                b"SL" => {
                    has_target = true;
                    // (whether there is more of it. With anything else there, bsdtar ignores it, and makes an empty file.)
                    checks.add(field.get(4).is_some_and(|flags| *flags < 2));
                }
                b"NM" | b"PL" | b"RE" | b"RR" | b"SP" | b"TF" => {}
                other => {
                    // (bsdtar takes anything else for the end of them)
                    checks.add(other.iter().all(u8::is_ascii_uppercase));
                    continue;
                }
            }
            checks.add(field[3] == 1);
        }
        let Some([n, start, len]) = next else {
            break;
        };
        let Some(sector) = sector(image, n)? else {
            break;
        };
        more = sector;
        let start = start as usize;
        let all = more.get(start..start.saturating_add(len as usize));
        fields = all.unwrap_or_default();
    }
    // (Each entry has permissions. If they are missing, a wrong length has hidden them, and the mark of a link with them.)
    checks.add(has_mode);
    checks.add(is_link == has_target);
    Ok(is_moved)
}

/// How many files and links are in the folder `out`, which is Filespace's own, and whether there is a link. It stops at
/// `most`.
fn files_in(out: &Path, most: usize, cancel: &AtomicBool) -> io::Result<(usize, bool)> {
    let (mut files, mut has_links) = (0, false);
    // (`out` itself is a link to an open folder)
    let (mut folders, mut closed) = (vec![(None, out.to_path_buf())], vec![]);
    let mut count = || {
        while let Some((mut open, mut folder)) = folders.pop() {
            // (A path can't have more than 4096 bytes, but bsdtar makes folders that are deeper.)
            if folder.as_os_str().len() > 3000 {
                let (dir, inside) = super::ops_ident::pin_dir(&folder)?;
                (open, folder) = (Some(Rc::new(dir)), inside);
            }
            // A folder can have been packed without the permission to look into it. It gets that for a moment.
            let mode = fs::metadata(&folder)?.mode();
            let more = fs::Permissions::from_mode(mode | 0o500);
            if mode & 0o500 != 0o500 && fs::set_permissions(&folder, more).is_ok() {
                closed.push((open.clone(), folder.clone(), mode));
            }
            for item in fs::read_dir(&folder)? {
                if cancel.load(Ordering::Relaxed) {
                    return Err(ErrorKind::Interrupted.into());
                }
                let item = item?;
                let kind = item.file_type()?;
                if kind.is_dir() {
                    folders.push((open.clone(), item.path()));
                    continue;
                }
                files += 1;
                has_links |= kind.is_symlink();
                if files == most {
                    return Ok(());
                }
            }
        }
        Ok(())
    };
    let mut counted: io::Result<()> = count();
    // (those that are in others first)
    for (_open, folder, mode) in closed.into_iter().rev() {
        counted = counted.and(fs::set_permissions(
            folder,
            fs::Permissions::from_mode(mode),
        ));
    }
    counted.map(|()| (files, has_links))
}

/// What this program extracts, if that is a RAR or a zip. (bsdtar takes the first for a RAR, too, unless it is also
/// something else.) The first one counts: others can be files in it.
fn kind_in_program(file: &File, cancel: &AtomicBool) -> io::Result<Option<Kind>> {
    let is_7z = |bytes: &[u8]| {
        let mut crc = flate2::Crc::new();
        crc.update(&bytes[12..32]);
        bytes.starts_with(b"7z\xbc\xaf\x27\x1c")
            && zip_number(&bytes[8..12]) == u64::from(crc.sum())
    };
    // (the first block of an image that says something. With ISO 9660, it is known already.)
    let mut image = [0; 5];
    if file.read_exact_at(&mut image, (32 << 10) + 1).is_ok() && &image == b"BEA01" {
        return Ok(None);
    }
    let rar = start_of_rar(file)?.map(|(at, _)| at);
    let end = rar.map_or_else(|| file.metadata().map(|m| m.len()), Ok)?;
    let is_other = |bytes: &[u8]| is_zip_file(bytes) || is_7z(bytes);
    let Some(at) = find_before(file, end, is_other, cancel)? else {
        // (with nothing in it, a zip is only its end)
        let is_rar = rar.is_some() && zip_end(file)?.is_none();
        return Ok(is_rar.then_some(Kind::Rar));
    };
    let mut mark = [0; 4];
    file.read_exact_at(&mut mark, at)?;
    Ok((&mark == b"PK\x03\x04").then_some(Kind::Zip))
}

/// How it is compressed, and with which program.
fn compression(file: &File) -> io::Result<Option<(&'static str, Comp)>> {
    if is_tar_header(&start_of(file)?) {
        return Ok(None);
    }
    Ok(match &start_of::<10>(file)? {
        [0x1f, 0x8b, 8, ..] => Some(("gzip", Comp::Gz)),
        [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => Some(("xz", Comp::Xz)),
        // (the second one if it begins with an empty file, which others can follow)
        [b'B', b'Z', b'h', _, b'1', b'A', b'Y', b'&', b'S', b'Y']
        | [b'B', b'Z', b'h', _, 0x17, b'r', b'E', b'8', b'P', 0x90] => Some(("bzip2", Comp::Bz2)),
        // (it can start with something to skip)
        [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..] => {
            Some(("zstd", Comp::Zst))
        }
        _ => None,
    })
}

/// Whether RAR wrote the archive that starts here as one of several files, if its first header tells. That can be
/// encrypted.
fn is_volume(rar: &File, at: u64) -> Option<bool> {
    let mut start = [0; 100];
    let len = rar.read_at(&mut start, at).ok()?;
    let start = &start[..len];
    // up to RAR 4: a checksum, the type of the header, and what it says about the archive
    if let Some(header) = start.strip_prefix(b"Rar!\x1a\x07\0") {
        return match header {
            [_, _, 0x73, about, ..] => Some(about & 1 != 0),
            _ => None,
        };
    }
    // after another one
    let mut header = start.strip_prefix(b"Rar!\x1a\x07\x01\0")?.get(4..)?;
    let mut number = || rar_number(&mut header);
    let (_size, kind, has) = (number()?, number()?, number()?);
    if has & 1 != 0 {
        // the size of what follows this header
        number()?;
    }
    let about = number()?;
    (kind == 1).then_some(about & 1 != 0)
}

/// A number in a header of RAR 5: 7 bits in each byte, and whether more follow.
fn rar_number(header: &mut &[u8]) -> Option<u64> {
    let last = header.iter().position(|b| b & 0x80 == 0)?;
    let bytes = header.split_off(..=last)?;
    let bits = bytes.iter().rev().map(|b| u64::from(b & 0x7f));
    Some(bits.fold(0, |n, bits| n << 7 | bits))
}

/// What the programs don't mention about a RAR.
#[derive(Debug, PartialEq)]
enum RarFault {
    Cut,
    /// A file is left out, or all that follow.
    Damaged,
}

/// What a RAR says about the volume behind it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Next {
    None,
    /// "x2.rar" behind "x1.rar"
    Numbered,
    /// "x.r00" behind "x.rar"
    Old,
}

/// What is wrong with a RAR that a program could extract.
fn rar_fault(rar: &File, cancel: &AtomicBool) -> io::Result<Result<Next, RarFault>> {
    Ok(match start_of_rar(rar)? {
        Some((start, true)) => end_of_rar(rar, start, cancel)?.ok_or(RarFault::Cut),
        Some((start, false)) => match end_of_old_rar(rar, start, cancel) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Err(RarFault::Cut),
            end => end?.ok_or(RarFault::Damaged),
        },
        None => Ok(Next::None),
    })
}

/// The volume behind the one at `path`.
fn next_volume(path: &Path, next: Next) -> io::Result<Option<(PathBuf, File)>> {
    let name = path.file_name().unwrap_or_default();
    for name in names_of_next(name.as_bytes(), next) {
        let path = path.with_file_name(OsStr::from_bytes(&name));
        match super::launch::open_regular_file(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            file => return Ok(Some((path, file?))),
        }
    }
    Ok(None)
}

/// How the volume behind this one can be called, in the order in which unrar looks for it. (7-Zip always writes a small
/// "r".)
fn names_of_next(name: &[u8], next: Next) -> Vec<Vec<u8>> {
    let mut names = Vec::new();
    let last_digit = |from: usize, to: usize| {
        let at = name[from..to].iter().rposition(u8::is_ascii_digit);
        at.map(|at| from + at)
    };
    if next == Next::Numbered
        && let Some(last) = last_digit(0, name.len())
    {
        // (in "x.part01of12.rar" it's the first number)
        let before = name[..last].iter().rposition(|b| !b.is_ascii_digit());
        let before = before.unwrap_or(0);
        let dot = name[..=before].iter().rposition(|b| *b == b'.');
        let mut at = dot.and_then(|dot| last_digit(dot, before)).unwrap_or(last);
        let mut name = name.to_owned();
        while name[at] == b'9' && at > 0 && name[at - 1].is_ascii_digit() {
            name[at] = b'0';
            at -= 1;
        }
        match name[at] {
            b'9' => drop(name.splice(at..=at, *b"10")),
            _ => name[at] += 1,
        }
        names.push(name);
    }
    let end = name
        .iter()
        .rposition(|b| *b == b'.')
        .map_or(0, |dot| dot + 1);
    let (before, end) = name.split_at(end);
    let [letter, number @ ..] = match *end {
        [letter, b'9', b'9'] => [letter.wrapping_add(1), b'0', b'0'],
        [letter, tens @ b'0'..=b'9', b'9'] => [letter, tens + 1, b'0'],
        [letter, tens @ b'0'..=b'9', ones @ b'0'..=b'9'] => [letter, tens, ones + 1],
        [letter, ..] => [letter, b'0', b'0'],
        [] => *b"r00",
    };
    names.extend(
        [letter, letter.to_ascii_lowercase()].map(|letter| [before, &[letter], &number].concat()),
    );
    names
}

/// What the header that ends every RAR 5 says, or `None` if it is missing. This one starts at `start`.
fn end_of_rar(rar: &File, start: u64, cancel: &AtomicBool) -> io::Result<Option<Next>> {
    // One header follows the other, each with its data.
    let mut at = start + 8;
    while !cancel.load(Ordering::Relaxed) {
        let mut header = [0; 64];
        let len = rar.read_at(&mut header, at)?;
        match rar_header(&header[..len]) {
            Some((5, _, mut about)) => {
                let is_last = rar_number(&mut about).is_none_or(|about| about & 1 == 0);
                return Ok(Some(if is_last { Next::None } else { Next::Numbered }));
            }
            // (the others are encrypted)
            Some((4, ..)) => return Ok(Some(Next::None)),
            Some((_, size, _)) => at = at.saturating_add(size),
            None => return Ok(None),
        }
    }
    Err(ErrorKind::Interrupted.into())
}

/// The same for the older RAR at `start`: `None` if its headers aren't as they were written, and
/// [`ErrorKind::UnexpectedEof`] if it ends too early. If the kind of one is damaged, unrar can take it for one that has no checksum, and 7-Zip can take a damaged
/// one for the end. (They don't all have a header at the end, so nobody can tell if one is cut between two files.)
fn end_of_old_rar(rar: &File, start: u64, cancel: &AtomicBool) -> io::Result<Option<Next>> {
    const MAIN: u8 = 0x73;
    const FILE: u8 = 0x74;
    const END: u8 = 0x7b;
    let len = rar.metadata()?.len();
    let mut at = start + 7;
    // how the next volume is called if there is one, and whether the last file goes on in it
    let (mut next, mut goes_on) = (Next::Old, false);
    while at < len {
        if cancel.load(Ordering::Relaxed) {
            return Err(ErrorKind::Interrupted.into());
        }
        let mut header = vec![0; 7];
        rar.read_exact_at(&mut header, at)?;
        let size = u16::from_le_bytes([header[5], header[6]]);
        if size < 7 {
            return Ok(None);
        }
        header.resize(size.into(), 0);
        rar.read_exact_at(&mut header, at)?;
        let (kind, flags) = (header[2], u16::from_le_bytes([header[3], header[4]]));
        let has_sum_of = |kind: u8| {
            // (that of a file only goes to the end of its name if a comment follows, as in RAR 2)
            let end = match kind == FILE && flags & 8 != 0 {
                true => {
                    let name = header.get(26..28).map_or(0, zip_number);
                    32 + u64::from(flags & 0x100 != 0) * 8 + name
                }
                false => size.into(),
            };
            header.get(3..end as usize).is_some_and(|rest| {
                let mut crc = flate2::Crc::new();
                crc.update(&[kind]);
                crc.update(rest);
                crc.sum().to_le_bytes()[..2] == header[..2]
            })
        };
        // unrar doesn't compare that of some old kinds, or not all of it, and the last header can be empty.
        let may_differ = match kind {
            MAIN | 0x75..=0x77 | 0x79 => true,
            END => flags & 4 != 0,
            _ => false,
        };
        if !has_sum_of(kind) && (!may_differ || has_sum_of(FILE)) {
            return Ok(None);
        }
        match kind {
            // (the others are encrypted)
            MAIN if flags & 0x80 != 0 => return Ok(Some(Next::None)),
            MAIN if flags & 0x10 != 0 => next = Next::Numbered,
            FILE => goes_on = flags & 2 != 0,
            END if flags & 1 != 0 => return Ok(Some(next)),
            END => return Ok(Some(Next::None)),
            _ => {}
        }
        let number = |at: usize| {
            let bytes = header.get(at..).and_then(|bytes| bytes.first_chunk());
            bytes.map(|bytes| u64::from(u32::from_le_bytes(*bytes)))
        };
        let data = match kind {
            FILE | 0x7a if flags & 0x100 != 0 => number(7)
                .zip(number(32))
                .map(|(low, high)| high << 32 | low),
            FILE | 0x77 | 0x78 | 0x7a => number(7),
            MAIN | 0x75 => Some(0),
            _ if flags & 0x8000 != 0 => number(7),
            _ => Some(0),
        };
        let Some(data) = data else {
            return Ok(None);
        };
        at = at.saturating_add(u64::from(size)).saturating_add(data);
    }
    match at > len {
        true => Err(ErrorKind::UnexpectedEof.into()),
        false => Ok(Some(if goes_on { next } else { Next::None })),
    }
}

/// Where the first RAR in this file begins, and whether it is a RAR 5. Something can be in front of it, for example a
/// program that extracts it, and unrar looks for it as far as this.
fn start_of_rar(rar: &File) -> io::Result<Option<(u64, bool)>> {
    const HEADER: usize = 64 << 10;
    // (each can take some time)
    let mut marks = 0;
    let len = rar.metadata()?.len();
    for most in [1, 4 << 20] {
        // (with the header behind the last place)
        let mut start = vec![0; len.min((most + HEADER) as u64) as usize];
        rar.read_exact_at(&mut start, 0)?;
        for at in 0..start.len().min(most) {
            let rest = &start[at..start.len().min(at + HEADER)];
            // (That program can have the mark in it, too. Then it isn't followed by what an archive starts with.)
            if let Some(header) = rest.strip_prefix(b"Rar!\x1a\x07\x01\0") {
                if at == 0 || is_rar5_header(header) {
                    return Ok(Some((at as u64, true)));
                }
                marks += 1;
                if marks > 1000 {
                    return Err(io::Error::other("there are too many starts of a RAR in it"));
                }
            }
            if let Some(header) = rest.strip_prefix(b"Rar!\x1a\x07\0")
                && (at == 0 || header.get(2) == Some(&0x73))
            {
                return Ok(Some((at as u64, false)));
            }
        }
    }
    Ok(None)
}

/// Whether a header of RAR 5 with the right checksum is here.
fn is_rar5_header(bytes: &[u8]) -> bool {
    let Some((sum, header)) = bytes.split_first_chunk() else {
        return false;
    };
    let mut rest = header;
    let size = rar_number(&mut rest).and_then(|size| usize::try_from(size).ok());
    let end = size.and_then(|size| size.checked_add(header.len() - rest.len()));
    let mut crc = flate2::Crc::new();
    end.and_then(|end| header.get(..end)).is_some_and(|header| {
        crc.update(header);
        crc.sum() == u32::from_le_bytes(*sum)
    })
}

/// The kind of this header of RAR 5, how long it is with its data, and what only this kind has.
fn rar_header(header: &[u8]) -> Option<(u64, u64, &[u8])> {
    // (after a checksum)
    let mut rest = header.get(4..)?;
    let size = rar_number(&mut rest)?;
    let start = (header.len() - rest.len()) as u64;
    let (kind, has) = (rar_number(&mut rest)?, rar_number(&mut rest)?);
    if has & 1 != 0 {
        rar_number(&mut rest)?;
    }
    let data = match has & 2 {
        0 => 0,
        _ => rar_number(&mut rest)?,
    };
    Some((kind, start.saturating_add(size).saturating_add(data), rest))
}

/// Only one part of each split archive: any of them stands for all.
pub fn one_per_set(mut archives: Vec<PathBuf>) -> Vec<PathBuf> {
    // What all names of a set have, how many digits the numbers in them have at least, and how many
    // this one has.
    let set = |p: &PathBuf| {
        let name = p.file_name()?.to_str()?;
        let (all_have, digits, length) = match (numbered_part(name), rar_part(name)) {
            (Some((whole, _)), _) => (format!("{whole}/"), Some(3), 3),
            (_, Some((before, number, after))) if !is_single(p) => {
                let all_have = format!("{before}/{after}");
                (all_have, least_digits(number), number.len())
            }
            _ => return None,
        };
        Some(((p.with_file_name(all_have), digits), length))
    };
    let sets: Vec<_> = archives.iter().map(set).collect();
    // ("10" isn't from the set with "001")
    let known = |of: &PathBuf, length: usize| {
        let mut all = sets.iter().flatten();
        all.any(|((other, digits), _)| other == of && digits.is_some_and(|least| least <= length))
    };
    let mut seen = std::collections::HashSet::new();
    let mut each = sets.iter();
    archives.retain(|_| match each.next().and_then(Option::as_ref) {
        None => true,
        Some(((of, None), length)) if known(of, *length) => false,
        Some((set, _)) => seen.insert(set),
    });
    archives
}

/// How the parts of an archive are called: a number with so many digits, or more, between these. A
/// program that has one of them finds the next one by that.
#[derive(Clone, Copy)]
struct Names<'a> {
    before: &'a str,
    digits: usize,
    after: &'a str,
}

impl Names<'_> {
    fn name(self, n: u32) -> String {
        let (Names { before, after, .. }, digits) = (self, self.digits);
        format!("{before}{n:0digits$}{after}")
    }

    fn number(self, name: &str) -> Option<u32> {
        let rest = name.strip_prefix(self.before)?;
        let n = rest.strip_suffix(self.after)?.parse().ok()?;
        (self.name(n) == name).then_some(n)
    }
}

/// The parts of a split archive: their names, in order, and the folder they were found in. It is
/// held open, as another folder could get its name before they are read.
#[derive(Debug)]
enum Split {
    /// Pieces of one file.
    Pieces(File, Vec<OsString>),
    /// Volumes, and the one from which a program that knows them finds the others by their names.
    /// Behind the name that it looks for is the one that the file has.
    Volumes(File, Vec<(OsString, OsString)>, OsString),
}

impl Split {
    fn last(&self) -> String {
        let last = match self {
            Split::Pieces(_, parts) => parts.last(),
            Split::Volumes(_, parts, _) => parts.last().map(|(_, file)| file),
        };
        last.map_or_else(String::new, |file| file.to_string_lossy().into_owned())
    }

    /// Make it readable for the programs. Takes the space of the whole in `dir` if it has to.
    fn whole(&self, dir: &Path, cancel: &AtomicBool) -> Result<Whole, String> {
        match self {
            Split::Pieces(from, parts) => Whole::joined(from, parts, dir, cancel),
            Split::Volumes(from, parts, first) => {
                // (the program may open all of them as well)
                allow_open_files(2 * parts.len() as u64);
                let mut whole = Whole::new(first)?;
                let is_rar = first.to_str().and_then(rar_part).is_some();
                let first = (first.clone(), first.clone());
                let others = parts.iter().filter(|part| **part != first);
                // (the first one of Zip isn't among them)
                for (name, file) in others.chain([&first]) {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(CANCELED.into());
                    }
                    let (part, private) = open_part(from, file, &mut whole.rules)?;
                    // (a program that starts with it wouldn't miss the others)
                    if is_rar && is_volume(&part, 0) == Some(false) {
                        return Err(format!("“{}” is another archive", file.to_string_lossy()));
                    }
                    whole.private |= private;
                    whole.add(name, part)?;
                }
                Ok(whole)
            }
        }
    }
}

/// Look for the other parts beside `archive`, the file `chosen`. `Ok(None)`: it isn't split.
fn split_set(archive: &Path, chosen: Option<Ident>) -> Result<Option<Split>, String> {
    let Some(name) = archive.file_name().and_then(OsStr::to_str) else {
        return Ok(None);
    };
    let (numbered, rar) = (numbered_part(name), rar_part(name));
    let zip = numbered.is_none() && rar.is_none();
    let (before, digits, after) = match (numbered, rar, kind_of_name(name)) {
        (Some((whole, _)), ..) => (&name[..whole.len() + ".".len()], Some(3), ""),
        (_, Some(_), _) if is_single(archive) => return Ok(None),
        (_, Some((before, number, after)), _) => (before, least_digits(number), after),
        // "photos.z01", …, "photos.zip"
        // (.z01 isn't taken for an archive by itself: .z64 and .z80 are also games)
        (.., Some((Kind::Zip, _))) => (&name[..name.len() - "ip".len()], Some(2), ""),
        _ => return Ok(None),
    };
    let names = |digits| Names {
        before,
        digits,
        after,
    };
    let found = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(archive.parent().unwrap_or(Path::new("/")))
        .and_then(|folder| Ok((fs::read_dir(inside(&folder))?, folder)));
    let (entries, folder) = match found {
        Ok(found) => found,
        // (an ordinary .zip doesn't need its folder)
        Err(_) if zip => return Ok(None),
        Err(e) => return Err(format!("Could not look for the other parts: {e}")),
    };
    // What a program looks for, and the name of the file.
    let mut files = BTreeMap::new();
    for entry in entries.flatten() {
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        // (beside "photos.ZIP" it looks for "photos.Z01", which some drives also find as "photos.z01")
        let volume = file.strip_prefix(&before[..before.len() - 1]);
        let name = match volume.and_then(|end| end.strip_prefix(['z', 'Z'])) {
            Some(end) if zip => format!("{before}{end}"),
            _ => file.clone(),
        };
        let can_be_part = name.starts_with(before) && name.ends_with(after);
        // (to ask a network drive about each file can take long)
        if can_be_part
            && (name == file || !files.contains_key(&name))
            && let Ok(kind) = entry.file_type()
            && (kind.is_file() || kind.is_symlink())
        {
            files.insert(name, file);
        }
    }
    // The sets of volumes there, by how many digits the numbers of each have at least, with the
    // first name that tells.
    let mut sets = BTreeMap::new();
    for file in files.keys() {
        if let Some((start, number, end)) = rar_part(file)
            && let Some(digits) = least_digits(number)
            && (start, end) == (before, after)
        {
            sets.entry(digits).or_insert(file);
        }
    }
    let most = rar.map_or(0, |(_, number, _)| number.len());
    let mut can_be = sets.range(..=most);
    let digits = match (digits, can_be.next(), can_be.next()) {
        (Some(digits), ..) => digits,
        (_, Some((_, one)), Some((_, other))) => {
            return Err(format!(
                "“{one}” and “{other}” are parts of two archives. Choose one of them"
            ));
        }
        (_, Some((digits, _)), _) => *digits,
        _ => most,
    };
    let set = names(digits);
    // (`split` counts from 0 unless told otherwise)
    let start = u32::from(numbered.is_none() || !files.contains_key(&set.name(0)));
    let numbers = files
        .iter()
        .filter_map(|part| Some((set.number(part.0)?, part)));
    let mut parts: BTreeMap<_, _> = numbers.filter(|(n, _)| *n >= start).collect();
    let missing = |n| Err(format!("“{}” is missing", set.name(n)));
    if zip {
        let own = super::launch::open_regular_file(&inside(&folder).join(name));
        match own.and_then(|file| zip_end(&file)).ok().flatten() {
            // (an old .z01 can be beside it)
            Some(ZipEnd { disk: 0, .. }) => return Ok(None),
            // It says how many are before it, unless they were put together to this one.
            Some(ZipEnd {
                disk, own: true, ..
            }) if disk != u16::MAX => {
                let count = u32::from(disk);
                if let Some(n) = (1..=count).find(|n| !parts.contains_key(n)) {
                    return missing(n);
                }
                // (more can be left over from another set)
                parts.split_off(&(count + 1));
            }
            _ if !parts.contains_key(&1) => return Ok(None),
            _ => {}
        }
    }
    // Someone else could have put another folder in the place of the one it was chosen in.
    if let Some(chosen) = chosen {
        let found = fs::symlink_metadata(inside(&folder).join(name)).map_err(unreadable)?;
        if !chosen.same_object(&found) {
            return Err(CHANGED_MSG.into());
        }
    }
    let gap = (start..).zip(&parts).find(|(n, (k, _))| n != *k);
    if let Some((n, (_, (next, _)))) = gap {
        // What comes then can be from another set: "part10" from the one with "part01".
        let mut others = sets.keys().filter(|other| **other != digits);
        if !others.any(|other| names(*other).number(next).is_some()) {
            return missing(n);
        }
        parts.split_off(&n);
    }
    if !zip && !parts.values().any(|(part, _)| *part == name) {
        return Err(format!("“{name}” is not a file"));
    }
    if numbered.is_some() {
        let parts = parts.into_values().map(|(_, file)| file.into());
        return Ok(Some(Split::Pieces(folder, parts.collect())));
    }
    let parts: Vec<_> = parts
        .into_values()
        .map(|(name, file)| (OsString::from(name), OsString::from(file)))
        .collect();
    let first = if zip { name.into() } else { parts[0].0.clone() };
    Ok(Some(Split::Volumes(folder, parts, first)))
}

/// A path that leads to exactly this open folder, whatever its name leads to by now.
fn inside(folder: &File) -> PathBuf {
    format!("/proc/self/fd/{}", folder.as_raw_fd()).into()
}

/// A split archive as the programs can read it: under its name, in a hidden folder. That is deleted
/// when this is dropped.
struct Whole {
    /// The joined pieces, under the name of the whole: some programs name the result after it. Or
    /// the first volume.
    file: PathBuf,
    folder: PathBuf,
    made: (u64, u64),
    /// The folder only has links to these open files, which the programs inherit. Where the files
    /// are, someone else could put something else in their place before they are read.
    files: Vec<File>,
    /// The folder in which the pieces were joined to the only one of these files.
    joined: Option<(PathBuf, (u64, u64))>,
    /// Who may do what with the parts.
    rules: Vec<Rules>,
    /// Nobody but the user may see what comes out of it.
    private: bool,
}

impl Whole {
    fn new(name: &OsStr) -> Result<Whole, String> {
        // (others can see its name there)
        let folder = make_temp_dir(&std::env::temp_dir(), "parts", 0o700)?;
        Ok(Whole {
            file: folder.join(name),
            made: super::ops_ident::made_dir(&folder).map_err(unreadable)?.1,
            folder,
            files: Vec::new(),
            joined: None,
            rules: Vec::new(),
            private: false,
        })
    }

    fn add(&mut self, name: &OsStr, file: File) -> Result<(), String> {
        let open = format!("/proc/self/fd/{}", file.as_raw_fd());
        self.files.push(file);
        std::os::unix::fs::symlink(open, self.folder.join(name)).map_err(unreadable)
    }

    fn joined(
        from: &File,
        parts: &[OsString],
        dir: &Path,
        cancel: &AtomicBool,
    ) -> Result<Whole, String> {
        let failed = |e| format!("Could not join the parts: {}", super::ops::io_msg(&e));
        let name = parts[0].to_str().and_then(numbered_part);
        let name = name.map_or("", |(whole, _)| whole);
        let mut whole = Whole::new(name.as_ref())?;
        let folder = make_temp_dir(dir, "parts", 0o700)?;
        let (open, made) = super::ops_ident::made_dir(&folder).map_err(failed)?;
        whole.joined = Some((folder, made));
        let out = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(inside(&open).join("joined"))
            .map_err(failed)?;
        whole.add(name.as_ref(), out)?;
        let mut out = &whole.files[0];
        // (Before anything is copied: the last one can be the one that not everyone may read. They
        // aren't held open, as there can be very many.)
        let (mut rules, mut private) = (vec![], false);
        for name in parts {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELED.into());
            }
            private |= open_part(from, name, &mut rules)?.1;
        }
        if private && !only_for_user(out) {
            return Err(NOT_PRIVATE.into());
        }
        for name in parts {
            let (part, private) = open_part(from, name, &mut whole.rules)?;
            whole.private |= private;
            if private && !only_for_user(out) {
                return Err(NOT_PRIVATE.into());
            }
            // in steps, so that it can be canceled
            while io::copy(&mut (&part).take(16 << 20), &mut out).map_err(failed)? > 0 {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELED.into());
                }
            }
        }
        written(out).map_err(failed)?;
        Ok(whole)
    }
}

/// Allow Filespace, and the programs it starts, this many open files beside the 1024 that are usual.
/// Without that, a set of some 1000 volumes could not be read.
fn allow_open_files(more: u64) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: valid pointers to an initialized rlimit
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_cur.max((1024 + more).min(limit.rlim_max));
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Open a part of an archive in the opened folder `from`, but no link to another file, and add its
/// rules to those of the parts before it. Also tells whether what comes out of the archive must stay
/// with the user: it has the permissions that the archive says, but someone who may not read all
/// parts could have changed one of them, or given its name to another file.
fn open_part(from: &File, name: &OsStr, parts: &mut Vec<Rules>) -> Result<(File, bool), String> {
    let part = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(inside(from).join(name))
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) => format!("“{}” is only a link", name.to_string_lossy()),
            _ => unreadable(e),
        })?;
    let meta = part.metadata().map_err(unreadable)?;
    // (what was in an empty one, after a failed download for example, isn't always missed)
    if !meta.is_file() || meta.len() == 0 {
        let wrong = if meta.is_file() {
            "empty"
        } else {
            "not a file"
        };
        return Err(format!("“{}” is {wrong}", name.to_string_lossy()));
    }
    // (`from` is only open as a place, which doesn't tell its ACL)
    let folder = File::open(inside(from)).map_err(unreadable)?;
    let [folder, file] = [&folder, &part].map(|file| Rules::of(file).map_err(unreadable));
    let (folder, file) = (folder?, file?);
    let by_readers = |one: &Rules| one.only_changed_by_readers_of(&file);
    let private = !by_readers(&folder)
        || !by_readers(&file)
        || parts
            .iter()
            .any(|other| !by_readers(other) || !file.only_changed_by_readers_of(other));
    parts.push(file);
    Ok((part, private))
}

/// Who may do what with a file or folder.
struct Rules {
    user: u32,
    group: u32,
    mode: u32,
    /// There are more rules than those of the mode.
    acl: bool,
}

impl Rules {
    fn of(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            user: meta.uid(),
            group: meta.gid(),
            mode: meta.mode(),
            acl: access_acl(file)?.is_some(),
        })
    }

    /// Whether everyone who can change this folder, or this file, may read `file`.
    fn only_changed_by_readers_of(&self, file: &Self) -> bool {
        let may_read = |bits| file.mode & bits == bits && !file.acl;
        let by_user = [0, me(), file.user].contains(&self.user);
        // (with an ACL, these bits are the most that anyone in it may do)
        let by_group =
            self.mode & 0o020 == 0 || self.group == file.group && may_read(0o040) && !self.acl;
        may_read(0o044) || by_user && by_group && self.mode & 0o002 == 0
    }
}

const NOT_PRIVATE: &str = "Not everyone may read the parts, but others could read what is \
                           extracted here. Copy them to another drive first";

/// Whether nobody else can open this new file or folder. Not every drive keeps permissions.
fn only_for_user(new: &File) -> bool {
    #[cfg(test)]
    if tests::is_shared(new) {
        return false;
    }
    new.metadata()
        .is_ok_and(|m| m.uid() == me() && m.mode() & 0o077 == 0)
}

/// Whether nobody else can add something to this new folder.
fn only_changed_by_user(new: &File) -> bool {
    #[cfg(test)]
    if tests::is_shared(new) {
        return false;
    }
    new.metadata()
        .is_ok_and(|m| m.uid() == me() && m.mode() & 0o022 == 0)
}

fn me() -> u32 {
    // SAFETY: always succeeds
    unsafe { libc::geteuid() }
}

fn unreadable(e: io::Error) -> String {
    format!("Could not read the parts: {e}")
}

/// The record that ends a zip.
#[derive(Debug, PartialEq)]
struct ZipEnd {
    /// Which volume this is, from 0.
    disk: u16,
    /// Its list of files is where the record says. It isn't after volumes were put together.
    own: bool,
    /// How much further back it is, so that much is in front of the zip.
    front: u64,
}

/// A number in a zip.
fn zip_number(bytes: &[u8]) -> u64 {
    let bytes = bytes.iter().rev();
    bytes.fold(0, |n, b| n << 8 | u64::from(*b))
}

/// How a zip ends. If it doesn't, bsdtar doesn't miss the list of files, which also says which of them
/// are links or programs.
fn zip_end(zip: &File) -> io::Result<Option<ZipEnd>> {
    let len = zip.metadata()?.len();
    // (a comment can follow it, whose length is its last field)
    let mut end = vec![0; len.min(22 + u64::from(u16::MAX)) as usize];
    let start = len - end.len() as u64;
    zip.read_exact_at(&mut end, start)?;
    // Larger numbers are in another record in front of it, and between the two is one that says where that is. (If
    // something is in front of the zip, it is further back.)
    let large = |end: u64| {
        let (behind, mut place) = (end.checked_sub(20)?, [0; 20]);
        zip.read_exact_at(&mut place, behind).ok()?;
        if !place.starts_with(b"PK\x06\x07") {
            return None;
        }
        let places = [zip_number(&place[8..16]), behind.saturating_sub(56)];
        places.into_iter().find_map(|at| {
            let mut large = [0; 56];
            zip.read_exact_at(&mut large, at).ok()?;
            let ends = zip_number(&large[4..12]).checked_add(at + 12);
            (large.starts_with(b"PK\x06\x06") && ends == Some(behind)).then_some((at, large))
        })
    };
    let records = end.windows(22).enumerate().rev();
    let mut records = records.filter(|(_, record)| record.starts_with(b"PK\x05\x06"));
    Ok(records.find_map(|(at, record)| {
        let large = large(start + at as u64);
        // where the list ends, and where it should
        let (list_end, sizes) = match &large {
            Some((at, large)) => (*at, [&large[40..48], &large[48..56]]),
            None => (start + at as u64, [&record[12..16], &record[16..20]]),
        };
        let expected = zip_number(sizes[0]).saturating_add(zip_number(sizes[1]));
        let own = expected == list_end;
        let mut front = list_end.saturating_sub(expected);
        if large.is_none() {
            // (some programs only write the last digits of a large number)
            front &= u64::from(u32::MAX);
        }
        // One in the middle is from another zip in this one, unless its list ends right before it.
        let comment = zip_number(&record[20..22]) as usize;
        let ends = own || at + 22 + comment == end.len();
        let disk = zip_number(&record[4..6]) as u16;
        ends.then_some(ZipEnd { disk, own, front })
    }))
}

/// Whether these are a file in a zip. (A program that extracts a zip can also have the mark in it, so this looks at more:
/// the version that is needed, how the file is compressed, and the length of its name.)
fn is_zip_file(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04")
        && matches!(bytes[4..6], [0..=63, 0])
        && zip_number(&bytes[8..10]) < 100
        && (1..=4096).contains(&zip_number(&bytes[26..28]))
}

/// Where the first one begins of what `is_it` (it gets 32 bytes, and zeros if there are fewer), if it can have something
/// in it that begins at `end`: a zip has at least 31 bytes in front of what is in its first file.
fn find_before(
    file: &File,
    end: u64,
    is_it: impl Fn(&[u8]) -> bool,
    cancel: &AtomicBool,
) -> io::Result<Option<u64>> {
    const HEADER: usize = 32;
    let len = file.metadata()?.len();
    let end = end.saturating_sub(30);
    let mut at = 0;
    while at < end && !cancel.load(Ordering::Relaxed) {
        let starts = (end - at).min(1 << 20);
        let mut bytes = vec![0; starts as usize + HEADER - 1];
        let there = len.saturating_sub(at).min(bytes.len() as u64) as usize;
        file.read_exact_at(&mut bytes[..there], at)?;
        if let Some(i) = bytes.windows(HEADER).position(&is_it) {
            return Ok(Some(at + i as u64));
        }
        at += starts;
    }
    Ok(None)
}

/// Where the list of files of a zip is.
struct ZipList {
    start: u64,
    end: u64,
    /// How many files it should have.
    files: u64,
    /// What is in front of the zip. Its numbers don't count that.
    front: u64,
    /// bsdtar finds it, too.
    for_bsdtar: bool,
}

/// The list of files of a zip, if it is where the end of the zip says.
fn zip_list(zip: &File) -> io::Result<Option<ZipList>> {
    let number = zip_number;
    let numbers = |mut bytes: &[u8], sizes: [usize; 6]| {
        sizes.map(|size| number(bytes.split_off(..size).unwrap_or_default()))
    };
    let len = zip.metadata()?.len();
    // (all programs take the last record, but bsdtar only looks for it in the last 16 KB)
    let mut end = vec![0; len.min(22 + u64::from(u16::MAX)) as usize];
    let before = len - end.len() as u64;
    zip.read_exact_at(&mut end, before)?;
    let mut records = end.windows(22);
    let Some(at) = records.rposition(|record| record.starts_with(b"PK\x05\x06")) else {
        return Ok(None);
    };
    let mut for_bsdtar = end.len() - at < 16 << 10;
    let mut list_end = before + at as u64;
    let mut record = numbers(&end[at + 4..], [2, 2, 2, 2, 4, 4]);
    // Larger numbers are in another record. Where that is comes right before this one.
    let mut place = [0; 20];
    if let Some(at) = list_end.checked_sub(20) {
        zip.read_exact_at(&mut place, at)?;
    }
    let is_large = place.starts_with(b"PK\x06\x07");
    if is_large {
        let large_end = list_end - 20;
        list_end = number(&place[8..16]);
        let mut large = [0; 56];
        match zip.read_exact_at(&mut large, list_end) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            read => read?,
        }
        // (OneDrive says that there are 0 of them)
        let disk = number(&place[4..8]);
        // (without its mark, bsdtar 3.8.12 goes on without the list)
        for_bsdtar &= number(&place[16..20]) == 1 && large.starts_with(b"PK\x06\x06");
        let len = number(&large[4..12]);
        let is_whole = len <= 16372 && list_end + 12 + len == large_end;
        if disk != 0 || !is_whole {
            return Ok(None);
        }
        record = numbers(&large[16..], [4, 4, 8, 8, 8, 8]);
    }
    let [disk, disk_of_list, files_here, files, size, list] = record;
    // (Something can be in front of it all, for example a program that extracts it. Then the list is further back
    // than the smaller numbers say.)
    let is_there = match list.checked_add(size) {
        Some(end) if !is_large => end <= list_end,
        end => end == Some(list_end),
    };
    if disk != 0 || disk_of_list != 0 || files_here != files || !is_there {
        return Ok(None);
    }
    let start = list_end - size;
    Ok(Some(ZipList {
        start,
        end: list_end,
        files,
        front: start - list,
        for_bsdtar,
    }))
}

/// The names in the list of files of a zip. None if that isn't whole.
fn zip_names(zip: &File, cancel: &AtomicBool) -> io::Result<Option<HashSet<Vec<u8>>>> {
    let mut names = HashSet::new();
    let Some(list) = zip_list(zip)? else {
        return Ok(None);
    };
    let (mut at, mut files) = (list.start, 0);
    while at < list.end {
        if cancel.load(Ordering::Relaxed) {
            return Err(ErrorKind::Interrupted.into());
        }
        let mut file = [0; 46];
        zip.read_exact_at(&mut file, at)?;
        if !file.starts_with(b"PK\x01\x02") {
            break;
        }
        let [name, more, comment] = [28, 30, 32].map(|n| zip_number(&file[n..n + 2]));
        names.insert(ZipName::read(zip, at + 46, &file[28..32])?.name);
        at += 46 + name + more + comment;
        files += 1;
    }
    let is_whole = at == list.end && files == list.files;
    Ok(is_whole.then_some(names))
}

/// Whether bsdtar, unzip and 7-Zip find all files of a zip. What they don't, they don't mention.
///
/// bsdtar has to find the whole list of files, and to know each kind of file in it. Otherwise it goes through the zip
/// without the list, or begins somewhere in the middle of it, or fills a file with zeros. It goes by the names in front
/// of the files, and the others by those in the list. If one of the two is damaged, it can be the name of another file,
/// and then one replaces the other. If the place of a file is damaged, it can be that of another one. And bsdtar and
/// 7-Zip make a folder if the list says that it is one, whatever is in it, and unzip leaves out a file that is the name of
/// the drive.
///
/// Also how many files come out, and whether unzip has to replace one of them with a later one of the same name.
fn find_all_of_zip(zip: &File, cancel: &AtomicBool) -> io::Result<([bool; 3], usize, bool)> {
    let number = zip_number;
    let Some(list) = zip_list(zip)? else {
        return Ok(([false, true, true], 0, false));
    };
    let (mut at, mut count) = (list.start, 0u64);
    let mut places = HashSet::new();
    let mut names = [(); 3].map(|()| ZipNames::default());
    let mut find = [list.for_bsdtar, true, true];
    while at < list.end {
        if cancel.load(Ordering::Relaxed) {
            return Err(ErrorKind::Interrupted.into());
        }
        let mut file = [0; 46];
        // (a wrong length of the last name can lead to behind the end)
        match zip.read_exact_at(&mut file, at) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            read => read?,
        }
        if !file.starts_with(b"PK\x01\x02") {
            break;
        }
        // (Unix's numbers for: not given, a pipe that was read, a folder, a file, a link)
        let (by, kind) = (file[5], file[41] >> 4);
        find[0] &= by != 3 || matches!(kind, 0 | 1 | 4 | 8 | 10);
        let is_listed_folder = match by {
            3 => kind == 4,
            _ => file[38] & 0x10 != 0,
        };
        // (as unzip has it: only for DOS, Atari, OS/2 and Windows)
        let is_drive = file[38] & 8 != 0 && matches!(by, 0 | 5 | 6 | 11);
        let listed = match ZipName::read(zip, at + 46, &file[28..32]) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            listed => listed?,
        };
        // (the extra data has those that are too large for their field, in this order)
        let large = extra_field(&listed.extra, 1).unwrap_or_default();
        let mut large = large.as_chunks::<8>().0.iter();
        let [size, packed, place] = [24, 20, 42].map(|n| match number(&file[n..n + 4]) {
            n if n == u64::from(u32::MAX) => large.next().map_or(n, |n| number(n)),
            n => n,
        });
        let checksum = number(&file[16..20]);
        // If a size is damaged and says that there is nothing, it makes an empty file, or one with only zeros.
        find[0] &= (size > 0 || checksum == 0) && (packed > 0 || size == 0);
        // Two files are never in the same place. One of them would be a folder or another file now.
        if !places.insert(place) {
            find = [false; 3];
        }
        // (if there is no file where the list says, all of them mention that)
        let mut header = [0; 30];
        let place = place.saturating_add(list.front);
        if zip.read_exact_at(&mut header, place).is_ok()
            && header.starts_with(b"PK\x03\x04")
            && let Ok(own) = ZipName::read(zip, place + 30, &header[26..30])
        {
            // It is another file, for example one of a zip that is in this one. (The checksum can also be behind a file.)
            let is_damaged = own.used() != listed.used();
            if is_damaged && header[6] & 8 == 0 && number(&header[14..18]) != checksum {
                find = [false; 3];
            }
            let paths = [own.path(true, by), listed.path(false, by)];
            // (7-Zip changes less in a name than unzip, so none get the same path that don't there)
            for (i, find) in find.iter_mut().enumerate() {
                if i == 1 && is_drive {
                    *find &= size == 0;
                    continue;
                }
                let (path, other) = (&paths[i.min(1)], &paths[1 - i.min(1)]);
                // (they leave out what is in a file that is called like a folder, and unzip gives one without a name
                // that of the file before it)
                *find &= !path.is_folder || other.is_folder && (size == 0 || path.is_slashed);
                *find &= !path.parts.is_empty() || other.parts.is_empty();
                // (some programs don't write the "/" behind a folder, and unzip can't extract what is in it then)
                let is_folder = path.is_folder || i != 1 && is_listed_folder;
                let name = (!is_damaged).then(|| own.used());
                *find &= names[i].add(&path.parts, is_folder, name);
            }
            // (a name can have thousands of folders)
            if names.iter().any(|names| names.paths.len() > MOST_PATHS) {
                let e = "there are too many files and folders in it";
                return Err(io::Error::other(e));
            }
            if own.is_disputed(&header[6..8]) || listed.is_disputed(&file[8..10]) {
                (find[1], find[2]) = (false, false);
            }
            let is_file = paths.iter().all(|path| !path.is_slashed);
            if is_listed_folder && is_file && size > 0 {
                (find[0], find[2]) = (false, false);
            }
        }
        let more = [28, 30, 32].map(|n| number(&file[n..n + 2]));
        at += 46 + more.iter().sum::<u64>();
        count += 1;
    }
    // (some programs only write the last digits of a large number)
    find[0] &= at == list.end && count as u16 == list.files as u16;
    let those = names.iter().zip(find).filter(|(_, find)| *find);
    let files = those.map(|(names, _)| names.files()).min();
    Ok((find, files.unwrap_or(0), names[1].has_same))
}

/// The name of a file in a zip, which is in front of the file and in the list.
struct ZipName {
    name: Vec<u8>,
    extra: Vec<u8>,
}

impl ZipName {
    /// Read the name and the extra data that are `at` this place. `lens`: the bytes that say how long they are.
    fn read(zip: &File, at: u64, lens: &[u8]) -> io::Result<Self> {
        let [name, extra] = [&lens[..2], &lens[2..]].map(|len| zip_number(len) as usize);
        let mut name = vec![0; name + extra];
        zip.read_exact_at(&mut name, at)?;
        let extra = name.split_off(name.len() - extra);
        Ok(Self { name, extra })
    }

    /// The one in Unicode that the extra data can have, with the checksum of the other one, and which version of such data
    /// it is.
    fn unicode(&self) -> Option<(u8, &[u8])> {
        let field = extra_field(&self.extra, 0x7075)?;
        let (head, name) = field.split_at_checked(5)?;
        let mut crc = flate2::Crc::new();
        crc.update(&self.name);
        (zip_number(&head[1..]) == u64::from(crc.sum())).then_some((head[0], name))
    }

    /// The one that the programs take.
    fn used(&self) -> &[u8] {
        let name = self.unicode().map_or(&self.name[..], |(_, name)| name);
        name.split(|b| *b == 0).next().unwrap_or_default()
    }

    /// Whether unzip and 7-Zip take another one than bsdtar, which always takes the one in Unicode. `flags`: those of the
    /// file; one says that the name itself is in Unicode.
    fn is_disputed(&self, flags: &[u8]) -> bool {
        self.unicode().is_some_and(|(version, name)| {
            (version > 1 || zip_number(flags) & 1 << 11 != 0) && name != self.name
        })
    }

    /// Where bsdtar, or the others, put it when they extract it. `by`: the system on which the zip was made. Programs
    /// leave out what isn't part of a name.
    fn path(&self, is_bsdtar: bool, by: u8) -> ZipPath {
        let name = self.used();
        // (Old programs for Windows write "\\" between the folders. On Unix it can be a part of a name, but bsdtar takes
        // it for a "/" there, too.)
        let is_old = !name.contains(&b'/') && (is_bsdtar || by == 0);
        let mark = if is_old && name.contains(&b'\\') {
            b'\\'
        } else {
            b'/'
        };
        let is_folder = name.ends_with(&[mark]);
        let path = if is_bsdtar {
            without_drive(name)
        } else {
            // (";1" is the first version of a file on VMS)
            let digits = name.iter().rev().take_while(|b| b.is_ascii_digit()).count();
            let unnumbered = &name[..name.len() - digits];
            unnumbered.strip_suffix(b";").unwrap_or(name)
        };
        let parts = path.split(|b| *b == mark).map(|part| {
            let mut part = part.to_vec();
            part.retain(|b| is_bsdtar || !b.is_ascii_control() && *b != 0xff);
            part
        });
        ZipPath {
            parts: parts
                .filter(|part| !matches!(&part[..], b"" | b"." | b".."))
                .collect(),
            is_folder,
            is_slashed: name.ends_with(b"/"),
        }
    }
}

/// bsdtar leaves out what stands for a drive or a server on Windows, and all "/" in front.
fn without_drive(mut path: &[u8]) -> &[u8] {
    const SLASH: [u8; 2] = *b"/\\";
    if let [a, b, kind @ (b'.' | b'?'), c, rest @ ..] = path
        && [a, b, c].iter().all(|b| SLASH.contains(b))
    {
        path = rest;
        if *kind == b'?'
            && let Some((name, rest)) = rest.split_first_chunk::<3>()
            && name.eq_ignore_ascii_case(b"UNC")
            && rest.first().is_some_and(|b| SLASH.contains(b))
        {
            path = &rest[1..];
        }
    }
    loop {
        path = match path {
            [drive, b':', rest @ ..] if drive.is_ascii_alphabetic() => rest,
            [b'/' | b'\\', b'.', b'.', rest @ ..] | [b'/' | b'\\', b'.', rest @ ..]
                if rest.first().is_some_and(|b| SLASH.contains(b)) =>
            {
                rest
            }
            [b'/' | b'\\', rest @ ..] => rest,
            _ => return path,
        };
    }
}

/// The path of a file in a zip.
struct ZipPath {
    parts: Vec<Vec<u8>>,
    /// It is called like a folder.
    is_folder: bool,
    /// (and not only with a "\\")
    is_slashed: bool,
}

/// How many different paths Filespace remembers for a zip, so that its list doesn't fill the memory (that is up to 300 MB).
const MOST_PATHS: usize = if cfg!(test) { 200_000 } else { 3_500_000 };

/// The paths in a zip, for finding two files that would get the same one: because a damaged name is now that of another
/// file, or because a program changes the names.
#[derive(Default)]
struct ZipNames {
    /// (only a number for each path, because there can be millions of them)
    paths: HashMap<u64, ZipItem>,
    hasher: RandomState,
    /// Two files have the same name, and not by mistake.
    has_same: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum ZipItem {
    Folder,
    /// With a number for its name, if that isn't damaged.
    File(Option<u64>),
}

impl ZipNames {
    /// Add a path, and the folders that it is in. `name`: the whole name, if it isn't damaged. `false` if one file would
    /// replace another one. (The last one with the same name counts.)
    fn add(&mut self, path: &[Vec<u8>], is_folder: bool, name: Option<&[u8]>) -> bool {
        let name = name.map(|name| self.hasher.hash_one(name));
        let (mut fits, mut number) = (true, 0);
        for (i, part) in path.iter().enumerate() {
            number = self.hasher.hash_one((number, part));
            let item = match i + 1 == path.len() && !is_folder {
                true => ZipItem::File(name),
                false => ZipItem::Folder,
            };
            let had = self.paths.insert(number, item);
            fits &= had.is_none_or(|had| had == item && item != ZipItem::File(None));
            self.has_same |= had.is_some() && item != ZipItem::Folder;
        }
        fits
    }

    /// How many of the paths are those of files.
    fn files(&self) -> usize {
        let items = self.paths.values();
        items.filter(|item| **item != ZipItem::Folder).count()
    }
}

/// The field with this number in the extra data of a file in a zip.
fn extra_field(mut extra: &[u8], number: u64) -> Option<&[u8]> {
    while let Some((head, rest)) = extra.split_first_chunk::<4>() {
        let (field, rest) = rest.split_at_checked(zip_number(&head[2..]) as usize)?;
        if zip_number(&head[..2]) == number {
            return Some(field);
        }
        extra = rest;
    }
    None
}

#[derive(Debug, Default, PartialEq)]
struct TarLook {
    /// It stops in the middle of something, or before its end. `false` too if it can't be told, because the file isn't
    /// understood.
    is_cut: bool,
    /// How many files and links have to come out of it, or 0 if that can't be told.
    files: usize,
}

/// `needs_end`: it is also cut without the empty block that ends it, which some programs don't write.
fn look_at_tar(tar: &File, needs_end: bool, cancel: &AtomicBool) -> io::Result<TarLook> {
    let len = tar.metadata()?.len();
    let mut from = (tar, 0);
    let read = |(tar, at): &mut (&File, u64), size: u64| {
        let mut bytes = vec![0; size.min(len.saturating_sub(*at)) as usize];
        tar.read_exact_at(&mut bytes, *at)?;
        *at += size;
        Ok(bytes)
    };
    let skip = |(_, at): &mut (&File, u64), size: u64| {
        *at = at.saturating_add(size);
        Ok(*at <= len)
    };
    look_through_tar(&mut from, read, skip, needs_end, cancel)
}

/// The same for what a program extracts meanwhile.
fn look_at_tar_stream(
    tar: &mut impl Read,
    needs_end: bool,
    cancel: &AtomicBool,
) -> io::Result<TarLook> {
    let read = |tar: &mut _, size| {
        let mut bytes = Vec::new();
        Read::take(tar, size).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let skip =
        |tar: &mut _, size| Ok(io::copy(&mut Read::take(tar, size), &mut io::sink())? == size);
    look_through_tar(tar, read, skip, needs_end, cancel)
}

/// See [`look_at_tar`]. `read` returns fewer bytes only at the end, and `skip` whether there were so many.
fn look_through_tar<T: ?Sized>(
    tar: &mut T,
    read: impl Fn(&mut T, u64) -> io::Result<Vec<u8>>,
    skip: impl Fn(&mut T, u64) -> io::Result<bool>,
    needs_end: bool,
    cancel: &AtomicBool,
) -> io::Result<TarLook> {
    const BLOCK: u64 = 512;
    /// (A longer one isn't read: nothing in it is about the size or the name of a file.)
    const LONGEST: u64 = 1 << 20;
    let cut = || TarLook {
        is_cut: true,
        files: 0,
    };
    let mut names = TarNames::default();
    let mut is_first = true;
    // from an extended header, for the next file
    let (mut long_size, mut long_name) = (None, None::<(u8, Vec<u8>)>);
    // what such headers are about is still to come
    let mut is_pending = false;
    while !cancel.load(Ordering::Relaxed) {
        let header = read(tar, BLOCK)?;
        let Ok(header) = <[u8; BLOCK as usize]>::try_from(&header[..]) else {
            // (nothing says that something so short is a tar)
            return Ok(TarLook {
                is_cut: needs_end || is_pending || !is_first && !header.is_empty(),
                files: names.files(),
            });
        };
        is_first = false;
        if header.iter().all(|b| *b == 0) {
            return Ok(TarLook {
                is_cut: is_pending,
                files: names.files(),
            });
        }
        if !is_tar_header(&header) {
            return Ok(TarLook::default());
        }
        is_pending = match header[156] {
            b'x' | b'L' | b'K' => true,
            // (about all that follow)
            b'g' => is_pending,
            _ => false,
        };
        let size = match &header[124..136] {
            // too large for octal digits
            [0x80, high @ .., _, _, _, _, _, _, _, _] if high.iter().all(|b| *b == 0) => {
                Some(u64::from_be_bytes(header[128..136].try_into().unwrap()))
            }
            digits => octal(digits),
        };
        let Some(mut size) = size else {
            return Ok(TarLook::default());
        };
        let mut had = 0;
        match header[156] {
            kind @ (b'x' | b'g' | b'L') if size <= LONGEST => {
                // (if it is cut in there, that shows below)
                let text = read(tar, size)?;
                had = text.len() as u64;
                // (the other name of a file with holes is a made up one)
                let name = extended(&text, b"GNU.sparse.name");
                let name = name.or_else(|| extended(&text, b"path"));
                let name = match kind {
                    b'L' => Some(until_zero(&text)),
                    _ => name,
                };
                // (one name for all files: GNU tar goes by it, and others don't. Nor do they agree which of two counts. And
                // if an extended header comes after another one, GNU tar forgets the first, with the name in it.)
                let before = long_name.as_ref().map(|(kind, _)| *kind);
                names.are_unsure |= name.is_some() && (kind == b'g' || before.is_some())
                    || kind == b'x' && before == Some(b'x');
                long_name = name.map(|name| (kind, name.to_vec())).or(long_name);
                if kind == b'x' {
                    let number = |value| std::str::from_utf8(value).ok()?.parse().ok();
                    long_size = extended(&text, b"size").and_then(number);
                }
            }
            // other extra headers: the size of a file may still be to come
            kind @ (b'x' | b'g' | b'L' | b'K') => names.are_unsure |= kind != b'K',
            // links, devices and folders have no content
            b'1'..=b'6' => (size, long_size) = (0, None),
            kind => {
                size = long_size.take().unwrap_or(size);
                // The map of a file with holes can go on in more blocks.
                let mut more = kind == b'S' && header[482] != 0;
                while more && !cancel.load(Ordering::Relaxed) {
                    let map = read(tar, BLOCK)?;
                    if map.len() < BLOCK as usize {
                        return Ok(cut());
                    }
                    more = map[504] != 0;
                }
            }
        }
        if !matches!(header[156], b'x' | b'g' | b'L' | b'K') {
            names.add(&header, long_name.take().map(|(_, name)| name));
        }
        match size.checked_next_multiple_of(BLOCK) {
            Some(size) if skip(tar, size - had)? => {}
            _ => return Ok(cut()),
        }
    }
    Ok(TarLook::default())
}

/// The value of `key` in an extended header, which has lines like "20 size=9663676416".
fn extended<'a>(mut text: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut last = None;
    while let Some(space) = text.iter().position(|b| *b == b' ') {
        let len: usize = std::str::from_utf8(&text[..space]).ok()?.parse().ok()?;
        let line = text.get(space + 1..len)?.strip_suffix(b"\n")?;
        let value = line.strip_prefix(key).and_then(|v| v.strip_prefix(b"="));
        last = value.or(last);
        text = &text[len..];
    }
    last
}

fn until_zero(text: &[u8]) -> &[u8] {
    text.split(|b| *b == 0).next().unwrap_or_default()
}

/// The files in a tar. Programs can make one file of two: bsdtar takes "A: x" and "B: x" for " x", and some drives "a"
/// and "A" for the same. None of them mentions that.
#[derive(Default)]
struct TarNames {
    paths: ZipNames,
    /// How many files there are can't be told from the names.
    are_unsure: bool,
}

impl TarNames {
    /// Add what this `header` is for. `long`: its name, if that was in another one before.
    fn add(&mut self, header: &[u8; 512], long: Option<Vec<u8>>) {
        if self.are_unsure {
            return;
        }
        let is_folder = match header[156] {
            b'\0' | b'0'..=b'4' | b'6' | b'7' | b'S' => false,
            b'5' | b'D' => true,
            // the name of the tar
            b'V' => return,
            // (the rest of a file from another tar, or something unknown)
            _ => return self.are_unsure = true,
        };
        let name = long.unwrap_or_else(|| {
            let (name, before) = (until_zero(&header[..100]), until_zero(&header[345..500]));
            // (the old format of GNU tar has something else there)
            match &header[257..263] == b"ustar\0" && !before.is_empty() {
                true => [before, b"/", name].concat(),
                false => name.to_vec(),
            }
        });
        let parts = name.split(|b| *b == b'/').map(<[u8]>::to_vec);
        let parts: Vec<_> = parts.filter(|p| !matches!(&p[..], b"" | b".")).collect();
        // (In old tars, only the slash makes a folder of a file. Of a sparse one, GNU tar makes a file, and bsdtar a
        // folder.)
        let has_slash = name.ends_with(b"/");
        let is_folder = is_folder || has_slash && matches!(header[156], b'\0' | b'0' | b'7');
        // (A file that comes again replaces the first one. But if a link or a file gets the place of a folder, what was in
        // there is gone, or somewhere else.)
        let fits = self.paths.add(&parts, is_folder, Some(b""));
        let is_odd = parts.is_empty() && !is_folder
            || parts.iter().any(|part| part == b"..")
            || has_slash && header[156] == b'S';
        self.are_unsure |= !fits || is_odd || self.paths.paths.len() > MOST_PATHS;
        if self.are_unsure {
            self.paths = ZipNames::default();
        }
    }

    fn files(&self) -> usize {
        match self.are_unsure {
            true => 0,
            false => self.paths.files(),
        }
    }
}

impl Drop for Whole {
    fn drop(&mut self) {
        if self.joined.is_some()
            && let [file] = &self.files[..]
            // (sshfs can do that by the name, and another file could have that by now)
            && !super::ops_ident::can_be_fuse(&inside(file))
        {
            // (nothing of it stays if someone else moved the folder)
            let _ = file.set_len(0);
        }
        // A network drive keeps a file that is still open under another name, and so the folder.
        self.files.clear();
        let joined = self.joined.as_ref().map(|(folder, made)| (folder, *made));
        for (folder, made) in joined.into_iter().chain([(&self.folder, self.made)]) {
            let _ = super::ops_ident::remove_dir_tree(folder, Some(made), true);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Command plans

/// What has to be looked at when a program has made an archive.
#[derive(Clone, Copy, Debug)]
enum Check {
    /// It says by itself if it can't read something.
    Nothing,
    /// The names in the archive.
    Names,
    /// Whether everything is still there: something can have gone before the program has started.
    AreThere,
}

/// Whether the `item` of [`look_at_all`] in the folder `around` isn't there any more, or is something else. On a
/// network drive, another computer can have moved it, and this one doesn't always know that for some seconds.
fn is_gone(look: &mut LastLook, around: &Path, item: &[u8]) -> bool {
    // (with a "/" behind it, a link to a folder would be one)
    let folder = item.strip_suffix(b"/");
    let path = around.join(OsStr::from_bytes(folder.unwrap_or(item)));
    !look
        .at(&path)
        .is_ok_and(|now| now.is_dir() == folder.is_some())
}

fn unless_canceled(cancel: &AtomicBool) -> Result<(), ToolErr> {
    match cancel.load(Ordering::Relaxed) {
        true => Err(ToolErr::Canceled),
        false => Ok(()),
    }
}

/// One way to run a tool.
#[derive(Clone, Debug)]
struct Plan {
    argv: Vec<OsString>,
    cwd: Option<PathBuf>,
    /// Read stdin from this file.
    stdin: Option<PathBuf>,
    /// Redirect stdout into this (new) file. If the program fails, it is removed again.
    stdout: Option<PathBuf>,
    /// Open files that stay open in the program.
    files: Vec<RawFd>,
    /// What it opens instead of the archive, and how that is called.
    input: Option<(PathBuf, PathBuf)>,
    /// What it has to pack, with the names that this gets in a zip, and how to find out whether it has.
    items: Rc<Vec<Vec<u8>>>,
    check: Check,
    /// Whether the program has run, or still does.
    started: std::cell::Cell<bool>,
}

impl Plan {
    fn new(prog: &Path, args: &[&OsStr]) -> Plan {
        let mut argv = vec![prog.as_os_str().to_os_string()];
        argv.extend(args.iter().map(|a| a.to_os_string()));
        Plan {
            argv,
            cwd: None,
            stdin: None,
            stdout: None,
            files: Vec::new(),
            input: None,
            items: Default::default(),
            check: Check::Nothing,
            started: Default::default(),
        }
    }
    fn cwd(mut self, d: &Path) -> Plan {
        self.cwd = Some(d.to_path_buf());
        self
    }
    fn stdin(mut self, f: &Path) -> Plan {
        self.stdin = Some(f.to_path_buf());
        self
    }
    fn stdout(mut self, f: &Path) -> Plan {
        self.stdout = Some(f.to_path_buf());
        self
    }
    /// Open the file `out`, which is one of the arguments, for the program. In a folder others can write to
    /// (on some drives, that is every folder), that name can lead to another file by the time the program opens
    /// it. Returns whether the program can do that: 7-Zip can't.
    fn open_output(&mut self, out: &Path) -> bool {
        let in_the_way = |dir: &PathBuf| match fs::metadata(dir.join("-")) {
            Ok(m) => !m.is_file(),
            Err(e) => e.kind() != ErrorKind::NotFound,
        };
        let opened = match self.tool().as_str() {
            "7z" | "7zz" | "7za" => return false,
            // GNU tar only fills up what it writes to "-" with zeros if something has that name. bsdtar always
            // does, and some systems call it tar.
            "tar" if is_gnu_tar(&self.argv[0]) && !self.cwd.iter().any(in_the_way) => "-",
            "tar" | "bsdtar" => "/dev/stdout",
            _ => "-",
        };
        let arg = self.argv.iter_mut().find(|arg| **arg == *out);
        *arg.unwrap() = opened.into();
        self.stdout = Some(out.to_path_buf());
        true
    }
    /// Let the program have the open `file`, which was looked at, and not the name of the `archive`. Another file could
    /// get that, and some take it for a pattern: for unzip, "a[1].zip" is "a1.zip", if there is one. The file has to
    /// stay open until the program is done. After an error, the program can't be used.
    fn open_input(&mut self, archive: &Path, file: &File, comp: Option<Comp>) -> io::Result<()> {
        if let Some(stdin) = &mut self.stdin {
            *stdin = inside(file);
            return Ok(());
        }
        match self.tool().as_str() {
            "bsdtar" | "unzip" => {}
            "tar" => {
                // (If it starts with something to skip, GNU tar only knows this from its name.)
                if comp == Some(Comp::Zst) {
                    self.argv.insert(1, "--zstd".into());
                }
            }
            "unrar" => {
                let start = start_of_rar(file)?.map_or(0, |(at, _)| at);
                // Beside the first volume, "x.rar", it looks for "x.r00".
                if is_volume(file, start) == Some(true) {
                    let special = |c: &u8| b"*?".contains(c);
                    if archive.as_os_str().as_encoded_bytes().iter().any(special) {
                        let why = "unrar takes “*” and “?” for a pattern. Rename the parts, or the folder, without them";
                        return Err(io::Error::other(why));
                    }
                    return Ok(());
                }
            }
            // (7-Zip calls some files after the archive)
            _ => return Ok(()),
        }
        if let Some(arg) = self.argv.iter_mut().find(|arg| **arg == *archive) {
            let open = inside(file);
            *arg = open.clone().into();
            self.files.push(file.as_raw_fd());
            self.input = Some((open, archive.to_path_buf()));
        }
        Ok(())
    }
    /// zip leaves out what it can't read any more since Filespace has looked at it. And if a name has the character
    /// 127, it writes that in a way that programs can't read: where the language en_US.UTF-8 is installed, it breaks
    /// the whole list with it, elsewhere bsdtar leaves out this file.
    fn has_all(&self, zip: Option<&File>, cancel: &AtomicBool) -> Result<(), ToolErr> {
        let zip = match (self.check, zip) {
            (Check::Names, Some(zip)) => zip,
            (Check::AreThere, _) => return self.are_there(cancel),
            _ => return Ok(()),
        };
        let failed = |e: io::Error| match cancel.load(Ordering::Relaxed) {
            true => ToolErr::Canceled,
            false => ToolErr::Failed(format!("zip: {}", super::ops::io_msg(&e))),
        };
        let packed = zip_names(zip, cancel).map_err(failed)?;
        if packed.is_none() && self.items.is_empty() {
            return Err(ToolErr::Failed("zip: the archive can't be read".into()));
        }
        let packed = packed.unwrap_or_default();
        let all = self.items.iter().chain(&packed);
        let odd: HashSet<_> = all.filter(|name| name.contains(&0x7f)).collect();
        let is_missing = |item: &&Vec<u8>| !packed.contains(*item);
        let mut missing: Vec<_> = match odd.is_empty() {
            true => self.items.iter().filter(is_missing).collect(),
            false => odd.into_iter().collect(),
        };
        missing.sort();
        let Some(first) = missing.first() else {
            return unless_canceled(cancel);
        };
        let name = String::from_utf8_lossy(first.strip_suffix(b"/").unwrap_or(first));
        let more = match missing.len() - 1 {
            0 => String::new(),
            1 => " and 1 more item".into(),
            n => format!(" and {n} more items"),
        };
        Err(ToolErr::Failed(format!(
            "zip: “{name}”{more} could not be packed"
        )))
    }
    fn are_there(&self, cancel: &AtomicBool) -> Result<(), ToolErr> {
        let around = self.cwd.as_deref().unwrap_or(Path::new("/"));
        let mut look = LastLook::default();
        for item in self.items.iter() {
            unless_canceled(cancel)?;
            if is_gone(&mut look, around, item) {
                let name = String::from_utf8_lossy(item.strip_suffix(b"/").unwrap_or(item));
                let why = format!("“{name}” was moved, replaced or deleted in the meantime");
                return Err(ToolErr::Failed(why));
            }
        }
        unless_canceled(cancel)
    }
    fn tool(&self) -> String {
        Path::new(&self.argv[0])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

fn is_gnu_tar(tar: &OsStr) -> bool {
    let mut ask = Command::new(tar);
    let said = ask.arg("--version").stdin(Stdio::null()).output();
    said.is_ok_and(|said| String::from_utf8_lossy(&said.stdout).contains("GNU tar"))
}

/// Fedora and Debian also have another program by that name, unrar-free: it reads only one volume, and doesn't
/// mention that there are more, or that the end of the archive is missing.
fn is_unrar(unrar: &Path) -> bool {
    let mut ask = Command::new(unrar);
    // (without -cfg-, ~/.rarrc can keep it from saying who made it)
    let said = ask.arg("-cfg-").stdin(Stdio::null()).output();
    said.is_ok_and(|said| String::from_utf8_lossy(&said.stdout).contains("Alexander Roshal"))
}

fn s(x: &str) -> &OsStr {
    OsStr::new(x)
}

/// This item of the folder that a program runs in, as its argument. Without the "./", "-" is what zip reads
/// from its input, and for bsdtar "@x" is what is in the archive x, "-Cx" a change to the folder x, "c:x" and
/// "\x" the item x, and "x\y" in a ZIP that it extracts the item y in the folder x.
fn as_argument(name: &OsStr) -> OsString {
    let has_meaning = matches!(name.as_encoded_bytes(), [b'-' | b'@', ..] | [_, b':', ..]);
    if has_meaning || has_backslash(name) {
        Path::new(".").join(name).into()
    } else {
        name.into()
    }
}

fn has_backslash(name: &OsStr) -> bool {
    name.as_encoded_bytes().contains(&b'\\')
}

fn comp_tool(t: &Tools, c: Comp) -> Option<&PathBuf> {
    match c {
        Comp::None => None,
        Comp::Gz => t.gzip.as_ref(),
        Comp::Xz => t.xz.as_ref(),
        Comp::Bz2 => t.bzip2.as_ref(),
        Comp::Zst => t.zstd.as_ref(),
    }
}

/// Candidate commands to extract `a` into the (empty) folder `t`, which they run in, best first.
/// Single compressed files are decompressed into `single_out`. `has_same`: see [`find_all_of_zip`].
fn extract_plans(
    tools: &Tools,
    kind: Kind,
    archive: &Path,
    t: &Path,
    single_out: &Path,
    has_same: bool,
) -> Vec<Plan> {
    let a = archive.as_os_str();
    let mut out = Vec::new();
    let bsdtar = |out: &mut Vec<Plan>| {
        if let Some(b) = &tools.bsdtar {
            out.push(Plan::new(b, &[s("-x"), s("-f"), a]));
        }
    };
    let sevenz = |out: &mut Vec<Plan>| {
        if let Some(z) = &tools.sevenz {
            // (-spd: "*" and "?" in the name are no pattern)
            let mut args = ["x", "-spd", "-y", "-bd", "-bb0", "--"].map(s).to_vec();
            // Which one of the file systems it reads would go by the name.
            if let Kind::Disc(image) = kind {
                let is_udf = image == Image::Udf;
                args.insert(1, s(if is_udf { "-tudf" } else { "-tiso" }));
            }
            args.push(a);
            out.push(Plan::new(z, &args));
        }
    };
    match kind {
        Kind::Tar(c) => {
            bsdtar(&mut out);
            if let Some(tar) = &tools.tar
                && (c == Comp::None || comp_tool(tools, c).is_some())
            {
                out.push(Plan::new(tar, &[s("-x"), s("-f"), a]));
            }
        }
        Kind::Zip => {
            bsdtar(&mut out);
            if let Some(u) = &tools.unzip {
                // (if two files have the same name, the last one counts, as for the others)
                let replace = s(if has_same { "-o" } else { "-n" });
                out.push(Plan::new(u, &[s("-qq"), replace, a]));
            }
            // 7-Zip's path hardening is the weakest: only when bsdtar can't have looked first
            if tools.bsdtar.is_none() {
                sevenz(&mut out);
            }
        }
        Kind::SevenZ | Kind::Iso | Kind::Disc(Image::Iso) => {
            bsdtar(&mut out);
            sevenz(&mut out);
        }
        Kind::Disc(Image::Links | Image::UdfAndLinks) => bsdtar(&mut out),
        Kind::Disc(Image::Udf) => sevenz(&mut out),
        Kind::Disc(Image::OddLinks) => {}
        Kind::Rar => {
            if let Some(u) = &tools.unrar {
                // (-cfg-: ~/.rarrc can say to leave files out)
                let args = [
                    s("x"),
                    s("-cfg-"),
                    s("-idq"),
                    s("-p-"),
                    s("-o-"),
                    s("-y"),
                    s("--"),
                    a,
                ];
                out.push(Plan::new(u, &args));
            }
            sevenz(&mut out);
            // (for something else that has this name)
            bsdtar(&mut out);
        }
        Kind::Single(c) => {
            if let Some(d) = comp_tool(tools, c) {
                let mut args = vec![s("-d"), s("-c")];
                if c == Comp::Zst {
                    args.push(s("-q"));
                }
                // (zstd opens no links, and the joined pieces are one)
                out.push(Plan::new(d, &args).stdin(archive).stdout(single_out));
            }
            if c != Comp::Zst {
                sevenz(&mut out);
            }
        }
    }
    out.into_iter().map(|plan| plan.cwd(t)).collect()
}

/// Whether everything in there can be found, for zip: it leaves out an item that is gone, and what it can't get
/// at in a folder, and doesn't say so. Returns the names that the files, folders and links in there get in a zip,
/// and the names of what doesn't get into one: pipes, sockets and devices.
fn look_at_all(
    source: &Path,
    cancel: &AtomicBool,
) -> Result<(Vec<Vec<u8>>, Vec<OsString>), String> {
    let (mut items, mut special) = (Vec::new(), Vec::new());
    let around = source.parent().unwrap_or(source);
    for entry in walkdir::WalkDir::new(source).follow_root_links(false) {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELED.into());
        }
        let look = |e: walkdir::DirEntry| e.metadata().map(|meta| (e.into_path(), meta));
        let e = match entry.and_then(look) {
            Ok((path, meta)) => {
                let name = path.strip_prefix(around).unwrap_or(&path);
                let mut name = name.as_os_str().as_bytes().to_vec();
                if meta.is_dir() {
                    name.push(b'/');
                }
                match meta.is_dir() || meta.is_file() || meta.is_symlink() {
                    true => items.push(name),
                    false => special.push(OsString::from_vec(name)),
                }
                continue;
            }
            Err(e) => e,
        };
        let why = e.io_error();
        // (Another program is at work in there.)
        if e.depth() > 0 && why.is_some_and(|e| e.kind() == ErrorKind::NotFound) {
            continue;
        }
        let name = e.path().and_then(Path::file_name).unwrap_or_default();
        let why = why.map_or(e.to_string(), super::ops::io_msg);
        let name = name.to_string_lossy();
        return Err(format!("“{name}” could not be read: {why}"));
    }
    Ok((items, special))
}

/// Candidate commands to write archive `out` from `names` (relative to the plan's cwd). There are pipes and the like
/// in there with the names `special`.
fn compress_plans(
    tools: &Tools,
    format: ArchiveFormat,
    out: &Path,
    names: &[OsString],
    special: &[OsString],
) -> Vec<Plan> {
    let o = out.as_os_str();
    let with_names = |mut p: Plan| {
        p.argv.push("--".into());
        p.argv.extend(names.iter().cloned());
        p
    };
    let mut v = Vec::new();
    // 7-Zip opens the archive by its name, and would copy what is in one that someone else has put there
    // (-up0q0). It would also follow links (-snl), and take "*" and "?" in names for anything (-spd). For a ZIP, it
    // would open a pipe and wait for a program that writes to it, so it leaves out what the others can't put there.
    let sevenz = |z: &Path, kind: &str| {
        let args = ["a", kind, "-up0q0", "-snl", "-spd", "-y", "-bd", "-bb0"];
        let mut plan = Plan::new(z, &args.map(s));
        let without = |name: &OsString| {
            let mut without = OsString::from("-x!");
            without.push(name);
            without
        };
        plan.argv.extend(special.iter().map(without));
        plan.argv.push(o.into());
        with_names(plan)
    };
    let tar_flag = |f: ArchiveFormat| match f {
        ArchiveFormat::TarGz => Some((s("-z"), Comp::Gz)),
        ArchiveFormat::TarXz => Some((s("-J"), Comp::Xz)),
        ArchiveFormat::TarZst => Some((s("--zstd"), Comp::Zst)),
        _ => None,
    };
    match format {
        ArchiveFormat::Zip => {
            if let Some(b) = &tools.bsdtar {
                v.push(with_names(Plan::new(
                    b,
                    &[s("-c"), s("--format"), s("zip"), s("-f"), o],
                )));
            }
            if let Some(z) = &tools.zip {
                // (with -q, it wouldn't say that it couldn't read a file to its end)
                v.push(with_names(Plan::new(z, &[s("-r"), s("-y"), o])));
            }
            if let Some(z) = &tools.sevenz {
                v.push(sevenz(z, "-tzip"));
            }
        }
        ArchiveFormat::SevenZ => {
            if let Some(z) = &tools.sevenz {
                v.push(sevenz(z, "-t7z"));
            }
            if let Some(b) = &tools.bsdtar {
                v.push(with_names(Plan::new(
                    b,
                    &[s("-c"), s("--format"), s("7zip"), s("-f"), o],
                )));
            }
        }
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarZst => {
            let flag = tar_flag(format);
            let mut args = vec![s("-c")];
            args.extend(flag.map(|f| f.0));
            args.extend([s("-f"), o]);
            if let Some(t) = &tools.tar
                && flag.is_none_or(|(_, c)| comp_tool(tools, c).is_some())
            {
                let mut args = args.clone();
                // (for GNU tar, "\101" is an "A"; others that are called tar don't know this option)
                if names.iter().any(|name| has_backslash(name)) {
                    args.push(s("--no-unquote"));
                }
                v.push(with_names(Plan::new(t, &args)));
            }
            if let Some(b) = &tools.bsdtar {
                v.push(with_names(Plan::new(b, &args)));
            }
        }
    }
    v
}

// ---------------------------------------------------------------------------------------------
// Running tools

/// Why a tool run failed.
#[derive(Debug, PartialEq)]
enum ToolErr {
    Canceled,
    /// The tool could not be started (missing, not executable).
    NotRun(String),
    /// The tool ran but cannot read this archive's format (nothing else went wrong).
    Unsupported(String),
    /// Anything else, including refusing unsafe members.
    Failed(String),
}

/// Try `plans` in order until one succeeds and has done all; `reset` undoes partial output between attempts.
/// The next plan is tried only after a tool could not run, could not read the format, or left something out,
/// unless `any_failure` (then after every failure). Returns the final failure's message, or
/// the first one's when every tool merely could not do it. For the file, see [`run_tool`].
fn run_plans(
    plans: &[Plan],
    cancel: &AtomicBool,
    reset: impl Fn() -> bool,
    has_done_all: impl Fn() -> Result<(), String>,
    any_failure: bool,
) -> Result<Option<FileId>, String> {
    let mut first_err = None;
    for (i, p) in plans.iter().enumerate() {
        if i > 0 && !reset() {
            break;
        }
        match run_tool(p, cancel) {
            Ok(made) => match has_done_all() {
                Ok(()) => return Ok(made),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            },
            Err(ToolErr::Canceled) => return Err(CANCELED.into()),
            Err(ToolErr::NotRun(e) | ToolErr::Unsupported(e)) => {
                first_err.get_or_insert(e);
            }
            Err(ToolErr::Failed(e)) if any_failure => {
                first_err.get_or_insert(e);
            }
            Err(ToolErr::Failed(e)) => return Err(e),
        }
    }
    Err(first_err.unwrap_or_else(|| "No suitable program found".into()))
}

/// Whole lines (trimmed) with which tools other than bsdtar report that the file is not an
/// archive they can open. Matched as whole lines so a member name cannot fake them.
const NOT_AN_ARCHIVE: &[&str] = &[
    "Is not archive",
    "Can not open the file as archive",
    "End-of-central-directory signature not found.  Either this file is not",
];

/// What gzip and bzip2 say if they stop before the end of a file. Such a file can have several parts, one after the
/// other, and if the beginning of one is damaged, they take it for something else. The programs that extract a tar don't
/// always miss the rest.
const BEHIND: &str = "trailing garbage";

/// The error if bsdtar would lose something in a .7z.
const NOT_IN_7Z: &str = "Some names or links can't be in a .7z archive without 7-Zip. Install it and start Filespace \
                         again, or make a .tar.gz archive.";

/// What zstd says about a file for which it would need too much memory. That is no damage.
const TOO_MUCH: &str = "too much memory";

/// Did the tool fail only because it cannot open the archive's format? For bsdtar (which
/// refuses unsafe members where its fallbacks would not) only the archive-open failure counts,
/// as the sole output: then no member was read, let alone refused. Member-level errors are
/// never a reason to fall back, since their text includes attacker-chosen member names.
fn only_unsupported(tool: &str, lines: &[&str], truncated: bool) -> bool {
    if truncated {
        return false;
    }
    if tool == "bsdtar" {
        return lines == ["bsdtar: Error opening archive: Unrecognized archive format"];
    }
    // the others strip unsafe paths instead of refusing, or are followed only by bsdtar
    lines.iter().any(|l| NOT_AN_ARCHIVE.contains(l))
}

/// The number of a drive, and that of a file on it.
type FileId = (u64, u64);

/// Which file is called `p`. A link isn't one.
fn file_at(p: &Path) -> Option<FileId> {
    let now = super::ops_ident::look_anew(p).ok();
    now.filter(|m| m.is_file()).map(|m| (m.dev(), m.ino()))
}

/// Is the file `made` still the one that is called `p`? For the last look before that is removed.
fn is_still(p: &Path, made: FileId) -> bool {
    let now = LastLook::default().at_last(p);
    now.is_ok_and(|now| now.is_file() && (now.dev(), now.ino()) == made)
}

/// Remove the open `file`, which was `made` and seems to be the one at `out`. sshfs has a number for each name, and
/// remembers for a while which file had it. But it has to ask the server what has a new name, and if that starts with
/// what was just written to ours, it is ours. (Ours isn't emptied before: with an option of sshfs, that would empty
/// what has the name by now.)
fn remove_output(out: &Path, file: File, made: FileId) {
    if !is_on_sshfs(out) {
        // (a server only forgets a file that is closed)
        drop(file);
        if is_still(out, made) {
            let _ = fs::remove_file(out);
        }
        return;
    }
    let aside = super::ops::passing_name(out.parent().unwrap_or(out), out);
    let mark = aside.as_os_str().as_bytes();
    let marked = file.write_all_at(mark, 0);
    drop(file);
    if marked.is_err() || fs::rename(out, &aside).is_err() {
        return;
    }
    // (With an option of sshfs, this computer remembers under a name what was written to ours, also after that was
    // replaced, and takes that for the answer if the server gives none. It moves along with a rename, and can come back
    // as long as another program here has ours open. So the file is read by a second name, of which nothing is known.)
    let second = super::ops::passing_name(out.parent().unwrap_or(out), out);
    let is_ours = || {
        if file_at(&aside).is_none() || fs::hard_link(&aside, &second).is_err() {
            return Ok(false);
        }
        let now = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&second);
        let mut text = Vec::new();
        let read = now.and_then(|now| now.take(mark.len() as u64).read_to_end(&mut text));
        fs::remove_file(&second)?;
        read.map(|_| text == mark)
    };
    if is_ours().unwrap_or(false) {
        let _ = fs::remove_file(&aside);
    } else {
        let _ = super::ops::give_back(&aside, out);
    }
}

/// (Also if that can't be found out.)
fn is_on_sshfs(p: &Path) -> bool {
    let drive = LastLook::default().is_on_sshfs(p);
    drive.unwrap_or(true)
}

/// Run one tool, and make the file for its output, if it gets one. Returns which one that is.
fn run_tool(plan: &Plan, cancel: &AtomicBool) -> Result<Option<FileId>, ToolErr> {
    let Some(out) = &plan.stdout else {
        let done = run_with(plan, None, cancel);
        return done
            .and_then(|()| plan.has_all(None, cancel))
            .map(|()| None);
    };
    let failed = |e: String| {
        let name = out.file_name().unwrap_or_default().to_string_lossy();
        ToolErr::Failed(format!("{name}: {e}"))
    };
    let file = File::create_new(out).map_err(|e| failed(e.to_string()))?;
    let result = run_with(plan, Some(&file), cancel);
    // Someone else who may write to that folder can have put something else in its place. That is left alone,
    // and doesn't count as what the program has made.
    let made = file.metadata().map(|m| (m.dev(), m.ino())).ok();
    let made = made.filter(|made| file_at(out) == Some(*made));
    let result = result.and_then(|()| match made {
        Some(_) => plan.has_all(Some(&file), cancel),
        None => Ok(()),
    });
    if let (Err(_), Some(made)) = (&result, made) {
        remove_output(out, file, made);
    } else {
        // (a server only forgets a file that is closed)
        drop(file);
    }
    result?;
    made.map(Some)
        .ok_or_else(|| failed(super::ops_ident::TAKEN.into()))
}

/// Run one tool in its own session, polling for exit and killing its process group on cancel.
fn run_with(plan: &Plan, stdout: Option<&File>, cancel: &AtomicBool) -> Result<(), ToolErr> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ToolErr::Canceled);
    }
    let tool = plan.tool();
    let mut cmd = Command::new(&plan.argv[0]);
    cmd.args(&plan.argv[1..]).stderr(Stdio::piped());
    // Somebody can have set options for their own commands there, which leave something out or keep quiet about it.
    for options in [
        "ZIP",
        "ZIPOPT",
        "UNZIP",
        "UNZIPOPT",
        "TAR_OPTIONS",
        "TAR_READER_OPTIONS", // (bsdtar)
        "TAR_WRITER_OPTIONS",
        "RARINISWITCHES",
    ] {
        cmd.env_remove(options);
    }
    // (Their options for how small an archive gets, and how fast, are fine.)
    if plan.argv.get(1).is_none_or(|arg| arg != "-c") {
        for options in ["XZ_OPT", "XZ_DEFAULTS", "GZIP", "BZIP", "BZIP2"] {
            cmd.env_remove(options);
        }
    }
    cmd.stdin(match &plan.stdin {
        // (a pipe that took its place by now would never open)
        Some(f) => super::launch::open_regular_file(f)
            .map_err(|e| ToolErr::Failed(e.to_string()))?
            .into(),
        None => Stdio::null(),
    });
    if let Some(d) = &plan.cwd {
        cmd.current_dir(d);
    }
    cmd.stdout(match stdout {
        Some(f) => f
            .try_clone()
            .map_err(|e| ToolErr::Failed(e.to_string()))?
            .into(),
        None => Stdio::null(),
    });
    let files = plan.files.clone();
    // SAFETY: setsid and fcntl are async-signal-safe; detaching from the controlling terminal makes
    // password prompts on /dev/tty fail instead of blocking, and gives us a process group.
    unsafe {
        cmd.pre_exec(move || {
            let kept = |fd: &RawFd| libc::fcntl(*fd, libc::F_SETFD, 0) != -1;
            if libc::setsid() == -1 || !files.iter().all(kept) {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolErr::NotRun(format!("{tool}: {e}")))?;
    plan.started.set(true);
    let mut stderr = child.stderr.take().map(io::BufReader::new);
    let is_zip = tool == "zip";
    // What these only mention, as if nothing was missing: zip couldn't read a file to its end (or it was changed
    // meanwhile), unzip couldn't make a link, or couldn't unpack a file and made an empty one, or made a path shorter,
    // which another file can have then, bsdtar (which some systems call tar) couldn't read what the
    // archive says about a file, and went on with the next one, and bzip2 has left out the rest. In a .7z, bsdtar
    // leaves out a link to a name that isn't UTF-8, and if the locale isn't UTF-8, names can become the same.
    let makes_7z = plan
        .argv
        .get(2..4)
        .is_some_and(|args| args == ["--format", "7zip"]);
    let losses: &[&str] = match tool.as_str() {
        _ if makes_7z => &[
            "symlink path could not be converted",
            "cannot be converted to UTF-16LE",
        ],
        "zip" => &["file size changed while zipping"],
        "unzip" => &[
            "symlink error",
            "symbolic link (",
            "deferred symlink (",
            ":  unknown compression method",
            "  error:  invalid compressed data to ",
            "  error:  not enough memory to ",
            "too long--truncating",
            "too long; truncating",
        ],
        "bsdtar" | "tar" => &["Damaged tar archive"],
        "bzip2" => &[BEHIND],
        _ => &[],
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut truncated = false;
        let mut lost = None;
        if let Some(e) = stderr.as_mut() {
            loop {
                let start = buf.len();
                // a line, or a part of a long one
                let line = e.by_ref().take(4096).read_until(b'\n', &mut buf);
                if !matches!(line, Ok(1..)) {
                    break;
                }
                // (It also names every item: "  adding: …".)
                if is_zip && !buf[start..].trim_ascii_start().starts_with(b"zip ") {
                    buf.truncate(start);
                }
                // (what it says can begin in the part before)
                let is_new = start == 0 || buf[start - 1] == b'\n';
                let from = if is_new {
                    start
                } else {
                    start.saturating_sub(100)
                };
                let said = String::from_utf8_lossy(&buf[from..]);
                if losses.iter().any(|loss| said.contains(loss)) {
                    lost.get_or_insert(said.into_owned());
                }
                if buf.len() > 16 * 1024 {
                    buf.drain(..buf.len() - 8 * 1024);
                    truncated = true;
                }
            }
        }
        (buf, truncated, lost)
    });
    let pid = child.id() as libc::pid_t;
    let mut delay = Duration::from_millis(5);
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            // SAFETY: plain kill(2) on the child's own process group (it called setsid).
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = child.wait();
            let _ = reader.join();
            return Err(ToolErr::Canceled);
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => return Err(ToolErr::Failed(format!("{tool}: {e}"))),
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(50));
    };
    let (err, truncated, lost) = reader.join().unwrap_or_default();
    let code = status.code();
    let does = plan.argv.get(1).and_then(|arg| arg.to_str());
    let warning_ok = match (tool.as_str(), code) {
        // unzip and 7-Zip use exit code 1 for non-fatal warnings. (But if 7-Zip makes an archive, that is about
        // files that it couldn't read and has left out.)
        ("unzip" | "7z" | "7zz" | "7za", Some(1)) => does != Some("a"),
        _ => false,
    };
    let text = match lost {
        None if status.success() || warning_ok => return Ok(()),
        Some(_) if status.success() && makes_7z => return Err(ToolErr::Failed(NOT_IN_7Z.into())),
        Some(line) if status.success() => line,
        _ => String::from_utf8_lossy(&err).into_owned(),
    };
    let lines: Vec<&str> = text
        .lines()
        // ("zip warning: …")
        .map(|l| l.split_once(':').filter(|_| is_zip).map_or(l, |(_, l)| l))
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(3)..].join("; ");
    let mut tail = tail.replace(&*plan.argv[0].to_string_lossy(), &tool);
    if let Some((open, archive)) = &plan.input {
        tail = tail.replace(&*open.to_string_lossy(), &archive.to_string_lossy());
    }
    let tail: String = tail.chars().take(400).collect();
    let msg = match (tail.is_empty(), code) {
        (false, _) if tail.starts_with(&format!("{tool}:")) => tail,
        (false, _) => format!("{tool}: {tail}"),
        (true, Some(c)) => format!("{tool} failed (exit code {c})"),
        (true, None) => format!("{tool} was terminated"),
    };
    Err(if only_unsupported(&tool, &lines, truncated) {
        ToolErr::Unsupported(msg)
    } else {
        ToolErr::Failed(msg)
    })
}

// ---------------------------------------------------------------------------------------------
// Placement / temp helpers

/// Make a hidden folder in `parent` for something that will be called `name`.
fn make_temp_dir(parent: &Path, name: impl AsRef<Path>, mode: u32) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let p = temp_name(parent, name.as_ref());
        match fs::DirBuilder::new().mode(mode).create(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Cannot create a folder in “{}”: {e}",
                    parent.display()
                ));
            }
        }
    }
    Err("Cannot create a temporary folder".into())
}

/// Remove a folder from [`make_temp_dir`], with all in it that `is_ours`. If a program was killed while it asked a server for a file, that
/// can still be made a moment later.
fn remove_temp_dir(dir: &Path, made: (u64, u64), is_ours: &dyn Fn(&Path, &fs::Metadata) -> bool) {
    for pause in [0, 20, 100, 400] {
        std::thread::sleep(Duration::from_millis(pause));
        let removed = super::ops_ident::remove_own_tree(dir, made, is_ours);
        let again = |e: io::Error| {
            matches!(
                e.kind(),
                ErrorKind::DirectoryNotEmpty | ErrorKind::ResourceBusy
            )
        };
        if !removed.is_err_and(again) {
            return;
        }
    }
}

/// Move the extraction result into `dest_parent`: it is in the folder that `out` leads to, which is
/// called `tmp` and has the identity `made`. If it is `private`, it stays in there: already a name
/// can tell something.
fn place_extracted(
    out: &Path,
    tmp: &Path,
    made: (u64, u64),
    dest_parent: &Path,
    stem: &str,
    private: bool,
) -> Result<PathBuf, String> {
    let entries = fs::read_dir(out).and_then(Iterator::collect::<io::Result<Vec<_>>>);
    let entries = entries.map_err(|e| e.to_string())?;
    match entries.as_slice() {
        [] => Err("The archive is empty".into()),
        [one] if !private => {
            let is_dir = one.file_type().is_ok_and(|t| t.is_dir());
            let placed = place_unique(&one.path(), dest_parent, &one.file_name(), is_dir)?;
            let _ = fs::remove_dir(tmp);
            Ok(placed)
        }
        _ => match super::ops_ident::Ident::lstat(tmp) {
            Ok(folder) if (folder.dev, folder.ino) == made => {
                place_unique(tmp, dest_parent, OsStr::new(stem), true)
            }
            _ => Err("The folder with the extracted files was moved".into()),
        },
    }
}

/// Rename `from` to `dir/name`, or "name (2)" … if taken (never overwrites).
fn place_unique(from: &Path, dir: &Path, name: &OsStr, is_dir: bool) -> Result<PathBuf, String> {
    // (a folder that can't be written to can't get into another one)
    let folder = is_dir
        .then(|| super::ops_ident::pin_dir(from).ok())
        .flatten();
    let closed = folder.and_then(|(open, path)| {
        let mode = super::ops_ident::mode_now(&open).ok()?;
        (mode & 0o200 == 0).then_some((open, path, mode))
    });
    let allow = |more| {
        if let Some((_, path, mode)) = &closed {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | more));
        }
    };
    allow(0o200);
    let place = |_| {
        let target = unique_target(dir, name, is_dir);
        match rename_noreplace(from, &target) {
            Ok(()) => Some(Ok(target)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => None, // lost a race; pick again
            Err(e) => Some(Err(format!("Cannot create “{}”: {e}", target.display()))),
        }
    };
    let placed = (0..1000).find_map(place);
    allow(0);
    placed.unwrap_or_else(|| Err("Cannot find a free name".into()))
}

fn unique_target(dir: &Path, name: &OsStr, is_dir: bool) -> PathBuf {
    match name.to_str() {
        Some(n) if !is_dir => templates::unique_name(dir, n),
        _ => {
            let first = dir.join(name);
            if fs::symlink_metadata(&first).is_err() {
                return first;
            }
            (2u64..)
                .map(|i| {
                    let mut n = name.to_os_string();
                    n.push(format!(" ({i})"));
                    dir.join(n)
                })
                .find(|p| fs::symlink_metadata(p).is_err())
                .unwrap()
        }
    }
}

fn absolute(p: &Path) -> Result<PathBuf, String> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|d| d.join(p))
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::devices::tests::{Phone, phone};
    use std::time::Instant;

    fn extract(from: &Path, to: &Path, cancel: &AtomicBool) -> Result<PathBuf, String> {
        super::extract(from, None, to, cancel)
    }

    fn extract_with(
        tools: &Tools,
        from: &Path,
        to: &Path,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, String> {
        super::extract_with(tools, from, None, to, cancel)
    }

    fn split_set(archive: &Path) -> Result<Option<Split>, String> {
        super::split_set(archive, None)
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "filespace-archive-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Makes the program `name` in the folder `d`, which it knows as `$d`. (A process of its own writes
    /// it: one that another test starts meanwhile would have it open for a moment, too, and a file that
    /// is open for writing can't run.)
    fn program(d: &Path, name: &str, script: &str) -> Option<PathBuf> {
        let path = d.join(name);
        let text = format!("#!/bin/sh\nd='{}'\n{script}", d.display());
        let write = "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\"";
        let mut sh = Command::new("sh");
        let made = sh.args(["-c", write]).arg(&path).arg(text).status();
        assert!(made.unwrap().success());
        Some(path)
    }

    /// For a stand-in for zip: the end of an archive with these names.
    fn list_of(names: &[&str]) -> String {
        let mut end = vec![];
        for name in names {
            let mut file = [0; 46];
            file[..4].copy_from_slice(b"PK\x01\x02");
            file[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
            // (more about it, and a comment)
            (file[30], file[32]) = (4, 2);
            end.extend([&file, name.as_bytes(), b"\0\0\0\0hi"].concat());
        }
        let (files, size) = (names.len() as u16, end.len() as u32);
        end.extend(b"PK\x05\x06\0\0\0\0");
        end.extend([files.to_le_bytes(); 2].concat());
        end.extend([size.to_le_bytes(), [0; 4]].concat());
        end.extend([0; 2]);
        let codes: String = end.iter().map(|byte| format!("\\{byte:03o}")).collect();
        format!("printf '{codes}'")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn archive_detection() {
        for n in [
            "a.zip",
            "A.ZIP",
            "a.tar",
            "a.tar.gz",
            "a.tgz",
            "a.tar.xz",
            "a.txz",
            "a.tar.bz2",
            "a.tbz2",
            "a.tar.zst",
            "a.7z",
            "a.rar",
            "a.iso",
            "a.gz",
            "a.xz",
            "a.bz2",
            "a.zst",
        ] {
            assert!(is_archive(Path::new(n)), "{n}");
        }
        for n in [
            "a.txt",
            "zip",
            ".zip",
            "a.deb",
            "a.rpm",
            "a.tar.gz.part",
            "a",
        ] {
            assert!(!is_archive(Path::new(n)), "{n}");
        }
        assert_eq!(
            kind_of(Path::new("x.tar.gz")).unwrap().0,
            Kind::Tar(Comp::Gz)
        );
        assert_eq!(
            kind_of(Path::new("x.txt.gz")).unwrap().0,
            Kind::Single(Comp::Gz)
        );
    }

    #[test]
    fn names_of_parts() {
        for (n, part) in [
            ("a.zip.001", Some(("a.zip", 1))),
            ("a.tar.gz.012", Some(("a.tar.gz", 12))),
            ("A.7Z.1000", Some(("A.7Z", 1000))),
            ("a.zip.01", None),
            ("a.zip.0001", None),
            ("a.zip.+01", None),
            ("a.txt.001", None),
            ("version.001", None),
            (".zip.001", None),
        ] {
            assert_eq!(numbered_part(n), part, "{n}");
            assert_eq!(is_archive(Path::new(n)), part.is_some(), "{n}");
        }
        let part = rar_part("My.Part.Part07.RAR");
        assert_eq!(part, Some(("My.Part.Part", "07", ".RAR")));
        for n in [
            "a.part.rar",
            "a.part0.rar",
            "a.part+1.rar",
            ".part1.rar",
            "a.rar",
        ] {
            assert_eq!(rar_part(n), None, "{n}");
        }
        assert_eq!(archive_stem(Path::new("/x/photos.tar.gz.003")), "photos");
        assert_eq!(archive_stem(Path::new("Photos.part02.rar")), "Photos");
        let paths = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            one_per_set(paths(&[
                "/x/a.zip.002",
                "/x/a.zip.001",
                "/x/b.zip",
                "/y/a.zip.001",
                "/x/a.zip",
                "/x/c.part1.rar",
                "/x/c.part2.rar",
                "/x/a.zip.part1.rar",
                // another set, and what is from one of both
                "/x/c.part01.rar",
                "/x/c.part10.rar",
                "/x/c.Part1.rar",
                "/x/d.part10.rar",
                "/x/d.part11.rar",
                // two sets, whichever comes first
                "/x/e.part001.rar",
                "/x/e.part10.rar",
                "/x/f.part10.rar",
                "/x/f.part001.rar",
                // and one
                "/x/g.part01.rar",
                "/x/g.part10.rar",
                "/x/h.part100.rar",
                "/x/h.part001.rar",
                "/x/i.part1000.rar",
                "/x/i.part001.rar",
                "/x/j.part100.rar",
                "/x/j.part1000.rar",
            ])),
            paths(&[
                "/x/a.zip.002",
                "/x/b.zip",
                "/y/a.zip.001",
                "/x/a.zip",
                "/x/c.part1.rar",
                "/x/a.zip.part1.rar",
                "/x/c.part01.rar",
                "/x/c.Part1.rar",
                "/x/d.part10.rar",
                "/x/e.part001.rar",
                "/x/e.part10.rar",
                "/x/f.part10.rar",
                "/x/f.part001.rar",
                "/x/g.part01.rar",
                "/x/h.part001.rar",
                "/x/i.part001.rar",
                "/x/j.part100.rar",
            ])
        );
    }

    #[test]
    fn stems_and_names() {
        assert_eq!(archive_stem(Path::new("/x/photos.tar.gz")), "photos");
        assert_eq!(archive_stem(Path::new("photos.TGZ")), "photos");
        assert_eq!(archive_stem(Path::new("notes.txt.gz")), "notes.txt");
        assert_eq!(archive_stem(Path::new("a.b.zip")), "a.b");
        assert_eq!(archive_stem(Path::new("plain.txt")), "plain");

        let d = tmpdir("names");
        fs::create_dir(d.join("My Folder.v2")).unwrap();
        fs::write(d.join("report.pdf"), "").unwrap();
        fs::write(d.join("README"), "").unwrap();
        assert_eq!(
            default_archive_name(&[d.join("My Folder.v2")]),
            "My Folder.v2.zip"
        );
        assert_eq!(default_archive_name(&[d.join("report.pdf")]), "report.zip");
        assert_eq!(default_archive_name(&[d.join("README")]), "README.zip");
        let parent = d.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            default_archive_name(&[d.join("report.pdf"), d.join("README")]),
            format!("{parent}.zip")
        );
        assert_eq!(
            default_archive_name(&[PathBuf::from("/a"), PathBuf::from("/b")]),
            "Archive.zip"
        );
        assert_eq!(default_archive_name(&[]), "Archive.zip");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn formats() {
        for f in ArchiveFormat::ALL {
            assert!(f.extension().starts_with('.'));
            assert!(f.label().contains(f.extension()));
            assert_eq!(
                ArchiveFormat::from_path(Path::new(&format!("x{}", f.extension()))),
                Some(f)
            );
            assert!(is_archive(Path::new(&format!("x{}", f.extension()))));
        }
        assert_eq!(ArchiveFormat::from_path(Path::new("x.rar")), None);
    }

    #[test]
    fn plans_use_safe_arguments() {
        let t = Tools {
            bsdtar: Some("/bin/bsdtar".into()),
            tar: Some("/bin/tar".into()),
            unzip: Some("/bin/unzip".into()),
            sevenz: Some("/bin/7z".into()),
            ..Default::default()
        };
        let p = extract_plans(
            &t,
            Kind::Zip,
            Path::new("/a/x.zip"),
            Path::new("/t"),
            Path::new("/t/x"),
            false,
        );
        assert_eq!(
            p.iter().map(Plan::tool).collect::<Vec<_>>(),
            ["bsdtar", "unzip"]
        );
        let no_bsdtar = Tools {
            bsdtar: None,
            ..t.clone()
        };
        let p2 = extract_plans(
            &no_bsdtar,
            Kind::Zip,
            Path::new("/a/x.zip"),
            Path::new("/t"),
            Path::new("/t/x"),
            false,
        );
        assert_eq!(
            p2.iter().map(Plan::tool).collect::<Vec<_>>(),
            ["unzip", "7z"]
        );
        for plan in &p {
            assert!(
                !plan
                    .argv
                    .iter()
                    .any(|a| a == "-P" || a == "-:" || a == "--absolute-names")
            );
        }
        // gzip helper missing: GNU tar can't do .tar.gz, bsdtar still can
        let p = extract_plans(
            &t,
            Kind::Tar(Comp::Gz),
            Path::new("/a/x.tgz"),
            Path::new("/t"),
            Path::new("/t/x"),
            false,
        );
        assert_eq!(p.iter().map(Plan::tool).collect::<Vec<_>>(), ["bsdtar"]);
        assert!(!t.can_compress(ArchiveFormat::TarGz) || t.bsdtar.is_some());
        let p = compress_plans(
            &t,
            ArchiveFormat::Tar,
            Path::new("/d/o.tar"),
            &["-x".into()],
            &[],
        );
        assert_eq!(
            p[0].argv.iter().rev().take(2).collect::<Vec<_>>(),
            ["-x", "--"]
        );
        assert!(!Tools::default().can_compress(ArchiveFormat::Zip));
        assert!(!Tools::default().can_extract(Path::new("a.zip")));
    }

    /// Round-trip every format whose tools are installed (skipped otherwise).
    #[test]
    fn roundtrip_all_available_formats() {
        for (label, tools) in tool_sets() {
            roundtrip(&label, &tools);
        }
    }

    /// The installed tools, plus restricted subsets to exercise the fallbacks.
    fn tool_sets() -> Vec<(String, Tools)> {
        let all = available_tools().clone();
        let no_bsdtar = Tools {
            bsdtar: None,
            ..all.clone()
        };
        let only_7z = Tools {
            sevenz: all.sevenz.clone(),
            ..Default::default()
        };
        vec![
            ("all".into(), all),
            ("no-bsdtar".into(), no_bsdtar),
            ("7z-only".into(), only_7z),
        ]
    }

    fn roundtrip(label: &str, tools: &Tools) {
        let compress =
            |a: &[PathBuf], b: &Path, c, d: &AtomicBool| compress_with(tools, a, b, c, d);
        let extract = |a: &Path, b: &Path, c: &AtomicBool| extract_with(tools, a, b, c);
        let cancel = AtomicBool::new(false);
        for format in ArchiveFormat::ALL {
            let ext = format.extension();
            if !tools.can_compress(format) || !tools.can_extract(Path::new(&format!("x{ext}"))) {
                eprintln!("[{label}] skipping {ext}: tools not installed");
                continue;
            }
            let root = tmpdir("rt");
            let src = root.join("src");
            let out = root.join("out");
            fs::create_dir_all(src.join("photos/sub")).unwrap();
            fs::create_dir_all(&out).unwrap();
            fs::write(src.join("photos/a.jpg"), "A").unwrap();
            fs::write(src.join("photos/sub/b.jpg"), "B").unwrap();
            fs::write(src.join("-dash.txt"), "D").unwrap();
            fs::write(src.join("notes.txt"), "N").unwrap();
            // (tar takes "-" for its output, but looks at this one)
            fs::create_dir(src.join("-")).unwrap();

            // one folder → the folder itself comes out, unique on repeat
            let arc = compress(
                &[src.join("photos")],
                &root.join(format!("photos{ext}")),
                format,
                &cancel,
            )
            .unwrap();
            assert_eq!(arc, root.join(format!("photos{ext}")), "[{label}] {ext}");
            let x = extract(&arc, &out, &cancel).unwrap();
            assert_eq!(x, out.join("photos"));
            assert_eq!(
                fs::read_to_string(out.join("photos/sub/b.jpg")).unwrap(),
                "B"
            );
            assert_eq!(
                extract(&arc, &out, &cancel).unwrap(),
                out.join("photos (2)")
            );

            // several items (one starting with '-') → folder named after the archive
            let srcs = [
                src.join("-dash.txt"),
                src.join("notes.txt"),
                src.join("photos"),
            ];
            let arc2 =
                compress(&srcs, &root.join(format!("bundle{ext}")), format, &cancel).unwrap();
            let x = extract(&arc2, &out, &cancel).unwrap();
            assert_eq!(x, out.join("bundle"), "[{label}] {ext}");
            assert_eq!(names(&x), ["-dash.txt", "notes.txt", "photos"]);
            assert_eq!(fs::read_to_string(x.join("-dash.txt")).unwrap(), "D");
            assert_eq!(
                extract(&arc2, &out, &cancel).unwrap(),
                out.join("bundle (2)")
            );

            // compressing onto an existing name picks a unique one
            let arc3 = compress(
                &[src.join("notes.txt")],
                &root.join(format!("bundle{ext}")),
                format,
                &cancel,
            )
            .unwrap();
            assert_eq!(arc3, root.join(format!("bundle (2){ext}")));
            // single file inside → the file itself, unique with its extension kept
            assert_eq!(
                extract(&arc3, &out, &cancel).unwrap(),
                out.join("notes.txt")
            );
            assert_eq!(
                extract(&arc3, &out, &cancel).unwrap(),
                out.join("notes (2).txt")
            );

            // no temp leftovers anywhere
            assert!(
                names(&out)
                    .iter()
                    .chain(names(&root).iter())
                    .all(|n| !n.contains(".filespace-")),
                "[{label}] {ext}"
            );
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// Cut `whole` into pieces "….001", "….002", … (counted from `first`) in `dir`.
    fn cut(whole: &Path, dir: &Path, pieces: usize, first: usize) -> Vec<PathBuf> {
        let bytes = fs::read(whole).unwrap();
        let name = whole.file_name().unwrap().to_str().unwrap();
        let parts = bytes.chunks(bytes.len().div_ceil(pieces)).enumerate();
        parts
            .map(|(i, b)| {
                let p = dir.join(format!("{name}.{:03}", i + first));
                fs::write(&p, b).unwrap();
                p
            })
            .collect()
    }

    #[test]
    fn split_archives() {
        let tools = available_tools();
        let without_7z = Tools {
            sevenz: None,
            ..tools.clone()
        };
        let no = AtomicBool::new(false);
        let d = tmpdir("split");
        let noise: Vec<u8> = (0..200_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        fs::create_dir_all(d.join("src/photos")).unwrap();
        fs::write(d.join("src/photos/a.bin"), &noise).unwrap();
        fs::write(d.join("src/photos/b.txt"), "b").unwrap();
        for f in [
            ArchiveFormat::Zip,
            ArchiveFormat::SevenZ,
            ArchiveFormat::TarGz,
            ArchiveFormat::Tar,
        ] {
            if !tools.can_compress(f) {
                continue;
            }
            let ext = f.extension();
            let sources = [d.join("src/photos")];
            let whole = compress(&sources, &d.join(format!("set{ext}")), f, &no).unwrap();
            for (tools, first) in [(tools, 1), (&without_7z, 1), (tools, 0)] {
                if !tools.can_extract(&whole) {
                    continue;
                }
                let dir = d.join(format!("{ext}-{first}-{}", tools.sevenz.is_some()));
                let out = dir.join("out");
                fs::create_dir_all(&out).unwrap();
                let parts = cut(&whole, &dir, 3, first);
                // (another set beside it)
                fs::write(dir.join(format!("other{ext}.004")), "x").unwrap();
                assert!(tools.can_extract(&parts[1]));
                let got = extract_with(tools, &parts[1], &out, &no).unwrap();
                assert_eq!(got, out.join("photos"), "{ext}");
                assert!(fs::read(got.join("a.bin")).unwrap() == noise, "{ext}");
                assert_eq!(names(&out), ["photos"]);

                let canceled = AtomicBool::new(true);
                let e = extract_with(tools, &parts[0], &out, &canceled).unwrap_err();
                assert_eq!(e, CANCELED);
                // the last one is missing, then also the one before it
                fs::rename(&parts[2], dir.join("last")).unwrap();
                let e = extract_with(tools, &parts[0], &out, &no).unwrap_err();
                let last = parts[1].file_name().unwrap().to_str().unwrap();
                assert!(e.contains(last) && e.ends_with("are there more?"), "{e}");
                fs::rename(dir.join("last"), &parts[2]).unwrap();
                fs::remove_file(&parts[1]).unwrap();
                let e = extract_with(tools, &parts[2], &out, &no).unwrap_err();
                assert_eq!(e, format!("“{last}” is missing"));
                assert_eq!(names(&out), ["photos"], "nothing left behind");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// What is missing starts between two files, so that the rest is a tar without an end.
    #[test]
    fn a_tar_without_its_end_is_not_extracted() {
        let d = tmpdir("tar-end");
        let no = AtomicBool::new(false);
        let sources = ["a", "b"].map(|n| d.join(n));
        for p in &sources {
            fs::write(p, "x").unwrap();
        }
        let format = ArchiveFormat::Tar;
        if !available_tools().can_compress(format) {
            return;
        }
        let whole = compress(&sources, &d.join("set.tar"), format, &no).unwrap();
        let bytes = fs::read(&whole).unwrap();
        fs::rename(&whole, d.join("whole")).unwrap();
        // (a header and one block for each file, also with extended headers)
        let second = bytes.windows(2).rposition(|w| w == b"b\0").unwrap() / 512 * 512;
        fs::create_dir(d.join("out")).unwrap();
        let first = d.join("set.tar.001");
        fs::write(&first, &bytes[..second]).unwrap();
        let e = extract(&first, &d.join("out"), &no).unwrap_err();
        assert!(e.starts_with("“set.tar” is not complete"), "{e}");
        assert!(e.contains("“set.tar.001”; are there more?"), "{e}");
        assert!(names(&d.join("out")).is_empty());
        fs::write(d.join("set.tar.002"), &bytes[second..]).unwrap();
        let got = extract(&first, &d.join("out"), &no).unwrap();
        assert_eq!(names(&got), ["a", "b"]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Cut after every block, archives in all common formats.
    #[test]
    fn the_end_of_a_tar_is_found_behind_everything() {
        let d = tmpdir("tar-cut");
        let no = AtomicBool::new(false);
        let Some(tar) = find_in_path("tar") else {
            return;
        };
        let from = d.join("from");
        fs::create_dir_all(from.join("folder")).unwrap();
        fs::write(from.join("a"), "a").unwrap();
        fs::hard_link(from.join("a"), from.join("hard link")).unwrap();
        std::os::unix::fs::symlink("a", from.join("link")).unwrap();
        fs::write(from.join("empty"), "").unwrap();
        fs::write(from.join("nothing but zeros"), [0; 2048]).unwrap();
        let holes = File::create(from.join("holes")).unwrap();
        holes.set_len(4 << 20).unwrap();
        for n in 0..40 {
            holes.write_all_at(b"data", n * 100_000).unwrap();
        }
        fs::write(from.join("n".repeat(90)), "b").unwrap();
        for format in ["v7", "ustar", "oldgnu", "gnu", "posix"] {
            let long = from.join("n".repeat(200));
            if matches!(format, "gnu" | "posix") {
                fs::write(&long, "c").unwrap();
            }
            let whole = d.join(format);
            let mut cmd = Command::new(&tar);
            cmd.arg(format!("--format={format}")).arg("-cf").arg(&whole);
            if format != "v7" && format != "ustar" {
                cmd.arg("-S");
            }
            let last = d.join("last");
            fs::write(&last, "x").unwrap();
            cmd.arg("-C").arg(&d).arg("from").arg("last");
            if !cmd.output().unwrap().status.success() {
                continue; // (another tar)
            }
            let bytes = fs::read(&whole).unwrap();
            let end = bytes.iter().rposition(|b| *b != 0).unwrap() / 512 + 1;
            assert!(end > 20 && bytes.len() >= (end + 2) * 512, "{format}");
            let file = File::options().write(true).read(true).open(&whole).unwrap();
            let all = look_at_tar(&file, true, &no).unwrap().files;
            assert_eq!(
                all,
                names(&from).len(),
                "{format}: all but the folder, and the last"
            );
            for blocks in (0..=end + 2).rev() {
                file.set_len(blocks as u64 * 512).unwrap();
                let cut = look_at_tar(&file, true, &no).unwrap().is_cut;
                assert_eq!(cut, blocks <= end, "{format}: {blocks} of {end}");
                file.set_len(blocks as u64 * 512 + 1).unwrap();
                let cut = look_at_tar(&file, false, &no).unwrap().is_cut;
                let is_right = cut == (1..=end).contains(&blocks);
                assert!(is_right, "{format}: 1 byte behind {blocks} of {end}");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_end_of_a_tar_is_found_behind_very_large_files() {
        let d = tmpdir("tar-large");
        let no = AtomicBool::new(false);
        let header = |kind: u8, size: &[u8]| {
            let mut h = [0; 512];
            h[..4].copy_from_slice(b"name");
            h[124..124 + size.len()].copy_from_slice(size);
            h[156] = kind;
            h[148..156].fill(b' ');
            let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
            h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            h
        };
        let size: u64 = 9 << 30;
        let mut binary = vec![0x80, 0, 0, 0];
        binary.extend(size.to_be_bytes());
        let line = format!("19 size={size}\n");
        assert_eq!(line.len(), 19);
        let mut extended = header(b'x', b"00000000023\0").to_vec();
        extended.extend(line.as_bytes());
        extended.resize(1024, 0);
        extended.extend(header(b'0', b"00000000000\0"));
        for (n, start) in [header(b'0', &binary).to_vec(), extended]
            .into_iter()
            .enumerate()
        {
            let file = File::create_new(d.join(n.to_string())).unwrap();
            file.write_all_at(&start, 0).unwrap();
            let end = start.len() as u64 + size;
            for (len, cut) in [
                (start.len() as u64, true),
                (end - 512, true),
                (end, true),
                (end + 1024, false),
            ] {
                file.set_len(len).unwrap();
                let file = File::open(d.join(n.to_string())).unwrap();
                let look = look_at_tar(&file, true, &no).unwrap();
                assert_eq!(look.is_cut, cut, "{n}: {len}");
            }
        }
        // something else is left to the programs
        fs::write(d.join("other"), [7; 4096]).unwrap();
        let other = File::open(d.join("other")).unwrap();
        assert_eq!(look_at_tar(&other, true, &no).unwrap(), TarLook::default());
        fs::remove_dir_all(&d).unwrap();
    }

    /// Two files with other names in the tar get the same one: from bsdtar, or on a drive that takes "A" for "a".
    #[test]
    fn a_tar_that_comes_out_with_fewer_files_is_an_error() {
        let (d, no) = (tmpdir("tar-fewer"), AtomicBool::new(false));
        let [out, x] = ["out", "x.tar"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        let pax = |name: &str| {
            let line = format!(" path={name}\n");
            let about = format!("{}{line}", line.len() + 2);
            [
                tar_entry("about", "x", 0o644, about.as_bytes()),
                tar_member("x", b"x"),
            ]
            .concat()
        };
        let all = available_tools();
        let bsdtar = all.bsdtar.as_ref().and_then(|tool| in_utf8(&d, tool));
        let with_bsdtar = |tools: Tools| Tools {
            bsdtar: tools.bsdtar.and(bsdtar.clone()),
            ..tools
        };
        let without_7zip = Tools {
            sevenz: None,
            ..all.clone()
        };
        for (two, by_bsdtar) in [
            (
                ["A: x.txt", "B: x.txt"].map(|name| (name, tar_member(name, b"x"))),
                1,
            ),
            (
                ["\u{e4}.txt", "a\u{308}.txt"].map(|name| (name, pax(name))),
                1,
            ),
            (
                ["a.txt", "b.txt"].map(|name| (name, tar_member(name, b"x"))),
                2,
            ),
        ] {
            let mut both = two.clone().map(|(name, _)| name.to_owned());
            both.sort();
            let tar = [&two.map(|(_, tar)| tar).concat(), &[0; 1024][..]].concat();
            for (tools, is_packed) in [
                (only("bsdtar"), false),
                (only("tar"), false),
                (all.clone(), false),
                (without_7zip.clone(), true),
            ] {
                let tools = with_bsdtar(tools);
                fs::write(&x, &tar).unwrap();
                let mut from = x.clone();
                if is_packed {
                    let Some(gzip) = &all.gzip else { continue };
                    let _ = fs::remove_file(d.join("x.tar.gz"));
                    assert!(Command::new(gzip).arg(&x).status().unwrap().success());
                    from = d.join("x.tar.gz");
                }
                if !tools.can_extract(&from) {
                    continue;
                }
                match extract_with(&tools, &from, &out, &no) {
                    Ok(got) => {
                        let mut names = names(&got);
                        names.sort();
                        assert_eq!(names, both);
                        fs::remove_dir_all(got).unwrap();
                    }
                    Err(e) => {
                        assert!(e.ends_with("only 1 of its 2 files came out"), "{e}");
                        // (on some systems, `tar` is bsdtar)
                        let tar = tools.tar.as_ref();
                        let has_gnu_tar = tar.is_some_and(|tar| is_gnu_tar(tar.as_os_str()));
                        assert!(!has_gnu_tar && by_bsdtar == 1, "{both:?}: {e}");
                    }
                }
                assert!(names(&out).is_empty());
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// As many as come out, or 0 if that can't be told from the names.
    #[test]
    fn the_files_in_a_tar_are_counted() {
        let long = "n".repeat(120);
        let pax = format!("130 path={long}\n");
        let (file, folder, link) = ("0", "5", "2");
        let sparse = |n: u32| format!("26 path=GNUSparseFile.{n}/x\n21 GNU.sparse.name=x\n");
        let sparse = [1, 2].map(sparse);
        for (entries, files) in [
            (&[("a", file, ""), ("b", link, ""), ("c", "1", "")][..], 3),
            (
                &[
                    ("./", folder, ""),
                    ("./f/", folder, ""),
                    ("./f/a", file, ""),
                ],
                1,
            ),
            // the same file again
            (&[("a", file, ""), ("./a", file, ""), (".//a", link, "")], 1),
            (
                &[
                    ("f", folder, ""),
                    ("f/", folder, ""),
                    ("f/", file, ""),
                    ("a", file, ""),
                ],
                1,
            ),
            // only files are folders with such a name
            (
                &[
                    ("a", file, ""),
                    ("b/", link, ""),
                    ("c/", "1", ""),
                    ("d/", "6", ""),
                    ("e/", "7", ""),
                    ("f/", "\0", ""),
                ],
                4,
            ),
            (&[("a", file, ""), ("b/", "S", "")], 0),
            (&[("a", file, ""), ("b", "S", "")], 2),
            // what was in there is gone, or comes out somewhere else
            (&[("a/b", file, ""), ("a", link, ""), ("c", file, "")], 0),
            (&[("a", link, ""), ("a/b", file, ""), ("c", file, "")], 0),
            (&[("c", file, ""), ("../a", file, "")], 0),
            // a part of a file from another tar, and a kind that nobody knows
            (&[("a", file, ""), ("b", "M", "")], 0),
            (&[("a", file, ""), ("b", "?", "")], 0),
            (&[("name of the tar", "V", ""), ("a", file, "")], 1),
            (
                &[
                    ("l", "L", &long),
                    ("n", file, ""),
                    ("x", "x", &pax),
                    ("m", file, ""),
                ],
                1,
            ),
            (&[("l", "K", &long), ("n", link, ""), ("m", file, "")], 2),
            (
                &[
                    ("g", "g", "13 comment=a\n"),
                    ("n", file, ""),
                    ("m", file, ""),
                ],
                2,
            ),
            (
                &[("g", "g", "10 path=a\n"), ("n", file, ""), ("m", file, "")],
                0,
            ),
            // two names for a file
            (
                &[("x", "x", "10 path=a\n"), ("l", "L", "b"), ("n", file, "")],
                0,
            ),
            (
                &[("l", "L", "b"), ("x", "x", "10 path=a\n"), ("n", file, "")],
                0,
            ),
            // (GNU tar forgets the first of them, and with it the name)
            (
                &[
                    ("x", "x", "10 path=a\n"),
                    ("x", "x", "13 comment=a\n"),
                    ("n", file, ""),
                ],
                0,
            ),
            (
                &[
                    ("l", "L", "b"),
                    ("x", "x", "13 comment=a\n"),
                    ("n", file, ""),
                    ("m", file, ""),
                ],
                2,
            ),
            (
                &[
                    ("x", "x", "10 path=a\n"),
                    ("g", "g", "13 comment=a\n"),
                    ("n", file, ""),
                    ("m", file, ""),
                ],
                2,
            ),
            (
                &[
                    ("x", "x", &sparse[0]),
                    ("a", file, ""),
                    ("x", "x", &sparse[1]),
                    ("b", file, ""),
                ],
                1,
            ),
        ] {
            let all = entries.iter();
            let tar = all.map(|(name, kind, data)| tar_entry(name, kind, 0o644, data.as_bytes()));
            let tar = [tar.collect::<Vec<_>>().concat(), vec![0; 1024]].concat();
            let look = look_at_tar_stream(&mut &tar[..], true, &AtomicBool::new(false)).unwrap();
            assert_eq!((look.files, look.is_cut), (files, false), "{entries:?}");
        }
    }

    /// GNU tar takes it for the end.
    #[test]
    fn a_tar_that_is_cut_in_front_of_a_file_is_an_error() {
        let (d, no) = (tmpdir("tar-front"), AtomicBool::new(false));
        let [out, x] = ["out", "x.tar"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        let files = [tar_member("one", b"one"), tar_member("two", b"two")];
        let between = files[0].len();
        let end = 2 * between;
        assert_eq!(files[1].len(), between);
        let whole = [&files.concat(), &[0; 1024][..]].concat();
        for tools in [only("tar"), only("bsdtar")] {
            if !tools.can_extract(&x) {
                continue;
            }
            for (len, is_whole) in [
                (between - 1, false),
                // (nobody can tell that something is missing here)
                (between, true),
                (between + 1, false),
                (between + 256, false),
                (between + 511, false),
                (between + 512, false),
                (end, true),
                (end + 100, false),
                (end + 512, true),
                (whole.len(), true),
            ] {
                fs::write(&x, &whole[..len]).unwrap();
                let got = extract_with(&tools, &x, &out, &no);
                let expected = "“x.tar” is not complete";
                assert_eq!(got.is_ok(), is_whole, "{len}: {got:?}");
                assert!(is_whole || got.as_ref().unwrap_err() == expected, "{len}");
                let there = names(&out).len();
                assert_eq!(there, usize::from(is_whole), "{len}");
                if let Ok(got) = got {
                    let _ = fs::remove_file(&got).or_else(|_| fs::remove_dir_all(&got));
                }
            }
        }
        // What comes first can also be about a file, and the programs don't mention that the file is missing. (Their size
        // and that of a file with a long name can be anything.)
        let long = "n".repeat(120);
        let path = format!("130 path={long}\n").into_bytes();
        for (kind, about, is_whole) in [
            ("x", &path[..], false),
            ("L", long.as_bytes(), false),
            ("K", long.as_bytes(), false),
            ("g", b"14 comment=a\n", true),
        ] {
            let about = tar_entry("about", kind, 0o644, about);
            let [end, more] = [&b""[..], &[0; 1024]];
            for (behind, is_whole) in [(end, is_whole), (more, is_whole), (&files[1], true)] {
                let tar = [&files[0], &about, behind].concat();
                fs::write(&x, &tar).unwrap();
                let look = look_at_tar(&File::open(&x).unwrap(), false, &no).unwrap();
                assert_eq!(look.is_cut, !is_whole, "{kind} {}", behind.len());
                let mut tar = &tar[..];
                let same = look_at_tar_stream(&mut tar, false, &no).unwrap();
                assert_eq!(same, look, "{kind} {}", behind.len());
            }
        }
        // The same if it is compressed in several parts and the last one is missing: the others are fine.
        let all = available_tools();
        for (end, program) in [
            ("gz", &all.gzip),
            ("bz2", &all.bzip2),
            ("xz", &all.xz),
            ("zst", &all.zstd),
        ] {
            let Some(program) = program else { continue };
            let pack = |part: &[u8]| {
                fs::write(d.join("part"), part).unwrap();
                let mut pack = Command::new(program);
                pack.stdin(File::open(d.join("part")).unwrap());
                pack.arg("-c").output().unwrap().stdout
            };
            let a = d.join(format!("x.tar.{end}"));
            for tool in ["tar", "bsdtar"] {
                let tools = Tools {
                    gzip: all.gzip.clone(),
                    bzip2: all.bzip2.clone(),
                    xz: all.xz.clone(),
                    zstd: all.zstd.clone(),
                    ..only(tool)
                };
                if !tools.can_extract(&a) {
                    continue;
                }
                for (len, is_whole) in [
                    (between, true),
                    (between + 256, false),
                    (between + 512, false),
                    (between + 513, false),
                    (whole.len(), true),
                ] {
                    let what = format!("{tool}, {end}, {len}");
                    // (what isn't compressed at all has the same name sometimes)
                    let plain = whole[..len].to_vec();
                    for bytes in [
                        pack(&whole[..len]),
                        [pack(&whole[..100]), pack(&whole[100..len])].concat(),
                        plain,
                    ] {
                        fs::write(&a, bytes).unwrap();
                        let got = extract_with(&tools, &a, &out, &no);
                        assert_eq!(got.is_ok(), is_whole, "{what}: {got:?}");
                        match got {
                            Ok(got) => {
                                let _ = fs::remove_file(&got).or_else(|_| fs::remove_dir_all(&got));
                            }
                            Err(e) => {
                                assert_eq!(e, format!("“x.tar.{end}” is not complete"), "{what}")
                            }
                        }
                        assert!(names(&out).is_empty(), "{what}");
                    }
                }
                // (it was split, so its end must be there)
                let first = d.join(format!("y.tar.{end}.001"));
                for (len, is_whole) in [(between, false), (whole.len(), true)] {
                    fs::write(&first, pack(&whole[..len])).unwrap();
                    let got = extract_with(&tools, &first, &out, &no);
                    assert_eq!(got.is_ok(), is_whole, "{tool}, {end}, {len}: {got:?}");
                    if let Ok(got) = got {
                        fs::remove_dir_all(got).unwrap();
                    }
                }
                fs::remove_file(&first).unwrap();
            }
        }
        // One that is compressed can be shorter than what is in front of a file.
        let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::best());
        io::Write::write_all(&mut gz, &whole).unwrap();
        let gz = gz.finish().unwrap();
        assert!(gz.len() < 512);
        fs::write(&x, gz).unwrap();
        if all.gzip.is_some() && (all.bsdtar.is_some() || all.tar.is_some()) {
            let got = extract_with(all, &x, &out, &no).unwrap();
            assert_eq!(names(&got), ["one", "two"]);
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// In a shared folder, someone else could add a link to a file that only the user may read.
    #[test]
    fn a_part_that_is_a_link_is_not_extracted() {
        let d = tmpdir("split-link");
        let no = AtomicBool::new(false);
        fs::create_dir(d.join("out")).unwrap();
        fs::write(d.join("secret"), "secret").unwrap();
        for name in ["x.tar.001", "x.tar.003", "y.part1.rar", "z.zip"] {
            fs::write(d.join(name), "x").unwrap();
        }
        for (archive, link) in [
            ("x.tar.001", "x.tar.002"),
            ("y.part1.rar", "y.part2.rar"),
            ("z.zip", "z.z01"),
        ] {
            std::os::unix::fs::symlink("secret", d.join(link)).unwrap();
            let e = extract(&d.join(archive), &d.join("out"), &no).unwrap_err();
            assert_eq!(e, format!("“{link}” is only a link"));
        }
        // nor when it takes the place of a part afterwards
        let parts = ["x.tar.001".into(), "x.tar.002".into()];
        let from = File::open(&d).unwrap();
        assert!(Whole::joined(&from, &parts, &d.join("out"), &no).is_err());
        assert!(names(&d.join("out")).is_empty());
        let whole = Whole::joined(&from, &parts[..1], &d.join("out"), &no).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
        let (joined, _) = whole.joined.clone().unwrap();
        let modes = [&whole.folder, &joined, &whole.file].map(|p| mode(p));
        assert_eq!(modes, [0o700, 0o700, 0o600]);
        // (others can see its name)
        assert!(!whole.folder.display().to_string().contains("x.tar"));
        // nor when something takes the place of what they were joined in, which isn't deleted then
        let there = joined.join(names(&joined).remove(0));
        fs::rename(&joined, d.join("aside")).unwrap();
        fs::create_dir(&joined).unwrap();
        fs::write(&there, "other").unwrap();
        assert_eq!(fs::read(&whole.file).unwrap(), b"x");
        drop(whole);
        assert_eq!(fs::read(&there).unwrap(), b"other");
        let aside = d.join("aside").join(there.file_name().unwrap());
        assert_eq!(fs::read(aside).unwrap(), b"", "nothing of it stays");
        fs::remove_dir_all(&joined).unwrap();
        drop(Whole::joined(&from, &parts[..1], &d.join("out"), &no).unwrap());
        assert!(names(&d.join("out")).is_empty());

        // nor when their folder is replaced by a link to another one
        for (folder, text) in [("shared", "mine"), ("private", "secret")] {
            fs::create_dir(d.join(folder)).unwrap();
            fs::write(d.join(folder).join("b.zip.001"), text).unwrap();
        }
        let chosen = d.join("shared/b.zip.001");
        let was = Ident::lstat(&chosen).ok();
        let split = super::split_set(&chosen, was).unwrap().unwrap();
        fs::rename(d.join("shared"), d.join("moved")).unwrap();
        std::os::unix::fs::symlink("private", d.join("shared")).unwrap();
        let whole = split.whole(&d.join("out"), &no).unwrap();
        assert_eq!(fs::read_to_string(&whole.file).unwrap(), "mine");
        drop(whole);
        let split = super::split_set(&chosen, was);
        assert_eq!(split.err().as_deref(), Some(CHANGED_MSG));
        // nor can another file take the place of one that isn't split, while its folder is searched
        for name in ["c.zip", "c.tar"] {
            let file = d.join(name);
            fs::write(&file, "").unwrap();
            for (chosen, same) in [(Ident::lstat(&file).ok(), true), (was, false)] {
                let tools = Tools::default();
                let error = super::extract_with(&tools, &file, chosen, &d, &no).unwrap_err();
                assert_eq!(error != CHANGED_MSG, same, "{name}: {error}");
            }
        }
        // but a folder that is reached through a link is as good as any
        let split = super::split_set(&chosen, Ident::lstat(&chosen).ok());
        assert!(matches!(split, Ok(Some(Split::Pieces(..)))), "{split:?}");
        fs::remove_dir_all(&d).unwrap();
    }

    /// Someone who can change the folder could give the name of a part to a file that only the user
    /// may read. And someone who can write to a part could change what the archive says about the
    /// others. Nobody else may see what comes out of the archive then.
    #[test]
    fn a_private_file_among_the_parts_stays_private() {
        use crate::fs::ops_ident::{acl_for_test, set_xattr_for_test};
        let d = tmpdir("split-private");
        let (no, out) = (AtomicBool::new(false), d.join("out"));
        fs::create_dir(&out).unwrap();
        let mode = |name: &str, mode| {
            fs::set_permissions(d.join(name), fs::Permissions::from_mode(mode)).unwrap();
        };
        for (parts, last) in [
            (["a.tar.001", "a.tar.002", "a.tar.003"], "a.tar.003"),
            (["b.part1.rar", "b.part2.rar", "b.part3.rar"], "b.part1.rar"),
            (["c.z01", "c.z02", "c.zip"], "c.zip"),
        ] {
            for name in parts {
                fs::write(d.join(name), name).unwrap();
            }
            let split = split_set(&d.join(parts[2])).unwrap().unwrap();
            for (folder, modes, private) in [
                (0o777, [0o644, 0o664, 0o646], false),
                (0o777, [0o644, 0o600, 0o644], true),
                (0o777, [0o644, 0o644, 0o640], true),
                (0o777, [0o604, 0o644, 0o644], true),
                (0o775, [0o600, 0o600, 0o600], true),
                (0o757, [0o600, 0o600, 0o600], true),
                // nobody else can change the folder, or all who can may read the parts
                (0o755, [0o644, 0o600, 0o640], false),
                (0o775, [0o644, 0o660, 0o640], false),
                // nobody else can change the folder, but someone can write to a part
                (0o755, [0o646, 0o600, 0o644], true),
                (0o755, [0o600, 0o644, 0o646], true),
                (0o755, [0o644, 0o664, 0o600], true),
                (0o755, [0o644, 0o642, 0o644], true),
                (0o755, [0o660, 0o644, 0o640], false),
            ] {
                mode("", folder);
                for (name, m) in parts.into_iter().zip(modes) {
                    mode(name, m);
                }
                let whole = split.whole(&out, &no).unwrap();
                let case = format!("{parts:?} {folder:o} {:?}", modes.map(|m| format!("{m:o}")));
                assert_eq!(whole.private, private, "{case}");
                drop(whole);
                assert!(names(&out).is_empty());
            }
            // One user may not read it, which the permission bits don't show.
            for name in parts {
                mode(name, 0o644);
            }
            let all = u32::MAX;
            let rules = [
                (1, 6, all),
                (2, 0, 1),
                (4, 4, all),
                (16, 4, all),
                (32, 4, all),
            ];
            let part = d.join(last);
            let set = set_xattr_for_test(&part, "system.posix_acl_access", &acl_for_test(&rules));
            if set.is_err_and(|e| e.raw_os_error() == Some(libc::EOPNOTSUPP)) {
                eprintln!("skipped: no ACLs on this file system");
                continue;
            }
            assert_eq!(fs::metadata(&part).unwrap().mode() & 0o777, 0o644);
            for (folder, private) in [(0o777, true), (0o755, false)] {
                mode("", folder);
                let whole = split.whole(&out, &no).unwrap();
                assert_eq!(whole.private, private, "{part:?} {folder:o}");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn who_can_change_a_folder_may_read_the_parts() {
        // SAFETY: always succeeds
        let me = unsafe { libc::geteuid() };
        if me == 0 {
            return;
        }
        let (other, team, friends) = (me + 1, 7, 8);
        let rules = |(user, group, mode, acl)| Rules {
            user,
            group,
            mode,
            acl,
        };
        let cases = [
            // only the user can change it
            ((me, team, 0o755, false), (me, team, 0o600, true), true),
            ((me, team, 0o755, true), (me, team, 0o600, false), true),
            ((0, team, 0o755, false), (me, team, 0o600, false), true),
            // everyone
            ((me, team, 0o777, false), (me, team, 0o644, false), true),
            ((me, team, 0o777, false), (me, team, 0o640, false), false),
            ((me, team, 0o777, false), (me, team, 0o604, false), false),
            ((me, team, 0o777, false), (me, team, 0o644, true), false),
            // a group
            ((me, team, 0o770, false), (me, team, 0o640, false), true),
            ((me, team, 0o770, false), (me, team, 0o600, false), false),
            ((me, team, 0o770, false), (me, friends, 0o640, false), false),
            ((me, team, 0o770, false), (me, team, 0o640, true), false),
            ((me, team, 0o770, true), (me, team, 0o640, false), false),
            // another user
            ((other, team, 0o755, false), (me, team, 0o644, false), true),
            ((other, team, 0o755, false), (me, team, 0o640, false), false),
            (
                (other, team, 0o755, false),
                (other, team, 0o600, false),
                true,
            ),
        ];
        for (folder, part, may) in cases {
            let found = rules(folder).only_changed_by_readers_of(&rules(part));
            assert_eq!(found, may, "{folder:?} {part:?}");
        }
    }

    #[test]
    fn a_private_result_is_in_a_folder_that_only_the_user_can_open() {
        let d = tmpdir("private-result");
        let (no, out) = (AtomicBool::new(false), d.join("out"));
        fs::create_dir(&out).unwrap();
        let chmod = |p: &Path, mode| {
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        };
        // What is in the private file could have become the name of the only file in the archive, and
        // the archive can say who may open the folder that it is extracted into.
        let secret = "secret".repeat(15);
        let mut tar = tar_folder("./", 0o755);
        tar.extend(tar_member(&secret, b"text"));
        tar.resize(tar.len() + 1024, 0);
        fs::write(d.join("set.tar"), tar).unwrap();
        let parts = cut(&d.join("set.tar"), &d, 2, 1);
        // tells who can open the folder while files are extracted into it, and the one around it
        let program = d.join("program");
        fs::write(&program, "#!/bin/sh\nstat -c %a . .. > mode\n").unwrap();
        chmod(&program, 0o755);
        let mut tools = tool_sets();
        tools.push((
            "mode".into(),
            Tools {
                tar: Some(program),
                ..Default::default()
            },
        ));
        chmod(&d, 0o777);
        fs::create_dir(d.join("usual")).unwrap();
        let usual = fs::metadata(d.join("usual")).unwrap().mode() & 0o777;
        for (part, private) in [(0o644, false), (0o600, true)] {
            chmod(&parts[1], part);
            for (label, tools) in &tools {
                if !tools.can_extract(&parts[0]) {
                    continue;
                }
                let got = extract_with(tools, &parts[0], &out, &no).unwrap();
                let (name, text) = match label.as_str() {
                    "mode" if private => ("mode", "700\n700\n".into()),
                    "mode" => ("mode", format!("{usual:o}\n700\n")),
                    _ => (&*secret, "text".to_string()),
                };
                let mode = fs::metadata(&got).unwrap().mode() & 0o777;
                let folder = if private {
                    out.join("set")
                } else {
                    out.clone()
                };
                assert_eq!(names(&folder), [name], "{label} {private}");
                if private {
                    assert_eq!((&got, mode), (&folder, 0o700), "{label}");
                    // (root can make it someone else's, as the archive says)
                    assert_eq!(fs::metadata(&got).unwrap().uid(), me(), "{label}");
                    assert_eq!(names(&out), ["set"]);
                } else {
                    assert_eq!(got, folder.join(name), "{label}");
                }
                assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), text);
                fs::remove_dir_all(&out).unwrap();
                fs::create_dir(&out).unwrap();
            }
        }
        for (mode, alone) in [(0o700, true), (0o750, false), (0o704, false)] {
            chmod(&out, mode);
            assert_eq!(only_for_user(&File::open(&out).unwrap()), alone, "{mode:o}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    thread_local! {
        /// Stand in for a drive without permissions: how large the files there were each time when
        /// somebody asked whether they are only for the user.
        static SHARED: std::cell::RefCell<Option<Vec<u64>>> = const { std::cell::RefCell::new(None) };
    }
    pub(super) fn is_shared(new: &File) -> bool {
        SHARED.with_borrow_mut(|asked| {
            let asked = asked
                .as_mut()
                .map(|asked| asked.push(new.metadata().unwrap().len()));
            asked.is_some()
        })
    }

    #[test]
    fn nothing_private_is_copied_to_where_others_can_read_it() {
        let d = tmpdir("private-shared");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        let from = File::open(&d).unwrap();
        let parts = ["a.tar.001", "a.tar.002", "a.tar.003"].map(OsString::from);
        // whichever of them tells that it is private
        for modes in [[0o600, 0o644, 0o646], [0o646, 0o600, 0o644], [0o644; 3]] {
            for (part, mode) in parts.iter().zip(modes) {
                fs::write(d.join(part), "x").unwrap();
                fs::set_permissions(d.join(part), fs::Permissions::from_mode(mode)).unwrap();
            }
            SHARED.set(Some(vec![]));
            let whole = Whole::joined(&from, &parts, &d, &AtomicBool::new(false));
            let asked = SHARED.take().unwrap();
            if modes == [0o644; 3] {
                assert_eq!(fs::read(&whole.unwrap().file).unwrap(), b"xxx");
                assert!(asked.is_empty());
            } else {
                assert_eq!(whole.err().as_deref(), Some(NOT_PRIVATE), "{modes:?}");
                assert_eq!(asked, [0], "{modes:?}");
            }
            assert_eq!(names(&d), ["a.tar.001", "a.tar.002", "a.tar.003"]);
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nothing_private_is_extracted_to_where_others_can_read_it() {
        let d = tmpdir("extracted-shared");
        let (no, out) = (AtomicBool::new(false), d.join("out"));
        fs::create_dir(&out).unwrap();
        let unrar = Tools {
            unrar: program(&d, "unrar", &format!("{UNRAR}touch file \"$d/ran\"")),
            ..Default::default()
        };
        // (the program reads these volumes itself, so nothing is joined there before)
        let parts = ["x.part1.rar", "x.part2.rar"].map(|name| d.join(name));
        for (part, rar) in parts.iter().zip(RAR) {
            fs::write(part, rar).unwrap();
        }
        // (whatever the umask is: others may change this folder, and everyone may read the first part)
        for (path, mode) in [(&d, 0o775), (&parts[0], 0o644)] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        for (mode, expected) in [
            (0o600, Err(NOT_PRIVATE.into())),
            (0o644, Ok(out.join("file"))),
        ] {
            fs::set_permissions(&parts[1], fs::Permissions::from_mode(mode)).unwrap();
            SHARED.set(Some(vec![]));
            let got = extract_with(&unrar, &parts[0], &out, &no);
            SHARED.take();
            assert_eq!(got, expected, "{mode:o}");
            // (not even for a moment)
            assert_eq!(d.join("ran").exists(), got.is_ok(), "{mode:o}");
            assert_eq!(
                fs::read_dir(&out).unwrap().count(),
                usize::from(got.is_ok())
            );
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// "one two three", only stored, in two volumes of RAR 5.
    const RAR: [&[u8]; 2] = [
        b"Rar!\x1a\x07\x01\0S*4E\x03\x01\0\x01dpz^\x17\x02\x12\x06\x04\x0d\xa4\x83\x02\xbc\xcc\xe5\
          \xdf\0\x01\x08trip.txtone tw\x8f\x82=B\x03\x05\0\x01",
        b"Rar!\x1a\x07\x01\0\xedU4\xd7\x04\x01\0\x03\x01\x17\x1dql\x17\x02\x0a\x07\x04\x0d\xa4\x83\
          \x02\xd7\xd3%x\0\x01\x08trip.txto three\x19\xb2:5\x03\x05\0\0",
    ];

    /// The same of RAR 4, which calls them "x.rar" and "x.r00".
    const OLD_RAR: [&[u8]; 2] = [
        b"Rar!\x1a\x07\0\xb2\xefs\x01\x01\x0d\0\0\0\0\0\0\0\x01\0t\x02\x80(\0\x06\0\0\0\x0d\0\0\
          \0\x03\xbc\xcc\xe5\xdf\0\0\0]\x1d0\x08\0\xa4\x81\0\0trip.txtone tw\xa1Z{\x01@\x07\0",
        b"Rar!\x1a\x07\0\xf1\xfbs\x01\0\x0d\0\0\0\0\0\0\0$?t\x01\x80(\0\x07\0\0\0\x0d\0\0\0\
          \x03\xd7\xd3%x\0\0\0]\x1d0\x08\0\xa4\x81\0\0trip.txto three\xc4={\0@\x07\0",
    ];

    /// "one.txt" and "two.txt" in two volumes of RAR 4. The first one ends between them.
    const RAR_OF_TWO: [&[u8]; 2] = [
        b"Rar!\x1a\x07\0\xb2\xefs\x01\x01\x0d\0\0\0\0\0\0\0\x9d\x06t\0\x80'\0\x03\0\0\0\x03\0\0\0\
          \x03\xf1\x86lz\0\0\0]\x1d0\x07\0\xa4\x81\0\0one.txtone\xa1Z{\x01@\x07\0",
        b"Rar!\x1a\x07\0\xf1\xfbs\x01\0\x0d\0\0\0\0\0\0\0\x01\xcat\0\x80'\0\x03\0\0\0\x03\0\0\0\
          \x03f\x8a\xca\x11\0\0\0]\x1d0\x07\0\xa4\x81\0\0two.txttwo\xc4={\0@\x07\0",
    ];

    /// Two that are no volumes: "one.txt", and "two.txt" with "three.txt".
    const SINGLE_RARS: [&[u8]; 2] = [
        b"Rar!\x1a\x07\x01\0\xc5\x1a32\x03\x01\0\0q6\xe1\xa7\x16\x02\x02\x03\x04\x03\xa4\x83\
          \x02\xf1\x86lz\0\x01\x07one.txtone\x19\xb2:5\x03\x05\0\0",
        b"Rar!\x1a\x07\x01\0\xc5\x1a32\x03\x01\0\0\x86u\xd9R\x16\x02\x02\x03\x04\x03\xa4\x83\
          \x02f\x8a\xca\x11\0\x01\x07two.txttwo\xfa\xc9\xa1\xf1\x18\x02\x02\x05\x04\x05\xa4\x83\
          \x02\xf5\xd8\xc5F\0\x01\x09three.txtthree\x19\xb2:5\x03\x05\0\0",
    ];

    /// "one.txt" and "two.txt" with their dates, by the real one (6.24).
    const REAL_RAR: &[u8] = b"Rar!\x1a\x07\x01\x003\x92\xb5\xe5\x0a\x01\x05\x06\0\x05\x01\x01\x80\x80\0\
          \xd1\x09\xe7\x96%\x02\x03\x0b\x83\0\x04\x83\0\xa4\x83\x02\xf1\x86lz\x80\0\x01\x07one.txt\x0a\x03\x13\
          \xa55Wi\0e\xcd\x1done\xcd\x86\x04B%\x02\x03\x0b\x83\0\x04\x83\0\xa4\x83\x02f\x8a\xca\x11\x80\0\
          \x01\x07two.txt\x0a\x03\x13\xa55Wi\0e\xcd\x1dtwo\x1dwVQ\x03\x05\x04\0";

    /// If a RAR ends where another file could start, unrar extracts what is there and says "All OK".
    #[test]
    fn a_rar_without_its_end_is_an_error() {
        let (d, no) = (tmpdir("rar-end"), AtomicBool::new(false));
        let [out, x] = ["out", "x.rar"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        let unrar = Tools {
            unrar: program(&d, "unrar", &format!("{UNRAR}touch file")),
            ..Default::default()
        };
        let all = for_rar();
        let only_one = [(all.sevenz.clone(), None), (None, all.unrar.clone())];
        let real = only_one.map(|(sevenz, unrar)| Tools {
            sevenz,
            unrar,
            ..Default::default()
        });
        let extract = |tools: &Tools, rar: &Path, bytes: &[u8]| {
            fs::write(rar, bytes).unwrap();
            let got = extract_with(tools, rar, &out, &no);
            got.map(|got| {
                fs::remove_dir_all(&got)
                    .or_else(|_| fs::remove_file(&got))
                    .unwrap();
            })
        };
        let is_cut = |rar: &[u8], cancel| {
            fs::write(&x, rar).unwrap();
            let fault = rar_fault(&File::open(&x).unwrap(), &AtomicBool::new(cancel));
            fault.map(|fault| fault == Err(RarFault::Cut))
        };
        for rar in [REAL_RAR, SINGLE_RARS[0], SINGLE_RARS[1]] {
            // (unrar notices if only the last byte is missing)
            for there in 8..rar.len() - 1 {
                assert!(is_cut(&rar[..there], false).unwrap(), "{there}");
            }
            assert_eq!(extract(&unrar, &x, rar), Ok(()));
            let without_end = &rar[..rar.len() - 8];
            let e = extract(&unrar, &x, without_end);
            assert_eq!(e, Err("“x.rar” is not complete".into()));
            let e = extract(&unrar, &d.join("y.rar.001"), without_end);
            assert!(e.unwrap_err().starts_with("“y.rar” is not complete. "));
        }
        for tools in real.iter().filter(|tools| tools.can_extract(&x)) {
            assert_eq!(extract(tools, &x, REAL_RAR), Ok(()));
            // before and after each of the two files
            for there in [23, 68, 113] {
                assert!(extract(tools, &x, &REAL_RAR[..there]).is_err(), "{there}");
            }
        }
        let parts = ["trip.part1.rar", "trip.part2.rar"].map(|name| d.join(name));
        for cut in [None, Some(0), Some(1)] {
            for (i, (part, rar)) in parts.iter().zip(RAR).enumerate() {
                let missing = if cut == Some(i) { 8 } else { 0 };
                fs::write(part, &rar[..rar.len() - missing]).unwrap();
            }
            let e = extract_with(&unrar, &parts[1], &out, &no).err();
            let expected = "“trip.part1.rar” is not complete. ";
            let is_cut = e.is_some_and(|e| e.starts_with(expected));
            assert_eq!(is_cut, cut.is_some(), "{cut:?}");
        }
        // Something can be in front of it. unrar takes the first one that it finds. (Only the newer ones go on if that
        // is none.)
        let no_rar = |mark: &str, more| [mark.as_bytes(), &[more; 50]].concat();
        for (front, for_all) in [
            (&[0; 8][..], true),
            (&[b'x'; 100_000], true),
            (&no_rar("xRar!\x1a\x07\x01\0", 0xff), false),
            (&no_rar("xRar!\x1a\x07\x01\0", 0), false),
            (&no_rar("xRar!\x1a\x07\0", 0), false),
        ] {
            let behind = |rar| [front, rar].concat();
            assert_eq!(is_cut(&behind(REAL_RAR), false).ok(), Some(false));
            assert_eq!(is_cut(&behind(&REAL_RAR[..68]), false).ok(), Some(true));
            let older = [RAR_OF_TWO[1], &REAL_RAR[..68]].concat();
            assert_eq!(is_cut(&behind(&older), false).ok(), Some(false));
            let real = real.last().filter(|_| for_all);
            for tools in [Some(&unrar), real].into_iter().flatten() {
                if tools.can_extract(&x) {
                    assert_eq!(extract(tools, &x, &behind(REAL_RAR)), Ok(()));
                    let e = extract(tools, &x, &behind(&REAL_RAR[..68]));
                    assert_eq!(e, Err("“x.rar” is not complete".into()));
                }
            }
        }
        // the next headers are encrypted
        assert!(!is_cut(&[&REAL_RAR[..8], b"\0\0\0\0\x21\x04\0"].concat(), false).unwrap());
        assert!(is_cut(REAL_RAR, true).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_next_volume_of_a_rar_is_looked_for_like_unrar_does() {
        for (name, next, expected) in [
            (
                "x1.rar",
                Next::Numbered,
                &["x2.rar", "x1.r00", "x1.r00"][..],
            ),
            ("x9.rar", Next::Numbered, &["x10.rar", "x9.r00", "x9.r00"]),
            (
                "x.099.rar",
                Next::Numbered,
                &["x.100.rar", "x.099.r00", "x.099.r00"],
            ),
            ("7.rar", Next::Numbered, &["8.rar", "7.r00", "7.r00"]),
            (
                "x.p1of9.rar",
                Next::Numbered,
                &["x.p2of9.rar", "x.p1of9.r00", "x.p1of9.r00"],
            ),
            (
                "p1of9.rar",
                Next::Numbered,
                &["p1of10.rar", "p1of9.r00", "p1of9.r00"],
            ),
            (
                "x2.p.3.rar",
                Next::Numbered,
                &["x2.p.4.rar", "x2.p.3.r00", "x2.p.3.r00"],
            ),
            ("x.r00", Next::Numbered, &["x.r01", "x.r01", "x.r01"]),
            ("x.rar", Next::Numbered, &["x.r00", "x.r00"]),
            ("x1.rar", Next::Old, &["x1.r00", "x1.r00"]),
            ("X.RAR", Next::Old, &["X.R00", "X.r00"]),
            ("x.r08", Next::Old, &["x.r09", "x.r09"]),
            ("x.R19", Next::Old, &["x.R20", "x.r20"]),
            ("x.r99", Next::Old, &["x.s00", "x.s00"]),
            ("x.zip", Next::Old, &["x.z00", "x.z00"]),
            ("x", Next::Old, &["x00", "x00"]),
            ("x.", Next::Old, &["x.r00", "x.r00"]),
            ("", Next::Numbered, &["r00", "r00"]),
        ] {
            let names = names_of_next(name.as_bytes(), next);
            let expected: Vec<_> = expected.iter().map(|name| name.as_bytes()).collect();
            assert_eq!(names, expected, "{name}");
        }
    }

    /// Their names don't tell that they belong together, so only the program knows of the others.
    #[test]
    fn a_damaged_volume_that_only_unrar_looks_for_is_an_error() {
        let (d, no) = (tmpdir("old-volumes"), AtomicBool::new(false));
        let out = d.join("out");
        let unrar = Tools {
            unrar: program(&d, "unrar", &format!("{UNRAR}touch file")),
            ..Default::default()
        };
        let extract = |tools: &Tools, files: &[(&str, &[u8])]| {
            let set = d.join("set");
            for folder in [&set, &out] {
                let _ = fs::remove_dir_all(folder);
                fs::create_dir(folder).unwrap();
            }
            for (name, bytes) in files {
                fs::write(set.join(name), bytes).unwrap();
            }
            extract_with(tools, &set.join(files[0].0), &out, &no).map(|_| ())
        };
        let [one, two] = RAR_OF_TWO;
        // (the kind of the header of "two.txt")
        let mut damaged = two.to_vec();
        assert_eq!(damaged[22], 0x74);
        damaged[22] ^= 2;
        let cut = &two[..two.len() - 9];
        let older = |rar: &'static [u8]| &rar[..rar.len() - 7];
        // (new names for the older ones)
        let mut numbered = one.to_vec();
        numbered[10] |= 0x10;
        let mut crc = flate2::Crc::new();
        crc.update(&numbered[9..20]);
        numbered[7..9].copy_from_slice(&crc.sum().to_le_bytes()[..2]);
        let is = |what: &str| Err(what.to_string());
        type Files<'a> = &'a [(&'a str, &'a [u8])];
        let sets: &[(Files, _)] = &[
            (&[("x.rar", one), ("x.r00", two)], Ok(())),
            (&[("X.RAR", one), ("X.R00", two)], Ok(())),
            (
                &[("X.RAR", one), ("X.r00", &damaged)],
                is("“X.r00” is damaged"),
            ),
            (
                &[("x.rar", one), ("x.r00", &damaged)],
                is("“x.r00” is damaged"),
            ),
            (
                &[("x.rar", one), ("x.r00", cut)],
                is("“x.r00” is not complete"),
            ),
            (
                &[("x.rar", one), ("x.r00", one), ("x.r01", &damaged)],
                is("“x.r01” is damaged"),
            ),
            (&[("x.rar", one)], is("“x.rar” is not complete")),
            // the first one that unrar looks for counts
            (
                &[("x1.rar", one), ("x1.r00", two), ("x2.rar", &damaged)],
                Ok(()),
            ),
            (
                &[("x1.rar", &numbered), ("x1.r00", &damaged), ("x2.rar", two)],
                Ok(()),
            ),
            (
                &[("x1.rar", &numbered), ("x2.rar", &damaged)],
                is("“x2.rar” is damaged"),
            ),
            // without an end it only goes on if a file does
            (
                &[("x.rar", older(OLD_RAR[0])), ("x.r00", &damaged)],
                is("“x.r00” is damaged"),
            ),
            (&[("x.rar", older(one)), ("x.r00", &damaged)], Ok(())),
            (&[("x.rar", two), ("x.r00", &damaged)], Ok(())),
            // RAR 5
            (&[("x1.rar", RAR[0]), ("x2.rar", RAR[1])], Ok(())),
            (&[("x.rar", RAR[0]), ("x.r00", RAR[1])], Ok(())),
            (
                &[("x1.rar", RAR[0]), ("x2.rar", &RAR[1][..RAR[1].len() - 8])],
                is("“x2.rar” is not complete"),
            ),
            (
                &[("x1.rar", RAR[1]), ("x2.rar", &RAR[1][..RAR[1].len() - 8])],
                Ok(()),
            ),
        ];
        for (files, expected) in sets {
            let what: Vec<_> = files.iter().map(|(name, _)| name).collect();
            assert_eq!(&extract(&unrar, files), expected, "{what:?}");
        }
        fs::remove_dir_all(d.join("set")).unwrap();
        fs::create_dir_all(d.join("set/x.r00")).unwrap();
        fs::write(d.join("set/x.rar"), one).unwrap();
        let e = extract_with(&unrar, &d.join("set/x.rar"), &out, &no);
        assert!(e.is_err_and(|e| e.contains("not a regular file")));
        // Another program changes it, or puts something else there and then the old one back.
        let changed = is("“x.r00” changed while it was being extracted");
        for (what, expected) in [
            ("printf new >> \"$d/set/x.r00\"", &changed),
            (
                "cp \"$d/set/x.r00\" \"$d/new\" && mv \"$d/new\" \"$d/set/x.r00\"",
                &changed,
            ),
            ("mv \"$d/set/x.r00\" \"$d/new\"", &Ok(())),
        ] {
            let unrar = Tools {
                unrar: program(&d, "unrar", &format!("{UNRAR}touch file; {what}")),
                ..Default::default()
            };
            let got = extract(&unrar, &[("x.rar", one), ("x.r00", two)]);
            assert_eq!(&got, expected, "{what}");
        }
        // On some drives, a file that isn't open can get another number by itself.
        let set = d.join("set");
        super::super::ops_ident::tests::stand_in(set.clone(), "fuse.sshfs");
        for (what, expected) in [
            (
                "cp -p \"$d/set/x.r00\" \"$d/new\" && mv \"$d/new\" \"$d/set/x.r00\"",
                &Ok(()),
            ),
            ("printf new >> \"$d/set/x.r00\"", &changed),
            ("touch -d 2020-01-01 \"$d/set/x.r00\"", &changed),
        ] {
            let unrar = Tools {
                unrar: program(&d, "unrar", &format!("{UNRAR}touch file; {what}")),
                ..Default::default()
            };
            let got = extract(&unrar, &[("x.rar", one), ("x.r00", two)]);
            assert_eq!(&got, expected, "{what}");
        }
        for name in ["unrar", "7z"] {
            let tools = only_of(&for_rar(), name);
            if !tools.can_extract(&d.join("x.rar")) {
                continue;
            }
            assert_eq!(extract(&tools, &[("x.rar", one), ("x.r00", two)]), Ok(()));
            assert_eq!(names(&out.join("x")), ["one.txt", "two.txt"], "{name}");
            for second in [&damaged, cut] {
                let got = extract(&tools, &[("x.rar", one), ("x.r00", second)]);
                assert!(got.is_err(), "{name}");
                assert!(names(&out).is_empty(), "{name}");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar can extract that, too, and doesn't mention what is damaged.
    #[test]
    fn a_rar_behind_a_program_is_a_rar() {
        let (d, no) = (tmpdir("rar-program"), AtomicBool::new(false));
        let out = d.join("out");
        fs::create_dir(&out).unwrap();
        let bsdtar = program(&d, "bsdtar", "touch file");
        let unrar = program(&d, "unrar", &format!("{UNRAR}touch file"));
        let behind = |front: &[u8], rar: &[u8]| {
            let mut all = front.to_vec();
            all.resize(100_000, 0);
            [&all, rar].concat()
        };
        let list = [&b"PK\x05\x06"[..], &[0; 18]].concat();
        // Something else that has it in one of its files.
        let in_zip = zip_of(&[[(b"a", b""); 2]]);
        let in_zip = [&in_zip[..32], REAL_RAR, &in_zip[32..]].concat();
        let in_7z = |crc: u32| {
            let header = [&b"7z\xbc\xaf\x27\x1c\0\x04"[..], &crc.to_le_bytes()].concat();
            [&header[..], &[7; 20], REAL_RAR].concat()
        };
        let mut crc = flate2::Crc::new();
        crc.update(&[7; 20]);
        let image = |mark: &[u8]| {
            let mut image = behind(b"MZ", REAL_RAR);
            image[(32 << 10) + 1..][..5].copy_from_slice(mark);
            image
        };
        let is_rar = "(install unrar from RARLAB, or a 7-Zip that can read RAR)";
        let (rar, zip, other) = (Some(Kind::Rar), Some(Kind::Zip), None);
        for (name, bytes, kind) in [
            ("a.rar", behind(b"MZ", REAL_RAR), rar),
            ("a.rar", behind(b"\x7fELF", REAL_RAR), rar),
            ("a.rar", behind(b"MZ", RAR_OF_TWO[1]), rar),
            ("a.zip", behind(b"MZ", REAL_RAR), rar),
            ("a.tar", behind(b"MZ", REAL_RAR), rar),
            ("a.tar.gz", behind(b"MZ", REAL_RAR), rar),
            ("a.7z", behind(b"MZ", REAL_RAR), rar),
            ("a.iso", behind(b"MZ", REAL_RAR), rar),
            // (the program can have the mark of the other one, too)
            ("a.7z", behind(b"MZ", &in_7z(crc.sum() ^ 1)), rar),
            // something else that has one in it, or none
            ("a.zip", [behind(b"MZ", REAL_RAR), list].concat(), other),
            ("a.zip", behind(b"MZ", &in_zip), zip),
            ("a.rar", behind(b"MZ", &in_zip), zip),
            ("a.zip", behind(b"MZ", &in_zip[..32 + REAL_RAR.len()]), zip),
            // (right behind the shortest name)
            (
                "a.zip",
                behind(b"MZ", &[&in_zip[..31], REAL_RAR].concat()),
                zip,
            ),
            ("a.zip", behind(b"MZ", &[&in_zip, &b"\n"[..]].concat()), zip),
            // (not in the first part that is read)
            (
                "a.zip",
                behind(b"MZ", &[&[0; 1 << 20], &in_zip[..]].concat()),
                zip,
            ),
            ("a.7z", behind(b"MZ", &in_7z(crc.sum())), other),
            ("a.tar", tar_member("MZ.rar", REAL_RAR), other),
            ("a.iso", image(b"CD001"), Some(Kind::Disc(Image::Iso))),
            ("a.iso", image(b"BEA01"), other),
            ("a.rar", behind(b"MZ", b""), other),
            ("a.rar", behind(b"M", REAL_RAR), other),
        ] {
            let a = d.join(name);
            fs::write(&a, bytes).unwrap();
            let tools = |unrar: &Option<PathBuf>| Tools {
                bsdtar: bsdtar.clone(),
                unrar: unrar.clone(),
                ..Default::default()
            };
            let file = File::open(&a).unwrap();
            assert_eq!(kind_inside(&file, &no).unwrap(), kind, "{name}");
            let is_one = kind == rar;
            let got = extract_with(&tools(&None), &a, &out, &no);
            if kind == zip {
                // (the end of it is missing, or not that of all in front of it)
                assert!(got.as_ref().is_err_and(|e| e.ends_with("is not complete")));
            }
            assert_eq!(
                got.as_ref().is_err_and(|e| e.ends_with(is_rar)),
                is_one,
                "{name}"
            );
            if is_one {
                fs::remove_file(extract_with(&tools(&unrar), &a, &out, &no).unwrap()).unwrap();
            } else if let Ok(got) = got {
                fs::remove_file(got).unwrap();
            }
        }
        // It is only looked for in the first 4 MB, but its header can be behind that.
        let most = 4 << 20;
        for (at, is_there) in [
            (most - 100, true),
            (most - 10, true),
            (most - 1, true),
            (most, false),
        ] {
            for (rar, is_new) in [(REAL_RAR, true), (RAR_OF_TWO[1], false)] {
                let all = [vec![0; at], rar.to_vec()].concat();
                fs::write(d.join("a.rar"), all).unwrap();
                let found = start_of_rar(&File::open(d.join("a.rar")).unwrap()).unwrap();
                assert_eq!(found, is_there.then_some((at as u64, is_new)), "{at}");
            }
        }
        // What only looks like one takes time, so there is an end to it.
        let size = [0xff, 0xff, 0x03];
        let like_one = [&b"Rar!\x1a\x07\x01\0\0\0\0\0"[..], &size].concat();
        for (marks, is_right) in [(1000, true), (1001, false), (most / 15, false)] {
            let all = [&b"MZ"[..], &like_one.repeat(marks), &[0; 100_000]].concat();
            fs::write(d.join("a.rar"), all).unwrap();
            let work = crate::test_time::Work::now();
            let found = start_of_rar(&File::open(d.join("a.rar")).unwrap());
            assert_eq!(
                found.is_ok_and(|found| found.is_none()),
                is_right,
                "{marks}"
            );
            assert!(work.elapsed() < Duration::from_secs(5));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// If one bit of the kind of a header is wrong in the older format, unrar leaves out that file and says "All OK".
    #[test]
    fn a_damaged_header_in_an_older_rar_is_an_error() {
        let (d, no) = (tmpdir("old-rar"), AtomicBool::new(false));
        let [out, x] = ["out", "x.rar"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        // (`note` isn't in the checksum, and `wrong` is what is wrong about that)
        let block_with = |kind: u8, flags: u16, more: &[u8], note: &[u8], wrong: u8| {
            let size = (7 + more.len() + note.len()) as u16;
            let [flags, size] = [flags, size].map(u16::to_le_bytes);
            let header = [&[kind][..], &flags, &size, more].concat();
            let mut crc = flate2::Crc::new();
            crc.update(&header);
            let sum = crc.sum().to_le_bytes();
            [&[sum[0] ^ wrong, sum[1]], &header[..], note].concat()
        };
        let block = |kind, flags, more: &[u8], wrong| block_with(kind, flags, more, b"", wrong);
        let main = |flags| [b"Rar!\x1a\x07\0", &block(0x73, flags, &[0; 6], 0)[..]].concat();
        // (that it is by Unix, its checksum, date, version, that it is stored, and its mode)
        let about = |name: &str, high: &[u8]| {
            let mut crc = flate2::Crc::new();
            crc.update(name.as_bytes());
            let (size, sum) = ((name.len() as u32).to_le_bytes(), crc.sum().to_le_bytes());
            let more = b"\0\0\x30\x5d\x14\x30";
            let (len, mode) = ([name.len() as u8, 0], [0xa4, 0x81, 0, 0]);
            let parts = [&size, &size, &[3][..], &sum, more, &len, &mode, high];
            [&parts.concat(), name.as_bytes()].concat()
        };
        let file =
            |name: &str| [&block(0x74, 0x8000, &about(name, b""), 0), name.as_bytes()].concat();
        let (one, two, end) = (file("one"), file("two"), block(0x7b, 0x4000, b"", 0));
        let whole = [&main(0), &one, &two, &end[..]].concat();
        let fault = |rar: &[u8]| {
            fs::write(&x, rar).unwrap();
            rar_fault(&File::open(&x).unwrap(), &no).unwrap().err()
        };

        let old_with = |more: &[&[u8]]| [&main(0), &one, &more.concat(), &two, &end[..]].concat();
        // Some kinds have a sum of only the beginning, or of more than is there.
        let odd = [0x75, 0x76, 0x79].map(|kind| block(kind, 0, b"comment", 1));
        let signed = [0x76, 0x79].map(|kind| {
            let header = block(kind, 0x8000, b"\x04\0\0\0", 1);
            [&header, &b"sign"[..]].concat()
        });
        let odd = [
            odd.concat(),
            signed.concat(),
            block(0x75, 0x8000, b"comment", 1),
        ];
        let owner = [&block(0x77, 0, b"\x03\0\0\0\x01\x01", 1), &b"own"[..]].concat();
        let with_note = |name: &str, flags: u16, high: &[u8]| {
            let header = block_with(0x74, 0x8008 | flags, &about(name, high), b"a note", 0);
            [&header, name.as_bytes()].concat()
        };
        let notes = [with_note("five", 0, b""), with_note("six", 0x100, &[0; 8])].concat();
        let unknown = [&block(0x99, 0xc000, b"\x04\0\0\0", 0), &b"what"[..]].concat();
        let is_large = [
            &block(0x74, 0x8100, &about("four", &[0; 8]), 0),
            &b"four"[..],
        ]
        .concat();
        for rar in [
            &whole,
            &old_with(&[&odd.concat(), &owner, &notes, &unknown, &is_large]),
            // Not all have an end, or it is one of a volume that was made from the others.
            &whole[..whole.len() - 7],
            &[&whole[..whole.len() - 7], b"\0\0\x7b\x04\x40\x07\0"].concat(),
            &[&whole, &b"something else"[..]].concat(),
            // (with a comment)
            &[b"Rar!\x1a\x07\0", &block(0x73, 2, b"comment", 1)[..], &one].concat(),
            // (the next headers are encrypted)
            &[&main(0x80)[..], b"something else"].concat(),
            // (unrar can't notice either that a file is missing at the end)
            &whole[..whole.len() - 7 - two.len()],
        ] {
            assert_eq!(fault(rar), None, "{rar:?}");
        }
        let headers = [0, one.len()].map(|at| main(0).len() + at);
        let noted = with_note("three", 0, b"");
        let has_note = [&main(0), &one, &noted, &end[..]].concat();
        for (rar, last) in [(&whole, two.len() - 3), (&has_note, noted.len() - 5 - 6)] {
            for (start, len) in [(headers[0], one.len() - 3), (headers[1], last)] {
                for (at, bit) in (0..len * 8).map(|bit| (bit / 8, bit % 8)) {
                    let mut rar = rar.clone();
                    rar[start + at] ^= 1 << bit;
                    let found = fault(&rar);
                    // (if its size is wrong, it can seem to be longer than the rest)
                    let is_longer = found == Some(RarFault::Cut) && [5, 6].contains(&at);
                    let is_right = found == Some(RarFault::Damaged) || is_longer;
                    assert!(is_right, "{bit} at {at} of {start}: {found:?}");
                }
            }
        }
        for rar in [
            old_with(&[&block(0x7a, 0x8000, &about("CMT", b""), 1), b"CMT"]),
            old_with(&[&block(0x78, 0x8000, b"", 0)]),
            old_with(&[b"\0\0\x76\0\0\0\0"]),
            // (too short for a name)
            old_with(&[&block(0x74, 0x8008, b"\0\0\0\0", 0)]),
        ] {
            assert_eq!(fault(&rar), Some(RarFault::Damaged), "{rar:?}");
        }
        // Only at the end of a file nobody can tell that something is missing.
        for there in 8..whole.len() {
            let ends = [main(0).len(), headers[1], headers[1] + two.len()];
            let cut = (!ends.contains(&there)).then_some(RarFault::Cut);
            assert_eq!(fault(&whole[..there]), cut, "{there}");
        }
        // behind a file of more than 4 GB
        let mut large = about("one", b"\x01\0\0\0\x01\0\0\0");
        large[..8].fill(0);
        let large = [main(0), block(0x74, 0x8100, &large, 0)].concat();
        for (wrong, expected) in [(0, None), (1, Some(RarFault::Damaged))] {
            fs::write(&x, &large).unwrap();
            let rar = File::options().read(true).write(true).open(&x).unwrap();
            let next = block(0x7b, 0x4000, b"", wrong);
            rar.write_all_at(&next, large.len() as u64 + (1 << 32))
                .unwrap();
            assert_eq!(rar_fault(&rar, &no).unwrap().err(), expected);
            assert!(rar_fault(&rar, &AtomicBool::new(true)).is_err());
        }

        let mut damaged = whole.clone();
        damaged[headers[1] + 2] ^= 2;
        let unrar = Tools {
            unrar: program(&d, "unrar", &format!("{UNRAR}touch file")),
            ..Default::default()
        };
        for tools in [
            unrar,
            only_of(&for_rar(), "unrar"),
            only_of(&for_rar(), "7z"),
        ] {
            if !tools.can_extract(&x) {
                continue;
            }
            for (rar, is_whole) in [(&whole, true), (&damaged, false)] {
                fs::write(&x, rar).unwrap();
                let got = extract_with(&tools, &x, &out, &no);
                if is_whole {
                    let got = got.unwrap();
                    assert!(got.is_file() || names(&got) == ["one", "two"]);
                    let removed = fs::remove_dir_all(&got).or_else(|_| fs::remove_file(&got));
                    removed.unwrap();
                } else {
                    assert_eq!(got, Err("“x.rar” is damaged".into()));
                }
                assert!(names(&out).is_empty());
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// "trip.part1.rar" can also be what someone called the first of two archives.
    #[test]
    fn archives_called_like_volumes_are_extracted_by_themselves() {
        let d = tmpdir("single-rars");
        let (no, out) = (AtomicBool::new(false), d.join("out"));
        let both = ["trip.part1.rar", "trip.part2.rar"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        for (path, rar) in both.iter().zip(SINGLE_RARS) {
            fs::write(path, rar).unwrap();
        }
        assert_eq!(one_per_set(both.to_vec()), both);
        let all = for_rar();
        for (sevenz, unrar) in [(all.sevenz.clone(), None), (None, all.unrar.clone())] {
            let tools = Tools {
                sevenz,
                unrar,
                ..Default::default()
            };
            if !tools.can_extract(&both[0]) {
                continue;
            }
            for (path, found) in both.iter().zip(["one.txt", "trip.part2"]) {
                let got = extract_with(&tools, path, &out, &no).unwrap();
                assert_eq!(got, out.join(found));
            }
            assert_eq!(names(&out.join("trip.part2")), ["three.txt", "two.txt"]);
            fs::remove_dir_all(&out).unwrap();
            fs::create_dir(&out).unwrap();
        }
        for (path, rar) in both.iter().zip(RAR) {
            fs::write(path, rar).unwrap();
        }
        assert_eq!(one_per_set(both.to_vec()), both[..1]);
        let [one, two] = &both;
        fs::write(one, SINGLE_RARS[0]).unwrap();
        let e = split_set(two).unwrap().unwrap().whole(&out, &no).err();
        assert_eq!(e.as_deref(), Some("“trip.part1.rar” is another archive"));

        for (start, volume) in [
            (RAR[0], Some(true)),
            (RAR[1], Some(true)),
            (SINGLE_RARS[0], Some(false)),
            // with more behind the header, 128 bytes long
            (
                b"Rar!\x1a\x07\x01\0----\x05\x01\x01\x80\x01\x01",
                Some(true),
            ),
            (
                b"Rar!\x1a\x07\x01\0----\x05\x01\x01\x80\x01\x04",
                Some(false),
            ),
            // encrypted
            (b"Rar!\x1a\x07\x01\0----\x21\x04\0\0\0\x0f", None),
            // RAR 4
            (b"Rar!\x1a\x07\0Zns\x11\x01\x0d\0\0\0\0\0\0\0", Some(true)),
            (
                b"Rar!\x1a\x07\0\xcf\x90s\x10\x01\x0d\0\0\0\0\0\0\0",
                Some(false),
            ),
            (b"Rar!\x1a\x07\0--t\x11\x01", None),
            // cut, or something else
            (b"Rar!\x1a\x07\x01\0----\x03\x01", None),
            (b"Rar!\x1a\x07\x01\0----\x03\x01\0\x81", None),
            (b"Rar!\x1a\x07\0--s", None),
            (b"Rar!", None),
            (b"", None),
        ] {
            fs::write(one, start).unwrap();
            assert_eq!(is_volume(&File::open(one).unwrap(), 0), volume, "{start:?}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A network drive keeps a deleted file that is still open under another name, and the folder
    /// that it is in could not be deleted.
    #[test]
    fn joined_parts_are_closed_before_they_are_deleted() {
        use notify::event::{AccessKind, AccessMode, EventKind};
        use notify::{RecursiveMode, Watcher};
        let d = tmpdir("closed-first");
        fs::write(d.join("a.tar.001"), "x").unwrap();
        let (from, parts) = (File::open(&d).unwrap(), ["a.tar.001".into()]);
        let closed_first = || {
            let whole = Whole::joined(&from, &parts, &d, &AtomicBool::new(false)).unwrap();
            let (joined, _) = whole.joined.clone().unwrap();
            let (sender, events) = std::sync::mpsc::channel();
            let mut watcher = notify::recommended_watcher(sender).unwrap();
            watcher.watch(&joined, RecursiveMode::NonRecursive).unwrap();
            drop(whole);
            assert_eq!(names(&d), ["a.tar.001"]);
            loop {
                let event = events.recv_timeout(Duration::from_secs(30)).unwrap();
                match event.unwrap().kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => return true,
                    EventKind::Remove(_) => return false,
                    _ => {}
                }
            }
        };
        // (a program that another test starts right then has the file for a moment, too)
        assert!((0..100).any(|_| closed_first()));
        fs::remove_dir_all(&d).unwrap();
    }

    /// On sshfs, that can hit another file, which has its name by now.
    #[test]
    fn the_joined_file_is_only_emptied_where_it_is_meant_for_sure() {
        for (kind, left) in [("", 0), ("fuse.sshfs", 1)] {
            let d = tmpdir(&format!("emptied-{left}"));
            if !kind.is_empty() {
                super::super::ops_ident::tests::stand_in(d.clone(), kind);
            }
            fs::write(d.join("a.tar.001"), "x").unwrap();
            let (from, parts) = (File::open(&d).unwrap(), ["a.tar.001".into()]);
            let whole = Whole::joined(&from, &parts, &d, &AtomicBool::new(false)).unwrap();
            let file = whole.files[0].try_clone().unwrap();
            drop(whole);
            assert_eq!(file.metadata().unwrap().len(), left, "{kind}");
            assert_eq!(names(&d), ["a.tar.001"]);
            fs::remove_dir_all(&d).unwrap();
        }
    }

    #[test]
    fn volumes_are_read_as_they_were_found() {
        let d = tmpdir("rar-volumes");
        let (no, out) = (AtomicBool::new(false), d.join("out"));
        let [one, two] = ["trip.part1.rar", "trip.part2.rar"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        fs::write(&one, RAR[0]).unwrap();
        fs::write(&two, RAR[1]).unwrap();
        let all = for_rar();
        for (sevenz, unrar) in [(all.sevenz.clone(), None), (None, all.unrar.clone())] {
            let tools = Tools {
                sevenz,
                unrar,
                ..Default::default()
            };
            if !tools.can_extract(&two) {
                continue;
            }
            let got = extract_with(&tools, &two, &out, &no).unwrap();
            assert_eq!(got, out.join("trip.txt"));
            assert_eq!(fs::read_to_string(&got).unwrap(), "one two three");
            fs::remove_file(got).unwrap();
            fs::rename(&two, d.join("away")).unwrap();
            let e = extract_with(&tools, &one, &out, &no).unwrap_err();
            assert!(e.contains(" trip.part2.rar"), "{e}");
            fs::rename(d.join("away"), &two).unwrap();
            assert!(names(&out).is_empty());
        }

        // Another program changes one meanwhile. (unrar doesn't miss what a shorter one had behind a file.)
        for (does, is_same) in [
            (":", true),
            ("truncate -s -1 \"$d/trip.part2.rar\"", false),
            ("printf x >> \"$d/trip.part1.rar\"", false),
            ("touch -d 2020-01-01 \"$d/trip.part2.rar\"", false),
            ("mv \"$d/trip.part2.rar\" \"$d/away\"", true),
        ] {
            fs::write(&two, RAR[1]).unwrap();
            let tools = Tools {
                unrar: program(&d, "unrar", &format!("{UNRAR}touch file; {does}")),
                ..Default::default()
            };
            match extract_with(&tools, &one, &out, &no) {
                Ok(got) if is_same => fs::remove_file(got).unwrap(),
                Err(e) if !is_same => {
                    assert!(e.contains("” changed while it was being extracted"), "{e}")
                }
                other => panic!("{does}: {other:?}"),
            }
            assert!(names(&out).is_empty(), "{does}");
            fs::write(&one, RAR[0]).unwrap();
        }
        fs::rename(d.join("away"), &two).unwrap();

        // Someone puts a link in the place of a volume, after it was opened and before that.
        let split = split_set(&two).unwrap().unwrap();
        let canceled = split.whole(&out, &AtomicBool::new(true));
        assert_eq!(canceled.err().as_deref(), Some(CANCELED));
        let whole = split.whole(&out, &no).unwrap();
        fs::write(d.join("secret"), "secret").unwrap();
        fs::remove_file(&one).unwrap();
        std::os::unix::fs::symlink("secret", &one).unwrap();
        assert_eq!(fs::read(&whole.file).unwrap(), RAR[0]);
        let folder = whole.folder.clone();
        assert_eq!(names(&folder), ["trip.part1.rar", "trip.part2.rar"]);
        drop(whole);
        assert!(!folder.exists());
        assert!(split.whole(&out, &no).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar reads only one, and doesn't mention that there are more.
    #[test]
    fn one_volume_is_not_taken_for_the_archive() {
        let (d, no) = (tmpdir("one-volume"), AtomicBool::new(false));
        let out = d.join("out");
        fs::create_dir(&out).unwrap();
        for (name, error) in [("two", FOR_RAR), ("t*o", "for a pattern")] {
            let [first, second] = ["rar", "r00"].map(|end| d.join(format!("{name}.{end}")));
            fs::write(&first, RAR_OF_TWO[0]).unwrap();
            fs::write(&second, RAR_OF_TWO[1]).unwrap();
            let mut tools = only("bsdtar");
            if name == "t*o" {
                tools.unrar = program(&d, "unrar", &format!("{UNRAR}touch file"));
            }
            if tools.can_extract(&first) {
                let e = extract_with(&tools, &first, &out, &no).unwrap_err();
                assert!(e.contains(error), "{e}");
                assert!(names(&out).is_empty());
            }
            let tools = for_rar();
            if tools.sevenz.is_some() || tools.unrar.is_some() && name == "two" {
                let got = extract_with(&tools, &first, &out, &no).unwrap();
                assert_eq!(names(&got), ["one.txt", "two.txt"]);
                fs::remove_dir_all(got).unwrap();
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar doesn't compare what it extracts with the checksums in there, so it gets none of them.
    #[test]
    fn a_damaged_rar_is_not_extracted() {
        let (d, no) = (tmpdir("damaged-rar"), AtomicBool::new(false));
        let out = d.join("out");
        fs::create_dir(&out).unwrap();
        let whole = SINGLE_RARS[0];
        let mut damaged = whole.to_vec();
        let text = whole.windows(3).rposition(|text| text == b"one");
        damaged[text.unwrap()] = b'0';
        // It can have another name, or be in pieces.
        let (first, second) = whole.split_at(20);
        let rars = [
            ("whole.rar", whole),
            ("whole.zip", whole),
            ("whole.tar.gz", whole),
            ("pieces.rar.001", first),
            ("pieces.rar.002", second),
            ("pieces.zip.001", first),
            ("pieces.zip.002", second),
        ];
        for (name, rar) in rars.iter().chain(&[("damaged.rar", &*damaged)]) {
            fs::write(d.join(name), rar).unwrap();
        }
        let others = Tools {
            sevenz: None,
            unrar: None,
            ..available_tools().clone()
        };
        for (name, _) in rars {
            let e = extract_with(&others, &d.join(name), &out, &no).unwrap_err();
            assert!(e.ends_with(FOR_RAR), "{e}");
            assert!(names(&out).is_empty());
        }
        for tool in ["7z", "unrar"] {
            let Tools { sevenz, unrar, .. } = only_of(&for_rar(), tool);
            if sevenz.is_none() && unrar.is_none() {
                continue;
            }
            let tools = Tools {
                sevenz,
                unrar,
                ..others.clone()
            };
            for (name, _) in rars {
                let got = extract_with(&tools, &d.join(name), &out, &no);
                assert_eq!(got, Ok(out.join("one.txt")), "{tool}, {name}");
                fs::remove_file(got.unwrap()).unwrap();
            }
            let damaged = extract_with(&tools, &d.join("damaged.rar"), &out, &no);
            assert!(damaged.is_err(), "{tool}");
            assert!(names(&out).is_empty());
        }

        // Something else can have that name, or start in a similar way.
        let (text, other) = (d.join("Rar!"), d.join("other.rar"));
        fs::write(&text, "text").unwrap();
        for format in [ArchiveFormat::Zip, ArchiveFormat::Tar] {
            if others.bsdtar.is_some() {
                let sources = std::slice::from_ref(&text);
                let made = compress_with(&others, sources, &d.join("made"), format, &no).unwrap();
                fs::rename(made, &other).unwrap();
                let got = extract_with(&others, &other, &out, &no);
                assert_eq!(got, Ok(out.join("Rar!")));
                fs::remove_file(got.unwrap()).unwrap();
            }
        }

        // A tar starts with the name of its first file, and any RAR can be in there.
        let (more, end) = (tar_member("more.txt", b"more"), [0; 1024]);
        let tar_of = |name| [&tar_member(name, whole)[..], &more, &end].concat();
        let readers = || {
            let all = available_tools();
            let all = ["bsdtar", "tar"].map(|tool| only_of(all, tool));
            all.map(|tools| Tools {
                unrar: for_rar().unrar,
                ..tools
            })
        };
        for name in [
            "Rar!\x1a\x07a.rar",
            "Rar!\x1a\x07\x01a.rar",
            "Rar!\x1a\x07",
            "Rar!\x1a\x07\x01",
            "PK001.jpg",
            "PK00PK001.jpg",
            "PK\x07\x08",
            "PK\x07\x08PK",
        ] {
            fs::write(d.join("name.tar"), tar_of(name)).unwrap();
            for tools in readers()
                .iter()
                .filter(|t| t.bsdtar.is_some() || t.tar.is_some())
            {
                let got = extract_with(tools, &d.join("name.tar"), &out, &no).unwrap();
                assert_eq!(names(&got), [name, "more.txt"]);
                fs::remove_dir_all(got).unwrap();
            }
        }
        // What is wrong with one in there is no matter of the tar.
        let cut = tar_member("cut.rar", &REAL_RAR[..68]);
        fs::write(d.join("name.tar"), [&cut[..], &more, &end].concat()).unwrap();
        for tools in readers()
            .iter()
            .filter(|t| t.bsdtar.is_some() || t.tar.is_some())
        {
            let got = extract_with(tools, &d.join("name.tar"), &out, &no).unwrap();
            assert_eq!(names(&got), ["cut.rar", "more.txt"]);
            fs::remove_dir_all(got).unwrap();
        }
        // The second piece of this one starts with the RAR.
        let tar = tar_of("whole.rar");
        for (name, piece) in [("in.tar.001", &tar[..512]), ("in.tar.002", &tar[512..])] {
            fs::write(d.join(name), piece).unwrap();
        }
        for tools in readers()
            .iter()
            .filter(|t| t.bsdtar.is_some() || t.tar.is_some())
        {
            for name in ["in.tar.001", "in.tar.002"] {
                let tools = Tools {
                    unrar: None,
                    ..tools.clone()
                };
                let got = extract_with(&tools, &d.join(name), &out, &no).unwrap();
                assert_eq!(names(&got), ["more.txt", "whole.rar"]);
                fs::remove_dir_all(got).unwrap();
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Without a look at it, a program could get it that doesn't mention what is missing.
    #[test]
    fn what_cannot_be_looked_at_is_not_extracted() {
        // (its beginning can't be read)
        let odd = File::open("/proc/self/mem").unwrap();
        assert!(kind_inside(&odd, &AtomicBool::new(false)).is_err() && compression(&odd).is_err());
        assert!(
            disc_image(&odd).is_err()
                && iso_files(&odd, Image::Iso, &AtomicBool::new(false)).is_err()
        );
        let (d, no) = (tmpdir("no-look"), AtomicBool::new(false));
        let (out, rar) = (d.join("out"), d.join("a.rar"));
        fs::create_dir(&out).unwrap();
        fs::write(&rar, SINGLE_RARS[0]).unwrap();
        fs::set_permissions(&rar, fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&rar).is_ok() {
            return eprintln!("skipped: root can read everything");
        }
        let tools = Tools {
            bsdtar: program(&d, "bsdtar", "echo x > x"),
            ..Default::default()
        };
        let e = extract_with(&tools, &rar, &out, &no).unwrap_err();
        assert!(e.starts_with("“a.rar” could not be extracted: "), "{e}");
        assert!(names(&out).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_tar_that_starts_like_a_rar_is_extracted_whole() {
        let (d, no) = (tmpdir("tar-like-rar"), AtomicBool::new(false));
        let (tar, out) = (d.join("photos.tar"), d.join("out"));
        // unrar looks for a RAR anywhere in the file, so it would only extract the one in there.
        for first in [
            "Rar!\x1a\x07notes.rar",
            "Rar!\x1a\x07",
            "Rar!\x1a\x07\x01",
            "PK\x03\x04notes",
            "P*M\x18notes",
            "MZ.rar",
        ] {
            let mut data = tar_member(first, SINGLE_RARS[0]);
            data.extend(tar_member("separate.txt", b"separate"));
            data.resize(data.len() + 1024, 0);
            fs::write(&tar, data).unwrap();
            for tool in ["", "7z", "unrar"] {
                let Tools { sevenz, unrar, .. } = only_of(&for_rar(), tool);
                let tools = Tools {
                    sevenz,
                    unrar,
                    ..available_tools().clone()
                };
                fs::create_dir(&out).unwrap();
                let at = extract_with(&tools, &tar, &out, &no);
                // (bsdtar 3.7 takes this one for the start of something by zstd)
                if first.starts_with("P*M") && at.is_err() {
                    let list = Command::new(tools.bsdtar.unwrap())
                        .arg("-tf")
                        .arg(&tar)
                        .output();
                    assert!(!list.unwrap().status.success());
                    assert!(names(&out).is_empty());
                    fs::remove_dir(&out).unwrap();
                    continue;
                }
                let at = at.unwrap();
                assert_eq!(names(&at), [first, "separate.txt"], "{first:?}, {tool}");
                assert_eq!(fs::read(at.join(first)).unwrap(), SINGLE_RARS[0]);
                fs::remove_dir_all(&out).unwrap();
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// What is asked for if there is only bsdtar.
    const FOR_RAR: &str = " was found (install unrar from RARLAB, or a 7-Zip that can read RAR)";

    /// The installed programs that read RAR archives: unrar-free doesn't count, and many a 7-Zip can't.
    fn for_rar() -> Tools {
        let all = available_tools();
        let can_read = |sevenz: &PathBuf| {
            let said = Command::new(sevenz).arg("i").output().unwrap();
            String::from_utf8_lossy(&said.stdout).contains(" Rar5 ")
        };
        Tools {
            sevenz: all.sevenz.clone().filter(can_read),
            unrar: all.unrar.clone().filter(|unrar| is_unrar(unrar)),
            ..Default::default()
        }
    }

    /// The beginning of a stand-in for unrar: it says who made it, as the real one does.
    const UNRAR: &str =
        "[ \"$1\" = -cfg- ] && exec echo 'UNRAR 7.20  Copyright (c) Alexander Roshal'; ";

    /// It extracts one volume, or nothing at all, and that is no error for it.
    #[test]
    fn unrar_free_is_not_taken_for_unrar() {
        let (d, no) = (tmpdir("unrar-free"), AtomicBool::new(false));
        let out = d.join("out");
        fs::create_dir(&out).unwrap();
        let (first, second) = SINGLE_RARS[0].split_at(20);
        for (name, rar) in [
            ("two.rar", RAR_OF_TWO[0]),
            ("two.r00", RAR_OF_TWO[1]),
            ("one.rar", SINGLE_RARS[0]),
            ("pieces.rar.001", first),
            ("pieces.rar.002", second),
        ] {
            fs::write(d.join(name), rar).unwrap();
        }
        let free =
            "[ \"$1\" = -cfg- ] && echo 'unrar-free: invalid option' >&2 && exit 64; echo > part";
        for name in ["two.rar", "one.rar", "pieces.rar.002"] {
            let mut tools = Tools {
                unrar: program(&d, "unrar", free),
                ..Default::default()
            };
            let e = extract_with(&tools, &d.join(name), &out, &no).unwrap_err();
            assert_eq!(e, format!("No program to extract “{name}”{FOR_RAR}"));
            assert!(names(&out).is_empty());
            tools.sevenz = program(&d, "7z", "echo > all");
            let all = extract_with(&tools, &d.join(name), &out, &no);
            assert_eq!(all, Ok(out.join("all")));
            fs::remove_file(out.join("all")).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// In a shared folder, someone else could rename the folder that an archive is extracted into,
    /// and put a link to a folder of the user in its place.
    #[test]
    fn a_link_in_the_place_of_the_folder_is_not_followed() {
        // (or the one in it, which only the user can do)
        for (files, inner) in [
            ("one", ""),
            ("one two", ""),
            ("one", "/.*-*"),
            ("one two", "/.*-*"),
        ] {
            let d = tmpdir("swapped");
            let (out, private) = (d.join("out"), d.join("private"));
            fs::create_dir(&out).unwrap();
            fs::create_dir(&private).unwrap();
            fs::write(private.join("one"), "private").unwrap();
            fs::write(d.join("a.tar"), "x").unwrap();
            let tools = Tools {
                // while this one runs, someone else is at work
                bsdtar: program(
                    &d,
                    "bsdtar",
                    &format!(
                        "tmp=$(echo \"$d\"/out/.extract.filespace-*{inner})\n\
                         mv \"$tmp\" \"$d/moved\" && ln -s \"$d/private\" \"$tmp\"\n\
                         echo 'bsdtar: Error opening archive: Unrecognized archive format' >&2\n\
                         exit 1"
                    ),
                ),
                tar: program(
                    &d,
                    "tar",
                    &format!("for f in {files}; do echo new > $f; done"),
                ),
                ..Default::default()
            };
            let got = extract_with(&tools, &d.join("a.tar"), &out, &AtomicBool::new(false));
            assert_eq!(names(&private), ["one"]);
            assert_eq!(fs::read_to_string(private.join("one")).unwrap(), "private");
            if files == "one" {
                assert_eq!(got, Ok(out.join("one")));
                assert_eq!(fs::read_to_string(out.join("one")).unwrap(), "new\n");
            } else if inner.is_empty() {
                assert_eq!(got, Ok(out.join("a")));
                assert_eq!(names(&out.join("a")), ["one", "two"]);
            } else {
                let e = "The folder with the extracted files was moved";
                assert_eq!(got, Err(e.into()));
                assert!(!out.join("a").exists());
                assert_eq!(names(&d.join("moved")), ["one", "two"]);
            }
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// Archives of programs often have such folders.
    #[test]
    fn a_folder_that_cannot_be_written_to_is_extracted() {
        let d = tmpdir("read-only-folder");
        let (no, out) = (AtomicBool::new(false), d.join("out"));
        for name in ["folder/", "./"] {
            let mut tar = tar_folder(name, 0o555);
            for file in ["one", "two"] {
                tar.extend(tar_member(&format!("{name}{file}"), b"text"));
            }
            tar.resize(tar.len() + 1024, 0);
            fs::write(d.join("folder.tar"), tar).unwrap();
            for (label, tools) in tool_sets() {
                if !tools.can_extract(&d.join("folder.tar")) {
                    continue;
                }
                fs::create_dir(&out).unwrap();
                let got = extract_with(&tools, &d.join("folder.tar"), &out, &no);
                assert_eq!(got, Ok(out.join("folder")), "{label} {name}");
                assert_eq!(names(&out), ["folder"], "{label} {name}");
                let folder = out.join("folder");
                assert_eq!(names(&folder), ["one", "two"], "{label} {name}");
                // (bsdtar leaves the permissions of the folder that it extracts into alone)
                let mode = fs::metadata(&folder).unwrap().mode() & 0o777;
                assert!(mode == 0o555 || name == "./", "{label}: {mode:o}");
                fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
                fs::remove_dir_all(&out).unwrap();
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_archive_is_made_in_a_folder_of_its_own() {
        let d = tmpdir("own-folder");
        let [out, private, file] = ["out", "private", "file"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        fs::create_dir(&private).unwrap();
        fs::write(&file, "x").unwrap();
        let compress = |tools: &Tools, format: ArchiveFormat, cancel: &AtomicBool| {
            let dest = out.join(format!("a{}", format.extension()));
            compress_with(tools, std::slice::from_ref(&file), &dest, format, cancel)
        };
        let no = AtomicBool::new(false);
        // 7-Zip opens the archive (here `$to`) by its name.
        let sevenz = |script: &str| {
            let find = "for arg; do [ \"$arg\" = -- ] && break; to=$arg; done";
            program(&d, "7z", &format!("{find}\n{script}"))
        };

        // One program fails. The next one finds nothing of it, and what 7-Zip adds itself goes as well.
        let mut tools = Tools {
            bsdtar: program(&d, "bsdtar", "echo part; exit 1"),
            sevenz: sevenz(
                "before=$(ls -A \"${to%/*}\")\necho \"before: $before\" | tee \"$to\" > \"$to.tmp1\"",
            ),
            ..Default::default()
        };
        assert_eq!(
            compress(&tools, ArchiveFormat::Zip, &no),
            Ok(out.join("a.zip"))
        );
        assert_eq!(fs::read_to_string(out.join("a.zip")).unwrap(), "before: \n");
        assert_eq!(names(&out), ["a.zip"]);
        tools.sevenz = sevenz("echo part | tee \"$to\" > \"$to.tmp1\"; exit 2");
        tools.bsdtar = program(&d, "bsdtar", "echo before: $(ls -A \"$d\"/out/.a.*)");
        assert_eq!(
            compress(&tools, ArchiveFormat::SevenZ, &no),
            Ok(out.join("a.7z"))
        );
        let made = fs::read_to_string(out.join("a.7z")).unwrap();
        assert_eq!(made, "before: archive.7z\n");
        fs::remove_file(out.join("a.7z")).unwrap();
        assert_eq!(names(&out), ["a.zip"]);

        // Someone else puts a link in the place of the folder.
        tools.bsdtar = None;
        tools.sevenz = sevenz(
            "tmp=$(echo \"$d\"/out/.a.zip.filespace-*)\n\
             mv \"$tmp\" \"$d/moved\" && ln -s \"$d/private\" \"$tmp\"\n\
             echo new > \"$to\"; ls -A \"$d/private\" > \"$d/seen\"",
        );
        let link = |name: &&String| name.contains(".filespace-");
        assert_eq!(
            compress(&tools, ArchiveFormat::Zip, &no),
            Ok(out.join("a (2).zip"))
        );
        assert_eq!(fs::read_to_string(out.join("a (2).zip")).unwrap(), "new\n");
        assert_eq!(fs::read_to_string(d.join("seen")).unwrap(), "");
        assert!(names(&private).is_empty() && names(&d.join("moved")).is_empty());
        fs::remove_file(out.join(names(&out).iter().find(link).unwrap())).unwrap();

        // Someone else puts a link in the place of the archive. It stays there, as 7-Zip makes none.
        tools.sevenz = sevenz("ln -s \"$d/file\" \"$to\"");
        let error = compress(&tools, ArchiveFormat::Zip, &no).unwrap_err();
        let hidden = names(&out).into_iter().find(|name| link(&name)).unwrap();
        let taken =
            "a.zip: Another item has taken its place. Something is left in the hidden folder";
        assert_eq!(error, format!("{taken} “{hidden}”"));
        assert_eq!(names(&out.join(&hidden)), ["archive.zip"]);
        fs::remove_dir_all(out.join(hidden)).unwrap();
        assert_eq!(names(&out), ["a (2).zip", "a.zip"]);

        // It is canceled, and a server still makes files that the program had asked for.
        tools.sevenz = sevenz(
            "setsid sh -c 'while kill -0 $0; do :; done\n\
             n=0; while [ $n -lt 300 ]; do : > \"$1.tmp$n\" || exit; n=$((n+1)); done' \\\n\
             $$ \"$to\" 2> /dev/null &\n\
             echo part > \"$to\"; : > \"$d/started\"; sleep 60",
        );
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let start = Instant::now();
                while !d.join("started").exists() && start.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                cancel.store(true, Ordering::Relaxed);
            });
            let canceled = compress(&tools, ArchiveFormat::Zip, &cancel);
            assert_eq!(canceled, Err(CANCELED.into()));
        });
        assert_eq!(names(&out), ["a (2).zip", "a.zip"]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// A USB stick can refuse names that the drive of the archive takes, such as "What's new?".
    #[test]
    fn hidden_folders_have_names_that_every_drive_takes() {
        let d = fs::canonicalize(tmpdir("names")).unwrap();
        let (out, no) = (d.join("out"), AtomicBool::new(false));
        fs::create_dir(&out).unwrap();
        let script = "pwd -P > \"$d/used\"; readlink -f \"$3\" >> \"$d/used\"; echo x > x";
        let tools = Tools {
            bsdtar: program(&d, "bsdtar", script),
            ..Default::default()
        };
        let archives = ["What's new?.tar.gz", "a:b?.tar.gz.001", "a:b?.tar.gz.002"];
        let [single, first, second] = archives.map(|name| d.join(name));
        for archive in [&single, &first, &second] {
            fs::write(archive, "x").unwrap();
        }
        // (nobody else may read the second one, so there is one more folder)
        for (archive, mode, hidden) in [(&single, 0o644, 1), (&first, 0o644, 2), (&first, 0o600, 2)]
        {
            for part in [&first, &second] {
                fs::set_permissions(part, fs::Permissions::from_mode(mode)).unwrap();
            }
            let made = extract_with(&tools, archive, &out, &no).unwrap();
            fs::remove_dir_all(&made)
                .or_else(|_| fs::remove_file(&made))
                .unwrap();
            let used = fs::read_to_string(d.join("used")).unwrap();
            let used: Vec<_> = used
                .lines()
                .filter_map(|p| p.strip_prefix(out.to_str().unwrap()))
                .collect();
            assert_eq!(used.len(), hidden, "{used:?}");
            assert!(!used.iter().any(|p| p.contains([':', '?'])), "{used:?}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// On a network drive, this computer can go by what it knew some seconds ago.
    #[test]
    fn what_another_computer_moves_away_is_missed() {
        use crate::fs::ops_ident::tests::{MEANWHILE, OUTDATED, stand_in};
        let d = fs::canonicalize(tmpdir("far")).unwrap();
        for file in ["near/a", "far/a"].map(|name| d.join(name)) {
            fs::create_dir(file.parent().unwrap()).unwrap();
            fs::write(file, "x").unwrap();
        }
        fs::write(d.join("old"), "x").unwrap();
        stand_in(d.join("far"), "fuse.sshfs");
        let no = AtomicBool::new(false);
        let mut plan = Plan::new(Path::new("true"), &[]).cwd(&d);
        plan.check = Check::AreThere;
        plan.items = Rc::new(vec![b"near/a".into(), b"far/a".into()]);
        assert!(run_tool(&plan, &no).is_ok());
        // If the job is canceled while it looks at the last item, it isn't done either.
        static STOP: AtomicBool = AtomicBool::new(false);
        let stop = |_: &Path| STOP.store(true, Ordering::Relaxed);
        MEANWHILE.lock().unwrap().push((d.join("far/a/x"), stop));
        assert!(matches!(run_tool(&plan, &STOP), Err(ToolErr::Canceled)));

        for (item, other, change) in [
            // (it finds out as soon as it asks)
            ("near/a", "gone", "exit 1"),
            // (with sshfs, that takes more)
            ("far/a", "old", "mv \"$d/far/a\" \"$d/far/moved\"; exit 1"),
        ] {
            let outdated = (d.join(item), d.join(other), usize::MAX);
            OUTDATED.lock().unwrap().push(outdated);
            let tools = Tools {
                zip: program(&d, "zip", change),
                sevenz: program(&d, "7z", "echo x > \"$d/used\""),
                ..Default::default()
            };
            let (from, to) = ([d.join(item)], d.join("a.zip"));
            let got = compress_with(&tools, &from, &to, ArchiveFormat::Zip, &no);
            assert_eq!(got, Err("zip failed (exit code 1)".into()), "{item}");
            assert!(!d.join("used").exists(), "{item}");
            let Err(ToolErr::Failed(why)) = run_tool(&plan, &no) else {
                panic!("{item}")
            };
            let gone = "was moved, replaced or deleted in the meantime";
            assert_eq!(why, format!("“{item}” {gone}"));
            OUTDATED
                .lock()
                .unwrap()
                .retain(|(name, ..)| *name != d.join(item));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Someone else puts something in the place of the archive right before it gets its name.
    #[test]
    fn only_the_archive_that_was_made_gets_its_name() {
        use crate::fs::ops_ident::tests::{OUTDATED, stand_in};
        let d = fs::canonicalize(tmpdir("swapped")).unwrap();
        let [file, link, folder, gone] =
            ["file", "link", "folder", "gone"].map(|name| d.join(name));
        fs::write(&file, "x").unwrap();
        std::os::unix::fs::symlink("file", &link).unwrap();
        fs::create_dir(&folder).unwrap();
        // With sshfs, a file has a number for each of its names. So another one is no sign there, but a link is.
        // Only a link doesn't stay where it is.
        let taken = Some("a.zip: Another item has taken its place");
        let no_look = Some("“a.zip” could not be made: No such file or folder");
        let sevenz = "for arg; do [ \"$arg\" = -- ] && break; to=$arg; done; echo new > \"$to\"";
        let sevenz = Tools {
            sevenz: program(&d, "7z", sevenz),
            ..Default::default()
        };
        let zip = Tools {
            zip: program(&d, "zip", &format!("echo new; {}", list_of(&["file"]))),
            ..Default::default()
        };
        for (name, tools) in [("7z", sevenz), ("zip", zip)] {
            for (kind, theirs, error, stays) in [
                ("ext4", &file, taken, true),
                ("ext4", &link, taken, false),
                ("ext4", &folder, taken, true),
                ("ext4", &gone, no_look, true),
                ("fuse.sshfs", &file, None, true),
                ("fuse.sshfs", &link, taken, false),
                ("fuse.sshfs", &folder, taken, true),
            ] {
                let theirs_is = theirs.file_name().unwrap().display();
                let case = format!("{name} {kind} {theirs_is}");
                let out = d.join(&case);
                fs::create_dir(&out).unwrap();
                stand_in(out.clone(), kind);
                let to = out.join("a.zip");
                let theirs = (to.clone(), theirs.clone(), usize::MAX);
                OUTDATED.lock().unwrap().push(theirs);
                let (files, no) = ([file.clone()], AtomicBool::new(false));
                let made = compress_with(&tools, &files, &to, ArchiveFormat::Zip, &no);
                let expected = error.map_or(Ok(to), |error| Err(error.into()));
                assert_eq!(made, expected, "{case}");
                assert_eq!(names(&out).len(), usize::from(stays), "{case}");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Zeros behind the end of a .tar.zst damage it. bsdtar writes some to "-", and so does GNU tar if something
    /// has that name.
    #[test]
    fn nothing_comes_after_the_end_of_an_archive() {
        use std::os::unix::fs::symlink;
        let (d, no, all) = (tmpdir("end"), AtomicBool::new(false), available_tools());
        let mut tars = vec![all.tar.clone()];
        // (some systems call it tar)
        if let Some(bsdtar) = &all.bsdtar {
            symlink(bsdtar, d.join("tar")).unwrap();
            tars.push(Some(d.join("tar")));
        }
        let [file, dash] = ["file", "-"].map(|name| d.join("in").join(name));
        for in_the_way in ["nothing", "a folder", "a link to itself"] {
            fs::create_dir(d.join("in")).unwrap();
            fs::write(&file, "x").unwrap();
            match in_the_way {
                "nothing" => {}
                "a folder" => fs::create_dir(&dash).unwrap(),
                _ => symlink("-", &dash).unwrap(),
            }
            for tar in &tars {
                let tools = Tools {
                    tar: tar.clone(),
                    bsdtar: None,
                    sevenz: None,
                    ..all.clone()
                };
                for format in ArchiveFormat::ALL {
                    // (what isn't compressed ends with zeros)
                    let skip = [ArchiveFormat::Zip, ArchiveFormat::Tar].contains(&format);
                    if skip || !tools.can_compress(format) {
                        continue;
                    }
                    let to = d.join(format!("a{}", format.extension()));
                    let made = compress_with(&tools, std::slice::from_ref(&file), &to, format, &no);
                    let size = fs::metadata(made.unwrap()).unwrap().len();
                    assert!(size < 10240, "{tar:?}, {format:?}, {in_the_way}: {size}");
                    fs::remove_file(to).unwrap();
                }
            }
            fs::remove_dir_all(d.join("in")).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Each program that makes archives, without the others.
    fn each_alone(all: &Tools) -> [(&'static str, Tools); 4] {
        let mut each = ["bsdtar", "7z", "zip", "tar"].map(|name| (name, all.clone()));
        for (name, tools) in &mut each {
            tools.bsdtar.take_if(|_| *name != "bsdtar");
            tools.sevenz.take_if(|_| *name != "7z");
            tools.zip.take_if(|_| *name != "zip");
            tools.tar.take_if(|_| *name != "tar");
        }
        each
    }

    const NEEDS_ONE: &str = "Permission denied (os error 13). 7-Zip needs one";

    /// Is 7-Zip the only one of these that makes such an archive?
    fn needs_7z(tools: &Tools, format: ArchiveFormat) -> bool {
        let sevenz = None;
        !Tools {
            sevenz,
            ..tools.clone()
        }
        .can_compress(format)
    }

    /// On some network drives, new items belong to somebody else. (Here, nobody may do anything with them.)
    /// Only bsdtar needs to open the archive once more.
    #[test]
    fn where_a_new_folder_is_of_no_use_an_archive_is_made_beside_it() {
        use crate::fs::ops_ident::{acl_for_test, set_xattr_for_test};
        let d = tmpdir("not-ours");
        let (no, out, file) = (AtomicBool::new(false), d.join("out"), d.join("file"));
        fs::create_dir(&out).unwrap();
        fs::write(&file, "x").unwrap();
        let rules = acl_for_test(&[1, 4, 32].map(|who| (who, 0, u32::MAX)));
        let set = set_xattr_for_test(&out, "system.posix_acl_default", &rules);
        if set.is_err_and(|e| e.raw_os_error() == Some(libc::EOPNOTSUPP)) {
            eprintln!("skipped: no ACLs on this file system");
            return;
        }
        let open = |p: &Path| fs::set_permissions(p, fs::Permissions::from_mode(0o644)).unwrap();
        let mut made = vec![];
        for (name, tools) in each_alone(available_tools()) {
            for format in ArchiveFormat::ALL {
                if !tools.can_compress(format) {
                    continue;
                }
                let name = format!("{name}{}", format.extension());
                let sources = std::slice::from_ref(&file);
                let archive = compress_with(&tools, sources, &out.join(&name), format, &no);
                // (some systems call it tar)
                let is_bsdtar = |tar: &PathBuf| !is_gnu_tar(tar.as_os_str());
                if tools.bsdtar.is_some() || tools.tar.as_ref().is_some_and(is_bsdtar) {
                    assert!(archive.is_err_and(|e| e.contains("/dev/stdout")));
                    continue;
                }
                if needs_7z(&tools, format) {
                    assert!(archive.is_err_and(|e| e.contains(NEEDS_ONE)));
                    continue;
                }
                assert_eq!(archive, Ok(out.join(&name)));
                open(&out.join(&name));
                let back = super::extract(&out.join(&name), None, &d, &no).unwrap();
                assert_eq!(fs::read_to_string(back).unwrap(), "x", "{name}");
                made.push(name);
            }
        }
        made.sort();
        assert_eq!(names(&out), made);
        // one program fails, and the next one finds nothing of it
        let tools = Tools {
            bsdtar: program(&d, "bsdtar", "echo part; exit 1"),
            zip: program(
                &d,
                "zip",
                "stat -c %s \"$d\"/out/.a.* > \"$d/seen\"; exit 1",
            ),
            ..Default::default()
        };
        let sources = std::slice::from_ref(&file);
        let archive = compress_with(&tools, sources, &out.join("a"), ArchiveFormat::Zip, &no);
        assert!(archive.is_err());
        assert_eq!(fs::read_to_string(d.join("seen")).unwrap(), "0\n");
        // nothing can be extracted there, and nothing stays
        fs::write(d.join("b.tar"), "").unwrap();
        assert!(super::extract(&d.join("b.tar"), None, &out, &no).is_err());
        assert_eq!(names(&out), made);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Everything at `p`, with what is in the files and where the links lead to.
    fn all_of(p: &Path) -> Vec<(PathBuf, String)> {
        let all = walkdir::WalkDir::new(p).follow_root_links(false);
        let all = all.sort_by_file_name().into_iter().map(|e| {
            let e = e.unwrap();
            let what = match e.file_type() {
                kind if kind.is_symlink() => {
                    format!("-> {}", e.path().read_link().unwrap().display())
                }
                kind if kind.is_dir() => "folder".into(),
                _ => fs::read_to_string(e.path()).unwrap(),
            };
            (e.path().strip_prefix(p).unwrap().into(), what)
        });
        all.collect()
    }

    /// No program may leave anything out, or put something else into the archive.
    #[test]
    fn an_archive_has_everything_or_is_not_there() {
        use std::os::unix::fs::symlink;
        let d = tmpdir("everything");
        let [from, to] = ["from", "to"].map(|name| d.join(name));
        let mut items = vec![];
        // names that mean something else to one of the programs
        for name in [
            "@a", "-Ca", "-", "--", "-x", "c:a", "\\a", "\\141", "a\\\\b", "a\\b", "a*b", "aXb",
            "a",
        ] {
            let [file, folder] = ["files", "folders"].map(|dir| from.join(dir).join(name));
            fs::create_dir_all(folder.join("sub")).unwrap();
            fs::write(folder.join("sub/file"), name).unwrap();
            symlink("sub", folder.join("to a folder")).unwrap();
            symlink("nowhere", folder.join("to nowhere")).unwrap();
            fs::create_dir_all(from.join("files")).unwrap();
            fs::write(&file, name).unwrap();
            items.extend([file, folder]);
        }
        // what can't be read, or of which only the names can
        let closed = [("file", 0), ("folder", 0), ("names", 0o400)];
        let mode = |kind: &str, mode| {
            let p = from.join(kind).join("closed");
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        };
        for (kind, bits) in closed {
            let mut file = from.join(kind).join("closed");
            if kind != "file" {
                file.push("inside");
            }
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "not empty (nobody opens an empty file)").unwrap();
            mode(kind, bits);
        }
        // (root can read everything)
        if File::open(from.join("file/closed")).is_err() {
            items.extend(closed.map(|(kind, _)| from.join(kind)));
        }
        // (nobody needs to look into what a link leads to)
        items.push(from.join("folder/link"));
        symlink("closed", items.last().unwrap()).unwrap();
        let (no, all) = (AtomicBool::new(false), available_tools());
        let together = [("all", all.clone())];
        for (program, tools) in each_alone(all).into_iter().chain(together) {
            for format in ArchiveFormat::ALL {
                for item in items.iter().filter(|_| tools.can_compress(format)) {
                    let what = format!("{program}, {format:?}, {item:?}");
                    fs::create_dir(&to).unwrap();
                    let archive = to.join(format!("a{}", format.extension()));
                    let item = std::slice::from_ref(item);
                    let made = compress_with(&tools, item, &archive, format, &no);
                    let is_closed = |(kind, _): &&(&str, u32)| item[0] == from.join(kind);
                    if let Some((kind, _)) = closed.iter().find(is_closed) {
                        let error = made.expect_err(&what);
                        let all_say =
                            |name| format!("“{name}” could not be read: Permission denied");
                        match *kind {
                            "folder" => assert_eq!(error, all_say("closed"), "{what}"),
                            "names" => assert_eq!(error, all_say("inside"), "{what}"),
                            _ => assert!(error.contains("ermission denied"), "{what}: {error}"),
                        }
                        assert!(names(&to).is_empty(), "{what}");
                    } else {
                        assert_eq!(made, Ok(archive.clone()), "{what}");
                        // (In a 7z archive, the names have no "./". Then "c:" is a drive for bsdtar again.)
                        let ours = program == "all" && format != ArchiveFormat::SevenZ;
                        let readers = match ours {
                            true => vec![("all", all.clone())],
                            false => each_alone(all).into(),
                        };
                        let is_whole = readers.iter().any(|(name, tools)| {
                            let into = to.join(name);
                            fs::create_dir(&into).unwrap();
                            let back = super::extract_with(tools, &archive, None, &into, &no);
                            back.is_ok_and(|back| {
                                back.file_name() == item[0].file_name()
                                    && all_of(&back) == all_of(&item[0])
                            })
                        });
                        assert!(is_whole, "{what}");
                    }
                    fs::remove_dir_all(&to).unwrap();
                }
            }
        }
        for (kind, _) in closed {
            mode(kind, 0o700);
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A disk can be damaged, and a network drive can be gone in the middle of a file.
    #[test]
    fn half_a_file_is_an_error() {
        let d = tmpdir("half");
        let (no, all) = (AtomicBool::new(false), available_tools());
        let compress = |tools: &Tools, file: &Path, format: ArchiveFormat| {
            let archive = d.join("out").join(format!("a{}", format.extension()));
            compress_with(tools, &[file.to_path_buf()], &archive, format, &no)
        };
        fs::create_dir(d.join("out")).unwrap();
        // It says that it has 4096 bytes, but nobody can read them.
        let speed = Path::new("/sys/class/net/lo/speed");
        if fs::metadata(speed).is_ok_and(|m| m.len() > 0) && fs::read(speed).is_err() {
            for (program, tools) in each_alone(all).into_iter().chain([("all", all.clone())]) {
                for format in ArchiveFormat::ALL {
                    if tools.can_compress(format) {
                        let made = compress(&tools, speed, format);
                        assert!(made.is_err(), "{program}, {format:?}");
                    }
                }
            }
        }
        // zip only warns, among the names of all files and other warnings.
        let says = |line: &str, end: &str| {
            let script = format!(
                "for n in $(seq 3000); do echo \"  adding: $n (stored 0%)\"; echo \"zip warning: ignoring FIFO: $n\"; \
                 [ $n != 9 ] || {line}; done >&2; {}; {end}",
                list_of(&["zip"])
            );
            let zip = program(&d, "zip", &script);
            let tools = Tools {
                zip,
                ..Default::default()
            };
            compress(&tools, &d.join("zip"), ArchiveFormat::Zip)
        };
        let warning =
            "printf '\\tzip warning:  file size changed while zipping zip\\n (stored 0%%)\\n'";
        let error = "zip: file size changed while zipping zip";
        assert_eq!(says(warning, ""), Err(error.into()));
        let full = "echo 'zip I/O error: No space left on device' >&2; exit 14";
        let error = says(warning, full).unwrap_err();
        assert!(error.ends_with("; No space left on device"), "{error}");
        assert!(names(&d.join("out")).is_empty());
        assert_eq!(says("echo", ""), Ok(d.join("out/a.zip")));
        fs::remove_dir_all(&d).unwrap();
    }

    /// 7-Zip would open them for a ZIP, and wait until a program writes something.
    #[test]
    fn pipes_are_left_out_by_7zip() {
        let tools = Tools {
            sevenz: available_tools().sevenz.clone(),
            ..Default::default()
        };
        if tools.sevenz.is_none() {
            return;
        }
        let d = tmpdir("pipes");
        // (it could take some of these names for an option, a list, another folder or a pattern)
        let chosen = ["-x", "b\\s", "@at", "c:x", "pipe", "file"].map(|name| d.join(name));
        for folder in &chosen[..4] {
            fs::create_dir(folder).unwrap();
            for name in ["file", "abc", "pip"] {
                fs::write(folder.join(name), name).unwrap();
            }
        }
        fs::write(&chosen[5], "file").unwrap();
        fs::write(d.join("-x/pipe"), "not a pipe").unwrap();
        let pipe = |path: &Path| {
            let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        };
        for name in [
            "b\\s/pipe",
            "@at/pipe",
            "c:x/pipe",
            "-x/a*c",
            "-x/ p\"\n",
            "pipe",
        ] {
            pipe(&d.join(name));
        }
        let _socket = std::os::unix::net::UnixListener::bind(d.join("-x/socket")).unwrap();
        for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ] {
            let out = d.join(format!("out{}", format.extension()));
            fs::create_dir(&out).unwrap();
            let no = AtomicBool::new(false);
            let archive = out.join(format!("a{}", format.extension()));
            let (done, wait) = std::sync::mpsc::channel::<()>();
            let made = std::thread::scope(|scope| {
                let no = &no;
                scope.spawn(move || {
                    if wait.recv_timeout(Duration::from_secs(20)).is_err() {
                        no.store(true, Ordering::Relaxed);
                    }
                });
                let made = compress_with(&tools, &chosen, &archive, format, no);
                done.send(()).ok();
                made
            });
            let all = extract_with(&tools, &made.unwrap(), &out, &no).unwrap();
            assert_eq!(names(&all), ["-x", "@at", "b\\s", "c:x", "file"]);
            assert_eq!(names(&all.join("-x")), ["abc", "file", "pip", "pipe"]);
            assert_eq!(fs::read(all.join("-x/pipe")).unwrap(), b"not a pipe");
            for folder in ["@at", "b\\s", "c:x"] {
                assert_eq!(names(&all.join(folder)), ["abc", "file", "pip"]);
            }
        }
        // For 7-Zip 16, these two have the same name, so it would leave out both.
        fs::write(d.join("@at/é"), "").unwrap();
        pipe(&d.join("@at").join(OsStr::from_bytes(b"\xe9")));
        let without_7zip = Tools {
            bsdtar: tools.sevenz.clone(), // (it isn't started)
            ..Default::default()
        };
        for (format, tools) in [
            (ArchiveFormat::Zip, &tools),
            (ArchiveFormat::SevenZ, &tools),
            // (bsdtar can't write all names to such an archive)
            (ArchiveFormat::SevenZ, available_tools()),
            (ArchiveFormat::SevenZ, &without_7zip),
        ] {
            let archive = d.join(format!("odd{}", format.extension()));
            let made = compress_with(tools, &chosen, &archive, format, &AtomicBool::new(false));
            let why = made.unwrap_err();
            assert!(why.contains("7-Zip can't leave it out safely"), "{why}");
            assert!(!archive.exists());
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// The same bsdtar, whatever the locale of the test is.
    fn in_utf8(d: &Path, bsdtar: &Path) -> Option<PathBuf> {
        let script = format!("LC_ALL=C.UTF-8 exec '{}' \"$@\"", bsdtar.display());
        fs::create_dir(d.join("utf8")).unwrap();
        program(&d.join("utf8"), "bsdtar", &script)
    }

    /// bsdtar writes each byte that isn't UTF-8 as the same character to a .7z, with exit code 0.
    #[test]
    fn no_file_is_lost_in_a_7z_for_its_name() {
        let d = tmpdir("odd-names");
        let folder = d.join("folder");
        fs::create_dir(&folder).unwrap();
        let odd = [&b"\xe8"[..], b"\xe9"].map(OsStr::from_bytes);
        for name in odd {
            fs::write(folder.join(name), name.as_bytes()).unwrap();
        }
        let no = AtomicBool::new(false);
        let make = |tools: &Tools| {
            let (from, to) = ([folder.clone()], d.join("a.7z"));
            compress_with(tools, &from, &to, ArchiveFormat::SevenZ, &no)
        };
        let Tools { bsdtar, sevenz, .. } = available_tools().clone();
        let bsdtar = bsdtar.and_then(|tool| in_utf8(&d, &tool));
        let all_tools = Tools {
            bsdtar: bsdtar.clone(),
            ..available_tools().clone()
        };
        // (if 7-Zip fails, bsdtar isn't asked, either)
        let broken = program(&d, "7z", "exit 2");
        for (sevenz, why) in [(None, NOT_IN_7Z), (broken, "7z failed")] {
            let bsdtar = bsdtar.clone().or_else(|| program(&d, "bsdtar", ""));
            let error = make(&Tools {
                bsdtar,
                sevenz,
                ..Default::default()
            });
            let error = error.unwrap_err();
            assert!(error.contains(why), "{error}");
            assert!(!d.join("a.7z").exists());
        }
        if sevenz.is_some() {
            let made = make(&all_tools).unwrap();
            let all = extract_with(&all_tools, &made, &d, &no).unwrap();
            fs::remove_file(made).unwrap();
            // (bsdtar spells such names from 7-Zip in another way, but both are there)
            let files = fs::read_dir(&all).unwrap();
            let mut inside = Vec::from_iter(files.map(|e| fs::read(e.unwrap().path()).unwrap()));
            inside.sort();
            assert_eq!(inside, odd.map(|name| name.as_bytes().to_vec()));
            fs::remove_dir_all(all).unwrap();
        }
        for name in odd {
            fs::remove_file(folder.join(name)).unwrap();
        }
        fs::write(folder.join("é"), "").unwrap();
        let make_by = |bsdtar| {
            make(&Tools {
                bsdtar,
                ..Default::default()
            })
        };
        if bsdtar.is_some() {
            let made = make_by(bsdtar.clone()).unwrap();
            assert!(made.exists());
            fs::remove_file(made).unwrap();
        }
        // It leaves out a link, or writes names in a wrong way, and only mentions that.
        for said in [
            "folder/link: symlink path could not be converted to UTF-8",
            "folder/é: A filename cannot be converted to UTF-16LE;You should disable making Joliet extension",
        ] {
            let bsdtar = program(&d, "bsdtar", &format!("echo 'bsdtar: {said}' >&2"));
            assert_eq!(make_by(bsdtar).unwrap_err(), NOT_IN_7Z);
            assert!(!d.join("a.7z").exists());
        }
        std::os::unix::fs::symlink(odd[0], folder.join("link")).unwrap();
        if bsdtar.is_some() {
            // (some versions can do it)
            match make_by(bsdtar) {
                Ok(made) => {
                    let all = extract_with(&all_tools, &made, &d, &no).unwrap();
                    assert!(all.join("link").is_symlink());
                    fs::remove_dir_all(all).unwrap();
                }
                Err(error) => assert_eq!(error, NOT_IN_7Z),
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// If a folder can't be read any more after Filespace has looked into it, zip leaves out what is in there, and
    /// doesn't mention it.
    #[test]
    fn what_zip_leaves_out_is_an_error() {
        let d = tmpdir("left-out");
        let [photos, closed, out] = ["photos", "photos/closed", "out"].map(|name| d.join(name));
        for dir in [&photos, &closed, &out] {
            fs::create_dir(dir).unwrap();
        }
        for file in ["note", "photos/line\nbreak", "photos/closed/a"] {
            fs::write(d.join(file), "x").unwrap();
        }
        std::os::unix::fs::symlink("closed", photos.join("link")).unwrap();
        // (not in a zip)
        let made = Command::new("mkfifo").arg(photos.join("pipe")).status();
        assert!(made.unwrap().success());
        let compress_by = |tools: Tools| {
            let (sources, no) = ([d.join("note"), photos.clone()], AtomicBool::new(false));
            compress_with(
                &tools,
                &sources,
                &out.join("a.zip"),
                ArchiveFormat::Zip,
                &no,
            )
            .map(|zip| {
                fs::remove_file(zip).unwrap();
            })
        };
        let compress = |zip: Option<PathBuf>| {
            compress_by(Tools {
                zip,
                ..Default::default()
            })
        };
        let lacks = |what: &str| Err(format!("zip: {what} could not be packed"));
        let all = [
            "note",
            "photos/",
            "photos/closed/",
            "photos/closed/a",
            "photos/line\nbreak",
            "photos/link",
        ];
        let makes = |names: &[&str]| compress(program(&d, "zip", &list_of(names)));
        assert_eq!(makes(&all), Ok(()));
        assert_eq!(makes(&all[1..]), lacks("“note”"));
        assert_eq!(makes(&all[..5]), lacks("“photos/link”"));
        let less = [&all[..2], &all[4..]].concat();
        assert_eq!(makes(&less), lacks("“photos/closed” and 1 more item"));
        // (it has made no archive)
        for script in ["", "echo new"] {
            let got = compress(program(&d, "zip", script)).unwrap_err();
            assert!(
                got.ends_with(" and 5 more items could not be packed"),
                "{got}"
            );
        }
        // Nor a list that isn't whole, although what is wrong is behind all that Filespace has seen.
        let more = list_of(&[&all[..], &["photos/new"]].concat());
        let nothing = lacks("“note” and 5 more items");
        assert_eq!(compress(program(&d, "zip", &more)), Ok(()));
        let end = "\\120\\113\\005\\006";
        let last = more.rfind("\\120\\113\\001\\002").unwrap();
        let (before, after) = more.split_at(last);
        for (was, now) in [
            // (another mark, a longer name, one more file)
            ("\\001\\002", "\\001\\003"),
            ("\\012\\000\\004", "\\013\\000\\004"),
            ("\\007\\000\\007", "\\010\\000\\010"),
            // (one byte more than it says: what zip writes if a name has the character 127)
            (end, &format!("\\000{end}")),
        ] {
            assert_eq!(after.matches(was).count(), 1, "{was}");
            let script = format!("{before}{}", after.replace(was, now));
            assert_eq!(compress(program(&d, "zip", &script)), nothing, "{now}");
        }
        // (or, on some computers, one name for which bsdtar leaves out the file)
        let odd = [&all[..], &["photos/new\x7f"]].concat();
        assert_eq!(makes(&odd), lacks("“photos/new\x7f”"));
        // What is new since Filespace has looked doesn't make up for what is missing, nor does something else that
        // has got the name.
        assert_eq!(makes(&[&all[..], &["photos/new"]].concat()), Ok(()));
        assert_eq!(makes(&[&all[1..], &["new"]].concat()), lacks("“note”"));
        assert_eq!(makes(&[&all[1..], &["note/"]].concat()), lacks("“note”"));
        // The next program wouldn't miss what is gone by now.
        let sevenz = "echo x > \"$d/used\"; for arg; do [ \"$arg\" = -- ] && break; to=$arg; done; \
                      echo x > \"$to\"";
        for (change, back) in [
            ("", ""),
            ("mv note moved", "mv moved note"),
            ("mv note moved; mkdir note", "rmdir note; mv moved note"),
            ("mv photos/closed moved", "mv moved photos/closed"),
            (
                "mv photos/closed moved; ln -s ../moved photos/closed",
                "rm photos/closed; mv moved photos/closed",
            ),
        ] {
            let script = format!("{change}\n{}", list_of(&all[2..]));
            let got = compress_by(Tools {
                zip: program(&d, "zip", &script),
                sevenz: program(&d, "7z", sevenz),
                ..Default::default()
            });
            let has_run = fs::remove_file(d.join("used")).is_ok();
            assert_eq!(has_run, change.is_empty(), "{change}");
            match has_run {
                true => assert_eq!(got, Ok(())),
                false => assert_eq!(got, lacks("“note” and 1 more item"), "{change}"),
            }
            let mut sh = Command::new("sh");
            let back = sh.args(["-c", back]).current_dir(&d).status();
            assert!(back.unwrap().success());
        }
        // (nor what goes after it has started)
        for (change, back) in [
            ("", ""),
            ("mv photos/closed/a moved", "mv moved photos/closed/a"),
            (
                "mv photos/closed moved; ln -s ../moved photos/closed",
                "rm photos/closed; mv moved photos/closed",
            ),
        ] {
            let script = format!("{change}\n{sevenz}");
            for zip in [None, program(&d, "zip", "exit 1")] {
                // (the first one looks for all by itself)
                let is_fine = zip.is_none() || change.is_empty();
                let got = compress_by(Tools {
                    zip,
                    sevenz: program(&d, "7z", &script),
                    ..Default::default()
                });
                let why = Err("zip failed (exit code 1)".into());
                assert_eq!(got, if is_fine { Ok(()) } else { why }, "{change}");
                let mut sh = Command::new("sh");
                let back = sh.args(["-c", back]).current_dir(&d).status();
                assert!(back.unwrap().success());
                assert!(names(&out).is_empty());
            }
        }
        // (if the job is canceled during that look, it isn't done)
        let mut plan = Plan::new(Path::new("7z"), &[]).cwd(&d);
        plan.items = Rc::new(vec![b"note".into(), b"gone".into()]);
        plan.check = Check::AreThere;
        let check = |canceled| plan.has_all(None, &AtomicBool::new(canceled));
        assert!(matches!(check(false), Err(ToolErr::Failed(_))));
        assert!(matches!(check(true), Err(ToolErr::Canceled)));
        // (what wasn't there before can break a zip, too)
        let only_pipe = |script: &str| {
            let (zip, no) = (program(&d, "zip", script), AtomicBool::new(false));
            let tools = Tools {
                zip,
                ..Default::default()
            };
            let pipe = [photos.join("pipe")];
            compress_with(&tools, &pipe, &out.join("a.zip"), ArchiveFormat::Zip, &no)
        };
        let broken = Err("zip: the archive can't be read".into());
        assert_eq!(only_pipe("echo new"), broken);
        assert_eq!(
            only_pipe(&list_of(&["pipe/a\x7f"])),
            lacks("“pipe/a\x7f”").map(|()| d.clone())
        );
        fs::remove_file(only_pipe(&list_of(&["pipe/", "pipe/a"])).unwrap()).unwrap();
        // (`zip` has packed what goes after that)
        let got = compress_by(Tools {
            bsdtar: program(&d, "bsdtar", "exit 1"),
            zip: program(&d, "zip", &format!("{}\nrm note", list_of(&all))),
            ..Default::default()
        });
        assert_eq!(got, Ok(()));
        fs::write(d.join("note"), "x").unwrap();
        // (looking through a long list can be canceled)
        let list = Command::new("sh").arg("-c").arg(list_of(&all)).output();
        fs::write(d.join("list"), list.unwrap().stdout).unwrap();
        let list = File::open(d.join("list")).unwrap();
        for cancel in [false, true] {
            let names = zip_names(&list, &AtomicBool::new(cancel));
            assert_eq!(names.is_ok_and(|names| names.unwrap().len() == 6), !cancel);
        }
        // (with the name of the file, this helps more)
        let changed = "file size changed while zipping note";
        let script = format!("echo '\tzip warning:  {changed}' >&2");
        let got = compress(program(&d, "zip", &script));
        assert_eq!(got, Err(format!("zip: {changed}")));
        if let Some(zip) = &available_tools().zip {
            assert_eq!(compress(Some(zip.clone())), Ok(()));
            let changes = |change: &str| {
                let script = format!("{change}; exec '{}' \"$@\"", zip.display());
                compress(program(&d, "zip", &script))
            };
            let got = changes("chmod 0 photos/closed; echo x > photos/new");
            // (root can read everything)
            if fs::read_dir(&closed).is_err() {
                assert_eq!(got, lacks("“photos/closed/a”"));
            }
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_file(photos.join("new")).unwrap();
            // It keeps every name as it is, but those with the character 127, and says that they are fine, too.
            let odd = [
                &b"\xc3\xa4\xc3\xb6"[..],
                b"a\xcc\x88",
                b"\xf0\x9f\x98\x80",
                b"bad\xff\xfe",
                b"caf\xc3",
                b"\x01\x1b[1m",
                b"#U00e4",
                b"back\\slash",
                b"c:x",
                b"[x]*?",
                b"-r",
                b"@",
                b" ",
                &[b'a'; 255],
            ];
            for name in odd.map(OsStr::from_bytes) {
                fs::write(photos.join(name), "x").unwrap();
            }
            assert_eq!(compress(Some(zip.clone())), Ok(()));
            let odd = photos.join("a\x7f");
            fs::write(&odd, "x").unwrap();
            assert_eq!(compress(Some(zip.clone())), lacks("“photos/a\x7f”"));
            // (also if there is another one that Filespace hasn't seen)
            assert_eq!(changes("echo x > photos/new"), lacks("“photos/a\x7f”"));
            // (or if it is new itself)
            fs::remove_file(&odd).unwrap();
            assert!(changes("echo x > \"$(printf 'photos/a\\177')\"").is_err());
            assert!(odd.exists());
        }
        assert!(names(&out).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn options_from_the_environment_are_not_used() {
        let options = [
            "ZIP",
            "ZIPOPT",
            "UNZIP",
            "UNZIPOPT",
            "TAR_OPTIONS",
            "TAR_READER_OPTIONS",
            "TAR_WRITER_OPTIONS",
            "RARINISWITCHES",
        ];
        let of_others = ["XZ_OPT", "XZ_DEFAULTS", "GZIP", "BZIP", "BZIP2"];
        if options.iter().any(|name| std::env::var_os(name).is_none()) {
            // (they are only set for a process of its own)
            let test = "fs::archive::tests::options_from_the_environment_are_not_used";
            let mut again = Command::new(std::env::current_exe().unwrap());
            again
                .args(["--exact", test])
                .envs(options.map(|name| (name, "-q")))
                .envs(of_others.map(|name| (name, "-9")));
            let said = String::from_utf8(again.output().unwrap().stdout).unwrap();
            assert!(said.contains("test result: ok. 1 passed"), "{said}");
            return;
        }
        let d = tmpdir("options");
        let is_free = format!(
            "[ -z \"{}\" ]",
            options.map(|name| format!("${name}")).concat()
        );
        let tar = program(&d, "tar", &is_free).unwrap();
        let which = of_others.map(|name| format!("${{{name}+is}}")).concat();
        let which = format!("[ \"{which}\" = \"$2\" ]");
        let others = program(&d, "xz", &which).unwrap();
        for plan in [
            Plan::new(&tar, &[]),
            Plan::new(&others, &[s("-x"), s("")]),
            Plan::new(&others, &[s("-d"), s("")]),
            Plan::new(&others, &[s("-c"), s("isisisisis")]),
        ] {
            let result = run_with(&plan, None, &AtomicBool::new(false));
            assert_eq!(result, Ok(()), "{plan:?}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// unzip and 7-Zip have extracted everything if they end with 1. The others have not, and an archive that
    /// 7-Zip has made lacks something then.
    #[test]
    fn a_warning_is_an_error_if_something_is_missing() {
        let d = tmpdir("warning");
        for (tool, option, is_whole) in [
            ("unzip", "-q", true),
            ("7z", "x", true),
            ("7z", "a", false),
            ("bsdtar", "-x", false),
            ("tar", "-x", false),
            ("zip", "-r", false),
        ] {
            let program = program(&d, tool, "exit 1").unwrap();
            let plan = Plan::new(&program, &[s(option)]);
            let result = run_with(&plan, None, &AtomicBool::new(false));
            assert_eq!(result.is_ok(), is_whole, "{tool} {option}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// unzip makes an empty file if it can't unpack one, and gives files with long paths the same one.
    #[test]
    fn what_unzip_does_not_extract_is_an_error() {
        let d = tmpdir("unzip");
        let said = [
            "a/b:  unknown compression method",
            // (it ends with 0 if the part in front of a file doesn't say that its size is behind it)
            "  error:  invalid compressed data to inflate a/b",
            "  error:  not enough memory to inflate a/b",
            "warning:  filename too long--truncating.",
            "checkdir warning:  path too long; truncating",
        ];
        // (also behind a long name)
        let long = [4000, 4070, 4096].map(|len| format!("{}{}", "n".repeat(len), said[0]));
        let said = said.into_iter().chain(long.iter().map(|line| &line[..]));
        for (said, status) in said.flat_map(|said| [(said, 0), (said, 1)]) {
            let script = format!("echo '{said}' >&2; exit {status}");
            let plan = Plan::new(&program(&d, "unzip", &script).unwrap(), &[s("-q")]);
            let result = run_with(&plan, None, &AtomicBool::new(false));
            assert!(result.is_err(), "{said} {status}");
        }

        let (tools, [out, a]) = (only("unzip"), ["out", "a.zip"].map(|name| d.join(name)));
        fs::create_dir(&out).unwrap();
        let whole = zip_of(&[[(b"one", b""); 2], [(b"two", b""); 2]]);
        fs::write(&a, &whole).unwrap();
        if tools.can_extract(&a) {
            let done = extract_with(&tools, &a, &out, &AtomicBool::new(false));
            assert_eq!(names(&done.unwrap()), ["one", "two"]);
            for bit in 0..16 {
                let mut zip = whole.clone();
                zip[8 + bit / 8] ^= 1 << (bit % 8);
                fs::write(&a, &zip).unwrap();
                let done = extract_with(&tools, &a, &out, &AtomicBool::new(false));
                // (it can happen that another method gives the same)
                let is_right = done.map(|done| fs::read(done.join("one")).unwrap() == b"0");
                assert!(is_right.unwrap_or(true), "{bit}");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A zip with these files, "0", "1", … For each of them the name and the extra data, first those that are in front
    /// of it, and then those in the list.
    fn zip_of(files: &[[(&[u8], &[u8]); 2]]) -> Vec<u8> {
        let (mut zip, mut list) = (vec![], vec![]);
        for (n, both) in files.iter().enumerate() {
            let content = n.to_string();
            let mut crc = flate2::Crc::new();
            crc.update(content.as_bytes());
            let size = (content.len() as u32).to_le_bytes();
            let [own, listed] = both.map(|(name, extra)| {
                let lens = [name, extra].map(|part| (part.len() as u16).to_le_bytes());
                let start = [20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0x50];
                [
                    &start[..],
                    &crc.sum().to_le_bytes(),
                    &size,
                    &size,
                    &lens.concat(),
                ]
                .concat()
            });
            let place = (zip.len() as u32).to_le_bytes();
            let [(name, extra), (listed_name, listed_extra)] = both;
            list.extend([b"PK\x01\x02\x14\0", &listed[..], &[0; 10], &place].concat());
            list.extend([*listed_name, listed_extra].concat());
            zip.extend([b"PK\x03\x04", &own[..], name, extra, content.as_bytes()].concat());
        }
        let count = (files.len() as u16).to_le_bytes();
        let [size, at] = [&list, &zip].map(|part| (part.len() as u32).to_le_bytes());
        zip.extend(list);
        zip.extend(
            [
                &b"PK\x05\x06\0\0\0\0"[..],
                &count,
                &count,
                &size,
                &at,
                &[0; 2],
            ]
            .concat(),
        );
        zip
    }

    /// The name of a file is in a zip twice, and nothing says which one is right. bsdtar goes by the one in front of the
    /// file, the others by the one in the list. If that is now the name of another file, one replaces the other.
    #[test]
    fn a_damaged_name_in_a_zip_is_no_reason_to_lose_a_file() {
        let (d, no) = (tmpdir("zip-names"), AtomicBool::new(false));
        let [out, a] = ["out", "a.zip"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        let unicode = |name: &[u8], unicode: &[u8]| {
            let mut crc = flate2::Crc::new();
            crc.update(name);
            let len = (unicode.len() as u16 + 5).to_le_bytes();
            [
                &b"\x99\x99\x01\0xup"[..],
                &len,
                &[1],
                &crc.sum().to_le_bytes(),
                unicode,
            ]
            .concat()
        };
        let [right, wrong] = [&b"k3"[..], b"k2"].map(|name| unicode(b"x3", name));
        let of_another = unicode(b"x4", b"k2");
        let plain = |name: &'static [u8]| (name, &b""[..]);
        // A file, one with a name that was damaged, what that is now, and whether one of them is lost: if bsdtar extracts
        // it, and if the others do.
        const NONE: [bool; 2] = [false; 2];
        const BOTH: [bool; 2] = [true; 2];
        let files = [
            (plain(b"s/f0"), plain(b"s/f1"), plain(b"s/f0"), BOTH),
            (plain(b"s/f0"), plain(b"s/f1"), plain(b"s/f3"), NONE),
            (plain(b"s/f0"), plain(b"s/f1"), plain(b"3/f1"), NONE),
            // (programs leave these characters out, or what is behind them)
            (plain(b"s"), plain(b"s 2"), plain(b"s\x002"), BOTH),
            (plain(b"s"), plain(b"s2"), plain(b"s\x12"), [false, true]),
            // (one that is only different from another one like it is damaged, too)
            (
                plain(b"s2"),
                plain(b"s\"2"),
                plain(b"s\x022"),
                [false, true],
            ),
            // bsdtar takes "\\" for "/", and so does unzip if it is from DOS
            (plain(b"s/f"), plain(b"sLf"), plain(b"s\\f"), BOTH),
            (plain(b"s"), plain(b"fileL"), plain(b"file\\"), BOTH),
            (plain(b"s/2"), plain(b"s/n/2"), plain(b"s/./2"), BOTH),
            (plain(b"s/2"), plain(b"s/o/2"), plain(b"s///2"), BOTH),
            // it is called like a folder now, or like the folder that another one is in
            (plain(b"s"), plain(b"main.o"), plain(b"main./"), BOTH),
            (plain(b"s/2"), plain(b"s 2"), plain(b"s\x002"), BOTH),
            // the name in Unicode counts, if it is for the other one
            (plain(b"k2"), (b"x3", &right), (b"x3", &wrong), BOTH),
            (plain(b"k2"), (b"x3", &right), (b"x3", &of_another), NONE),
            (plain(b"x3"), (b"x3", &right), (b"x3", &of_another), BOTH),
        ];
        // (the folder that was compressed can be in there, too: `bsdtar -acf x.zip .` calls it "./")
        fs::write(&a, zip_of(&[[plain(b"./"); 2], [plain(b"./s"); 2]])).unwrap();
        let found = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0;
        assert_eq!(found, [true; 3]);
        // unzip and 7-Zip take the other name if the one in Unicode is of an unknown version, or if the flags say that the
        // other one is in Unicode, too. (The bytes in front of the name: its version is behind its size.)
        let unicode_x3 = [[(&b"x3"[..], &right[..]); 2], [plain(b"x3"); 2]];
        let whole = zip_of(&unicode_x3);
        let list = whole.len() - 22 - 2 * 48 - right.len();
        assert!(whole[list..].starts_with(b"PK\x01\x02"));
        let own_version = 30 + 2 + 9;
        assert_eq!(whole[own_version - 4..=own_version], *b"up\x07\0\x01");
        for (at, bits, find) in [
            (own_version, 0, [true; 3]),
            (own_version, 1, [true; 3]),
            (own_version, 2, [true, false, false]),
            (list + 46 + 2 + 9, 1, [true; 3]),
            (list + 46 + 2 + 9, 2, [true, false, false]),
            (7, 8, [true, false, false]),
            (list + 9, 8, [true, false, false]),
            (list + 9, 4, [true; 3]),
        ] {
            let mut zip = whole.clone();
            zip[at] ^= bits;
            fs::write(&a, zip).unwrap();
            let found = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0;
            assert_eq!(found, find, "{at} {bits}");
            for tools in ["bsdtar", "unzip", "7z"].map(only) {
                let Some(done) = extract_with(&tools, &a, &out, &no).ok() else {
                    continue;
                };
                let contents = all_of(&done).into_iter().map(|(_, what)| what);
                let mut contents: Vec<_> = contents.filter(|what| what != "folder").collect();
                contents.sort();
                assert_eq!(contents, ["0", "1"], "{at} {bits} {tools:?}");
                fs::remove_dir_all(done).unwrap();
            }
        }
        // (nor does it matter if both are the same)
        let same = unicode(b"x3", b"x3");
        let mut zip = zip_of(&[[(&b"x3"[..], &same[..]); 2], [plain(b"x4"); 2]]);
        let at = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        (zip[7], zip[at + 9]) = (8, 8);
        fs::write(&a, zip).unwrap();
        let found = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0;
        assert_eq!(found, [true; 3]);
        // (two damaged names can be the same one now)
        let [one, two, wrong] = [&b"s/f0"[..], b"s/f1", b"s/f3"].map(|name| (name, &b""[..]));
        for (files, find) in [
            ([[wrong, one], [wrong, two]], [false, true, true]),
            ([[one, wrong], [two, wrong]], [true, false, false]),
        ] {
            fs::write(&a, zip_of(&files)).unwrap();
            let found = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0;
            assert_eq!(found, find);
        }
        let all = available_tools();
        for (other, name, damaged, is_lost) in files {
            let whole = [[other; 2], [name; 2]];
            // which of the two names it is, and which file comes first
            let zips = [0, 1].map(|n| {
                let mut both = [name; 2];
                both[n] = damaged;
                let mut find = [true; 2];
                find[n] = !is_lost[n];
                [([[other; 2], both], find), ([both, [other; 2]], find)]
            });
            let zips = [[(whole, [true; 2]); 2]].into_iter().chain(zips);
            for (files, find) in zips.flatten() {
                let what = format!("{files:?}");
                let zip = zip_of(&files);
                // (something can be in front of it)
                for zip in [&b""[..], b"front"].map(|front| [front, &zip].concat()) {
                    fs::write(&a, &zip).unwrap();
                    let found = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0;
                    assert_eq!(found, [find[0], find[1], find[1]], "{what}");
                }
                fs::write(&a, &zip).unwrap();
                let both = Tools {
                    sevenz: None,
                    ..all.clone()
                };
                let readers = ["bsdtar", "unzip", "7z"]
                    .map(only)
                    .into_iter()
                    .chain([both]);
                for tools in readers.filter(|tools| tools.can_extract(&a)) {
                    let programs = [&tools.bsdtar, &tools.unzip].map(Option::is_some);
                    let is_7z = tools.sevenz.is_some();
                    let done = extract_with(&tools, &a, &out, &no);
                    let Ok(done) = done else {
                        // (only the program that would lose one doesn't do it, and 7-Zip mentions any difference)
                        let is_whole = files == whole;
                        assert!(find != [true; 2] || is_7z && !is_whole, "{what}: {done:?}");
                        assert!(programs != [true; 2], "{what}: {done:?}");
                        continue;
                    };
                    let mut contents = vec![];
                    let mut folders = vec![done.clone()];
                    while let Some(folder) = folders.pop() {
                        if folder.is_file() {
                            contents.push(fs::read_to_string(&folder).unwrap());
                            continue;
                        }
                        folders.extend(fs::read_dir(&folder).unwrap().map(|e| e.unwrap().path()));
                    }
                    contents.sort();
                    assert_eq!(contents, ["0", "1"], "{what}, {programs:?}");
                    fs::remove_dir_all(&done).unwrap();
                }
                // unzip doesn't get it if it would lose one, also if bsdtar isn't there any more
                let without = Tools {
                    bsdtar: Some(d.join("missing")),
                    sevenz: None,
                    ..all.clone()
                };
                if find == [true, false] && without.unzip.is_some() {
                    let error = extract_with(&without, &a, &out, &no).unwrap_err();
                    assert!(error.starts_with("missing: "), "{what}: {error}");
                }
            }
        }
        // Two files with the same name are nothing that is damaged. (the last one counts)
        let same = zip_of(&[[plain(b"s/f"); 2], [plain(b"s/f"); 2]]);
        // And a folder isn't replaced by what is in it.
        let folder = zip_of(&[[plain(b"s/"); 2], [plain(b"s/f1"), plain(b"s/f3")]]);
        for zip in [same, folder] {
            fs::write(&a, zip).unwrap();
            assert_eq!(
                find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0,
                [true; 3]
            );
        }
        // Names with very many folders don't fill the memory.
        let many = |files: u8| {
            let names = (b'A'..b'A' + files).map(|n| [&[n][..], &b"/d".repeat(30_000)].concat());
            let names: Vec<_> = names.collect();
            let files: Vec<_> = names
                .iter()
                .map(|name| [(&name[..], &b""[..]); 2])
                .collect();
            fs::write(&a, zip_of(&files)).unwrap();
            find_all_of_zip(&File::open(&a).unwrap(), &no).map_err(|e| e.to_string())
        };
        assert_eq!(many(6), Ok(([true; 3], 6, false)));
        let e = "there are too many files and folders in it";
        assert_eq!(many(7), Err(e.into()));
        // Very deep folders take no longer than other names that are as long.
        let deep = b"d/".repeat(30_000);
        let names: Vec<_> = (b'A'..=b'Z').map(|n| [&deep[..], &[n]].concat()).collect();
        let files: Vec<_> = names
            .iter()
            .map(|name| [(&name[..], &b""[..]); 2])
            .collect();
        fs::write(&a, zip_of(&files)).unwrap();
        let work = crate::test_time::Work::now();
        let found = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0;
        assert_eq!(found, [true; 3]);
        assert!(work.elapsed() < Duration::from_secs(20));
        fs::remove_dir_all(&d).unwrap();
    }

    /// unzip writes to where a link leads, if somebody else has added one to the folder.
    #[test]
    fn unzip_replaces_no_file_of_the_user() {
        let d = tmpdir("unzip-replaces");
        let (no, out, a) = (AtomicBool::new(false), d.join("out"), d.join("a.zip"));
        fs::create_dir(&out).unwrap();
        let file = d.join("private/f");
        fs::create_dir(d.join("private")).unwrap();
        let real = available_tools().unzip.as_deref();
        let real = real.map(|path| format!("exec '{}' \"$@\"", path.display()));
        let script = format!(
            "printf %s \"$2\" > \"$d/how\"; ln -s \"$d/private\" s; {}",
            real.unwrap_or_default()
        );
        let unzip = Tools {
            unzip: program(&d, "unzip", &script),
            ..Default::default()
        };
        let [one, two] = [1, 2].map(|n| zip_of(&vec![[(&b"s/f"[..], &b"new"[..]); 2]; n]));
        for (zip, is_shared, how) in [
            (&one, false, "-n"),
            (&one, true, "-n"),
            // the last one of them counts, and nobody else gets into the folder
            (&two, false, "-o"),
            (&two, true, ""),
        ] {
            fs::write(&a, zip).unwrap();
            fs::write(&file, "old").unwrap();
            SHARED.set(is_shared.then(Vec::new));
            let done = extract_with(&unzip, &a, &out, &no);
            SHARED.take();
            assert_eq!(
                fs::read_to_string(d.join("how")).unwrap_or_default().trim(),
                how
            );
            if how != "-o" {
                assert_eq!(fs::read_to_string(&file).unwrap(), "old");
            }
            if how.is_empty() {
                let e = done.unwrap_err();
                assert!(e.contains("two files with the same name"), "{e}");
                assert!(names(&out).iter().all(|name| !name.starts_with('.')));
            } else {
                fs::remove_file(d.join("how")).unwrap();
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Whatever the reason is that a program gives two files the same name, it doesn't count as done.
    #[test]
    fn a_zip_that_comes_out_with_fewer_files_is_an_error() {
        let (d, no) = (tmpdir("zip-fewer"), AtomicBool::new(false));
        let [out, a] = ["out", "a.zip"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        // "ä" can be one character, or an "a" and the two dots. bsdtar makes the first of the second, if the zip says that
        // the names are in Unicode.
        let names_of_two = ["\u{e4}", "a\u{308}"].map(|name| [(name.as_bytes(), &b""[..]); 2]);
        let mut zip = zip_of(&names_of_two);
        for at in 0..zip.len() {
            match zip.get(at..at + 4) {
                Some(b"PK\x03\x04") => zip[at + 7] = 8,
                Some(b"PK\x01\x02") => zip[at + 9] = 8,
                _ => {}
            }
        }
        fs::write(&a, zip).unwrap();
        let found = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap();
        assert_eq!(found, ([true; 3], 2, false));
        // (a program that loses one doesn't say how many there are)
        let drives = d.join("drives.zip");
        let names_of_two = ["A:x", "B:x"].map(|name| [(name.as_bytes(), &b""[..]); 2]);
        fs::write(&drives, zip_of(&names_of_two)).unwrap();
        let found = find_all_of_zip(&File::open(drives).unwrap(), &no).unwrap();
        assert_eq!(found, ([false, true, true], 2, false));
        let all = available_tools();
        let extract = |tools: &Tools| {
            let done = extract_with(tools, &a, &out, &no)?;
            let contents = all_of(&done).into_iter().map(|(_, what)| what);
            let mut contents: Vec<_> = contents.filter(|what| what != "folder").collect();
            contents.sort();
            fs::remove_dir_all(done).unwrap();
            Ok::<_, String>(contents)
        };
        let fewer = "“a.zip” could not be extracted: only 1 of its 2 files came out";
        let one = program(&d, "bsdtar", "mkdir -p x/y; echo x > x/y/x; chmod 0 x");
        let two = program(&d, "unzip", "mkdir x; echo 0 > x/0; ln -s 0 x/1");
        for (tools, right) in [
            (only("bsdtar"), None),
            (only("unzip"), Some(["0", "1"])),
            (only("7z"), Some(["0", "1"])),
            (
                Tools {
                    sevenz: None,
                    ..all.clone()
                },
                all.unzip.as_ref().map(|_| ["0", "1"]),
            ),
        ] {
            if !tools.can_extract(&a) {
                continue;
            }
            match (extract(&tools), right) {
                (Ok(contents), Some(right)) => assert_eq!(contents, right, "{tools:?}"),
                (Ok(contents), None) => panic!("{contents:?}: {tools:?}"),
                // (it can't extract such names at all if the system isn't set to Unicode)
                (Err(e), None) => assert!(e == fewer || e.contains("current locale"), "{e}"),
                (Err(e), Some(_)) => panic!("{e}: {tools:?}"),
            }
            assert!(names(&out).is_empty());
        }
        // (links count, folders don't, and it says what the first one did)
        for (bsdtar, unzip, is_right) in [
            (&one, &None, false),
            (&one, &one, false),
            (&two, &None, true),
            (&one, &two, true),
        ] {
            let tools = Tools {
                bsdtar: bsdtar.clone(),
                unzip: unzip.clone(),
                ..Default::default()
            };
            match extract(&tools) {
                Ok(contents) => assert!(is_right, "{contents:?}"),
                Err(e) => assert!(!is_right && e == fewer, "{e}"),
            }
            assert!(names(&out).is_empty());
        }
        // The next program doesn't run if what the first one has left can't be deleted. (Here, the folder isn't found at its
        // name.)
        let moves = "echo x > x; p=$(pwd -P) && mv \"$p\" \"$d/moved\" && mkdir \"$p\"";
        let tools = Tools {
            bsdtar: program(&d, "bsdtar", moves),
            unzip: program(&d, "unzip", "echo > \"$d/asked\"; echo y > y"),
            ..Default::default()
        };
        assert_eq!(extract(&tools).unwrap_err(), fewer);
        assert!(!d.join("asked").exists());
        for name in names(&out) {
            fs::remove_dir(out.join(name)).unwrap();
        }
        fs::create_dir_all(d.join("x/y")).unwrap();
        for name in ["x/y/0", "x/1", "x/2"] {
            fs::write(d.join(name), "").unwrap();
        }
        // (without the permission to look into the folders)
        let mode = |path: &str| fs::metadata(d.join(path)).unwrap().mode() & 0o777;
        for (path, mode) in [("x/y", 0o100), ("x", 0o000)] {
            fs::set_permissions(d.join(path), fs::Permissions::from_mode(mode)).unwrap();
        }
        let x = d.join("x");
        assert_eq!(
            [3, 4, 2].map(|most| files_in(&x, most, &no).unwrap().0),
            [3, 3, 2]
        );
        assert!(files_in(&x, 3, &AtomicBool::new(true)).is_err());
        assert_eq!(mode("x"), 0o000);
        fs::set_permissions(&x, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(mode("x/y"), 0o100);
        fs::set_permissions(x.join("y"), fs::Permissions::from_mode(0o700)).unwrap();
        // (the path of this one is too long to open it)
        let deep: PathBuf = std::iter::repeat_n("a".repeat(250), 9).collect();
        for folder in ["x", "rest"] {
            fs::create_dir_all(d.join(folder).join(&deep)).unwrap();
        }
        fs::write(d.join("rest").join(&deep).join("3"), "").unwrap();
        fs::rename(d.join("rest"), x.join(&deep).join("rest")).unwrap();
        assert_eq!(files_in(&x, 9, &no).unwrap(), (4, false));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Nothing is damaged in these, but not every program can give the files the names that they have, and one would
    /// replace the other. And if a file is called a folder in the list, some make one, without what is in it.
    #[test]
    fn a_zip_goes_to_a_program_that_keeps_its_files_apart() {
        let (d, no) = (tmpdir("zip-apart"), AtomicBool::new(false));
        let [out, a] = ["out", "a.zip"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        const DOS: u8 = 0;
        const UNIX: u8 = 3;
        // What the list says about each file: the system that made it, and what it is there.
        let made = |names: &[&[u8]], by: u8, attributes: u32| {
            let files: Vec<_> = names.iter().map(|name| [(*name, &b""[..]); 2]).collect();
            let mut zip = zip_of(&files);
            for at in 0..zip.len() {
                if zip[at..].starts_with(b"PK\x01\x02") {
                    zip[at + 5] = by;
                    zip[at + 38..at + 42].copy_from_slice(&attributes.to_le_bytes());
                }
            }
            zip
        };
        let with_comment = |zip: &[u8], len: u16| {
            let zip = &zip[..zip.len() - 2];
            [zip, &len.to_le_bytes(), &vec![b'c'; len.into()]].concat()
        };
        const FILE: u32 = 0o100_644 << 16;
        const FOLDER: u32 = 0o040_755 << 16;
        let two = made(&[b"0", b"1"], DOS, 0);
        // (another name of the second one in the list, with the longest comments that bsdtar sees, and longer ones)
        let twice = {
            let mut zip = two.clone();
            let at = zip.len() - 22 - 1;
            assert_eq!(zip[at], b'1');
            zip[at] = b'0';
            zip
        };
        let sees = (16 << 10) - 1 - 22;
        for (zip, find) in [
            (made(&[b"a\\b", b"a/b"], UNIX, FILE), [false, true, true]),
            (made(&[b"a/b", b"a\\b"], UNIX, FILE), [false, true, true]),
            (made(&[b"a\\b", b"a"], UNIX, FILE), [false, true, true]),
            (made(&[b"a\\b", b"a/b"], DOS, 0), [false; 3]),
            (made(&[b"a\\b", b"a\\c"], DOS, 0), [true; 3]),
            (made(&[b"a\\b", b"a\\c"], UNIX, FILE), [true; 3]),
            (made(&[b"d/a\\b", b"d/a/b"], UNIX, FILE), [true; 3]),
            (made(&[b"a\\", b"b"], UNIX, FILE), [false, true, true]),
            (made(&[b"a\\", b"b"], DOS, 0), [false; 3]),
            // (a drive or a server of Windows)
            (made(&[b"A: x", b"B: x"], DOS, 0), [false, true, true]),
            (made(&[b"/c:/C:x", b"x"], UNIX, FILE), [false, true, true]),
            (made(&[b"a/C:x", b"a/x"], UNIX, FILE), [true; 3]),
            (made(&[b"1:x", b"x"], UNIX, FILE), [true; 3]),
            (made(&[b"\\a/b", b"a/b"], UNIX, FILE), [false, true, true]),
            (
                made(&[b"/\\../a/b", b"a/b"], UNIX, FILE),
                [false, true, true],
            ),
            (
                made(&[b"/\\./a/b", b"a/b"], UNIX, FILE),
                [false, true, true],
            ),
            (made(&[b"/../C:x", b"x"], UNIX, FILE), [false, true, true]),
            (made(&[b"/./C:x", b"x"], UNIX, FILE), [false, true, true]),
            (made(&[b"//?/a", b"a"], UNIX, FILE), [false, true, true]),
            (made(&[b"//?/unc/a", b"a"], UNIX, FILE), [false, true, true]),
            (made(&[b"//?/und/a", b"a"], UNIX, FILE), [true; 3]),
            (made(&[b"a\x01b", b"ab"], UNIX, FILE), [true, false, false]),
            (made(&[b"a\xff", b"a"], UNIX, FILE), [true, false, false]),
            // (a version of a file)
            (made(&[b"a;1", b"a;22"], UNIX, FILE), [true, false, false]),
            (made(&[b"a;", b"a"], DOS, 0), [true, false, false]),
            (made(&[b"a;x1", b"a;x2"], UNIX, FILE), [true; 3]),
            (made(&[b"a;1/b", b"a;2/b"], UNIX, FILE), [true; 3]),
            // (the name of the drive)
            (made(&[b"a", b"b"], DOS, 0x28), [true, false, true]),
            (made(&[b"a", b"b"], 11, 0x28), [true, false, true]),
            (made(&[b"a", b"b"], UNIX, FILE | 0x28), [true; 3]),
            (made(&[b"a", b"b"], UNIX, FOLDER), [false, true, false]),
            (made(&[b"a", b"b"], DOS, 0x10), [false, true, false]),
            (made(&[b"a", b"b"], DOS, 0x20), [true; 3]),
            (made(&[b"a", b"b"], UNIX, FILE | 0x10), [true; 3]),
            (made(&[b"a", b"b"], UNIX, FILE), [true; 3]),
            (with_comment(&two, sees), [true; 3]),
            (with_comment(&two, sees + 1), [false, true, true]),
            (with_comment(&two, u16::MAX), [false, true, true]),
            (with_comment(&twice, sees), [true, false, false]),
            (with_comment(&twice, sees + 1), [false; 3]),
            (with_comment(&twice, u16::MAX), [false; 3]),
        ] {
            fs::write(&a, &zip).unwrap();
            let start = String::from_utf8_lossy(&zip[..zip.len().min(200)]);
            assert_eq!(
                find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0,
                find,
                "{start:?}"
            );
            let all = available_tools();
            for tools in ["bsdtar", "unzip", "7z"].map(only).iter().chain([all]) {
                if !tools.can_extract(&a) {
                    continue;
                }
                let what = format!("{start:?}: {tools:?}");
                let programs = [&tools.bsdtar, &tools.unzip, &tools.sevenz].map(Option::is_some);
                // (7-Zip only gets it if there is no bsdtar)
                let fits = programs[0] && find[0]
                    || programs[1] && find[1]
                    || programs == [false, false, true] && find[2];
                match extract_with(tools, &a, &out, &no) {
                    Ok(done) => {
                        assert!(fits, "{what}");
                        let contents = all_of(&done).into_iter().map(|(_, what)| what);
                        let mut contents: Vec<_> =
                            contents.filter(|what| what != "folder").collect();
                        contents.sort();
                        assert_eq!(contents, ["0", "1"], "{what}");
                        fs::remove_dir_all(done).unwrap();
                    }
                    Err(e) => {
                        let expected = match find {
                            [true, ..] => {
                                "No program to extract “a.zip” was found (install bsdtar/libarchive)"
                            }
                            [_, true, _] => {
                                "No program to extract “a.zip” was found (install unzip)"
                            }
                            _ => "“a.zip” is damaged",
                        };
                        assert!(!fits && e == expected, "{what}: {e}");
                    }
                }
                assert!(names(&out).is_empty());
            }
        }
        let found = |zip: &[u8]| {
            fs::write(&a, zip).unwrap();
            find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0
        };
        // (all of them make a folder of what is called like one, and an empty file can also be a folder)
        assert_eq!(found(&made(&[b"a/", b"b/"], UNIX, FOLDER)), [true; 3]);
        let mut empty = made(&[b"a", b"b"], UNIX, FOLDER);
        for at in 0..empty.len() {
            if empty[at..].starts_with(b"PK\x01\x02") {
                empty[at + 16..at + 28].fill(0);
            }
        }
        assert_eq!(found(&empty), [true; 3]);
        let mut old = made(&[b"d\\", b"d\\f"], DOS, 0);
        let at = old.windows(4).position(|at| at == b"PK\x01\x02").unwrap();
        old[at + 16..at + 28].fill(0);
        assert_eq!(found(&old), [true; 3]);
        // The name of a drive can also be there without anything, and unzip leaves it out.
        let mut drive = made(&[b"DISK 1", b"b"], DOS, 0x20);
        let at = drive.windows(4).position(|at| at == b"PK\x01\x02").unwrap();
        drive[14..26].fill(0);
        drive[at + 16..at + 28].fill(0);
        drive[at + 38] = 8;
        fs::write(&a, &drive).unwrap();
        let all = find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap();
        assert_eq!(all, ([true; 3], 1, false));
        for tools in ["bsdtar", "unzip", "7z"].map(only) {
            if tools.can_extract(&a) {
                let done = extract_with(&tools, &a, &out, &no).unwrap();
                let all = all_of(&done);
                assert!(all.iter().any(|(_, what)| what == "1"), "{all:?}");
                let _ = fs::remove_dir_all(&done).or_else(|_| fs::remove_file(&done));
            }
        }
        // Some programs write no "/" behind a folder. What is in it isn't in a file then, but unzip makes one.
        for (by, folder, file) in [(UNIX, FOLDER, FILE), (DOS, 0x10, 0x20)] {
            for name in [&b"d/f"[..], b"d\\f"] {
                let mut zip = made(&[b"d", name], by, file);
                let at = zip.windows(4).position(|at| at == b"PK\x01\x02").unwrap();
                zip[14..26].fill(0);
                zip[at + 16..at + 28].fill(0);
                zip[at + 38..at + 42].copy_from_slice(&folder.to_le_bytes());
                // (or that is a part of the name)
                let by_unzip = by == UNIX && name == b"d\\f";
                assert_eq!(found(&zip), [true, by_unzip, true]);
                for tools in ["bsdtar", "7z"].map(only) {
                    if !tools.can_extract(&a) || tools.sevenz.is_some() && by == UNIX {
                        continue;
                    }
                    let done = extract_with(&tools, &a, &out, &no).unwrap();
                    let all = all_of(&done);
                    assert!(all.iter().any(|(_, what)| what == "1"), "{all:?}");
                    let _ = fs::remove_dir_all(&done).or_else(|_| fs::remove_file(&done));
                }
            }
        }
        // Large ones: OneDrive counts its volumes from 0, and the place of the numbers can be damaged.
        for (zip, find) in [(&two, [false, true, true]), (&twice, [false; 3])] {
            let mut large = with_large_records(zip, 0);
            let disks = large.len() - 22 - 4;
            assert_eq!(large[disks], 1);
            large[disks] = 0;
            assert_eq!(found(&large), find);
            large[disks - 1] = 1;
            assert_eq!(found(&large), [false, true, true]);
            // (what says where the numbers are is further in front than all other ends of a zip)
            let large = with_comment(&with_large_records(zip, 0), u16::MAX);
            assert_eq!(found(&large), find);
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn only_what_was_chosen_has_to_be_there() {
        let d = tmpdir("gone");
        let (busy, no) = (d.join("busy"), AtomicBool::new(false));
        fs::create_dir(&busy).unwrap();
        let looks = std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                while !no.load(Ordering::Relaxed) {
                    fs::write(busy.join("a"), "").unwrap();
                    fs::remove_file(busy.join("a")).unwrap();
                }
            });
            let never = AtomicBool::new(false);
            let looks: Vec<_> = (0..5000).map(|_| look_at_all(&busy, &never)).collect();
            no.store(true, Ordering::Relaxed);
            other.join().unwrap();
            looks
        });
        assert!(looks.iter().all(Result::is_ok), "{looks:?}");
        // (it has been canceled)
        assert_eq!(look_at_all(&busy, &no), Err(CANCELED.into()));
        let gone = look_at_all(&busy.join("a"), &AtomicBool::new(false));
        let error = "“a” could not be read: No such file or folder";
        assert_eq!(gone, Err(error.into()));
        fs::remove_dir_all(&d).unwrap();
    }

    /// A network drive that is full takes the data, and only says so when a file is closed. bsdtar and unzip
    /// don't look.
    #[test]
    fn what_a_full_drive_did_not_take_is_an_error() {
        use crate::fs::ops_ident::tests::{fill, stand_in};
        let d = fs::canonicalize(tmpdir("full")).unwrap();
        let (no, tools) = (AtomicBool::new(false), available_tools());
        fs::create_dir(d.join("in")).unwrap();
        for name in ["a", "b"] {
            fs::write(d.join("in").join(name), name).unwrap();
        }
        // (the folder that everything is extracted into gets the permissions of the one in here)
        fs::set_permissions(d.join("in"), fs::Permissions::from_mode(0o500)).unwrap();
        let mut tar = Command::new("tar");
        let tar = tar.current_dir(&d).args(["-cf", "in.tar", "-C", "in", "."]);
        assert!(tar.status().unwrap().success());
        // (bsdtar leaves the permissions of that folder alone)
        let sevenz = "for arg; do [ \"$arg\" = -- ] && break; to=$arg; done; echo new > \"$to\"";
        let tools = &Tools {
            sevenz: program(&d, "7z", sevenz),
            tar: tools.tar.clone(),
            ..Default::default()
        };
        for (kind, forgets) in [
            ("ext4", true),
            ("fuseblk", true),
            ("nfs4", false),
            ("cifs", false),
            ("virtiofs", false),
            ("fuse", false),
            ("fuse.sshfs", false),
        ] {
            let out = d.join(kind);
            fs::create_dir(&out).unwrap();
            stand_in(out.clone(), kind);
            let make_as = |name: &str, format| {
                let sources = [d.join("in/a"), d.join("in/b")];
                compress_with(tools, &sources, &out.join(name), format, &no)
            };
            let make = |name: &str| make_as(name, ArchiveFormat::Tar);
            let extract = || super::extract_with(tools, &d.join("in.tar"), None, &out, &no);
            // with room, all is well, and nothing stays of looking
            assert_eq!(make("one.tar"), Ok(out.join("one.tar")));
            assert_eq!(extract(), Ok(out.join("in")));
            assert_eq!(names(&out), ["in", "one.tar"], "{kind}");
            assert_eq!(names(&out.join("in")), ["a", "b"], "{kind}");
            fill(&out);
            // (nobody has to be able to read the folder)
            let mode = |mode| fs::set_permissions(&out, fs::Permissions::from_mode(mode)).unwrap();
            mode(0o300);
            let (made, extracted) = (make("two.tar"), extract());
            mode(0o700);
            if forgets {
                assert!(made.is_ok() && extracted.is_ok());
                continue;
            }
            let why = "No space left on device";
            let is_left = |made: Result<_, String>, ending: &str| {
                let (made, error) = (
                    made.unwrap_err(),
                    format!("“two.{ending}” could not be made: {why}"),
                );
                if kind == "fuse.sshfs" {
                    // (nothing tells there whether it still is that archive, so it stays)
                    let left = names(&out).swap_remove(0);
                    let place = format!("Something is left in the hidden folder “{left}”");
                    assert_eq!(made, format!("{error}. {place}"));
                    assert_eq!(names(&out.join(&left)), [format!("archive.{ending}")]);
                    fs::remove_dir_all(out.join(left)).unwrap();
                } else {
                    assert_eq!(made, error);
                }
            };
            is_left(made, "tar");
            // (7-Zip makes its archive by itself)
            is_left(make_as("two.7z", ArchiveFormat::SevenZ), "7z");
            let error = format!("“in.tar” could not be extracted: {why}");
            assert_eq!(extracted, Err(error), "{kind}");
            assert_eq!(names(&out), ["in", "one.tar"], "{kind}");
        }
        for dir in [
            "in",
            "ext4/in",
            "ext4/in (2)",
            "fuseblk/in",
            "fuseblk/in (2)",
            "nfs4/in",
            "cifs/in",
            "virtiofs/in",
            "fuse/in",
            "fuse.sshfs/in",
        ] {
            fs::set_permissions(d.join(dir), fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Sometimes the user may only make folders in the destination. (Here, that is so after the program has run.)
    #[test]
    fn where_no_files_can_be_made_the_extracted_folder_shows_whether_the_drive_is_full() {
        use crate::fs::ops_ident::tests::{fill, stand_in};
        let d = fs::canonicalize(tmpdir("only-folders")).unwrap();
        let (archive, out) = (d.join("a.tar"), d.join("out"));
        fs::write(&archive, "").unwrap();
        fs::create_dir(&out).unwrap();
        stand_in(out.clone(), "fuse.sshfs");
        fill(&out);
        let tools = Tools {
            bsdtar: program(&d, "bsdtar", "echo x > file; chmod 500 \"$d/out\""),
            ..Default::default()
        };
        let extracted = extract_with(&tools, &archive, &out, &AtomicBool::new(false));
        fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
        let error = "“a.tar” could not be extracted: No space left on device";
        assert_eq!(extracted, Err(error.into()));
        fs::remove_dir_all(&d).unwrap();
    }

    const MAKE_DIR: u64 = 1 << 7;
    const MAKE_SYM: u64 = 1 << 12;

    /// Landlock takes a right from this thread, and from what it starts.
    fn give_up(right: u64) -> bool {
        let rules = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &right, 8, 0) };
        rules >= 0
            && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0
            && unsafe { libc::syscall(libc::SYS_landlock_restrict_self, rules, 0) } == 0
    }

    const EXTRACTORS: [&str; 5] = ["bsdtar", "unzip", "7z", "tar", "unrar"];

    /// One of them, without the others.
    fn only(name: &str) -> Tools {
        only_of(available_tools(), name)
    }

    fn only_of(all: &Tools, name: &str) -> Tools {
        let its = |tool: &Option<PathBuf>, called| tool.clone().filter(|_| name == called);
        Tools {
            bsdtar: its(&all.bsdtar, "bsdtar"),
            unzip: its(&all.unzip, "unzip"),
            sevenz: its(&all.sevenz, "7z"),
            tar: its(&all.tar, "tar"),
            unrar: its(&all.unrar, "unrar"),
            ..Default::default()
        }
    }

    #[test]
    fn an_archive_on_a_phone_never_replaces_another_one() {
        let (d, no) = (tmpdir("on-a-phone"), AtomicBool::new(false));
        let phone = phone(&d, Phone::Usual);
        fs::write(d.join("file"), "text").unwrap();
        fs::write(phone.join("A.ZIP"), "theirs").unwrap();
        let (from, to) = ([d.join("file")], phone.join("a.zip"));
        let made = compress_with(available_tools(), &from, &to, ArchiveFormat::Zip, &no).unwrap();
        assert_eq!(made, phone.join("a (2).zip"));
        assert_eq!(fs::read_to_string(phone.join("A.ZIP")).unwrap(), "theirs");
        // What the programs extract can't get its dates there.
        let failed = extract_with(available_tools(), &made, &phone, &no).unwrap_err();
        assert!(
            failed.contains("can't be extracted on this device"),
            "{failed}"
        );
        assert_eq!(names(&phone), ["A.ZIP", "a (2).zip"]);
        // (a single file gets none)
        if available_tools().gzip.is_some() {
            let mut packed = flate2::write::GzEncoder::new(Vec::new(), Default::default());
            io::Write::write_all(&mut packed, b"text").unwrap();
            fs::write(d.join("a.zip.gz"), packed.finish().unwrap()).unwrap();
            let got = extract_with(available_tools(), &d.join("a.zip.gz"), &phone, &no).unwrap();
            assert_eq!(got, phone.join("a (3).zip"));
            assert_eq!(fs::read_to_string(got).unwrap(), "text");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Some programs take "*", "?" or "[" in the name of an archive for a pattern.
    #[test]
    fn an_archive_is_not_mistaken_for_another_one() {
        let (d, no, all) = (tmpdir("pattern"), AtomicBool::new(false), available_tools());
        let (out, for_rar) = (d.join("out"), for_rar());
        fs::create_dir(&out).unwrap();
        for name in ["chosen", "other"] {
            fs::write(d.join(name), name).unwrap();
        }
        let formats = [
            ArchiveFormat::Zip,
            ArchiveFormat::SevenZ,
            ArchiveFormat::Tar,
        ];
        for (chosen, other) in [
            ("a[1]", "a1"),
            ("b*c", "bXc"),
            ("d?e", "dXe"),
            ("f\\101", "fA"),
        ] {
            let mut archives = vec![];
            for format in formats
                .into_iter()
                .filter(|format| all.can_compress(*format))
            {
                let make = |archive: &str, item: &str| {
                    let to = d.join(format!("{archive}{}", format.extension()));
                    compress_with(all, &[d.join(item)], &to, format, &no).unwrap()
                };
                make(other, "other");
                archives.push((make(chosen, "chosen"), "chosen"));
            }
            for (name, rar) in [chosen, other].into_iter().zip(SINGLE_RARS) {
                fs::write(d.join(format!("{name}.rar")), rar).unwrap();
            }
            for tool in EXTRACTORS {
                let tools = only(tool);
                for (archive, item) in archives.iter().filter(|(a, _)| tools.can_extract(a)) {
                    let got = extract_with(&tools, archive, &out, &no);
                    assert_eq!(got, Ok(out.join(item)), "{tool}, {archive:?}");
                    fs::remove_file(out.join(item)).unwrap();
                }
            }
            // (here, the program has to find the second part by its name)
            let parts = [1, 2].map(|n| d.join(format!("{chosen}.part{n}.rar")));
            let old_parts = ["rar", "r00"].map(|end| d.join(format!("{chosen} old.{end}")));
            for (part, rar) in parts.iter().zip(RAR).chain(old_parts.iter().zip(OLD_RAR)) {
                fs::write(part, rar).unwrap();
            }
            // (the first one of these is a program that extracts them)
            let own_parts = ["rar", "r00"].map(|end| d.join(format!("{chosen} own.{end}")));
            let program_and_rar = [b"MZ, and what else a program has", OLD_RAR[0]].concat();
            fs::write(&own_parts[0], &program_and_rar).unwrap();
            fs::write(&own_parts[1], OLD_RAR[1]).unwrap();
            let has_old_name = |rar: &Path| old_parts[0] == *rar || own_parts[0] == *rar;
            for end in ["part1", "old", "own"] {
                fs::write(d.join(format!("{other} {end}.rar")), SINGLE_RARS[1]).unwrap();
            }
            let is_pattern = chosen.contains(['*', '?']);
            let single = d.join(format!("{chosen}.rar"));
            for (tool, first) in [
                ("7z", &single),
                ("7z", &parts[0]),
                ("7z", &old_parts[0]),
                ("unrar", &single),
                ("unrar", &parts[0]),
                ("unrar", &old_parts[0]),
                ("unrar", &own_parts[0]),
            ] {
                let tools = only_of(&for_rar, tool);
                if tools.can_extract(first) {
                    let got = extract_with(&tools, first, &out, &no);
                    if is_pattern && tool == "unrar" && has_old_name(first) {
                        assert!(got.unwrap_err().contains("for a pattern"));
                        assert!(names(&out).is_empty());
                        continue;
                    }
                    let (item, text) = match first == &single {
                        true => ("one.txt", "one"),
                        false => ("trip.txt", "one two three"),
                    };
                    assert_eq!(got, Ok(out.join(item)), "{tool}, {first:?}");
                    let found = fs::read_to_string(out.join(item)).unwrap();
                    assert_eq!(found, text, "{tool}, {first:?}");
                    fs::remove_file(out.join(item)).unwrap();
                }
            }
            // (unrar is often not there)
            let unrar = "[ \"$2\" = -cfg- ] || exit 7; for a; do :; done
                printf %s \"$a\" > \"$d/asked\"; cp \"$a\" copy";
            let unrar = Tools {
                unrar: program(&d, "unrar", &format!("{UNRAR}{unrar}")),
                ..Default::default()
            };
            for (rar, content) in [
                (&single, SINGLE_RARS[0]),
                (&parts[0], RAR[0]),
                (&old_parts[0], OLD_RAR[0]),
                (&own_parts[0], &program_and_rar),
            ] {
                let _ = fs::remove_file(d.join("asked"));
                let got = extract_with(&unrar, rar, &out, &no);
                if is_pattern && has_old_name(rar) {
                    // (another program can extract these)
                    let other = Tools {
                        sevenz: program(&d, "7z", "printf %s \"$*\" > other"),
                        ..unrar.clone()
                    };
                    let made = extract_with(&other, rar, &out, &no).unwrap();
                    let asked = fs::read_to_string(&made).unwrap();
                    assert!(asked.contains(rar.to_str().unwrap()), "{asked}");
                    fs::remove_file(made).unwrap();
                    assert!(got.unwrap_err().contains("for a pattern"));
                    assert!(!d.join("asked").exists());
                    continue;
                }
                let got = got.unwrap();
                assert_eq!(fs::read(&got).unwrap(), content);
                fs::remove_file(got).unwrap();
                let asked = fs::read_to_string(d.join("asked")).unwrap();
                let by_name = asked.ends_with(rar.file_name().unwrap().to_str().unwrap());
                assert_eq!(by_name, rar != &single, "{asked}");
            }
            // (what a program says is about the archive, not about how it got it)
            let unrar = Tools {
                unrar: program(
                    &d,
                    "unrar",
                    &format!("{UNRAR}for a; do :; done; echo \"Bad: $a\" >&2; exit 3"),
                ),
                ..Default::default()
            };
            let e = extract_with(&unrar, &single, &out, &no).unwrap_err();
            assert_eq!(e, format!("unrar: Bad: {}", single.display()));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Some drives can't hold links (exFAT, for example). unzip only mentions that.
    #[test]
    fn without_its_links_an_archive_is_not_extracted() {
        let (d, no, all) = (tmpdir("links"), AtomicBool::new(false), available_tools());
        let [from, out] = ["in", "out"].map(|name| d.join(name));
        for folder in [&from, &out] {
            fs::create_dir(folder).unwrap();
        }
        fs::write(from.join("file"), "x").unwrap();
        std::os::unix::fs::symlink("file", from.join("link")).unwrap();
        let sources = std::slice::from_ref(&from);
        let archives: Vec<_> = ArchiveFormat::ALL
            .into_iter()
            .filter(|format| all.can_compress(*format))
            .map(|format| {
                let to = d.join(format!("a{}", format.extension()));
                compress_with(all, sources, &to, format, &no).unwrap()
            })
            .collect();
        let is_done = std::thread::scope(|scope| {
            let thread = scope.spawn(|| {
                if !give_up(MAKE_SYM) {
                    return false;
                }
                for name in EXTRACTORS {
                    let tools = only(name);
                    for archive in archives.iter().filter(|a| tools.can_extract(a)) {
                        let error = extract_with(&tools, archive, &out, &no).unwrap_err();
                        // (what is there couldn't get its place either)
                        let is_noticed = !error.contains("Cannot create “");
                        assert!(is_noticed, "{name}, {archive:?}: {error}");
                    }
                }
                true
            });
            thread.join().unwrap()
        });
        if !is_done {
            eprintln!("skipped: no Landlock");
        }
        assert!(names(&out).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    /// What a folder says about new ones can close them to the user.
    #[test]
    fn an_archive_is_made_where_new_folders_are_closed() {
        use crate::fs::ops_ident::{acl_for_test, set_xattr_for_test};
        let d = tmpdir("closed");
        let (no, out, file) = (AtomicBool::new(false), d.join("out"), d.join("file"));
        fs::create_dir(&out).unwrap();
        fs::write(&file, "x").unwrap();
        let rules = acl_for_test(&[1, 4, 32].map(|who| (who, 5, u32::MAX)));
        let set = set_xattr_for_test(&out, "system.posix_acl_default", &rules);
        if set.is_err_and(|e| e.raw_os_error() == Some(libc::EOPNOTSUPP)) {
            eprintln!("skipped: no ACLs on this file system");
            return;
        }
        // new files get the group of the folder, if it says so
        let zip = "stat -c %a \"$d\"/out/.a.* > \"$d/mode\"; ";
        let tools = Tools {
            zip: program(&d, "zip", &(zip.to_owned() + &list_of(&["file"]))),
            ..Default::default()
        };
        for (mode, inside) in [(0o755, "700\n"), (0o2755, "2700\n")] {
            fs::set_permissions(&out, fs::Permissions::from_mode(mode)).unwrap();
            let sources = std::slice::from_ref(&file);
            compress_with(&tools, sources, &out.join("a.zip"), ArchiveFormat::Zip, &no).unwrap();
            assert_eq!(fs::read_to_string(d.join("mode")).unwrap(), inside);
            fs::remove_file(out.join("a.zip")).unwrap();
        }
        let mut made = vec![];
        for (name, tools) in each_alone(available_tools()) {
            for format in ArchiveFormat::ALL {
                // (bsdtar opens the archive once more, which is closed as well)
                let is_bsdtar = |tar: &PathBuf| !is_gnu_tar(tar.as_os_str());
                let is_bsdtar = tools.bsdtar.is_some() || tools.tar.as_ref().is_some_and(is_bsdtar);
                if is_bsdtar || !tools.can_compress(format) {
                    continue;
                }
                let name = format!("{name}{}", format.extension());
                let sources = std::slice::from_ref(&file);
                let archive = compress_with(&tools, sources, &out.join(&name), format, &no);
                assert_eq!(archive, Ok(out.join(&name)));
                made.push(name);
            }
        }
        made.sort();
        assert_eq!(names(&out), made);
        fs::remove_dir_all(&d).unwrap();
    }

    /// On some drives, everyone can write to every folder, also to the hidden one.
    #[test]
    fn what_others_put_into_the_hidden_folder_stays() {
        let d = fs::canonicalize(tmpdir("theirs")).unwrap();
        let (out, file) = (d.join("out"), d.join("file"));
        fs::create_dir(&out).unwrap();
        fs::write(&file, "x").unwrap();
        let to = "for arg; do [ \"$arg\" = -- ] && break; to=$arg; done";
        let theirs = "echo more > \"${to%/*}/other\"";
        let first = program(
            &d,
            "bsdtar",
            &format!(
                "to=$(ls -d \"$d\"/out/.a.*/*); mv \"$to\" \"$d/moved\"\n\
                 echo theirs > \"$to\"; {theirs}; echo new\n\
                 [ ! -e \"$d/waits\" ] || {{ : > \"$d/started\"; sleep 60; }}\n\
                 [ ! -e \"$d/fails\" ]"
            ),
        );
        let second = program(&d, "zip", "touch \"$d/started\"; echo new");
        let sevenz = |end: &str| {
            let script = format!(
                "{to}\necho new > \"$to\"; echo part > \"$to.tmp\"; {theirs}\n\
                    echo old > \"$to.old\"; mkdir \"$to.tmp2\"; echo important > \"$to.tmp2/x\"\n{end}"
            );
            program(&d, "7z", &script)
        };
        let compress = |tools: &Tools, cancel: &AtomicBool| {
            let sources = std::slice::from_ref(&file);
            compress_with(
                tools,
                sources,
                &out.join("a.zip"),
                ArchiveFormat::Zip,
                cancel,
            )
        };
        // what is in the hidden folder, which goes then
        let left = || {
            let all = names(&out);
            assert_eq!(all.len(), 1, "{all:?}");
            let folder = out.join(&all[0]);
            let text = |name: &String| {
                let item = folder.join(name);
                let file = if item.is_dir() { item.join("x") } else { item };
                fs::read_to_string(file).unwrap()
            };
            let left: Vec<_> = names(&folder).iter().map(text).collect();
            fs::remove_dir_all(&folder).unwrap();
            (left, format!(" left in the hidden folder “{}”", all[0]))
        };
        let mut tools = Tools {
            bsdtar: first,
            zip: second,
            sevenz: sevenz("touch \"$d/started\""),
            ..Default::default()
        };
        // It is moved away, and there is another one in its place. No other program changes or replaces that,
        // and it doesn't count as made by 7-Zip, which would be the next one the last time.
        for case in ["works", "fails", "waits", "fails"] {
            let _ = fs::write(d.join(case), "");
            let cancel = AtomicBool::new(false);
            let error = std::thread::scope(|scope| {
                if case == "waits" {
                    scope.spawn(|| {
                        let start = Instant::now();
                        while !d.join("started").exists() && start.elapsed().as_secs() < 20 {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        cancel.store(true, Ordering::Relaxed);
                    });
                }
                compress(&tools, &cancel).unwrap_err()
            });
            let (left, place) = left();
            assert_eq!(left, ["theirs\n", "more\n"], "{case}");
            let why = match case {
                "works" => "a.zip: Another item has taken its place",
                "fails" => "bsdtar failed (exit code 1)",
                _ => CANCELED,
            };
            assert!(error.starts_with(why), "{error}");
            assert_eq!(error.ends_with(&place), case != "waits", "{error}");
            assert_eq!(d.join("started").exists(), case == "waits", "{case}");
            let _ = fs::remove_file(d.join(case));
            if case == "waits" {
                fs::remove_file(d.join("started")).unwrap();
                tools.zip = None;
            }
        }
        // of what 7-Zip has made, nothing stays
        for (end, works) in [("exit 2", false), ("rm \"$to.tmp\"", true)] {
            let tools = Tools {
                sevenz: sevenz(end),
                ..Default::default()
            };
            let made = compress(&tools, &AtomicBool::new(false));
            if works {
                assert_eq!(fs::read_to_string(made.unwrap()).unwrap(), "new\n");
                fs::remove_file(out.join("a.zip")).unwrap();
            } else {
                assert!(
                    made.unwrap_err()
                        .contains(" left in the hidden folder “.a.zip.")
                );
            }
            assert_eq!(left().0, ["old\n", "important\n", "more\n"], "{end}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A program that can't be started has made nothing, whatever is in the hidden folder by then.
    #[test]
    fn what_is_there_without_a_program_stays() {
        let d = fs::canonicalize(tmpdir("not-started")).unwrap();
        let (out, file) = (d.join("out"), d.join("file"));
        fs::create_dir(&out).unwrap();
        fs::write(&file, "x").unwrap();
        let tools = Tools {
            sevenz: Some(d.join("7z")),
            ..Default::default()
        };
        let done = AtomicBool::new(false);
        // Someone else puts a file there as soon as the folder is, if that is quick enough.
        let put = || {
            let (mut seen, mut theirs) = (Vec::new(), Vec::new());
            while !done.load(Ordering::Relaxed) {
                for folder in names(&out) {
                    if !seen.contains(&folder) {
                        let file = out.join(&folder).join("archive.7z");
                        theirs.extend(File::create_new(&file).map(|_| file));
                        seen.push(folder);
                    }
                }
            }
            theirs
        };
        let theirs = std::thread::scope(|scope| {
            let put = scope.spawn(put);
            let (start, mut kept) = (Instant::now(), 0);
            for n in 0.. {
                let (sources, no) = (std::slice::from_ref(&file), AtomicBool::new(n % 2 == 1));
                let (to, format) = (out.join("a.7z"), ArchiveFormat::SevenZ);
                let before = names(&out).len();
                let error = compress_with(&tools, sources, &to, format, &no).unwrap_err();
                // (a folder that isn't empty from the start isn't used)
                let is_used = error.starts_with("7z: ") || error == CANCELED;
                kept += usize::from(is_used && names(&out).len() > before);
                if kept > 3 || start.elapsed().as_secs() > 10 {
                    break;
                }
            }
            done.store(true, Ordering::Relaxed);
            put.join().unwrap()
        });
        assert!(theirs.iter().all(|file| file.exists()));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Network drives still know the archive under its name after someone else has replaced it.
    #[test]
    fn what_has_replaced_an_archive_that_failed_stays() {
        use crate::fs::ops_ident::tests::{OUTDATED, stand_in};
        let d = fs::canonicalize(tmpdir("replaced")).unwrap();
        // (theirs can still be empty)
        for (kind, theirs) in [
            ("ext4", None),
            ("cifs", None),
            ("cifs", Some("theirs")),
            ("fuse.sshfs", None),
            ("fuse.sshfs", Some("theirs")),
            ("fuse.sshfs", Some("")),
        ] {
            let dir = d.join(format!("{kind}-{theirs:?}"));
            fs::create_dir(&dir).unwrap();
            stand_in(dir.clone(), kind);
            let [out, moved] = ["out", "moved"].map(|name| dir.join(name));
            let mut script = "echo part".to_owned();
            if let Some(theirs) = theirs {
                let [out, moved] = [&out, &moved].map(|p| p.display());
                script += &format!("; mv '{out}' '{moved}'; printf '{theirs}' > '{out}'");
                let outdated = (out.to_string().into(), moved.to_string().into(), usize::MAX);
                OUTDATED.lock().unwrap().push(outdated);
            }
            script += "; exit 1";
            let mut plan = Plan::new(&program(&d, "tool", &script).unwrap(), &[]);
            plan.stdout = Some(out.clone());
            assert!(run_tool(&plan, &AtomicBool::new(false)).is_err());
            let left = names(&dir);
            if let Some(theirs) = theirs {
                assert_eq!(left, ["moved", "out"], "{kind}");
                assert_eq!(fs::read_to_string(&out).unwrap(), theirs);
            } else {
                assert_eq!(left, [""; 0], "{kind}");
            }
        }
        // Nothing is emptied: sshfs can do that by the name, and somebody else's file can have that by now.
        let dir = d.join("whole");
        fs::create_dir(&dir).unwrap();
        stand_in(dir.clone(), "fuse.sshfs");
        let [out, link] = ["out", "link"].map(|name| dir.join(name));
        let [this, second] = [&out, &link].map(|p| p.display());
        let script = format!("printf '%05000d' 1; ln '{this}' '{second}'; exit 1");
        let mut plan = Plan::new(&program(&d, "tool", &script).unwrap(), &[]);
        plan.stdout = Some(out);
        assert!(run_tool(&plan, &AtomicBool::new(false)).is_err());
        assert_eq!(names(&dir), ["link"]);
        assert_eq!(fs::metadata(&link).unwrap().len(), 5_000);
        // A finished archive can't get its name, because the folder is read-only by then.
        let file = d.join("file");
        fs::write(&file, "x").unwrap();
        for (kind, stays) in [("ext4", false), ("fuse.sshfs", true)] {
            let dir = d.join(format!("closed-{kind}"));
            fs::create_dir(&dir).unwrap();
            stand_in(dir.clone(), kind);
            let script = format!("echo made; chmod 555 '{}'", dir.display());
            let tools = Tools {
                bsdtar: program(&d, "bsdtar", &script),
                ..Default::default()
            };
            let sources = std::slice::from_ref(&file);
            let (to, format) = (dir.join("a.zip"), ArchiveFormat::Zip);
            let error = compress_with(&tools, sources, &to, format, &AtomicBool::new(false));
            assert!(error.unwrap_err().contains("Something is left"), "{kind}");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            let hidden = names(&dir);
            let [hidden] = &hidden[..] else {
                panic!("{hidden:?}");
            };
            let left = names(&dir.join(hidden));
            assert_eq!(left.len(), usize::from(stays), "{kind}: {left:?}");
            if let [archive] = &left[..] {
                let made = fs::read_to_string(dir.join(hidden).join(archive)).unwrap();
                assert_eq!(made, "made\n");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// On some network drives, the user may make files, but no folders.
    #[test]
    fn where_no_folder_can_be_made_an_archive_has_the_hidden_name() {
        let d = tmpdir("no-folders");
        let [out, private, file] = ["out", "private", "file"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        fs::write(&private, "private").unwrap();
        fs::write(&file, "x").unwrap();
        let no = AtomicBool::new(false);
        let compress = |tools: &Tools, name: &str, format| {
            let sources = std::slice::from_ref(&file);
            compress_with(tools, sources, &out.join(name), format, &no)
        };
        // While one of these runs, someone else puts a link in the place of the archive. Then it opens what it
        // was told to, as the real ones do. In the end, it can fail.
        let script = "[ \"$1\" != --version ] || { echo GNU tar; exit; }\n\
                      for arg; do [ \"$arg\" = -- ] && break; to=$arg; done\n\
                      open=$(ls -d \"$d\"/out/.a.* \"$d\"/out/.a.*/* 2> /dev/null | tail -n 1)\n\
                      case $to in -|/dev/stdout) name=$open;; *) name=$to;; esac\n\
                      mv \"$name\" \"$d/out/moved\"; ln -s \"$d/private\" \"$name\"\n\
                      [ \"$to\" = - ] || exec > \"$to\"\n\
                      echo new; [ ! -e \"$d/fail\" ]";
        let links = Tools {
            bsdtar: program(&d, "bsdtar", script),
            zip: program(&d, "zip", script),
            tar: program(&d, "tar", script),
            sevenz: program(&d, "7z", "touch \"$d/started\""),
            ..available_tools().clone()
        };
        let with_links = |has_folder: bool| {
            let mut links = links.clone();
            links.sevenz.take_if(|_| has_folder);
            for fails in [false, true] {
                if fails {
                    fs::write(d.join("fail"), "").unwrap();
                }
                let together = [("all", links.clone())];
                for (name, tools) in each_alone(&links).into_iter().chain(together) {
                    for format in ArchiveFormat::ALL {
                        if !tools.can_compress(format) {
                            continue;
                        }
                        let to = format!("a{}", format.extension());
                        let error = compress(&tools, &to, format).unwrap_err();
                        if needs_7z(&tools, format) {
                            assert!(error.contains(NEEDS_ONE));
                            assert!(!d.join("started").exists());
                            continue;
                        }
                        let message = match fails {
                            false => format!("{to}: Another item has taken its place"),
                            true => "failed (exit code 1)".into(),
                        };
                        assert!(error.contains(&message), "{name}: {error}");
                        // the link isn't the archive, and it isn't ours either
                        assert_eq!(fs::read_to_string(&private).unwrap(), "private");
                        let mut left = names(&out);
                        let hidden = left.remove(0);
                        let mut link = out.join(&hidden);
                        let place = match has_folder {
                            true => "in the hidden folder",
                            false => "under the hidden name",
                        };
                        let said = format!(" left {place} “{hidden}”");
                        assert!(error.ends_with(&said), "{name}: {error}");
                        if has_folder {
                            link.push(format!("archive{}", format.extension()));
                        }
                        assert_eq!(fs::read_link(&link).unwrap(), private);
                        fs::remove_file(link).unwrap();
                        if has_folder {
                            fs::remove_dir(out.join(hidden)).unwrap();
                        }
                        assert_eq!(left, ["moved"], "{name}");
                        let moved = out.join("moved");
                        assert_eq!(fs::read_to_string(&moved).unwrap(), "new\n", "{name}");
                        fs::remove_file(moved).unwrap();
                    }
                }
            }
            fs::remove_file(d.join("fail")).unwrap();
        };
        // on some drives, everyone can write to every folder
        with_links(true);
        let made = std::thread::scope(|scope| {
            let thread = scope.spawn(|| {
                if !give_up(MAKE_DIR) {
                    return None;
                }
                assert!(fs::create_dir(d.join("no")).is_err());
                with_links(false);
                let mut made = vec![];
                let all = available_tools();
                let together = [("all", all.clone())];
                for (name, tools) in each_alone(all).into_iter().chain(together) {
                    for format in ArchiveFormat::ALL {
                        if !tools.can_compress(format) {
                            continue;
                        }
                        let to = format!("{name}{}", format.extension());
                        let archive = compress(&tools, &to, format);
                        if needs_7z(&tools, format) {
                            assert!(archive.unwrap_err().contains(NEEDS_ONE));
                        } else {
                            made.push(archive.unwrap());
                        }
                    }
                }
                // an archive that can't get its name goes again
                let long = format!("{}.tar", "a".repeat(300));
                let error = compress(available_tools(), &long, ArchiveFormat::Tar).unwrap_err();
                assert!(error.contains("Cannot create"), "{error}");
                Some(made)
            });
            thread.join().unwrap()
        });
        let Some(made) = made else {
            eprintln!("skipped: no Landlock");
            return;
        };
        assert_eq!(names(&out).len(), made.len());
        for archive in made {
            let back = super::extract(&archive, None, &d, &no).unwrap();
            assert_eq!(fs::read_to_string(back).unwrap(), "x", "{archive:?}");
            // it ends where it should
            if archive.extension() == Some(OsStr::new("zip")) {
                let all = fs::read(&archive).unwrap();
                assert!(all[all.len() - 22..].starts_with(b"PK\x05\x06"));
            }
        }
        // where nothing can be made, the message has the name that was asked for
        fs::set_permissions(&out, fs::Permissions::from_mode(0o500)).unwrap();
        if File::create_new(out.join("root can")).is_err() {
            let error = compress(&links, "b.zip", ArchiveFormat::Zip).unwrap_err();
            assert_eq!(error, "b.zip: Permission denied (os error 13)");
        }
        fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&d).unwrap();
    }

    /// 7-Zip opens the archive by its name, which someone else may have given to a link by then.
    #[test]
    fn nothing_of_an_archive_that_is_there_gets_into_a_new_one() {
        let tools = Tools {
            sevenz: available_tools().sevenz.clone(),
            ..Default::default()
        };
        let d = tmpdir("planted");
        for name in ["private", "mine"] {
            fs::write(d.join(name), name).unwrap();
        }
        let no = AtomicBool::new(false);
        for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ] {
            let make = |out: &Path, name: &str| {
                let plans = compress_plans(&tools, format, out, &[name.into()], &[]);
                for plan in plans {
                    run_tool(&plan.cwd(&d), &no).unwrap();
                }
            };
            let named = |name: &str| d.join(format!("{name}{}", format.extension()));
            let [private, archive, out] = ["private", "archive", "out"].map(named);
            make(&private, "private");
            let Ok(before) = fs::read(&private) else {
                eprintln!("skipped: no 7-Zip");
                break;
            };
            std::os::unix::fs::symlink(&private, &archive).unwrap();
            make(&archive, "mine");
            assert!(fs::read(&private).unwrap() == before);
            fs::create_dir(&out).unwrap();
            let back = super::extract(&archive, None, &out, &no);
            assert_eq!(back, Ok(out.join("mine")), "{format:?}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// 7-Zip names what it unpacks after the file it reads.
    #[test]
    fn a_split_single_file_keeps_its_name() {
        let tools = available_tools();
        let only_7z = Tools {
            sevenz: tools.sevenz.clone(),
            ..Default::default()
        };
        for comp in [Comp::Gz, Comp::Xz, Comp::Bz2, Comp::Zst] {
            let Some(program) = comp_tool(tools, comp) else {
                continue;
            };
            let d = tmpdir("split-single");
            fs::write(d.join("notes.txt"), "some notes").unwrap();
            let mut cmd = Command::new(program);
            let packed = cmd.arg(d.join("notes.txt")).stderr(Stdio::null()).status();
            assert!(packed.unwrap().success());
            let _ = fs::remove_file(d.join("notes.txt"));
            let packed = d.join(names(&d).first().unwrap());
            let parts = cut(&packed, &d, 2, 1);
            for (n, tools) in [tools, &only_7z].into_iter().enumerate() {
                if !tools.can_extract(&packed) {
                    continue;
                }
                let out = d.join(format!("out{n}"));
                fs::create_dir(&out).unwrap();
                let got = extract_with(tools, &parts[1], &out, &AtomicBool::new(false)).unwrap();
                assert_eq!(got, out.join("notes.txt"));
                assert_eq!(fs::read_to_string(got).unwrap(), "some notes");
                assert_eq!(names(&out), ["notes.txt"]);
            }
            fs::remove_dir_all(&d).unwrap();
        }
    }

    #[test]
    fn volumes() {
        let d = tmpdir("volumes");
        let p = |n: &str| d.join(n);
        for n in ["a.part01.rar", "a.part02.rar", "b.part1.rar", "c.rar"] {
            fs::write(p(n), "x").unwrap();
        }
        let set = |first: &str, last: &str| Ok(Some((first.into(), last.into())));
        let split_set = |archive: &Path| {
            super::split_set(archive, None).map(|split| {
                split.map(|split| match split {
                    Split::Volumes(_, mut parts, first) => (first, parts.pop().unwrap().1),
                    pieces => panic!("{pieces:?}"),
                })
            })
        };
        assert_eq!(
            split_set(&p("a.part02.rar")),
            set("a.part01.rar", "a.part02.rar")
        );
        assert_eq!(
            split_set(&p("b.part1.rar")),
            set("b.part1.rar", "b.part1.rar")
        );
        assert_eq!(split_set(&p("c.rar")), Ok(None));
        fs::remove_file(p("a.part01.rar")).unwrap();
        assert_eq!(
            split_set(&p("a.part02.rar")),
            Err("“a.part01.rar” is missing".into())
        );
        for n in ["g.zip", "g.z64", "z.zip", "z.z01", "z.z03"] {
            fs::write(p(n), "x").unwrap();
        }
        assert_eq!(split_set(&p("g.zip")), Ok(None), "beside a game");
        std::os::unix::fs::symlink("g.z64", p("g.z80")).unwrap();
        assert_eq!(split_set(&p("g.zip")), Ok(None), "beside a link to one");
        assert_eq!(split_set(&p("z.zip")), Err("“z.z02” is missing".into()));
        fs::write(p("z.z02"), "x").unwrap();
        assert_eq!(split_set(&p("z.zip")), set("z.zip", "z.z03"));
        // (the others only read one of them)
        let others = Tools {
            sevenz: None,
            ..available_tools().clone()
        };
        let e = extract_with(&others, &p("z.zip"), &d, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(e, "No program to extract “z.zip” was found (install 7-Zip)");
        // the last volume says how many are before it
        let missing = |name| Err(format!("“{name}” is missing"));
        for (disk, list_end, alone, beside_one) in [
            // (an old .z01 can be beside a whole one)
            (0, 0, Ok(None), Ok(None)),
            (1, 0, missing("w.z01"), set("w.zip", "w.z01")),
            (2, 0, missing("w.z01"), missing("w.z02")),
            // put together to one: its list isn't where it says any more
            (1, 1, Ok(None), set("w.zip", "w.z01")),
            // the number is somewhere else
            (u16::MAX, 0, Ok(None), set("w.zip", "w.z01")),
        ] {
            fs::write(p("w.zip"), end_of_zip(disk, list_end, "")).unwrap();
            assert_eq!(split_set(&p("w.zip")), alone, "{disk} {list_end}");
            fs::write(p("w.z01"), "x").unwrap();
            assert_eq!(split_set(&p("w.zip")), beside_one, "{disk} {list_end}");
            fs::remove_file(p("w.z01")).unwrap();
        }
        for n in ["w.z01", "w.z03"] {
            fs::write(p(n), "x").unwrap();
        }
        fs::write(p("w.zip"), end_of_zip(1, 0, "")).unwrap();
        assert_eq!(split_set(&p("w.zip")), set("w.zip", "w.z01"));
        // only the letter is written in another way, but not if there is one that isn't
        fs::write(p("w.ZIP"), end_of_zip(1, 0, "")).unwrap();
        assert_eq!(split_set(&p("w.ZIP")), set("w.ZIP", "w.z01"));
        fs::write(p("w.Z01"), "x").unwrap();
        assert_eq!(split_set(&p("w.ZIP")), set("w.ZIP", "w.Z01"));
        assert_eq!(split_set(&p("w.zip")), set("w.zip", "w.z01"));
        // a folder that can be entered, but not listed
        let mode = |m| fs::set_permissions(&d, fs::Permissions::from_mode(m)).unwrap();
        mode(0o300);
        if fs::read_dir(&d).is_err() {
            assert_eq!(split_set(&p("g.zip")), Ok(None));
            assert!(split_set(&p("a.part02.rar")).is_err());
        }
        mode(0o700);

        // What is cut can have any contents, such as a RAR that is in the ZIP.
        fs::write(p("w.z01"), SINGLE_RARS[0]).unwrap();
        let whole = super::split_set(&p("w.zip"), None).unwrap().unwrap();
        assert!(whole.whole(&d, &AtomicBool::new(false)).is_ok());

        // written by Info-ZIP: a.z01, a.z02, …, a.zip
        let tools = available_tools();
        if let (Some(zip), Some(_)) = (&tools.zip, &tools.sevenz) {
            let noise: Vec<u8> = (0..200_000u32)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
                .collect();
            fs::write(p("noise"), &noise).unwrap();
            let mut cmd = Command::new(zip);
            cmd.args(["-q", "-0", "-s", "64k", "a.zip", "noise"]);
            assert!(cmd.current_dir(&d).status().unwrap().success());
            assert!(p("a.z01").is_file());
            fs::create_dir(p("out")).unwrap();
            let no = AtomicBool::new(false);
            let got = extract(&p("a.zip"), &p("out"), &no).unwrap();
            assert!(fs::read(got).unwrap() == noise);
            // (7-Zip would look for "a.Z01")
            fs::rename(p("a.zip"), p("a.ZIP")).unwrap();
            let got = extract(&p("a.ZIP"), &p("out"), &no).unwrap();
            assert!(fs::read(got).unwrap() == noise);
            fs::rename(p("a.ZIP"), p("a.zip")).unwrap();
            for name in ["a.z03", "a.z01"] {
                fs::remove_file(p(name)).unwrap();
                assert_eq!(split_set(&p("a.zip")), missing(name));
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// After splitting an archive once more, there can be two sets with the same numbers.
    #[test]
    fn sets_with_similar_names_are_not_mixed() {
        let two = "“a.part1.rar” and “a.part01.rar” are parts of two archives. Choose one of them";
        let cut = "“a.part1.rar” and “a.part02.rar” are parts of two archives. Choose one of them";
        for (there, chosen, expected) in [
            ("1 2 01 02", "1", Ok("1 2")),
            ("1 2 01 02", "01", Ok("01 02")),
            ("1 2 01 02 03", "2", Ok("1 2")),
            ("1 2 01 02 03", "03", Ok("01 02 03")),
            // "10" can be from both
            ("1 2 01 02 03 04 05 06 07 08 09 10", "1", Ok("1 2")),
            ("1 2 01 02 03 04 05 06 07 08 09 10", "10", Err(two)),
            // also without the first one of the second
            (
                "1 2 3 4 5 6 7 8 9 02 03 04 05 06 07 08 09 10",
                "10",
                Err(cut),
            ),
            ("1 02 03 04 05 06 07 08 09 10", "1", Ok("1")),
            (
                "01 02 03 04 05 06 07 08 09 10",
                "10",
                Ok("01 02 03 04 05 06 07 08 09 10"),
            ),
            ("1 2 3 4 5 6 7 8 9 10", "10", Ok("1 2 3 4 5 6 7 8 9 10")),
            // but not from "001", nor from "a.part1.part1.rar"
            ("1 2 3 4 5 6 7 8 9 10 001", "10", Ok("1 2 3 4 5 6 7 8 9 10")),
            (
                "01 02 03 04 05 06 07 08 09 10 1.part1",
                "10",
                Ok("01 02 03 04 05 06 07 08 09 10"),
            ),
            ("2 3 4 5 6 7 8 9 10", "10", Err("“a.part1.rar” is missing")),
            (
                "02 03 04 05 06 07 08 09 10",
                "10",
                Err("“a.part01.rar” is missing"),
            ),
            ("10 11", "10", Err("“a.part01.rar” is missing")),
            ("1 2 10", "10", Err("“a.part3.rar” is missing")),
            // and "3" only from the first
            ("1 3 01 02 10", "1", Err("“a.part2.rar” is missing")),
            ("1 2 10", "1", Err("“a.part3.rar” is missing")),
            ("2 01 02", "2", Err("“a.part1.rar” is missing")),
            ("1 2", "3", Err("“a.part3.rar” is not a file")),
        ] {
            let d = tmpdir("similar-sets");
            let name = |n: &str| format!("a.part{n}.rar");
            for n in there.split(' ') {
                fs::write(d.join(name(n)), "x").unwrap();
            }
            let found = split_set(&d.join(name(chosen))).map(|split| match split {
                Some(Split::Volumes(_, parts, first)) if parts[0].0 == first => {
                    parts.into_iter().map(|(_, file)| file).collect::<Vec<_>>()
                }
                other => panic!("{other:?}"),
            });
            let expected = expected.map(|parts| {
                let parts = parts.split(' ').map(|n| OsString::from(name(n)));
                parts.collect::<Vec<_>>()
            });
            assert_eq!(found, expected.map_err(String::from), "{there}: {chosen}");
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// The last record of a zip that has its list of files in front of it, up to `list_end`.
    fn end_of_zip(disk: u16, list_end: u32, comment: &str) -> Vec<u8> {
        let mut end = b"PK\x05\x06".to_vec();
        end.extend(disk.to_le_bytes());
        end.extend([0; 6]);
        end.extend(list_end.min(1).to_le_bytes());
        end.extend((list_end - list_end.min(1)).to_le_bytes());
        end.extend((comment.len() as u16).to_le_bytes());
        end.extend(comment.as_bytes());
        end
    }

    /// bsdtar doesn't miss the list of files at the end of a zip, in which it says which ones are
    /// links or programs.
    #[test]
    fn a_zip_without_its_end_is_not_extracted() {
        let d = tmpdir("zip-end");
        let (no, out) = (AtomicBool::new(false), d.join("out"));
        fs::create_dir(&out).unwrap();
        fs::create_dir(d.join("set")).unwrap();
        let program = d.join("set/run.sh");
        fs::write(&program, "#!/bin/sh").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(d.join("set/notes.txt"), "notes").unwrap();
        if available_tools().can_compress(ArchiveFormat::Zip) {
            let to = d.join("set.zip");
            let zip = compress(&[d.join("set")], &to, ArchiveFormat::Zip, &no).unwrap();
            let (zip, part) = (fs::read(zip).unwrap(), d.join("set.zip.001"));
            let cut = d.join("cut.7z");
            for there in 1..zip.len() {
                fs::write(&part, &zip[..there]).unwrap();
                fs::write(&cut, &zip[..there]).unwrap();
                let e = extract(&part, &out, &no).unwrap_err();
                assert!(e.starts_with("“set.zip” is not complete. "), "{there}: {e}");
                let e = extract(&cut, &out, &no).unwrap_err();
                // (its name doesn't say what it is, but the first bytes do)
                let is_zip = there >= 8;
                assert!(!is_zip || e == "“cut.7z” is not complete", "{there}: {e}");
            }
            for mark in ["PK\x07\x08", "PK00"] {
                fs::write(&cut, [mark.as_bytes(), &zip[..zip.len() - 1]].concat()).unwrap();
                let e = extract(&cut, &out, &no).unwrap_err();
                assert_eq!(e, "“cut.7z” is not complete");
            }
            assert!(names(&out).is_empty());
            fs::write(&part, &zip).unwrap();
            let got = extract(&part, &out, &no).unwrap();
            assert_eq!(names(&got), ["notes.txt", "run.sh"]);
            let mode = fs::metadata(got.join("run.sh")).unwrap().mode();
            assert_eq!(mode & 0o777, 0o755);
        }

        let found = |zip: &[u8]| {
            fs::write(d.join("zip"), zip).unwrap();
            zip_end(&File::open(d.join("zip")).unwrap()).unwrap()
        };
        let long = "c".repeat(u16::MAX.into());
        for (comment, behind, before) in [
            ("", "", 100),
            ("a comment", "", 100),
            (&*long, "", 100_000),
            // (something was added to it)
            ("", "more", 100),
            ("a comment", "more", 100_000),
        ] {
            let end = |own: bool| {
                let front = u64::from(!own);
                let disk = 0x102;
                Some(ZipEnd { disk, own, front })
            };
            let record = end_of_zip(0x102, before, comment);
            let zip = [&vec![b'x'; before as usize][..], &record, behind.as_bytes()].concat();
            assert_eq!(found(&zip), end(true));
            // something in front of it can make it a program that unpacks itself
            let program = [b"x", &zip[..]].concat();
            let fine = behind.is_empty();
            assert_eq!(found(&program), if fine { end(false) } else { None });
            // but this is only the end of another zip in it
            assert_eq!(found(&[&program[..], b"more"].concat()), None);
        }
        for nothing in [&b""[..], b"PK\x05\x06", &[b'x'; 100]] {
            assert_eq!(found(nothing), None);
        }
        // The same if larger numbers are in another record.
        let small = [&[b'x'; 100][..], &end_of_zip(0, 100, "")].concat();
        let large = with_large_records(&small, 0);
        let end = |front| {
            let own = front == 0;
            let disk = 0;
            Some(ZipEnd { disk, own, front })
        };
        assert_eq!(found(&large), end(0));
        assert_eq!(found(&[&large[..], b"\0"].concat()), end(0));
        assert_eq!(found(&[b"program", &large[..]].concat()), end(7));
        assert_eq!(found(&[b"program", &large[..], b"\0"].concat()), None);
        let more = with_large_records(&small, 9);
        assert_eq!(found(&[&more[..], b"\0"].concat()), end(0));
        // (if its length is wrong, nothing says where the list is)
        let mut odd = large.clone();
        odd[100 + 4] += 1;
        let (disk, own, front) = (0, false, 0);
        assert_eq!(found(&odd), Some(ZipEnd { disk, own, front }));
        // Of one that is larger than 4 GB, some programs only write the last digits.
        let many = File::create(d.join("zip")).unwrap();
        many.write_all_at(&small, 1 << 32).unwrap();
        let found = zip_end(&File::open(d.join("zip")).unwrap()).unwrap();
        assert_eq!(found.map(|end| (end.own, end.front)), Some((false, 0)));
        fs::remove_dir_all(&d).unwrap();
    }

    /// If a zip is cut right behind another one that is in it, it ends like that one. The programs take everything
    /// before that for a program that extracts it.
    #[test]
    fn a_zip_that_ends_with_another_one_in_it_is_not_extracted() {
        let (d, no) = (tmpdir("zip-in-zip"), AtomicBool::new(false));
        let (out, a, one) = (d.join("out"), d.join("a.zip"), d.join("one"));
        fs::create_dir(&out).unwrap();
        fs::write(&one, "one").unwrap();
        if !available_tools().can_compress(ArchiveFormat::Zip) {
            return;
        }
        let made = compress(&[one], &d.join("made"), ArchiveFormat::Zip, &no).unwrap();
        let inner = fs::read(made).unwrap();
        // (stored as it is)
        let file = |name: &str, bytes: &[u8]| {
            let size = (bytes.len() as u32).to_le_bytes();
            let mut file = b"PK\x03\x04\x0a\0\0\0\0\0\0\0\0\0\0\0\0\0".to_vec();
            file.extend([size, size, [name.len() as u8, 0, 0, 0]].concat());
            [&file, name.as_bytes(), bytes].concat()
        };
        // It has the mark of a file in it, but none of a file. (The version, how it is compressed, or the length of the
        // name is none.)
        let mut program = b"#!/bin/sh\n".to_vec();
        for (at, wrong) in [(4, 64), (5, 1), (8, 100), (9, 1), (26, 0), (27, 0x10)] {
            let mut mark = file("n", b"");
            mark[at] = wrong;
            program.extend(mark);
        }
        program.resize(3 << 19, 0xff);
        for tool in ["bsdtar", "unzip", "7z"] {
            let tools = only(tool);
            if !tools.can_extract(&a) {
                continue;
            }
            for (front, at_all) in [(&b""[..], true), (&program, tool != "7z")] {
                fs::write(&a, [front, &inner].concat()).unwrap();
                let got = extract_with(&tools, &a, &out, &no);
                assert!(got.is_ok() || !at_all, "{tool}: {got:?}");
                if let Ok(got) = got {
                    assert_eq!(fs::read(&got).unwrap(), b"one");
                    fs::remove_file(got).unwrap();
                }
                for inner in [
                    &inner,
                    &with_large_records(&inner, 0),
                    &[&program[..], &inner].concat(),
                ] {
                    // (the second one is only as far behind the start as it has to be)
                    for files in [
                        [file("early", b"early"), file("in.zip", inner)].concat(),
                        file("x", inner),
                    ] {
                        let cut = [front, &files].concat();
                        let (first, second) = cut.split_at(cut.len() / 2);
                        fs::write(d.join("b.zip.001"), first).unwrap();
                        fs::write(d.join("b.zip.002"), second).unwrap();
                        fs::write(&a, cut).unwrap();
                        let e = extract_with(&tools, &a, &out, &no);
                        assert_eq!(e, Err("“a.zip” is not complete".into()), "{tool}");
                        let e = extract_with(&tools, &d.join("b.zip.001"), &out, &no).unwrap_err();
                        assert!(e.starts_with("“b.zip” is not complete. "), "{tool}: {e}");
                        assert!(names(&out).is_empty());
                    }
                }
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// The same zip with its numbers in the records for large ones. The first one has this much `more`, which a
    /// program can add for itself.
    fn with_large_records(zip: &[u8], more: usize) -> Vec<u8> {
        let (files, end) = zip.split_at(zip.len() - 22);
        let mut large = b"PK\x06\x06".to_vec();
        large.extend((44 + more as u64).to_le_bytes());
        large.extend([45, 0, 45, 0]);
        large.extend([0; 8]);
        for number in [&end[8..10], &end[10..12], &end[12..16], &end[16..20]] {
            large.extend(number);
            large.resize(large.len() + 8 - number.len(), 0);
        }
        large.resize(large.len() + more, b'x');
        large.extend(b"PK\x06\x07\0\0\0\0");
        large.extend((files.len() as u64).to_le_bytes());
        large.extend(1u32.to_le_bytes());
        [files, &large, b"PK\x05\x06\0\0\0\0", &[0xff; 12], &[0; 2]].concat()
    }

    /// If bsdtar doesn't find the list at the end of a zip, or not all of it, links become text files, or something
    /// is missing. It doesn't mention that.
    #[test]
    fn bsdtar_only_gets_a_zip_whose_list_it_finds() {
        let (d, no) = (tmpdir("zip-list"), AtomicBool::new(false));
        let (set, out, a) = (d.join("set"), d.join("out"), d.join("a.zip"));
        fs::create_dir(&out).unwrap();
        fs::create_dir(&set).unwrap();
        for name in ["one", "run.sh"] {
            fs::write(set.join(name), name).unwrap();
        }
        fs::set_permissions(set.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("one", set.join("link")).unwrap();
        // Whatever it is, all of it comes out, or nothing.
        let extract = |tools: &Tools, zip: &[u8], what: &str| {
            fs::write(&a, zip).unwrap();
            let got = extract_with(tools, &a, &out, &no).map(|got| {
                assert_eq!(names(&got), ["link", "one", "run.sh"], "{what}");
                let link = fs::read_link(got.join("link"));
                assert!(link.is_ok_and(|to| to == Path::new("one")), "{what}");
                for (name, may_run) in [("one", false), ("run.sh", true)] {
                    let file = got.join(name);
                    assert_eq!(fs::read(&file).unwrap(), name.as_bytes(), "{what}");
                    let mode = fs::metadata(&file).unwrap().mode();
                    assert_eq!(mode & 0o111 != 0, may_run, "{what}");
                }
                fs::remove_dir_all(got).unwrap();
            });
            assert!(names(&out).is_empty(), "{what}");
            got
        };
        let mut readers = Vec::from(["bsdtar", "unzip", "7z"].map(|name| (name, only(name))));
        readers.retain(|(_, tools)| tools.can_extract(&a));
        for (_, tools) in readers.iter_mut().filter(|(name, _)| *name == "bsdtar") {
            // (it isn't asked if bsdtar is there)
            tools.sevenz = available_tools().sevenz.clone();
        }
        for (maker, tools) in each_alone(available_tools()) {
            if !tools.can_compress(ArchiveFormat::Zip) {
                continue;
            }
            let (sources, to) = (std::slice::from_ref(&set), d.join("made"));
            let made = compress_with(&tools, sources, &to, ArchiveFormat::Zip, &no).unwrap();
            let zip = fs::read(&made).unwrap();
            fs::remove_file(made).unwrap();
            let end = zip.len() - 22;
            let list = u32::from_le_bytes(zip[end + 16..end + 20].try_into().unwrap()) as usize;
            let mut entries = zip.windows(4).enumerate().skip(list);
            let mut entries = entries.by_ref().filter(|(_, mark)| mark == b"PK\x01\x02");
            let (second, last) = (entries.nth(1).unwrap().0, entries.last().unwrap().0);
            // Something else at this place.
            let with = |at: usize, bytes: &[u8], zip: &[u8]| {
                [&zip[..at], bytes, &zip[at + bytes.len()..]].concat()
            };
            let with_comment = |comment: &[u8]| {
                let len = (comment.len() as u16).to_le_bytes();
                [&zip[..zip.len() - 2], &len, comment].concat()
            };
            let size = |from: usize| ((end - from) as u32).to_le_bytes();
            let record = [&b"PK\x05\x06"[..], &[b'x'; 18]].concat();
            let program = b"#!/bin/sh\n";
            let large = with_large_records(&zip, 0);
            let list_of_large = end + 48;
            let (none, both) = ([""; 2], ["unzip", "7z"]);
            for (what, zip, bsdtar_can, others) in [
                ("as it is", zip.clone(), true, both),
                ("before something", [&zip[..], b"more"].concat(), true, both),
                (
                    "in a program",
                    [program, &zip[..]].concat(),
                    true,
                    ["unzip"; 2],
                ),
                ("with a comment", with_comment(&[b'c'; 16361]), true, both),
                (
                    "with a long comment",
                    with_comment(&[b'c'; 16362]),
                    false,
                    both,
                ),
                (
                    "with a record in its comment",
                    with_comment(&record),
                    false,
                    none,
                ),
                (
                    "with another number of files",
                    with(end + 8, &[5, 0, 5], &zip),
                    false,
                    none,
                ),
                (
                    "without the first one",
                    with(end + 12, &size(second), &zip),
                    false,
                    none,
                ),
                (
                    "with a damaged first one",
                    with(list, b"p", &zip),
                    false,
                    none,
                ),
                (
                    "with a longer last one",
                    with(last + 32, &[1], &zip),
                    false,
                    none,
                ),
                ("large", large.clone(), true, both),
                (
                    "large, before something",
                    [&large[..], b"\0"].concat(),
                    true,
                    both,
                ),
                (
                    "large, in a program",
                    [program, &large[..]].concat(),
                    false,
                    none,
                ),
                (
                    "large, with more",
                    with_large_records(&zip, 16328),
                    true,
                    none,
                ),
                (
                    "large, with much more",
                    with_large_records(&zip, 16329),
                    false,
                    none,
                ),
                (
                    "large, with its list before that",
                    with(list_of_large, &(list as u32 - 1).to_le_bytes(), &large),
                    false,
                    none,
                ),
            ] {
                if maker != "bsdtar" && what != "as it is" {
                    continue;
                }
                for (reader, tools) in &readers {
                    let what = format!("{maker}: {what}, {reader}");
                    let got = extract(tools, &zip, &what);
                    if others.contains(reader) || *reader == "bsdtar" && bsdtar_can {
                        assert_eq!(got, Ok(()), "{what}");
                    } else if what.contains("without the first one") {
                        // (it looks like the end of another zip, behind that file)
                        assert_eq!(got, Err("“a.zip” is not complete".into()), "{what}");
                    } else if *reader == "bsdtar" {
                        let why = "No program to extract “a.zip” was found (install unzip)";
                        assert_eq!(got, Err(why.into()), "{what}");
                        // (and that isn't there any more)
                        let unzip = Some(d.join("missing"));
                        let tools = Tools {
                            unzip,
                            ..tools.clone()
                        };
                        let got = extract(&tools, &zip, &what);
                        assert!(got.is_err_and(|e| e.starts_with("missing: ")), "{what}");
                    }
                }
            }
            if maker != "bsdtar" {
                continue;
            }
            // Every kind that the list can say a file is. (If it is a link there, nobody can tell that that is wrong. For
            // folders there is another test.) The number only counts if the zip was made on Unix.
            let one = zip.windows(7).rposition(|name| name == b"set/one").unwrap() - 46;
            let kinds = (0..16).filter(|kind| ![4, 10].contains(kind));
            for (made_by, kind) in kinds.map(|kind| (3, kind)).chain([(0, 9)]) {
                let zip = with(one + 41, &[kind << 4 | 1], &with(one + 5, &[made_by], &zip));
                for (reader, tools) in &readers {
                    let what = format!("kind {kind} by {made_by}, {reader}");
                    let is_known = made_by != 3 || [0, 1, 8].contains(&kind);
                    let got = extract(tools, &zip, &what);
                    assert_eq!(got.is_ok(), is_known || *reader != "bsdtar", "{what}");
                }
            }
            // One bit is wrong somewhere in the records at the end.
            for (mut zip, records, readers) in [
                (zip.clone(), 22, &readers[..readers.len().min(2)]),
                (large, 98, &readers[..readers.len().min(1)]),
            ] {
                for at in zip.len() - records..zip.len() {
                    let bit = 1 << (at % 8);
                    zip[at] ^= bit;
                    for (reader, tools) in readers {
                        let what = format!("bit {bit} at {at} of {}, {reader}", zip.len());
                        // (that is all of it, or an error: either is right)
                        let _ = extract(tools, &zip, &what);
                    }
                    zip[at] ^= bit;
                }
            }
        }

        // With this many files, some programs only write the last digits of the number.
        let count = u32::from(u16::MAX) + 2;
        let entry = |n: u32| [&b"PK\x01\x02"[..], &[0; 38], &n.to_le_bytes()].concat();
        let mut many: Vec<u8> = (0..count).flat_map(entry).collect();
        let size = (many.len() as u32).to_le_bytes();
        for (files, is_right) in [(1, true), (2, false)] {
            let end = [
                &b"PK\x05\x06\0\0\0\0"[..],
                &[files, 0, files, 0],
                &size,
                &[0; 6],
            ]
            .concat();
            many.extend(&end);
            fs::write(&a, &many).unwrap();
            let zip = File::open(&a).unwrap();
            assert_eq!(
                find_all_of_zip(&zip, &no).unwrap().0[0],
                is_right,
                "{files}"
            );
            // (going through a long one can be canceled)
            assert!(find_all_of_zip(&zip, &AtomicBool::new(true)).is_err());
            let bsdtar = Tools {
                bsdtar: Some(d.join("missing")),
                ..Default::default()
            };
            let canceled = extract_with(&bsdtar, &a, &out, &AtomicBool::new(true));
            assert_eq!(canceled, Err(CANCELED.into()));
            many.truncate(many.len() - end.len());
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// One wrong bit in the list of a zip can say that a file is empty, or that it is where a folder or another file is.
    /// bsdtar extracts what the list says, and unzip only warns about the other name.
    #[test]
    fn a_damaged_size_or_place_in_a_zip_is_no_reason_to_lose_a_file() {
        let (d, no) = (tmpdir("zip-size"), AtomicBool::new(false));
        let [out, a, set] = ["out", "a.zip", "set"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        let finds = |zip: &[u8]| {
            fs::write(&a, zip).unwrap();
            let [bsdtar, others, sevenz] =
                find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0;
            assert_eq!(others, sevenz);
            [bsdtar, others]
        };
        // Other numbers in what the list says about this file.
        let with = |zip: &[u8], name: &[u8], numbers: &[(usize, u32)]| {
            let mut zip = zip.to_vec();
            let entry = zip.windows(name.len()).rposition(|n| n == name).unwrap() - 46;
            for (at, number) in numbers {
                zip[entry + at..entry + at + 4].copy_from_slice(&number.to_le_bytes());
            }
            zip
        };
        // (the front of another file, in the extra data of the second one)
        let inner = [
            &b"PK\x03\x04\x14\0\0\0\0\0\0\0\x21\x50"[..],
            b"abcd\x01\0\0\0\x01\0\0\0\x01\0\0\0z",
        ];
        let inner = [b"\x99\x99\x20\0", &inner.concat()[..], b"0"].concat();
        let zip = zip_of(&[
            [(b"one", b""); 2],
            [(b"two", &inner), (b"two", b"")],
            [(b"six", b""); 2],
        ]);
        let place_of =
            |mark: &[u8]| zip.windows(mark.len()).position(|m| m == mark).unwrap() as u32;
        let (first, inside) = (0, place_of(b"PK\x03\x04\x14\0\0\0\0\0\0\0\x21\x50abcd"));
        let (packed, size, checksum, place) = (20, 24, 16, 42);
        for (numbers, find) in [
            (&[][..], [true, true]),
            (&[(size, 0)], [false, true]),
            (&[(packed, 0)], [false, true]),
            (&[(packed, 0), (size, 0)], [false, true]),
            (&[(packed, 0), (size, 0), (checksum, 0)], [true, true]),
            // (one that is made smaller can be larger than an empty one)
            (&[(size, 0), (checksum, 0)], [true, true]),
            (&[(place, first)], [false, false]),
            (&[(place, inside)], [false, false]),
        ] {
            let damaged = with(&zip, b"six", numbers);
            assert_eq!(finds(&damaged), find, "{numbers:?}");
        }
        // The checksum and the sizes of the first file are behind it now, as in a zip that was written to a pipe.
        let mut behind = zip.clone();
        behind[6] = 8;
        behind[14..26].fill(0);
        assert_eq!(finds(&behind), [true, true]);
        assert_eq!(
            finds(&with(&behind, b"six", &[(place, first)])),
            [false, false]
        );
        // (only its name is damaged)
        let name = u32::from_le_bytes(*b"onf\0") | u32::from(b'P') << 24;
        assert_eq!(finds(&with(&behind, b"one", &[(46, name)])), [true, true]);

        // The last name in the list is shorter, and what is behind it is no other entry and no end.
        let last = zip_of(&[[(b"one", b""); 2], [(b"n/x", b""); 2]]);
        for (len, find) in [(3, [true, true]), (2, [false, false]), (0, [false, false])] {
            let zip = with(&last, b"n/x", &[(28, len)]);
            assert_eq!(finds(&zip), find, "{len}");
            for name in ["bsdtar", "unzip", "7z"] {
                let tools = only(name);
                if tools.can_extract(&a) {
                    let done = extract_with(&tools, &a, &out, &no);
                    assert_eq!(done.is_ok(), len == 3, "{len}, {name}: {done:?}");
                    done.map(|done| fs::remove_dir_all(done).unwrap()).ok();
                }
            }
        }
        // (much longer)
        let zip = with(&last, b"n/x", &[(28, 0xffff)]);
        assert_eq!(finds(&zip), [false, true]);

        // With what the programs really do.
        fs::create_dir(&set).unwrap();
        fs::write(set.join("four"), "four").unwrap();
        let all = available_tools();
        for (maker, tools) in each_alone(all) {
            if !tools.can_compress(ArchiveFormat::Zip) {
                continue;
            }
            let (sources, to) = (std::slice::from_ref(&set), d.join("made"));
            let made = compress_with(&tools, sources, &to, ArchiveFormat::Zip, &no).unwrap();
            let zip = fs::read(made).unwrap();
            let folder = [("bsdtar", "unzip"), ("unzip", "7z")];
            for (what, numbers) in [("size", [(size, 0)]), ("place", [(place, 0)])] {
                fs::write(&a, with(&zip, b"set/four", &numbers)).unwrap();
                for (one, other) in folder {
                    let mut tools = only(one);
                    let other = only(other);
                    tools.unzip = tools.unzip.or(other.unzip);
                    tools.sevenz = other.sevenz;
                    let is_there = tools.can_extract(&a);
                    let done = extract_with(&tools, &a, &out, &no);
                    let what = format!("{maker}: {what}, {one}, {done:?}");
                    let is_right = is_there && numbers[0].0 == size && tools.unzip.is_some();
                    assert_eq!(done.is_ok(), is_right, "{what}");
                    if let Ok(done) = done {
                        assert_eq!(fs::read(done.join("four")).unwrap(), b"four", "{what}");
                        fs::remove_dir_all(done).unwrap();
                    }
                    assert!(names(&out).is_empty(), "{what}");
                }
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar only extracts one of them then, and doesn't mention the other.
    #[test]
    fn two_files_of_a_zip_in_the_same_place_are_an_error() {
        let (d, no) = (tmpdir("zip-place"), AtomicBool::new(false));
        let [out, a] = ["out", "a.zip"].map(|name| d.join(name));
        fs::create_dir(&out).unwrap();
        // `large`: the fields that are only in the extra data are these, before that of the place.
        let zip = |places: [Option<u64>; 3], large: &[usize]| {
            let (mut files, mut list) = (vec![], vec![]);
            for (name, place) in [b"a", b"b", b"c"].into_iter().zip(places) {
                let mut crc = flate2::Crc::new();
                crc.update(name);
                let sum = crc.sum().to_le_bytes();
                let sizes = [1, 0, 0, 0, 1, 0, 0, 0];
                let start =
                    |head: &[u8]| [head, &[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0x50], &sum].concat();
                let place = place.unwrap_or(files.len() as u64);
                let mut extra = b"\x99\x99\x01\0x\x01\0".to_vec();
                extra.extend([large.len() as u8 * 8 + 8, 0]);
                extra.extend([1, 0, 0, 0, 0, 0, 0, 0].repeat(large.len()));
                extra.extend(place.to_le_bytes());
                files.extend(
                    [&start(b"PK\x03\x04"), &sizes[..], &[1, 0, 0, 0], name, name].concat(),
                );
                let is_large = !large.is_empty();
                let extra = if is_large { &extra[..] } else { &[] };
                let mut entry = [&start(b"PK\x01\x02\x14\0"), &sizes[..], &[1, 0]].concat();
                entry.extend([extra.len() as u8, 0]);
                entry.extend([0; 10]);
                entry.extend((place as u32).to_le_bytes());
                for at in large.iter().copied().chain(is_large.then_some(42)) {
                    entry[at..at + 4].fill(0xff);
                }
                list.push([&entry, &name[..], extra].concat());
            }
            let list = list.concat();
            let [size, at] = [list.len(), files.len()].map(|n| (n as u32).to_le_bytes());
            let end = [&b"PK\x05\x06\0\0\0\0\x03\0\x03\0"[..], &size, &at, &[0, 0]].concat();
            [files, list, end].concat()
        };
        let same = [None, Some(0), None];
        let finds_list = |bytes: &[u8]| {
            fs::write(&a, bytes).unwrap();
            find_all_of_zip(&File::open(&a).unwrap(), &no).unwrap().0[0]
        };
        for large in [&[][..], &[24], &[20], &[24, 20]] {
            assert!(finds_list(&zip([None; 3], large)), "{large:?}");
            assert!(!finds_list(&zip(same, large)), "{large:?}");
        }
        // two places that aren't there
        let mut without = zip([None; 3], &[24]);
        for at in 0..without.len() - 4 {
            if without[at..].starts_with(b"\x01\0\x10\0") {
                without[at] = 2;
            }
        }
        assert!(!finds_list(&without));

        let all = available_tools();
        for name in ["bsdtar", "unzip", "7z"] {
            let tools = only(name);
            if !tools.can_extract(&a) {
                continue;
            }
            for (places, is_whole) in [([None; 3], true), (same, false)] {
                fs::write(&a, zip(places, &[])).unwrap();
                let got = extract_with(&tools, &a, &out, &no);
                assert_eq!(got.is_ok(), is_whole, "{name}: {got:?}");
                if let Ok(got) = got {
                    assert_eq!(names(&got), ["a", "b", "c"], "{name}");
                    fs::remove_dir_all(got).unwrap();
                }
                assert!(names(&out).is_empty(), "{name}");
            }
        }
        assert!(all.bsdtar.is_none() || extract_with(all, &a, &out, &no).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    /// Some programs only add the new version of a file to a zip, and the old one stays in it.
    #[test]
    fn the_last_file_with_a_name_in_a_zip_counts() {
        let (d, no) = (tmpdir("zip-twice"), AtomicBool::new(false));
        let (out, a) = (d.join("out"), d.join("a.zip"));
        fs::create_dir(&out).unwrap();
        let Some(bsdtar) = &available_tools().bsdtar else {
            return;
        };
        let mut make = Command::new(bsdtar);
        make.args(["--format", "zip", "-cf"]).arg(&a);
        for (dir, text) in [("1", "old"), ("2", "new")] {
            fs::create_dir(d.join(dir)).unwrap();
            fs::write(d.join(dir).join("file"), text).unwrap();
            make.arg("-C").arg(d.join(dir)).arg("file");
        }
        assert!(make.status().unwrap().success());
        for tool in ["bsdtar", "unzip", "7z"] {
            let tools = only(tool);
            if tools.can_extract(&a) {
                let got = extract_with(&tools, &a, &out, &no).unwrap();
                assert_eq!(fs::read_to_string(&got).unwrap(), "new", "{tool}");
                fs::remove_file(got).unwrap();
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// The programs that extract a compressed tar stop at the end of the tar. They don't see a wrong checksum far
    /// behind that, and bsdtar doesn't compare the one of gzip at all.
    #[test]
    fn a_damaged_compressed_tar_is_an_error() {
        let (d, no) = (tmpdir("damaged"), AtomicBool::new(false));
        let (all, out) = (available_tools(), d.join("out"));
        fs::create_dir(&out).unwrap();
        // This can't be made smaller, so it is stored as it is, and one wrong bit there is one in the file.
        let mut number = 1u32;
        let noise = std::iter::repeat_with(|| {
            number = number.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (number >> 24) as u8
        });
        let noise: Vec<u8> = noise.take(100_000).collect();
        // (the name only starts like something from bzip2)
        let folder = tar_folder("BZh91", 0o755);
        let files = [folder, tar_member("BZh91/noise", &noise)].concat();
        let write = |name: &str, bytes: &[u8]| fs::write(d.join(name), bytes).unwrap();
        write("plain.tar", &[&files[..], &[0; 1 << 20]].concat());
        let pack = |program: &Path| {
            let mut pack = Command::new(program);
            pack.stdin(File::open(d.join("plain.tar")).unwrap());
            pack.arg("-c").output().unwrap().stdout
        };
        let extract = |tools: &Tools, name: &str, cancel: &AtomicBool| {
            let got = extract_with(tools, &d.join(name), &out, cancel).map(|got| {
                assert!(fs::read(got.join("noise")).unwrap() == noise, "{name}");
                fs::remove_dir_all(got).unwrap();
            });
            assert!(names(&out).is_empty(), "{name}");
            got
        };
        for tool in ["bsdtar", "tar"] {
            let tools = Tools {
                gzip: all.gzip.clone(),
                xz: all.xz.clone(),
                bzip2: all.bzip2.clone(),
                zstd: all.zstd.clone(),
                ..only(tool)
            };
            if !tools.can_extract(Path::new("plain.tar")) {
                continue;
            }
            assert_eq!(extract(&tools, "plain.tar", &no), Ok(()));
            for (end, name, program, front) in [
                ("gz", "gzip", &all.gzip, &b""[..]),
                ("xz", "xz", &all.xz, b""),
                ("bz2", "bzip2", &all.bzip2, b""),
                // (an empty file, which others can follow)
                (
                    "bz2",
                    "bzip2",
                    &all.bzip2,
                    b"BZh9\x17\x72\x45\x38\x50\x90\0\0\0\0",
                ),
                ("zst", "zstd", &all.zstd, b""),
                // (something that zstd skips)
                ("zst", "zstd", &all.zstd, b"\x5f\x2a\x4d\x18\x04\0\0\0more"),
            ] {
                let Some(program) = program else { continue };
                let whole = [front, &pack(program)].concat();
                let a = format!("a.tar.{end}");
                write(&a, &whole);
                assert_eq!(extract(&tools, &a, &no), Ok(()), "{tool}, {a}");
                if tool == "bsdtar" {
                    write("a.zip", &whole);
                    assert_eq!(extract(&tools, "a.zip", &no), Ok(()), "{a}");
                }
                for at in [whole.len() / 2, whole.len() - 3] {
                    let mut damaged = whole.clone();
                    damaged[at] ^= 4;
                    let (first, second) = damaged.split_at(50);
                    // (whatever it is called, and also in pieces)
                    let piece = format!("{a}.001");
                    write(&format!("{a}.002"), second);
                    let forms = [(&*a, &*damaged), ("a.tar", &damaged), (&piece, first)];
                    for (called, bytes) in forms {
                        write(called, bytes);
                    }
                    for called in [&*a, "a.tar", &piece] {
                        let e = extract(&tools, called, &no).unwrap_err();
                        let start = format!("“{called}” is damaged ({name}: ");
                        assert!(e.starts_with(&start), "{tool}, {at}: {e}");
                    }
                }
                if tool == "bsdtar" {
                    let why = format!("No program to extract “{a}” was found (install {name})");
                    assert_eq!(extract(&only(tool), &a, &no), Err(why));
                    // (or it isn't there any more)
                    let gone = Some(d.join("gone"));
                    let tools = Tools {
                        gzip: gone.clone(),
                        xz: gone.clone(),
                        bzip2: gone.clone(),
                        zstd: gone,
                        ..only(tool)
                    };
                    let e = extract(&tools, &a, &no).unwrap_err();
                    assert!(e.starts_with("gone: "), "{e}");
                }
            }
            // It can be in several parts, and if the first byte of one is wrong, the rest looks like something else. It
            // starts with a file here, so only that one would be missing.
            let one = tar_member("one", &noise);
            write("one", &one);
            let parts = [&one[..], &files, &[0; 1 << 20]];
            for (end, program) in [
                ("gz", &all.gzip),
                ("bz2", &all.bzip2),
                ("xz", &all.xz),
                ("zst", &all.zstd),
            ] {
                let Some(program) = program else { continue };
                let packed = parts.map(|part| {
                    write("plain.tar", part);
                    pack(program)
                });
                let a = format!("parts.tar.{end}");
                for (damaged, behind) in [
                    (None, &b""[..]),
                    (Some(1), b""),
                    (Some(2), b""),
                    (None, b"more"),
                ] {
                    let mut packed = packed.clone();
                    if let Some(part) = damaged {
                        packed[part][0] ^= 1;
                    }
                    write(&a, &[&packed.concat()[..], behind].concat());
                    let got = extract_with(&tools, &d.join(&a), &out, &no);
                    let what = format!("{tool}, {a}, {damaged:?}, {behind:?}");
                    if damaged.is_none() && behind.is_empty() {
                        let got = got.unwrap();
                        assert_eq!(names(&got), ["BZh91", "one"], "{what}");
                        fs::remove_dir_all(got).unwrap();
                        continue;
                    }
                    let e = got.unwrap_err();
                    let or = match end {
                        "gz" | "bz2" => ", or something else is behind it",
                        _ => "",
                    };
                    let start = format!("“{a}” is damaged{or} (");
                    assert!(e.starts_with(&start), "{what}: {e}");
                    assert!(names(&out).is_empty(), "{what}");
                }
            }
            write("plain.tar", &[&files[..], &[0; 1 << 20]].concat());
            // The name in a file from gzip can have the mark of a tar in the place where a tar has it.
            if let Some(gzip) = &all.gzip {
                let mut named = pack(gzip);
                named[3] = 8;
                named.splice(10..10, [&[b'x'; 247][..], b"ustar\0"].concat());
                write("a.tar.gz", &named);
                assert_eq!(extract(&tools, "a.tar.gz", &no), Ok(()), "{tool}");
                *named.last_mut().unwrap() ^= 1;
                write("a.tar.gz", &named);
                let e = extract(&tools, "a.tar.gz", &no).unwrap_err();
                assert!(e.starts_with("“a.tar.gz” is damaged"), "{tool}: {e}");
            }
            // Reading this takes up to 2 GB of memory. That is too much for them, but nothing is damaged.
            let block = ((files.len() << 3) | 1).to_le_bytes();
            let large = [b"\x28\xb5\x2f\xfd\0\xa8", &block[..3], &files].concat();
            write("large.tar.zst", &large);
            if tools.zstd.is_some() {
                let e = extract(&tools, "large.tar.zst", &no).unwrap_err();
                let start = "“large.tar.zst” could not be extracted: zstd: ";
                assert!(e.starts_with(start) && e.contains("memory"), "{e}");
            }
        }
        // (the first two bytes from gzip can also start the name of a file)
        for (start, is_gzip) in [
            (b"\x1f\x8b\x08\0 a name", true),
            (b"\x1f\x8bphoto.jpg", false),
        ] {
            write("start", start);
            let found = compression(&File::open(d.join("start")).unwrap()).unwrap();
            assert_eq!(found.is_some(), is_gzip);
        }
        // A single file can be in several parts, too.
        if let Some(bzip2) = &all.bzip2 {
            let mut parts = [pack(bzip2), pack(bzip2)];
            for is_right in [true, false] {
                write("two.bz2", &parts.concat());
                let got = extract_with(all, &d.join("two.bz2"), &out, &no);
                assert_eq!(got.is_ok(), is_right, "{got:?}");
                got.map(|got| fs::remove_file(got).unwrap()).ok();
                assert!(names(&out).is_empty());
                parts[1][0] ^= 1;
            }
        }
        // All of a name can look like it. (bsdtar takes that for bzip2, too.)
        let tools = only("tar");
        if let Some(tar) = &tools.tar
            && is_gnu_tar(tar.as_os_str())
        {
            let file = tar_member("BZh91AY&SY", b"x");
            write("name.tar", &[&file[..], &[0; 1024]].concat());
            let got = extract_with(&tools, &d.join("name.tar"), &out, &no);
            assert_eq!(got, Ok(out.join("BZh91AY&SY")));
            fs::remove_file(got.unwrap()).unwrap();
        }

        let gzip = "echo \"$*\" >> \"$d/asked\"\n\
            [ ! -e \"$d/slow\" ] || exec sleep 60\n\
            exec gzip \"$@\"";
        let tools = Tools {
            gzip: program(&d, "gzip", gzip),
            ..only("bsdtar")
        };
        if let Some(gzip) = all.gzip.as_ref().filter(|_| tools.bsdtar.is_some()) {
            let asked = || fs::read_to_string(d.join("asked")).unwrap_or_default();
            // A single file isn't read twice.
            write("noise.gz", &pack(gzip));
            let single = extract_with(&tools, &d.join("noise.gz"), &out, &no).unwrap();
            fs::remove_file(single).unwrap();
            assert_eq!(asked(), "-d -c\n");
            // Zeros may follow.
            write("a.tar.gz", &[&pack(gzip)[..], &[0; 512]].concat());
            assert_eq!(extract(&tools, "a.tar.gz", &no), Ok(()));
            assert_eq!(asked(), "-d -c\n-d -c\n");
            // All of this can be canceled.
            write("slow", b"");
            let start = Instant::now();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while asked().lines().count() < 3 && start.elapsed() < Duration::from_secs(30) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    no.store(true, Ordering::Relaxed);
                });
                assert_eq!(extract(&tools, "a.tar.gz", &no), Err(CANCELED.into()));
            });
            assert_eq!(asked(), "-d -c\n-d -c\n-d -c\n");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// The programs open an archive by its name, so what was checked may not be what they get.
    #[test]
    fn an_archive_that_changes_meanwhile_is_not_extracted() {
        let (d, no) = (tmpdir("changes"), AtomicBool::new(false));
        let (a, out, all) = (d.join("a.tar.gz"), d.join("out"), available_tools());
        fs::create_dir(&out).unwrap();
        let whole = Ok(out.join("one"));
        let changed = Err("“a.tar.gz” changed while it was being extracted".to_string());
        let (keep, replace) = (
            "mv \"$d/a.tar.gz\" \"$d/gone\"",
            "mv \"$d/other\" \"$d/a.tar.gz\"",
        );
        let keep_and_replace = format!("{keep} && {replace}");
        // (another date in there)
        let write = "printf new | dd of=\"$d/a.tar.gz\" bs=1 seek=4 conv=notrunc";
        // what happens after the checksums were compared, and after everything was extracted
        for is_fat in [false, true] {
            if is_fat {
                // (a file can get another date there by itself, but not while it is open)
                super::super::ops_ident::tests::stand_in(d.clone(), "vfat");
            }
            for (first, then, want) in [
                (":", ":", &whole),
                (replace, ":", &changed),
                (write, ":", &changed),
                (write, keep, &changed),
                // (by then, all of it has been read)
                (":", keep, &whole),
                // Another one is only there while it is extracted.
                (&keep_and_replace, "mv \"$d/gone\" \"$d/a.tar.gz\"", &whole),
                (&keep_and_replace, "mv \"$d/a.tar.gz\" \"$d/other\"", &whole),
            ] {
                let mut tools = Tools {
                    gzip: all.gzip.clone(),
                    ..only("bsdtar")
                };
                let (Some(bsdtar), Some(gzip)) = (&mut tools.bsdtar, &mut tools.gzip) else {
                    break;
                };
                for (name, to) in [("two", d.join("other")), ("one", a.clone())] {
                    fs::write(d.join(name), name).unwrap();
                    let (from, dest) = (d.join(name), d.join("made"));
                    let made = compress_with(all, &[from], &dest, ArchiveFormat::TarGz, &no);
                    fs::rename(made.unwrap(), to).unwrap();
                }
                let file = File::options().write(true).open(&a).unwrap();
                file.set_modified(std::time::UNIX_EPOCH).unwrap();
                for (name, of, then) in [("gzip", gzip, first), ("bsdtar", bsdtar, then)] {
                    let script = format!("'{}' \"$@\" && {then}", of.display());
                    *of = program(&d, name, &script).unwrap();
                }
                let got = extract_with(&tools, &a, &out, &no);
                assert_eq!(&got, want, "{first}, {then}");
                if let Ok(got) = got {
                    assert_eq!(fs::read(&got).unwrap(), b"one", "{first}, {then}");
                    fs::remove_file(got).unwrap();
                }
                assert!(names(&out).is_empty(), "{first}, {then}");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_single_compressed_file_is_the_one_that_was_looked_at() {
        let d = tmpdir("single-changes");
        let (a, out) = (d.join("a.txt.gz"), d.join("a.txt"));
        fs::write(&a, "one").unwrap();
        let tools = Tools {
            gzip: find_in_path("cat").and(program(&d, "gzip", "exec cat")),
            ..Default::default()
        };
        let mut plans = extract_plans(&tools, Kind::Single(Comp::Gz), &a, &d, &out, false);
        assert_eq!(plans.len(), 1);
        let file = File::open(&a).unwrap();
        plans[0].open_input(&a, &file, None).unwrap();
        fs::rename(&a, d.join("gone")).unwrap();
        fs::write(&a, "another one").unwrap();
        assert!(run_tool(&plans[0], &AtomicBool::new(false)).is_ok());
        assert_eq!(fs::read(&out).unwrap(), b"one");
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar goes on with the next file that it finds, and ends with 0.
    #[test]
    fn a_tar_with_a_damaged_header_is_an_error() {
        let (d, no) = (tmpdir("header"), AtomicBool::new(false));
        let (a, out) = (d.join("a.tar"), d.join("out"));
        fs::create_dir(&out).unwrap();
        let [one, mut two, three] = ["one", "two", "three"].map(|name| tar_member(name, b"x"));
        two[110] ^= 1;
        fs::write(&a, [one, two, three, vec![0; 1024]].concat()).unwrap();
        // (some systems call it tar)
        let bsdtar = only("bsdtar").bsdtar.map(|bsdtar| {
            std::os::unix::fs::symlink(bsdtar, d.join("tar")).unwrap();
            d.join("tar")
        });
        let as_tar = Tools {
            tar: bsdtar,
            ..Default::default()
        };
        for tools in [only("bsdtar"), only("tar"), as_tar] {
            if tools.can_extract(&a) {
                let got = extract_with(&tools, &a, &out, &no);
                assert!(got.is_err(), "{tools:?}: {got:?}");
                assert!(names(&out).is_empty());
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// The image of a disc with the folder "src" of `d`, by bsdtar.
    fn image_of(d: &Path, options: &str) -> Option<Vec<u8>> {
        let mut bsdtar = Command::new(available_tools().bsdtar.as_ref()?);
        bsdtar.args(["--format", "iso9660", "--options", options, "-cf"]);
        let image = d.join("image");
        let made = bsdtar.arg(&image).arg("-C").arg(d).arg("src").status();
        assert!(made.unwrap().success());
        let bytes = fs::read(&image).unwrap();
        fs::remove_file(image).unwrap();
        Some(bytes)
    }

    /// The image with these marks behind those that it has. (bsdtar doesn't need what is in their place.)
    fn with_marks(mut image: Vec<u8>, marks: &[&[u8; 5]]) -> Vec<u8> {
        let mut sectors = image.chunks_mut(2048).skip(16);
        let mut others = sectors
            .by_ref()
            .skip_while(|sector| &sector[1..6] == b"CD001");
        for mark in marks {
            others.next().unwrap()[..7].copy_from_slice(&[b"\0", &mark[..], b"\x01"].concat());
        }
        image
    }

    const UDF: &[&[u8; 5]] = &[b"BEA01", b"NSR02", b"TEA01"];

    /// What UDF starts with in sector 256, or another one that has these bytes.
    fn anchor(sector: [u8; 2]) -> [u8; 16] {
        tag(2, sector)
    }

    /// How each kind of thing in UDF starts.
    fn tag(kind: u16, sector: [u8; 2]) -> [u8; 16] {
        let [low, high] = kind.to_le_bytes();
        let mut tag = [
            low, high, 3, 0, 0, 0, 1, 0, 9, 9, 200, 1, sector[0], sector[1], 0, 0,
        ];
        tag[4] = tag.iter().fold(0, |sum: u8, byte| sum.wrapping_add(*byte));
        tag
    }

    /// A number as ISO 9660 has it.
    fn twice(n: u32) -> [u8; 8] {
        [n.to_le_bytes(), n.to_be_bytes()]
            .concat()
            .try_into()
            .unwrap()
    }

    /// Where the entries of its folders are.
    fn entries_of(image: &[u8]) -> Vec<std::ops::Range<usize>> {
        let mut entries = vec![];
        for n in 18..image.len() / SECTOR {
            let sector = &image[n * SECTOR..][..SECTOR];
            if number(&sector[2..]) as usize != n || sector[32..34] != [1, 0] {
                continue;
            }
            let mut at = n * SECTOR;
            while let len @ 34.. = usize::from(image[at]) {
                entries.push(at..at + len);
                at += len;
            }
        }
        entries
    }

    /// Where the top folder of this image starts.
    fn top_of(image: &[u8]) -> usize {
        number(&image[16 * SECTOR + 158..]) as usize * SECTOR
    }

    /// The image with the marks of CD-XA in front of those of Rock Ridge.
    fn with_xa(mut image: Vec<u8>) -> Vec<u8> {
        let top = top_of(&image);
        let folder = &mut image[top..][..SECTOR];
        folder.copy_within(34..SECTOR - 14, 34 + 14);
        folder[34..][..14].copy_from_slice(b"\0\0\0\0\x8d\x55XA\x01\0\0\0\0\0");
        folder[0] += 14;
        image
    }

    /// The image with room for another file of 4 GB behind the last one, and for some sectors more (or less).
    fn with_room(mut image: Vec<u8>, more: i32) -> Vec<u8> {
        let text = |sector: &[u8]| sector.starts_with(b"text\0");
        let last = image.chunks(SECTOR).rposition(text).unwrap() as u32;
        let end = twice((last + 1 + (1 << 21)).strict_add_signed(more));
        image[16 * SECTOR + 80..][..8].copy_from_slice(&end);
        image
    }

    #[test]
    fn what_a_disc_image_has() {
        let (d, src) = (tmpdir("image"), "src");
        fs::create_dir(d.join(src)).unwrap();
        let has = |bytes: &[u8]| {
            fs::write(d.join("bytes"), bytes).unwrap();
            disc_image(&File::open(d.join("bytes")).unwrap()).unwrap()
        };
        for (options, image, image_with_udf) in [
            ("!rockridge,!joliet", Image::Iso, Image::Udf),
            ("!rockridge", Image::Iso, Image::Udf),
            ("rockridge=strict,!joliet", Image::Links, Image::UdfAndLinks),
            ("rockridge=strict", Image::Links, Image::UdfAndLinks),
        ] {
            let Some(bytes) = image_of(&d, options) else {
                continue;
            };
            assert_eq!(has(&bytes), Some(image), "{options}");
            let with = |marks| has(&with_marks(bytes.clone(), marks));
            assert_eq!(with(UDF), Some(image_with_udf), "{options}");
            // (the newer version)
            assert_eq!(with(&[b"BEA01", b"NSR03"]), Some(image_with_udf));
            assert_eq!(with(&[b"BEA01", b"BOOT2"]), Some(image));
            let mut other_version = with_marks(bytes.clone(), UDF);
            let mark = other_version.windows(5).position(|mark| mark == b"NSR02");
            other_version[mark.unwrap() + 5] = 2;
            assert_eq!(has(&other_version), Some(image));
            // (another mark ends them)
            assert_eq!(with(&[b"OTHER", b"NSR02"]), Some(image));
            // One wrong bit in the marks is no reason to leave out all that is in UDF.
            let (mut damaged, start) = (with_marks(bytes.clone(), UDF), anchor([0, 1]));
            damaged.resize(damaged.len().max(300 * SECTOR), 0);
            let mark = damaged
                .windows(5)
                .position(|mark| mark == b"BEA01")
                .unwrap();
            damaged[mark + 4] ^= 1;
            assert_eq!(has(&damaged), Some(image));
            damaged[256 * SECTOR..][..16].copy_from_slice(&anchor([1, 1]));
            assert_eq!(has(&damaged), Some(image), "{options}");
            damaged[256 * SECTOR..][..16].copy_from_slice(&start);
            assert_eq!(has(&damaged), Some(image_with_udf), "{options}");
            for at in [0, 1, 7, 12] {
                damaged[256 * SECTOR + at] ^= 1;
                assert_eq!(has(&damaged), Some(image), "{at}");
                damaged[256 * SECTOR + at] ^= 1;
            }
            // (compressed, but it looks like an image there)
            for start in [
                &b"\x1f\x8b\x08"[..],
                b"\x28\xb5\x2f\xfd",
                b"7z\xbc\xaf\x27\x1c",
            ] {
                let mut packed = with_marks(bytes.clone(), UDF);
                packed[..start.len()].copy_from_slice(start);
                fs::write(d.join("bytes"), packed).unwrap();
                let file = File::open(d.join("bytes")).unwrap();
                assert_eq!(kind_inside(&file, &AtomicBool::new(false)).unwrap(), None);
            }
            // bsdtar reads Joliet if its files come first.
            let joliet = bytes.windows(7).position(|mark| mark == b"\x02CD001\x01");
            if let Some(joliet) = joliet {
                let mut first = bytes.clone();
                first[joliet + 158..][..8].copy_from_slice(&twice(17));
                let odd = match image {
                    Image::Links => Image::OddLinks,
                    _ => image,
                };
                assert_eq!(has(&first), Some(odd), "{options}");
                // (it is none without this mark)
                first[joliet + 90] = b'?';
                assert_eq!(has(&first), Some(image), "{options}");
            }
            // bsdtar only finds the links in one place.
            let odd = match image {
                Image::Links => [Image::OddLinks; 2],
                _ => [image, image_with_udf],
            };
            let with_xa = with_xa(bytes.clone());
            assert_eq!(has(&with_xa), Some(odd[0]), "{options}");
            assert_eq!(has(&with_marks(with_xa, UDF)), Some(odd[1]), "{options}");
            // (or if the length of the name in front of them is wrong)
            let mut long_name = bytes.clone();
            long_name[top_of(&bytes) + 32] += 2;
            assert_eq!(has(&long_name), Some(odd[0]), "{options}");
            // It takes the first place that is said to have the files.
            let mut twice = with_marks(bytes.clone(), &[b"CD001"]);
            let second = twice.windows(6).position(|mark| mark == b"\0CD001");
            let (first, second) = (16 * 2048, second.unwrap());
            twice[second] = 1;
            assert_eq!(has(&twice), Some(image), "{options}");
            // (what a computer can start from can be in front of it)
            twice.copy_within(first..first + 2048, second);
            twice[first] = 0;
            twice[first + 7..first + 2048].fill(0);
            assert_eq!(has(&twice), Some(image), "{options}");
            // Its top folder is missing.
            assert_eq!(has(&bytes[..20 * 2048]), Some(Image::Iso));
            let cut = &with_marks(bytes, UDF)[..22 * 2048];
            assert_eq!(has(cut), Some(Image::Udf));
        }
        let only_udf = with_marks(vec![0; 40 * 2048], UDF);
        assert_eq!(has(&only_udf), Some(Image::Udf));
        assert_eq!(has(&vec![0; 40 * 2048]), None);
        assert_eq!(has(b"CD001"), None);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn what_is_in_iso_9660() {
        let (d, no) = (tmpdir("iso"), AtomicBool::new(false));
        fs::create_dir_all(d.join("src/sub/empty")).unwrap();
        for (name, text) in [
            ("a", "text"),
            ("none", ""),
            ("sub/b", "text"),
            ("sub/c", ""),
        ] {
            fs::write(d.join("src").join(name), text).unwrap();
        }
        let file = |bytes: &[u8]| {
            fs::write(d.join("bytes"), bytes).unwrap();
            File::open(d.join("bytes")).unwrap()
        };
        let list = |bytes: &[u8]| {
            let kind = disc_image(&file(bytes)).unwrap().unwrap();
            let listed = iso_files(&file(bytes), kind, &no).unwrap();
            (listed.files, listed.has_more, listed.is_damaged)
        };
        for (options, first) in [
            ("!rockridge,!joliet", &b"\x04A.;1"[..]),
            ("rockridge=strict", b"\x04A.;1"),
            // (Joliet comes last, with two bytes for each character)
            ("!rockridge", b"\x02\0a"),
        ] {
            let Some(image) = image_of(&d, options) else {
                break;
            };
            assert_eq!(list(&image), (4, false, false), "{options}");
            // (something small can be behind the last file, but in between, it is what has been replaced)
            let room = |more| list(&with_room(image.clone(), more)).1;
            let rooms = [-1, 0, 200, 5000, (1 << 21) - 1, 1 << 21].map(room);
            let want = [false, true, true, false, false, true];
            assert_eq!(rooms, want, "{options}");
            // The entry of "a" has its place, its size, and what it is.
            let name = image.windows(first.len()).rposition(|name| name == first);
            let entry = name.unwrap() - 32;
            let with = |at: usize, bytes: &[u8]| {
                let mut image = image.clone();
                image[entry + at..][..bytes.len()].copy_from_slice(bytes);
                list(&image)
            };
            assert_eq!(with(25, &[0]), (4, false, false));
            assert_eq!(with(25, &[4]), (3, false, false));
            // (without a size, its place says nothing)
            let far = twice((1 << 21) + number(&image[16 * SECTOR + 80..]));
            assert_eq!(with(2, &far), (4, true, false), "{options}");
            assert_eq!(with(2, &[far, [0; 8]].concat()), (4, false, false));
            // (other files can be inside of a large one)
            let mut large = with_room(image.clone(), 200);
            large[entry + 2..][..8].copy_from_slice(&twice(1));
            large[entry + 10..][..8].copy_from_slice(&twice(u32::MAX << 11));
            assert_eq!(list(&large), (4, false, false), "{options}");
            // (and one can be a copy of a folder, such as an image in an image)
            let mut copy = image.clone();
            let place = number(&image[entry + 2..]) as usize * SECTOR;
            copy.copy_within(top_of(&image)..top_of(&image) + SECTOR, place);
            copy[entry + 10..][..8].copy_from_slice(&twice(2048));
            assert_eq!(list(&copy), (4, false, false), "{options}");
            // (without the serial number of a file, as older programs do it)
            let mut older = image.clone();
            for at in 0..older.len() - 44 {
                if older[at..].starts_with(b"PX\x2c\x01") {
                    older[at + 2] = 36;
                    older[at + 36..][..8].copy_from_slice(b"PD\x08\x01\0\0\0\0");
                }
            }
            assert_eq!(list(&older), (4, false, false), "{options}");
            // The next entry is hidden in this one.
            if options.starts_with('!') {
                let len = image[entry];
                assert!(with(0, &[len + image[entry + usize::from(len)]]).2);
            }
            // Now it is a folder that is in itself, or one that isn't there.
            for place in [twice((entry / SECTOR) as u32), far] {
                let folder = [&place[..], &twice(2048), &[0; 7], &[2]].concat();
                let (files, _, is_damaged) = with(2, &folder);
                assert_eq!((files, is_damaged), (3, false));
            }
            // Something else can be in front of what is in a folder.
            let sub = match options {
                "!rockridge" => &b"\x06\0s\0u\0b"[..],
                _ => b"\x03SUB",
            };
            let name = image.windows(sub.len()).rposition(|name| name == sub);
            let entry = name.unwrap() - 32;
            let mut no_folder = image.clone();
            no_folder[entry + 25] = 0;
            assert!(list(&no_folder).2, "{options}");
            // (what is in a file can look a bit like a folder)
            let mut alike = no_folder;
            alike[number(&image[entry + 2..]) as usize * SECTOR + 25] = 0;
            assert!(!list(&alike).2, "{options}");
            // Even an empty folder has a size.
            let mut empty = image.clone();
            empty[entry + 10..][..8].fill(0);
            assert!(list(&empty).2, "{options}");
            let mut behind = image.clone();
            behind[entry + 1] = 1;
            let start = twice(number(&image[entry + 2..]) - 1);
            behind[entry + 2..][..8].copy_from_slice(&start);
            assert_eq!(list(&behind), (4, false, false));
            // The place and the size are there twice, and the second one tells if a bit is wrong.
            for at in [2, 6, 10, 14] {
                for bit in 0..32 {
                    let at = entry + at + bit / 8;
                    let mut damaged = image.clone();
                    damaged[at] ^= 1 << (bit % 8);
                    assert!(list(&damaged).2, "{options}, {at}");
                }
            }
            // (some programs always leave out the second one)
            let mut once = image.clone();
            for entry in entries_of(&image) {
                once[entry.start + 6..][..4].fill(0);
                once[entry.start + 14..][..4].fill(0);
            }
            assert_ne!(once, image);
            assert_eq!(list(&once), (4, false, false), "{options}");
            // Something else is where the top folder should be, and most numbers in that are different, too.
            let mut other = image.clone();
            let joliet = image.windows(6).position(|mark| mark == b"\x02CD001");
            let start = match options {
                "!rockridge" => joliet.unwrap(),
                _ => 16 * SECTOR,
            };
            let end = (image.len() / SECTOR) as u32;
            other[start + 158..][..8].copy_from_slice(&twice(end));
            other.extend((0..SECTOR).map(|n| 64 + (n % 64) as u8));
            assert!(list(&other).2, "{options}");
            let kind = disc_image(&file(&image)).unwrap().unwrap();
            let e = iso_files(&file(&image), kind, &AtomicBool::new(true)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Interrupted);
        }
        let only_udf = with_marks(vec![0; 40 * SECTOR], UDF);
        assert_eq!(list(&only_udf), (0, false, false));

        // The files that came out: a, b, c and none.
        assert_eq!(files_in(&d.join("src"), 9, &no).unwrap(), (4, false));
        assert_eq!(files_in(&d.join("src"), 2, &no).unwrap(), (2, false));
        let e = files_in(&d, 9, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Interrupted);
        fs::remove_dir_all(&d).unwrap();
    }

    /// A file of more than 4 GB is in several parts, with an entry for each. If one says so by mistake, bsdtar puts the next
    /// file behind it.
    #[test]
    fn the_parts_of_a_large_file_on_a_disc_have_the_same_name() {
        let (d, no) = (tmpdir("iso-parts"), AtomicBool::new(false));
        fs::create_dir(d.join("src")).unwrap();
        for name in ["1", "2", "3"] {
            fs::write(d.join("src").join(name), name).unwrap();
        }
        for (options, name) in [
            ("!rockridge,!joliet", &b"\x042.;1"[..]),
            ("rockridge=strict", b"\x042.;1"),
            ("!rockridge", b"\x02\x002"),
        ] {
            let Some(image) = image_of(&d, options) else {
                break;
            };
            let at = image.windows(name.len()).rposition(|bytes| bytes == name);
            let second = at.unwrap() - 32;
            let first = second - usize::from(image[second]);
            let third = second + usize::from(image[second]);
            let digit = 32 + name.iter().position(|byte| *byte == b'2').unwrap();
            for (parts, is_same, want) in [
                (&[first][..], false, (2, true)),
                (&[first], true, (2, false)),
                (&[first, second], true, (1, true)),
                (&[third], false, (2, true)),
            ] {
                let mut image = image.clone();
                for part in parts {
                    image[part + 25] |= 0x80;
                }
                if is_same {
                    image[second + digit] = b'1';
                }
                fs::write(d.join("image"), image).unwrap();
                let file = File::open(d.join("image")).unwrap();
                let kind = disc_image(&file).unwrap().unwrap();
                let listed = iso_files(&file, kind, &no).unwrap();
                assert_eq!(
                    (listed.files, listed.is_damaged),
                    want,
                    "{options}, {parts:?}"
                );
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Not all programs do what ISO 9660 says, but other ones can read what they have made.
    #[test]
    fn a_disc_image_by_an_odd_program_is_whole() {
        let (d, no) = (tmpdir("iso-odd"), AtomicBool::new(false));
        fs::create_dir(d.join("src")).unwrap();
        let [first, last] =
            ["BEGIN", "END"].map(|word| format!("-----{word} PGP SIGNATURE-----\n"));
        for (name, size) in [("a", 481), ("b", 2048)] {
            let middle = "a".repeat(size - first.len() - last.len());
            let text = [&first, &middle, &last].map(String::as_str).concat();
            fs::write(d.join("src").join(name), text).unwrap();
        }
        // (files that are empty say nothing about the second numbers, however many there are)
        for n in 10..22 {
            fs::write(d.join(format!("src/e{n}")), "").unwrap();
        }
        for (options, first) in [
            ("!rockridge,!joliet", &b"\x04A.;1"[..]),
            ("!rockridge", b"\x02\0a"),
            ("rockridge=strict", b"\x04A.;1"),
        ] {
            let Some(image) = image_of(&d, options) else {
                break;
            };
            let list = |image: &[u8]| {
                fs::write(d.join("image"), image).unwrap();
                let file = File::open(d.join("image")).unwrap();
                let kind = disc_image(&file).unwrap().unwrap();
                let listed = iso_files(&file, kind, &no).unwrap();
                (listed.files, listed.is_damaged)
            };
            // One leaves out the second one of the numbers that should be there twice, in one or both places.
            for places in [&[6, 14][..], &[6], &[14]] {
                let mut once = image.clone();
                for entry in entries_of(&image) {
                    for place in places {
                        once[entry.start + place..][..4].fill(0);
                    }
                }
                assert_eq!(list(&once), (14, false), "{options}, {places:?}");
            }
            // openSUSE's signatures have been put in the place of larger files.
            let entry_of = |file: &[u8]| {
                let name = image.windows(file.len()).rposition(|name| name == file);
                name.unwrap() - 32
            };
            let entry = entry_of(first);
            let with_sizes_at = |entry: usize, size: u32, other: u32| {
                let mut image = image.clone();
                image[entry + 10..][..4].copy_from_slice(&size.to_le_bytes());
                image[entry + 14..][..4].copy_from_slice(&other.to_be_bytes());
                list(&image)
            };
            let with_sizes = |size, other| with_sizes_at(entry, size, other);
            assert_eq!(with_sizes(481, 2048), (14, false), "{options}");
            assert_eq!(with_sizes(481, 8192), (14, false), "{options}");
            // (not all sectors of what was there, or nothing was)
            for other in [2047, 993, 480, 0] {
                assert_eq!(with_sizes(481, other), (14, true), "{options}, {other}");
            }
            // One wrong bit is no new size, also if a whole signature is before it.
            let second = first.iter().map(|byte| match byte {
                b'A' | b'a' => byte + 1,
                byte => *byte,
            });
            let second = entry_of(&second.collect::<Vec<_>>());
            for (other, is_damaged) in [(10240, true), (14336, false)] {
                let listed = with_sizes_at(second, 2048, other);
                assert_eq!(listed, (14, is_damaged), "{options}, {other}");
            }
            // (not all of it, more than it, and more than a sector)
            for size in [30, 480, 482, 4096] {
                assert_eq!(with_sizes(size, 2048), (14, true), "{options}, {size}");
            }
            // (another text, and other files)
            for (at, byte) in [(0, b'_'), (481 - 27, b'_'), (480, b' ')] {
                let mut other = image.clone();
                let start = number(&image[entry + 2..]) as usize * SECTOR;
                other[start + at] = byte;
                other[entry + 14..][..4].copy_from_slice(&2048_u32.to_be_bytes());
                assert_eq!(list(&other), (14, true), "{options}, {at}");
            }
            // Nero hides a file behind the name of the second entry. Anywhere else, or with another name, it isn't Nero's.
            let top = entry / SECTOR * SECTOR;
            let second = top + usize::from(image[top]);
            for (name, place, is_damaged) in [
                (&b"!!MSFFC5.NRI;1\0"[..], second, false),
                (
                    b"\0!\0!\0M\0S\0F\0F\0C\x005\0.\0N\0R\0I\0;\x001\0",
                    second,
                    false,
                ),
                (b"!!MSFGC5.NRI;1\0", second, true),
                (b"!!MSFFC5.NRI;1\0", entry, true),
            ] {
                // (Rock Ridge has other things there)
                if !options.starts_with('!') {
                    break;
                }
                let mut nero = image.clone();
                let (hidden, more) = (place + usize::from(image[place]), 33 + name.len());
                nero.copy_within(hidden..top + SECTOR - more, hidden + more);
                nero.copy_within(hidden + more..hidden + more + 33, hidden);
                nero[hidden + 33..][..name.len()].copy_from_slice(name);
                nero[place] += more as u8;
                // (the last byte only makes the length even)
                nero[hidden + 32] = name.len() as u8 - 1;
                assert_eq!(
                    list(&nero),
                    (14, is_damaged),
                    "{options}, {}, {place}",
                    name.escape_ascii()
                );
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// 7-Zip can't read the UDF of a PlayStation 2. Then ISO 9660 is enough if it has all of the files.
    #[test]
    fn a_disc_with_udf_that_cannot_be_read_is_extracted_from_iso_9660() {
        let (d, no) = (tmpdir("disc-udf"), AtomicBool::new(false));
        let (out, a) = (d.join("out"), d.join("a.iso"));
        fs::create_dir(&out).unwrap();
        fs::create_dir(d.join("src")).unwrap();
        for (new, options) in [
            (&["a", "b"][..], "!rockridge,!joliet"),
            (&["c"], "!rockridge"),
            (&["d"], "!rockridge"),
            // (only a note)
            (&[], "!rockridge"),
        ] {
            for name in new {
                fs::write(d.join("src").join(name), "text").unwrap();
            }
            if new.is_empty() {
                for name in ["a", "b", "c"] {
                    fs::remove_file(d.join("src").join(name)).unwrap();
                }
            }
            let files = fs::read_dir(d.join("src")).unwrap().count();
            let Some(mut image) = image_of(&d, options) else {
                break;
            };
            image = with_marks(image, UDF);
            image[16 * SECTOR + 8..][..12].copy_from_slice(b"PLAYSTATION ");
            image.resize(image.len().max(300 * SECTOR), 0);
            // UDF starts here, and says where it has what it is about, and how many files.
            let udf = image.len();
            // (and behind that, what each file and the folder is)
            let last = udf + (7 + files) * SECTOR;
            image.resize(last + SECTOR, 0);
            let place = |n: usize| ((udf / SECTOR + n) as u32).to_le_bytes();
            let mut set =
                |at: usize, bytes: &[u8]| image[at..][..bytes.len()].copy_from_slice(bytes);
            set(256 * SECTOR, &[0; SECTOR]);
            set(256 * SECTOR, &anchor([0, 1]));
            set(
                256 * SECTOR + 16,
                &[&(4 * 2048_u32).to_le_bytes()[..], &place(0)].concat(),
            );
            set(udf, &[1, 0]);
            set(udf + SECTOR, &[6, 0]);
            set(
                udf + SECTOR + 432,
                &[&4096_u32.to_le_bytes()[..], &place(4)].concat(),
            );
            set(udf + 2 * SECTOR, &[8, 0]);
            set(udf + 3 * SECTOR, &[6, 0]);
            let count = udf + 4 * SECTOR;
            set(count, &[9, 0]);
            // (it was changed: only the last one counts)
            set(count + SECTOR, &[9, 0]);
            let count = count + SECTOR;
            set(count + 72, &[1]);
            set(count + 120, &[files as u8]);
            for n in 0..=files {
                let at = udf + (7 + n) * SECTOR;
                set(at, &tag(261, [n as u8, 0]));
                set(at + 27, &[if n == 0 { 4 } else { 5 }]);
            }
            let seven = program(
                &d,
                "7z",
                "case \"$*\" in *-tudf*) echo x > part; exit 2;; esac; exit 1",
            );
            let tools = Tools {
                sevenz: seven,
                ..only("bsdtar")
            };
            // (what the first sector of UDF says of itself)
            let sum = image[256 * SECTOR + 4];
            for (more, partitions, system, wrong, (kind, is), is_right) in [
                (0, 1, b'P', 0, (261, 5), true),
                (0, 1, b'P', 0, (266, 5), true),
                // (one is a link in UDF, or nothing says what it is)
                (0, 1, b'P', 0, (261, 12), false),
                (0, 1, b'P', 0, (266, 12), false),
                (0, 1, b'P', 0, (261, 4), false),
                (0, 1, b'P', 0, (260, 5), false),
                // (on others, that has never been seen)
                (0, 1, b'L', 0, (261, 5), false),
                (1, 1, b'P', 0, (261, 5), false),
                (0, 2, b'P', 0, (261, 5), false),
                (0, u32::MAX, b'P', 0, (261, 5), false),
                (0, 1, b'P', 1, (261, 5), false),
            ] {
                image[last..][..16].copy_from_slice(&tag(kind, [9, 0]));
                image[last + 27] = is;
                image[256 * SECTOR + 4] = sum.wrapping_add(wrong);
                image[16 * SECTOR + 8] = system;
                image[count + 72..][..4].copy_from_slice(&partitions.to_le_bytes());
                image[count + 120] = files as u8 + more;
                fs::write(&a, &image).unwrap();
                assert_eq!(
                    disc_image(&File::open(&a).unwrap()).unwrap(),
                    Some(Image::Udf)
                );
                let done = extract_with(&tools, &a, &out, &no);
                assert_eq!(
                    done.is_ok(),
                    is_right,
                    "{new:?}, {more}, {partitions}, {system}, {wrong}, {kind}, {is}: {done:?}"
                );
                if let Ok(done) = done {
                    assert_eq!(files_in(&done, 9, &no).unwrap().0, files);
                    fs::remove_dir_all(done).unwrap();
                }
                assert!(names(&out).is_empty());
            }
            image[256 * SECTOR + 4] = sum;
            // If 7-Zip can read it, but not all files come out, UDF says so, too.
            image[count + 72..][..4].copy_from_slice(&1_u32.to_le_bytes());
            let two = Tools {
                sevenz: program(&d, "7z", "echo x > x; echo y > y"),
                ..Default::default()
            };
            for in_udf in [2, 3] {
                image[count + 120] = in_udf;
                fs::write(&a, &image).unwrap();
                let all = in_udf.max(files as u8);
                match extract_with(&two, &a, &out, &no) {
                    Ok(done) => {
                        assert_eq!(all, 2);
                        fs::remove_dir_all(done).unwrap();
                    }
                    Err(e) => {
                        let fewer = format!("only 2 of its {all} files came out");
                        assert!(all > 2 && e.ends_with(&fewer), "{e}");
                    }
                }
                assert!(names(&out).is_empty());
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A folder with many files is in several sectors. The first entry of each can be damaged as well.
    #[test]
    fn an_entry_that_is_skipped_in_a_large_folder_of_a_disc_is_noticed() {
        let (d, no) = (tmpdir("iso-large"), AtomicBool::new(false));
        for (more, options) in [
            ("", "!rockridge,!joliet,iso-level=2"),
            ("", "!rockridge"),
            ("", "rockridge=strict"),
            // (nothing is in this one, so it can be anywhere)
            ("empty", "!rockridge"),
        ] {
            let _ = fs::remove_dir_all(d.join("src"));
            fs::create_dir(d.join("src")).unwrap();
            for n in 0..40 {
                let text = if more.is_empty() { "text" } else { "" };
                fs::write(d.join("src").join(format!("{n:015}")), text).unwrap();
            }
            let Some(mut image) = image_of(&d, options) else {
                break;
            };
            for entry in entries_of(&image) {
                if number(&image[entry.start + 10..]) == 0 {
                    image[entry.start + 2..][..8].fill(0);
                }
            }
            let file = File::create_new(d.join("image")).unwrap();
            file.write_all_at(&image, 0).unwrap();
            let file = File::open(d.join("image")).unwrap();
            let change = File::options().write(true).open(d.join("image")).unwrap();
            let kind = disc_image(&file).unwrap().unwrap();
            let list = || iso_files(&file, kind, &no).unwrap();
            let whole = list();
            assert!(whole.files == 40 && !whole.is_damaged, "{options}");
            let list_at = match options {
                "!rockridge" => image.windows(6).position(|mark| mark == b"\x02CD001"),
                _ => Some(16 * SECTOR),
            };
            // (the only folder in the top folder comes behind that one itself and the one it is in)
            let mut entry = number(&image[list_at.unwrap() + 158..]) as usize * SECTOR;
            entry += usize::from(image[entry]);
            entry += usize::from(image[entry]);
            let (start, size) = (number(&image[entry + 2..]), number(&image[entry + 10..]));
            let (start, size) = (start as usize, size as usize);
            assert!(size > SECTOR, "{options}");
            let (mut skipped, mut firsts) = (0, 0);
            for n in start..start + size / SECTOR {
                let mut at = n * SECTOR;
                while at < (n + 1) * SECTOR && image[at] > 0 {
                    // (the first two are folders)
                    let is_file = image[at + 25] & 2 == 0;
                    if is_file {
                        change.write_all_at(&[0], at as u64).unwrap();
                        assert!(list().is_damaged, "{options}, {at}");
                        change.write_all_at(&image[at..=at], at as u64).unwrap();
                        firsts += usize::from(at == n * SECTOR);
                        skipped += 1;
                    }
                    at += usize::from(image[at]);
                }
            }
            assert!(skipped == 40 && firsts > 0, "{options}");
            // The only one in the last sector.
            let last = start * SECTOR + size - SECTOR;
            let one = usize::from(image[last]);
            change
                .write_all_at(&vec![0; SECTOR - one], (last + one) as u64)
                .unwrap();
            assert!(!list().is_damaged, "{options}");
            change.write_all_at(&[0], last as u64).unwrap();
            assert!(list().is_damaged, "{options}");
            // (nothing is left of what was there)
            change.write_all_at(&[0; SECTOR], last as u64).unwrap();
            assert!(list().is_damaged, "{options}");
            // The folder is somewhere else, with one more sector that is empty. In Joliet, that can be.
            let mut longer = image.clone();
            longer.extend_from_within(start * SECTOR..start * SECTOR + size);
            longer.resize(longer.len() + SECTOR, 0);
            for entry in [entry, image.len()] {
                let place = [image.len() / SECTOR, size + SECTOR].map(|n| twice(n as u32));
                longer[entry + 2..][..16].copy_from_slice(&place.concat());
            }
            change.write_all_at(&longer, 0).unwrap();
            assert_eq!(list().files, 40, "{options}");
            assert_eq!(list().is_damaged, options != "!rockridge", "{options}");
            // (but not if the other list is damaged, even if that has as many files)
            let other = entries_of(&image).into_iter().find(|entry| {
                let start = number(&image[16 * SECTOR + 158..]) as usize;
                entry.start / SECTOR > start && image[entry.start + 25] & 2 == 0
            });
            let at = other.unwrap().start + 10;
            change.write_all_at(&[image[at] ^ 1], at as u64).unwrap();
            assert!(list().is_damaged && list().files == 40, "{options}");
            fs::remove_file(d.join("image")).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar and 7-Zip don't mention it: files would be missing, or a link be an empty file.
    #[test]
    fn one_wrong_bit_in_the_list_of_a_disc_image_is_noticed() {
        let (d, no) = (tmpdir("iso-bit"), AtomicBool::new(false));
        fs::create_dir_all(d.join("src/sub")).unwrap();
        fs::create_dir(d.join("src/nero")).unwrap();
        // (the last one is called like the file that Nero hides)
        let names = [
            "a",
            "a longer name",
            "sub/b",
            "sub/c",
            "nero/!!MSFFC5.NRI;1",
        ];
        for name in names {
            fs::write(d.join("src").join(name), name).unwrap();
        }
        std::os::unix::fs::symlink("a longer name", d.join("src/link")).unwrap();
        for options in ["!rockridge,!joliet", "!rockridge", "rockridge=strict"] {
            let Some(image) = image_of(&d, options) else {
                break;
            };
            // Each place of a byte that is checked, and up to which value more makes no difference there: only zeros are behind
            // the last entry.
            let (mut places, mut marks, mut kinds) = (vec![], vec![], vec![]);
            let mut links = vec![];
            let joliet = image.windows(6).position(|mark| mark == b"\x02CD001");
            // (where the list is that is read, and the one of ISO 9660, which says that there are links)
            let read = joliet.filter(|_| options == "!rockridge");
            places.extend((158..174).map(|at| (read.unwrap_or(16 * SECTOR) + at, 0)));
            places.extend((80..88).chain(158..166).map(|at| (16 * SECTOR + at, 0)));
            let joliet = joliet.map_or(usize::MAX, |at| number(&image[at + 158..]) as usize);
            for entry in entries_of(&image) {
                // (the names of Windows come last, and only one list is read)
                if (entry.start / SECTOR >= joliet) != (options == "!rockridge") {
                    continue;
                }
                let (start, end) = (entry.start, entry.end);
                places.push((start, if image[end] == 0 { 255 } else { 0 }));
                places.extend((2..18).map(|byte| (start + byte, 0)));
                // (is it a folder, and is there more of it?)
                kinds.extend((image[start + 32] > 1).then_some(start + 25));
                let mut fields = fields_of(&image[entry]);
                while let Some(len @ 4..) = fields.get(2) {
                    let start = end - fields.len();
                    let field = fields.split_off(..usize::from(*len)).unwrap();
                    // (a mark can also become another one that exists)
                    marks.extend([start, start + 1]);
                    links.extend(field.starts_with(b"SL").then_some(start + 4));
                    // (a wrong length can also hide only the next field, such as a name)
                    let checked = match &field[..2] {
                        b"SP" => 0..6,
                        b"PX" => 2..field.len(),
                        b"CE" => 2..28,
                        b"SL" => 0..4,
                        b"RR" => 2..4,
                        b"NM" | b"TF" => 3..4,
                        _ => 0..0,
                    };
                    places.extend(checked.map(|byte| (start + byte, 0)));
                }
            }
            let path = d.join("bytes");
            fs::write(&path, &image).unwrap();
            let mut both = fs::OpenOptions::new();
            let file = both.read(true).write(true).open(&path).unwrap();
            let list = || match disc_image(&file).unwrap() {
                Some(Image::OddLinks) => None,
                kind => Some(iso_files(&file, kind.unwrap(), &no).unwrap()),
            };
            let whole = list().unwrap();
            // (without Rock Ridge, the link is left out)
            assert!(!whole.is_damaged && whole.files >= 4, "{options}");
            assert!(places.len() > 100, "{options}");
            let marks = marks.into_iter().map(|at| (at, 0, 5..8));
            let kinds = kinds
                .into_iter()
                .flat_map(|at| [(at, 0, 1..2), (at, 0, 7..8)]);
            let places = places.into_iter().map(|(at, up_to)| (at, up_to, 0..8));
            assert_eq!(links.len(), usize::from(options == "rockridge=strict"));
            let links = links.into_iter().map(|at| (at, 0, 1..8));
            for (at, up_to, bits) in places.chain(marks).chain(kinds).chain(links) {
                for bit in bits {
                    let byte = image[at] ^ 1 << bit;
                    file.write_all_at(&[byte], at as u64).unwrap();
                    let is_same = image[at] < byte && byte <= up_to;
                    let is_noticed = list().is_none_or(|list| list.is_damaged);
                    let entry = &image[at.saturating_sub(8)..at + 8];
                    assert!(
                        is_noticed || is_same,
                        "{options}: bit {bit} at {at}: {}",
                        entry.escape_ascii()
                    );
                }
                file.write_all_at(&image[at..=at], at as u64).unwrap();
            }
            if options == "rockridge=strict" {
                // One wrong length can hide all that says that this is a link: the permissions, and where it leads.
                let mut image = image.clone();
                let name = b"NM\x09\x01\0link";
                let at = image.windows(name.len()).position(|field| field == name);
                image[at.unwrap() + 2] ^= 64;
                fs::write(&path, &image).unwrap();
                assert!(list().unwrap().is_damaged);
            }
            // All links would be missing without the beginning of Rock Ridge, too.
            if options == "rockridge=strict" {
                let start = top_of(&image) + 34;
                // (the permissions are shorter in older versions of it)
                for (len, size) in (2..=LINKS.len()).flat_map(|len| [(len, 44), (len, 36)]) {
                    let mut image = image.clone();
                    for at in start..start + SECTOR - 34 {
                        if image[at..].starts_with(b"PX\x2c\x01") {
                            image[at + 2] = size;
                        }
                    }
                    image[start..][..len].fill(0);
                    fs::write(&path, &image).unwrap();
                    assert!(list().is_none_or(|list| list.is_damaged), "{len}, {size}");
                }
            }
            // And the place of a file can be gone, or the beginning of its entry.
            for entry in entries_of(&image) {
                let is_read = (entry.start / SECTOR >= joliet) == (options == "!rockridge");
                if !is_read || number(&image[entry.start + 10..]) == 0 {
                    continue;
                }
                for zeros in [2..10, 0..1, 0..3, 0..34] {
                    let mut image = image.clone();
                    image[entry.start..][zeros.clone()].fill(0);
                    fs::write(&path, &image).unwrap();
                    let is_noticed = list().is_none_or(|list| list.is_damaged);
                    assert!(is_noticed, "{options}: {entry:?}, {zeros:?}");
                }
            }
            // And without the sector that says where the files are.
            for (marks, at) in [&[], UDF]
                .iter()
                .flat_map(|m| (0..6).map(move |at| (m, at)))
            {
                let mut image = with_marks(image.clone(), marks);
                image[16 * SECTOR + at] ^= 1;
                fs::write(&path, &image).unwrap();
                assert!(list().unwrap().is_damaged, "{options}: {marks:?}, {at}");
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar doesn't read UDF, and 7-Zip makes empty files of links in many images. Neither of them says so.
    #[test]
    fn a_disc_image_is_extracted_with_all_files_and_links() {
        let (d, no) = (tmpdir("disc"), AtomicBool::new(false));
        let (src, out) = (d.join("src"), d.join("out"));
        for dir in [&src, &out] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(src.join("a.txt"), "text").unwrap();
        fs::write(src.join("empty"), "").unwrap();
        let no_links = ["rockridge=strict", "!rockridge"].map(|options| image_of(&d, options));
        std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
        let options = ["rockridge=strict,!joliet", "rockridge=strict"];
        let links = options.map(|options| image_of(&d, options));
        let ([Some(unix), Some(windows)], [Some(simple), Some(linked)]) = (no_links, links) else {
            return;
        };
        let udf = |image: &[u8]| with_marks(image.to_vec(), UDF);

        // What 7-Zip extracts here are other files, so it can be told who did it.
        let sevenz = "echo \"$*\" >> \"$d/asked\"; mkdir src\n\
            for file in $(cat \"$d/files\"); do echo > src/$file; done";
        let bsdtar = only("bsdtar").bsdtar;
        let sevenz = program(&d, "7z", sevenz);
        let tools = |has_bsdtar: bool, has_7z: bool| Tools {
            bsdtar: bsdtar.clone().filter(|_| has_bsdtar),
            sevenz: sevenz.clone().filter(|_| has_7z),
            ..Default::default()
        };
        // The names of the files, or the error. And what 7-Zip was asked for.
        let extract = |tools: &Tools, name: &str| {
            let _ = fs::remove_file(d.join("asked"));
            let got = extract_with(tools, &d.join(name), &out, &no).map(|got| {
                if let Ok(link) = fs::read_link(got.join("link")) {
                    assert_eq!(link, Path::new("a.txt"));
                }
                let names = names(&got).join(" ");
                fs::remove_dir_all(got).unwrap();
                names
            });
            assert!(names(&out).is_empty());
            let asked = fs::read_to_string(d.join("asked")).unwrap_or_default();
            (got.unwrap_or_else(|e| e), asked)
        };
        let install = |name: &str, what: &str| {
            format!("No program to extract “{name}” was found (install {what})")
        };
        let (all, plain) = ("a.txt empty link", "a.txt empty");
        fs::write(d.join("files"), "7z two").unwrap();
        // (whatever it is called, and also in pieces)
        for end in ["iso", "zip", "tar.gz", "iso.001", "zip.001"] {
            let name = format!("a.{end}");
            let (bsdtar_missing, sevenz_missing) =
                (install(&name, "bsdtar/libarchive"), install(&name, "7-Zip"));
            let odd = format!("“{name}” can have links that bsdtar and 7-Zip don't find");
            let only_udf = with_marks(vec![0; 40 * 2048], UDF);
            for (what, image, option, both, only_bsdtar, only_7z) in [
                ("Joliet", &windows, "-tiso", plain, plain, "7z two"),
                ("Rock Ridge", &simple, "", all, all, &*bsdtar_missing),
                ("both", &linked, "", all, all, &*bsdtar_missing),
                ("CD-XA", &with_xa(simple.clone()), "", &*odd, &*odd, &*odd),
                (
                    "only UDF",
                    &only_udf,
                    "-tudf",
                    "7z two",
                    &*sevenz_missing,
                    "7z two",
                ),
                (
                    "UDF",
                    &udf(&windows),
                    "-tudf",
                    "7z two",
                    &*sevenz_missing,
                    "7z two",
                ),
                (
                    "UDF and links",
                    &udf(&linked),
                    "",
                    all,
                    all,
                    &*bsdtar_missing,
                ),
            ] {
                if let Some(end) = end.strip_suffix(".001") {
                    // (or the first one ends right before the top folder)
                    let at = match end {
                        "zip" => top_of(image).max(20 * SECTOR),
                        _ => image.len() / 2,
                    };
                    let (first, second) = image.split_at(at);
                    fs::write(d.join(&name), first).unwrap();
                    fs::write(d.join(format!("a.{end}.002")), second).unwrap();
                } else {
                    fs::write(d.join(&name), image).unwrap();
                }
                for (has_bsdtar, has_7z, want) in [
                    (true, true, both),
                    (true, false, only_bsdtar),
                    (false, true, only_7z),
                ] {
                    let what = format!("{what}, {end}, {has_bsdtar}, {has_7z}");
                    let (got, asked) = extract(&tools(has_bsdtar, has_7z), &name);
                    assert_eq!(got, want, "{what}");
                    let is_right = asked.starts_with(&format!("x {option} "));
                    assert_eq!(is_right, want == "7z two", "{what}: {asked}");
                }
            }
        }

        // A large file is without its end in ISO 9660. (What is behind it only counts for that.)
        let large = |image: &[u8]| with_room(udf(image), 0);
        fs::write(d.join("links.iso"), large(&linked)).unwrap();
        // (its size isn't the same as the second time that it is there)
        let mut damaged = large(&linked);
        damaged[16 * SECTOR + 84] ^= 1;
        fs::write(d.join("damaged.iso"), damaged).unwrap();
        fs::write(d.join("none.iso"), large(&unix)).unwrap();
        fs::write(d.join("windows.iso"), udf(&windows)).unwrap();
        fs::write(d.join("only.iso"), with_marks(vec![0; 40 * 2048], UDF)).unwrap();
        let why = "bsdtar can't read all files in it, and 7-Zip no links";
        let no_way = |name| format!("“{name}” could not be extracted: {why}");
        let less =
            |name| format!("“{name}” could not be extracted: only 1 of its 2 files came out");
        for (files, none, windows, only) in [
            (
                "7z two three",
                "7z three two",
                "7z three two",
                "7z three two",
            ),
            ("7z two", "7z two", "7z two", "7z two"),
            ("7z", &*less("none.iso"), &*less("windows.iso"), "7z"),
        ] {
            fs::write(d.join("files"), files).unwrap();
            for (name, want, asks) in [
                ("links.iso", &*no_way("links.iso"), false),
                ("damaged.iso", "“damaged.iso” is damaged", false),
                ("none.iso", none, true),
                ("windows.iso", windows, true),
                ("only.iso", only, true),
            ] {
                let (got, asked) = extract(&tools(true, true), name);
                assert_eq!(got, want, "{files}, {name}");
                assert_eq!(asked.starts_with("x -tudf "), asks, "{name}: {asked}");
            }
        }
        // Without UDF, nothing knows how large it is.
        let why = "it doesn't have the size of a file of more than 4 GB";
        let no_size = format!("“size.iso” could not be extracted: {why}");
        for image in [&unix, &windows, &simple, &linked] {
            // (4000: what somebody has replaced with xorriso)
            for (more, is_right) in [(0, false), (-1, true), (4000, true)] {
                fs::write(d.join("size.iso"), with_room(image.clone(), more)).unwrap();
                let (got, _) = extract(&tools(true, true), "size.iso");
                assert_eq!(got == no_size, !is_right, "{got}");
                assert!(!is_right || got.starts_with("a.txt empty"), "{got}");
            }
        }
        // 7-Zip gets an empty folder, or doesn't run. (Here, the folder isn't found at its name.)
        let moves = format!(
            "'{}' \"$@\" && p=$(pwd -P) && mv \"$p\" \"$d/moved\" && mkdir \"$p\"",
            tools(true, false).bsdtar.unwrap().display()
        );
        let moving = Tools {
            bsdtar: program(&d, "bsdtar", &moves),
            ..tools(false, true)
        };
        let _ = fs::remove_file(d.join("asked"));
        let e = extract_with(&moving, &d.join("none.iso"), &out, &no).unwrap_err();
        assert!(
            e.ends_with("what bsdtar has extracted can't be deleted"),
            "{e}"
        );
        assert!(!d.join("asked").exists());
        for name in names(&out) {
            fs::remove_dir(out.join(name)).unwrap();
        }
        // It can be canceled while Filespace looks at the lists of files.
        let e = extract_with(
            &tools(true, true),
            &d.join("none.iso"),
            &out,
            &AtomicBool::new(true),
        );
        assert_eq!(e, Err(CANCELED.into()));
        for (name, want) in [
            ("links.iso", no_way("links.iso")),
            ("none.iso", install("none.iso", "7-Zip")),
        ] {
            assert_eq!(extract(&tools(true, false), name).0, want);
            let (got, _) = extract(&tools(false, true), name);
            assert_eq!(got, install(name, "bsdtar/libarchive"));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// bsdtar gives two files the same name if the only difference is how their "ä" is written, and also ends with 0.
    #[test]
    fn a_disc_image_that_comes_out_with_fewer_files_is_an_error() {
        let (d, no) = (tmpdir("disc-fewer"), AtomicBool::new(false));
        let (src, out) = (d.join("src"), d.join("out"));
        for dir in [&src, &out] {
            fs::create_dir(dir).unwrap();
        }
        let names_of_two = ["\u{e4}.txt", "a\u{308}.txt"];
        for name in names_of_two {
            fs::write(src.join(name), name).unwrap();
        }
        let Some(image) = image_of(&d, "!rockridge") else {
            return;
        };
        fs::write(d.join("a.iso"), image).unwrap();
        let mut both = names_of_two.map(str::to_owned);
        both.sort();
        for tools in [only("bsdtar"), only("7z"), available_tools().clone()] {
            if !tools.can_extract(&d.join("a.iso")) {
                continue;
            }
            match extract_with(&tools, &d.join("a.iso"), &out, &no) {
                Ok(got) => {
                    let mut names = names(&got);
                    names.sort();
                    assert_eq!(names, both);
                    fs::remove_dir_all(got).unwrap();
                }
                Err(e) => {
                    assert!(e.ends_with("only 1 of its 2 files came out"), "{e}");
                    assert!(tools.sevenz.is_none(), "{e}");
                }
            }
            assert!(names(&out).is_empty());
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Rock Ridge moves folders that are too deep for ISO 9660, and leaves an entry that looks like a file.
    #[test]
    fn a_disc_image_with_deep_folders_has_all_files() {
        let (d, no) = (tmpdir("disc-deep"), AtomicBool::new(false));
        let out = d.join("out");
        // (with a long name, what says so is somewhere else in the image)
        for name in ["sub", &"long".repeat(50)] {
            let _ = fs::remove_dir_all(d.join("src"));
            let deep = d.join("src").join([name; 12].join("/"));
            fs::create_dir_all(&deep).unwrap();
            fs::create_dir(&out).unwrap();
            fs::write(deep.join("file"), "text").unwrap();
            fs::write(d.join("src/top"), "text").unwrap();
            let Some(image) = image_of(&d, "rockridge=strict,!joliet") else {
                return;
            };
            fs::write(d.join("a.iso"), image).unwrap();
            let file = File::open(d.join("a.iso")).unwrap();
            let listed = iso_files(&file, Image::Links, &no).unwrap();
            assert_eq!((listed.files, listed.is_damaged), (2, false));
            let got = extract_with(&only("bsdtar"), &d.join("a.iso"), &out, &no).unwrap();
            assert_eq!(files_in(&got, 9, &no).unwrap().0, 2);
            fs::remove_dir_all(&out).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Large discs for the PlayStation 2 have a second list where the first one says that the disc ends. Its places start there, too.
    #[test]
    fn a_disc_with_two_layers_is_an_error() {
        let (d, no) = (tmpdir("disc-layers"), AtomicBool::new(false));
        let (out, archive) = (d.join("out"), d.join("a.iso"));
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(d.join("src/file"), "text").unwrap();
        for options in ["!rockridge,!joliet", "!rockridge", "rockridge=strict"] {
            let Some(mut image) = image_of(&d, options) else {
                break;
            };
            let end = number(&image[16 * SECTOR + 80..]) as usize * SECTOR;
            let second = image[16 * SECTOR..].to_vec();
            image.resize(end + SECTOR, 0);
            fs::write(&archive, &image).unwrap();
            extract_with(&only("bsdtar"), &archive, &out, &no).unwrap();
            fs::remove_dir_all(&out).unwrap();
            fs::create_dir(&out).unwrap();
            image.truncate(end);
            image.extend(second);
            fs::write(&archive, &image).unwrap();
            let e = extract_with(&only("bsdtar"), &archive, &out, &no).unwrap_err();
            assert!(e.contains("the disc has two layers"), "{options}: {e}");
            assert!(names(&out).is_empty(), "{options}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// The image has a note in ISO 9660, and all files in UDF, as those of Windows have. It was made with
    /// `genisoimage -udf -V X -hide notes.txt -hide sub -hide empty`, and what no program needs of it is zeros.
    #[test]
    fn seven_zip_extracts_the_files_of_windows() {
        let (d, no) = (tmpdir("windows"), AtomicBool::new(false));
        let packed = &include_bytes!("archive/windows.iso.gz")[..];
        let mut image = Vec::new();
        let mut packed = flate2::read::GzDecoder::new(packed);
        packed.read_to_end(&mut image).unwrap();
        // (by itself, 7-Zip reads ISO 9660 if it is called .zip)
        for name in ["a.iso", "a.zip"] {
            let (archive, out) = (d.join(name), d.join(format!("{name}-out")));
            fs::write(&archive, &image).unwrap();
            fs::create_dir(&out).unwrap();
            let e = extract_with(&only("bsdtar"), &archive, &out, &no).unwrap_err();
            assert!(e.ends_with("was found (install 7-Zip)"), "{e}");
            if available_tools().sevenz.is_none() {
                continue;
            }
            let got = extract_with(&only("7z"), &archive, &out, &no).unwrap();
            assert_eq!(got, out.join("a"));
            assert_eq!(names(&got), ["empty", "notes.txt", "readme.txt", "sub"]);
            for (file, text) in [
                ("empty", ""),
                ("notes.txt", "some notes"),
                ("readme.txt", "needs UDF"),
                ("sub/b.txt", "one two three"),
            ] {
                assert_eq!(fs::read_to_string(got.join(file)).unwrap(), text);
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// An empty part is one that couldn't be downloaded, for example. Not every program misses what
    /// was in it.
    #[test]
    fn an_empty_part_is_noticed() {
        let d = tmpdir("empty-part");
        fs::write(d.join("a.iso.001"), "x").unwrap();
        fs::write(d.join("a.iso.002"), "").unwrap();
        let parts = ["a.iso.001".into(), "a.iso.002".into()];
        let from = File::open(&d).unwrap();
        let whole = Whole::joined(&from, &parts, &d, &AtomicBool::new(false));
        assert_eq!(whole.err().as_deref(), Some("“a.iso.002” is empty"));
        assert_eq!(names(&d), ["a.iso.001", "a.iso.002"], "nothing left behind");
        fs::remove_dir_all(&d).unwrap();
    }

    /// Someone else could put a pipe in the place of an archive: opening it would wait forever.
    #[test]
    fn a_pipe_is_not_waited_for() {
        let d = tmpdir("pipe");
        let made = Command::new("mkfifo").arg(d.join("a.txt.gz")).status();
        assert!(made.unwrap().success());
        let plan = Plan::new(Path::new("cat"), &[]).stdin(&d.join("a.txt.gz"));
        let e = run_tool(&plan, &AtomicBool::new(false));
        assert!(matches!(e, Err(ToolErr::Failed(_))));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn mixed_parents_rejected() {
        let root = tmpdir("mixed");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("x"), "").unwrap();
        fs::write(root.join("a/y"), "").unwrap();
        let err = compress(
            &[root.join("x"), root.join("a/y")],
            &root.join("o.zip"),
            ArchiveFormat::Zip,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("same folder"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn single_file_decompression() {
        let Some(gzip) = available_tools().gzip.clone() else {
            return;
        };
        let root = tmpdir("gz");
        fs::write(root.join("notes.txt"), "hello").unwrap();
        assert!(
            Command::new(gzip)
                .arg(root.join("notes.txt"))
                .status()
                .unwrap()
                .success()
        );
        let x = extract(&root.join("notes.txt.gz"), &root, &AtomicBool::new(false)).unwrap();
        assert_eq!(x, root.join("notes.txt"));
        assert_eq!(fs::read_to_string(&x).unwrap(), "hello");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn broken_and_canceled_leave_nothing() {
        let root = tmpdir("broken");
        fs::write(root.join("bad.zip"), "this is not a zip file").unwrap();
        let tools = available_tools();
        if tools.can_extract(Path::new("x.zip")) {
            assert!(extract(&root.join("bad.zip"), &root, &AtomicBool::new(false)).is_err());
        }
        assert_eq!(
            extract(&root.join("bad.zip"), &root, &AtomicBool::new(true)).unwrap_err(),
            CANCELED
        );
        assert_eq!(names(&root), ["bad.zip"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cancel_kills_running_tool() {
        let Some(sleep) = find_in_path("sleep") else {
            return;
        };
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            c2.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let r = run_tool(&Plan::new(&sleep, &[s("30")]), &cancel);
        assert_eq!(r.unwrap_err(), ToolErr::Canceled);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn fallback_only_for_unreadable_formats() {
        let u = |tool: &str, text: &str| {
            only_unsupported(tool, &text.lines().collect::<Vec<_>>(), false)
        };
        assert!(u(
            "bsdtar",
            "bsdtar: Error opening archive: Unrecognized archive format"
        ));
        // member-level errors are final, whatever the member is called
        assert!(!u(
            "bsdtar",
            "a.txt: Unsupported ZIP compression method (120: ??)\nbsdtar: Error exit delayed from previous errors"
        ));
        assert!(!u(
            "bsdtar",
            "../unsupported.txt: Path contains '..'\nbsdtar: Error exit delayed from previous errors"
        ));
        assert!(!u(
            "bsdtar",
            "../x: Unrecognized archive format\nbsdtar: Error exit delayed from previous errors"
        ));
        assert!(!only_unsupported(
            "bsdtar",
            &["bsdtar: Error opening archive: Unrecognized archive format"],
            true
        ));
        assert!(u(
            "7z",
            "ERROR: x.7z\nx.7z\nOpen ERROR: Cannot open the file as [7z] archive\nERRORS:\nIs not archive"
        ));
        assert!(!u("7z", "ERROR: Data Error : Is not archive"));
        assert!(!u("unrar", "ERROR: Bad archive x.rar"));
    }

    /// A minimal ustar member (regular file).
    fn tar_member(name: &str, data: &[u8]) -> Vec<u8> {
        tar_entry(name, "0", 0o644, data)
    }

    fn tar_folder(name: &str, mode: u32) -> Vec<u8> {
        tar_entry(name, "5", mode, b"")
    }

    fn tar_entry(name: &str, kind: &str, mode: u32, data: &[u8]) -> Vec<u8> {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        let mut put = |off: usize, v: &str| h[off..off + v.len()].copy_from_slice(v.as_bytes());
        put(100, &format!("{mode:07o}\0"));
        put(108, "0001750\0");
        put(116, "0001750\0");
        put(124, &format!("{:011o}\0", data.len()));
        put(136, &format!("{:011o}\0", 1_700_000_000u64));
        put(148, "        ");
        put(156, kind);
        put(257, "ustar\0");
        put(263, "00");
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let mut v = h.to_vec();
        v.extend_from_slice(data);
        v.resize(v.len().div_ceil(512) * 512, 0);
        v
    }

    #[test]
    fn traversal_is_contained() {
        let mut sets = tool_sets();
        let all = available_tools();
        sets.push((
            "gnu-tar".into(),
            Tools {
                tar: all.tar.clone(),
                ..Default::default()
            },
        ));
        for (label, tools) in sets {
            if tools.can_extract(Path::new("x.tar")) {
                traversal(&label, &tools);
            }
        }
    }

    fn traversal(label: &str, tools: &Tools) {
        let root = tmpdir("evil");
        let dest = root.join("a/b");
        fs::create_dir_all(&dest).unwrap();
        let abs_target = root.join("abs-evil.txt");
        let mut tar = Vec::new();
        tar.extend(tar_member("ok.txt", b"ok"));
        tar.extend(tar_member("../evil.txt", b"evil"));
        tar.extend(tar_member("../../evil2.txt", b"evil"));
        tar.extend(tar_member(&abs_target.to_string_lossy(), b"evil"));
        tar.extend([0u8; 1024]);
        fs::write(root.join("evil.tar"), &tar).unwrap();

        let r = extract_with(
            tools,
            &root.join("evil.tar"),
            &dest,
            &AtomicBool::new(false),
        );
        eprintln!("[{label}] evil.tar → {r:?}");
        // bsdtar refuses the unsafe members; that is final, no weaker tool gets to try
        if tools.bsdtar.is_some() {
            assert!(
                r.as_ref().is_err_and(|e| e.starts_with("bsdtar")),
                "[{label}] {r:?}"
            );
        }
        assert!(!root.join("a/evil.txt").exists());
        assert!(!root.join("evil2.txt").exists());
        assert!(!abs_target.exists());
        assert_eq!(names(&root), ["a", "evil.tar"]);
        assert_eq!(names(&root.join("a")), ["b"]);
        if let Ok(p) = r {
            assert!(p.starts_with(&dest), "[{label}] {}", p.display());
        }
        assert!(names(&dest).iter().all(|n| !n.contains(".filespace-")));
        fs::remove_dir_all(&root).unwrap();
    }
}
