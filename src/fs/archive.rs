//! Archives through external tools (bsdtar, GNU tar, unzip, zip, 7-Zip, unrar and the
//! single-file decompressors). No archive code lives in-process.
//!
//! * [`extract`] does Nautilus-style "smart" extraction: everything is unpacked into a fresh
//!   hidden temp folder inside the destination, then a single top-level entry is moved out
//!   as-is, while several entries keep the temp folder, renamed after the archive. Names are
//!   made unique ("photos (2)") and nothing existing is ever overwritten.
//! * [`compress`] runs the tool in the sources' common parent with relative names (clean member
//!   paths), writes a temp file and renames it into place on success.
//!
//! Safety: archive paths passed to tools are absolute and file operands follow `--`, so names
//! starting with `-` are never parsed as options. Tools run in their default safe modes: bsdtar
//! without `-P` (refuses `..`, absolute paths and extraction through symlinks), GNU tar (strips
//! leading `/`, skips `..` members), unzip without `-:`. Extraction falls back to the next tool
//! only when a tool is missing or reports that it cannot read the archive's format; any other
//! failure (in particular bsdtar refusing an unsafe member) is final, so a weaker tool never
//! gets to extract what a stricter one refused. 7-Zip, which has the weakest path hardening,
//! is not a zip fallback when bsdtar is installed. Tools run in their own session (no
//! controlling terminal, stdin on /dev/null) so a password prompt fails instead of hanging.
//! Long-running tools are polled and killed (whole process group) when `cancel` is set.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::fs::launch::find_in_path;
use crate::fs::ops::rename_noreplace;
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
            !extract_plans(self, k, Path::new("/a"), Path::new("/t"), Path::new("/t/x")).is_empty()
        })
    }

    /// Is some installed tool able to create `format`?
    pub fn can_compress(&self, format: ArchiveFormat) -> bool {
        !compress_plans(self, format, Path::new("/t"), &[]).is_empty()
    }
}

/// Installed archive tools, detected once per process.
pub fn available_tools() -> &'static Tools {
    static TOOLS: OnceLock<Tools> = OnceLock::new();
    TOOLS.get_or_init(Tools::detect)
}

/// Does the file name look like an archive or a compressed file we can open
/// (zip, tar, tar.gz/tgz, tar.xz/txz, tar.bz2/tbz2, tar.zst, 7z, rar, iso, gz/xz/bz2/zst)?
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
/// the created file or folder. On failure or cancellation nothing is left behind.
pub fn extract(archive: &Path, dest_parent: &Path, cancel: &AtomicBool) -> Result<PathBuf, String> {
    extract_with(available_tools(), archive, dest_parent, cancel)
}

fn extract_with(
    tools: &Tools,
    archive: &Path,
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
    let stem = archive_stem(&archive);
    let tmp = make_temp_dir(&dest_parent)?;
    let single_out = tmp.join(&stem);
    let plans = extract_plans(tools, kind, &archive, &tmp, &single_out);
    if plans.is_empty() {
        let _ = fs::remove_dir(&tmp);
        return Err(format!(
            "No program to extract “{display}” was found (install bsdtar/libarchive or 7-Zip)"
        ));
    }
    let result = run_plans(&plans, cancel, || clear_dir(&tmp), false)
        .and_then(|()| place_extracted(&tmp, &dest_parent, &stem));
    if result.is_err() {
        let _ = remove_tree_force(&tmp);
    }
    result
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
        names.push(n.to_os_string());
    }
    let parent = parent.unwrap();
    let tmp = temp_path(dest_dir, "archive", format.extension());
    let plans = compress_plans(tools, format, &tmp, &names)
        .into_iter()
        .map(|p| p.cwd(&parent))
        .collect::<Vec<_>>();
    if plans.is_empty() {
        return Err(format!(
            "No program to create {} archives was found",
            format.extension()
        ));
    }
    let cleanup = || {
        let _ = fs::remove_file(&tmp);
    };
    // a failed attempt only ever wrote our own temp file: any failure may try the next tool
    if let Err(e) = run_plans(&plans, cancel, cleanup, true) {
        cleanup();
        return Err(e);
    }
    let dest_name = dest_name.to_os_string();
    let placed = place_unique(&tmp, dest_dir, &dest_name, false);
    if placed.is_err() {
        cleanup();
    }
    placed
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

/// Archive kind and the byte length of the matched suffix.
fn kind_of(path: &Path) -> Option<(Kind, usize)> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    SUFFIXES
        .iter()
        .find(|(s, _)| name.len() > s.len() && name.ends_with(s))
        .map(|&(s, k)| (k, s.len()))
}

// ---------------------------------------------------------------------------------------------
// Command plans

/// One way to run a tool.
#[derive(Clone, Debug)]
struct Plan {
    argv: Vec<OsString>,
    cwd: Option<PathBuf>,
    /// Redirect stdout into this (new) file.
    stdout: Option<PathBuf>,
}

impl Plan {
    fn new(prog: &Path, args: &[&OsStr]) -> Plan {
        let mut argv = vec![prog.as_os_str().to_os_string()];
        argv.extend(args.iter().map(|a| a.to_os_string()));
        Plan {
            argv,
            cwd: None,
            stdout: None,
        }
    }
    fn cwd(mut self, d: &Path) -> Plan {
        self.cwd = Some(d.to_path_buf());
        self
    }
    fn stdout(mut self, f: &Path) -> Plan {
        self.stdout = Some(f.to_path_buf());
        self
    }
    fn tool(&self) -> String {
        Path::new(&self.argv[0])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

fn s(x: &str) -> &OsStr {
    OsStr::new(x)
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

/// Candidate commands to extract `a` into the (empty) folder `t`, best first. Single
/// compressed files are decompressed into `single_out`.
fn extract_plans(tools: &Tools, kind: Kind, a: &Path, t: &Path, single_out: &Path) -> Vec<Plan> {
    let a = a.as_os_str();
    let t = t.as_os_str();
    let mut o7 = OsString::from("-o");
    o7.push(t);
    let mut out = Vec::new();
    let bsdtar = |out: &mut Vec<Plan>| {
        if let Some(b) = &tools.bsdtar {
            out.push(Plan::new(b, &[s("-x"), s("-f"), a, s("-C"), t]));
        }
    };
    let sevenz = |out: &mut Vec<Plan>| {
        if let Some(z) = &tools.sevenz {
            out.push(Plan::new(
                z,
                &[s("x"), s("-y"), s("-bd"), s("-bb0"), &o7, s("--"), a],
            ));
        }
    };
    match kind {
        Kind::Tar(c) => {
            bsdtar(&mut out);
            if let Some(tar) = &tools.tar
                && (c == Comp::None || comp_tool(tools, c).is_some())
            {
                out.push(Plan::new(tar, &[s("-x"), s("-f"), a, s("-C"), t]));
            }
        }
        Kind::Zip => {
            bsdtar(&mut out);
            if let Some(u) = &tools.unzip {
                out.push(Plan::new(u, &[s("-qq"), s("-n"), a, s("-d"), t]));
            }
            // 7-Zip's path hardening is the weakest: only when bsdtar can't have looked first
            if tools.bsdtar.is_none() {
                sevenz(&mut out);
            }
        }
        Kind::SevenZ | Kind::Iso => {
            bsdtar(&mut out);
            sevenz(&mut out);
        }
        Kind::Rar => {
            if let Some(u) = &tools.unrar {
                let mut dir = t.to_os_string();
                dir.push("/");
                out.push(Plan::new(
                    u,
                    &[
                        s("x"),
                        s("-idq"),
                        s("-p-"),
                        s("-o-"),
                        s("-y"),
                        s("--"),
                        a,
                        &dir,
                    ],
                ));
            }
            sevenz(&mut out);
            bsdtar(&mut out);
        }
        Kind::Single(c) => {
            if let Some(d) = comp_tool(tools, c) {
                let mut args = vec![s("-d"), s("-c")];
                if c == Comp::Zst {
                    args.push(s("-q"));
                }
                args.extend([s("--"), a]);
                out.push(Plan::new(d, &args).stdout(single_out));
            }
            if c != Comp::Zst {
                sevenz(&mut out);
            }
        }
    }
    out
}

/// Candidate commands to write archive `out` from `names` (relative to the plan's cwd).
fn compress_plans(
    tools: &Tools,
    format: ArchiveFormat,
    out: &Path,
    names: &[OsString],
) -> Vec<Plan> {
    let o = out.as_os_str();
    let with_names = |mut p: Plan| {
        p.argv.push("--".into());
        p.argv.extend(names.iter().cloned());
        p
    };
    let mut v = Vec::new();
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
                v.push(with_names(Plan::new(z, &[s("-r"), s("-y"), s("-q"), o])));
            }
            if let Some(z) = &tools.sevenz {
                v.push(with_names(Plan::new(
                    z,
                    &[s("a"), s("-tzip"), s("-y"), s("-bd"), s("-bb0"), o],
                )));
            }
        }
        ArchiveFormat::SevenZ => {
            if let Some(z) = &tools.sevenz {
                v.push(with_names(Plan::new(
                    z,
                    &[s("a"), s("-t7z"), s("-y"), s("-bd"), s("-bb0"), o],
                )));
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

/// Try `plans` in order until one succeeds; `reset` undoes partial output between attempts.
/// The next plan is tried only after a tool could not run or could not read the format,
/// unless `any_failure` (then after every failure). Returns the final failure's message, or
/// the first one's when every tool merely could not run or read the archive.
fn run_plans(
    plans: &[Plan],
    cancel: &AtomicBool,
    reset: impl Fn(),
    any_failure: bool,
) -> Result<(), String> {
    let mut first_err = None;
    for (i, p) in plans.iter().enumerate() {
        if i > 0 {
            reset();
        }
        match run_tool(p, cancel) {
            Ok(()) => return Ok(()),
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

/// Messages of tools that could not read the archive at all (or an entry's compression
/// method), lowercase. Nothing in them concerns where a member would be written.
const UNSUPPORTED: &[&str] = &[
    "unrecognized archive format",
    "unsupported",
    "cannot open the file as",
    "can not open the file as",
    "is not archive",
    "end-of-central-directory signature not found",
    "cannot find zipfile directory",
];

/// Did the tool fail only because it cannot read the format? Every message line must say so
/// (bsdtar adds a generic final line) and the output must be complete: any other line could
/// be a refused member.
fn only_unsupported(tool: &str, lines: &[&str], truncated: bool) -> bool {
    let unsupported = |l: &str| {
        let l = l.to_ascii_lowercase();
        UNSUPPORTED.iter().any(|u| l.contains(u))
    };
    let noise = |l: &str| {
        l.to_ascii_lowercase()
            .contains("error exit delayed from previous errors")
    };
    if truncated || !lines.iter().any(|l| unsupported(l)) {
        return false;
    }
    // bsdtar refuses unsafe members (its fallbacks would not); the other tools strip unsafe
    // paths instead of refusing and wrap one message over several lines, or are followed
    // only by bsdtar, so one such line is enough for them
    tool != "bsdtar" || lines.iter().all(|l| unsupported(l) || noise(l))
}

/// Run one tool in its own session, polling for exit and killing its process group on cancel.
fn run_tool(plan: &Plan, cancel: &AtomicBool) -> Result<(), ToolErr> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ToolErr::Canceled);
    }
    let tool = plan.tool();
    let mut cmd = Command::new(&plan.argv[0]);
    cmd.args(&plan.argv[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(d) = &plan.cwd {
        cmd.current_dir(d);
    }
    match &plan.stdout {
        Some(f) => {
            let file = File::create_new(f)
                .map_err(|e| ToolErr::Failed(format!("{}: {e}", f.display())))?;
            cmd.stdout(file);
        }
        None => {
            cmd.stdout(Stdio::null());
        }
    }
    // SAFETY: setsid is async-signal-safe; detaching from the controlling terminal makes
    // password prompts on /dev/tty fail instead of blocking, and gives us a process group.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolErr::NotRun(format!("{tool}: {e}")))?;
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut truncated = false;
        if let Some(e) = stderr.as_mut() {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = e.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 16 * 1024 {
                    buf.drain(..buf.len() - 8 * 1024);
                    truncated = true;
                }
            }
        }
        (buf, truncated)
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
    let (err, truncated) = reader.join().unwrap_or_default();
    let code = status.code();
    // unzip and 7-Zip use exit code 1 for non-fatal warnings
    let warning_ok = code == Some(1) && matches!(tool.as_str(), "unzip" | "7z" | "7zz" | "7za");
    if status.success() || warning_ok {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&err);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(3)..].join("; ");
    let tail: String = tail
        .replace(&*plan.argv[0].to_string_lossy(), &tool)
        .chars()
        .take(400)
        .collect();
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

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(dir: &Path, tag: &str, ext: &str) -> PathBuf {
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let p = dir.join(format!(
            ".cockpit-{tag}-{}-{n}-{nanos:08x}{ext}",
            std::process::id()
        ));
        if fs::symlink_metadata(&p).is_err() {
            return p;
        }
    }
}

fn make_temp_dir(parent: &Path) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let p = temp_path(parent, "extract", "");
        match fs::create_dir(&p) {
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

/// Move the extraction result out of `tmp` into `dest_parent`.
fn place_extracted(tmp: &Path, dest_parent: &Path, stem: &str) -> Result<PathBuf, String> {
    let entries: Vec<_> = fs::read_dir(tmp)
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();
    match entries.as_slice() {
        [] => Err("The archive is empty".into()),
        [one] => {
            let is_dir = one.file_type().is_ok_and(|t| t.is_dir());
            let placed = place_unique(&one.path(), dest_parent, &one.file_name(), is_dir)?;
            let _ = fs::remove_dir(tmp);
            Ok(placed)
        }
        _ => place_unique(tmp, dest_parent, OsStr::new(stem), true),
    }
}

/// Rename `from` to `dir/name`, or "name (2)" … if taken (never overwrites).
fn place_unique(from: &Path, dir: &Path, name: &OsStr, is_dir: bool) -> Result<PathBuf, String> {
    for _ in 0..1000 {
        let target = unique_target(dir, name, is_dir);
        match rename_noreplace(from, &target) {
            Ok(()) => return Ok(target),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue, // lost a race; pick again
            Err(e) => return Err(format!("Cannot create “{}”: {e}", target.display())),
        }
    }
    Err("Cannot find a free name".into())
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

/// Remove everything inside `dir` (keeping `dir`).
fn clear_dir(dir: &Path) {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let _ = remove_tree_force(&e.path());
        }
    }
}

/// Remove a file or folder tree without following symlinks, fixing up read-only folders
/// (common in extracted archives) when removal is denied.
fn remove_tree_force(p: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(p)?;
    if !m.is_dir() {
        return fs::remove_file(p);
    }
    fs::remove_dir_all(p).or_else(|_| {
        make_dirs_writable(p);
        fs::remove_dir_all(p)
    })
}

fn make_dirs_writable(p: &Path) {
    let Ok(m) = fs::symlink_metadata(p) else {
        return;
    };
    if m.is_dir() {
        let _ = fs::set_permissions(
            p,
            fs::Permissions::from_mode(m.permissions().mode() | 0o700),
        );
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                make_dirs_writable(&e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn tmpdir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d =
            std::env::temp_dir().join(format!("cockpit-archive-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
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
        );
        assert_eq!(p.iter().map(Plan::tool).collect::<Vec<_>>(), ["bsdtar"]);
        assert!(!t.can_compress(ArchiveFormat::TarGz) || t.bsdtar.is_some());
        let p = compress_plans(
            &t,
            ArchiveFormat::Tar,
            Path::new("/d/o.tar"),
            &["-x".into()],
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
                    .all(|n| !n.starts_with(".cockpit-")),
                "[{label}] {ext}"
            );
            fs::remove_dir_all(&root).unwrap();
        }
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
        assert!(u(
            "bsdtar",
            "a.txt: Unsupported ZIP compression method (120: ??)\nbsdtar: Error exit delayed from previous errors"
        ));
        // a refused member anywhere makes it final
        assert!(!u(
            "bsdtar",
            "../evil.txt: Path contains '..'\nbsdtar: Error exit delayed from previous errors"
        ));
        assert!(!u(
            "bsdtar",
            "a.txt: Unsupported ZIP compression method\n../e: Path contains '..'"
        ));
        assert!(!u(
            "bsdtar",
            "bsdtar: Error exit delayed from previous errors"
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
        assert!(!u("unrar", "ERROR: Bad archive x.rar"));
    }

    /// A minimal ustar member (regular file).
    fn tar_member(name: &str, data: &[u8]) -> Vec<u8> {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        let mut put = |off: usize, v: &str| h[off..off + v.len()].copy_from_slice(v.as_bytes());
        put(100, "0000644\0");
        put(108, "0001750\0");
        put(116, "0001750\0");
        put(124, &format!("{:011o}\0", data.len()));
        put(136, &format!("{:011o}\0", 1_700_000_000u64));
        put(148, "        ");
        put(156, "0");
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
        assert!(names(&dest).iter().all(|n| !n.starts_with(".cockpit-")));
        fs::remove_dir_all(&root).unwrap();
    }
}
