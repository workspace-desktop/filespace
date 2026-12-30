//! Tracker modules (MOD, XM, S3M, IT and their relatives) through libopenmpt.
//!
//! libopenmpt is loaded at runtime, like libmpv, so machines without it keep every other
//! preview. A [`Stream`] renders a module as raw PCM on demand and remembers which order, row
//! and channel levels belong to each stretch of that PCM. A player that reports how far into
//! the stream it is playing therefore gets the pattern position that is audible right now,
//! whatever tempo changes and pattern jumps the song contains.

use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 48_000;
/// One frame of interleaved stereo `f32`.
pub const FRAME_BYTES: u64 = 8;
pub const BYTES_PER_SECOND: u64 = SAMPLE_RATE as u64 * FRAME_BYTES;
/// Largest module file read into memory.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
/// Width of one formatted pattern cell: note, instrument, volume and effect.
pub const CELL_CHARS: usize = 13;

/// Rendered per step, so a position mark is at most this far from the audio it describes.
const CHUNK_FRAMES: usize = 480;
/// Marks kept behind the read position (ten per 100 ms): enough for any player buffer.
const MAX_MARKS: usize = 6000;
const MAX_CACHED_PATTERNS: usize = 6;
/// Pattern cells formatted before the stream lock is released for the player.
const FORMAT_CELLS_PER_LOCK: usize = 512;
const MAX_NAME_CHARS: usize = 120;
const MAX_NAMES: usize = 4000;
const MAX_MESSAGE_CHARS: usize = 16 * 1024;
/// Orders that get a start time, so that clicking one can seek to it.
const MAX_TIMED_ORDERS: usize = 2048;

const EXTENSIONS: &[&str] = &[
    "mod", "xm", "s3m", "it", "mptm", "stm", "mtm", "669", "okt", "ult", "ptm", "psm", "mdl",
    "mo3", "mt2", "gdm", "j2b", "dsm", "digi", "dtm", "wow", "nst", "m15", "stk", "med", "mmd0",
    "mmd1", "mmd2", "mmd3", "far", "amf", "ams", "dbm", "imf", "umx", "plm", "stp", "dmf", "sfx",
];
/// Amiga archives name files `mod.title` rather than `title.mod`.
const PREFIXES: &[&str] = &["mod", "med", "okt", "xm", "s3m", "it"];

/// Does the file name follow a tracker-module naming convention?
pub fn is_module_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if extension.is_some_and(|e| EXTENSIONS.contains(&e.as_str())) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    PREFIXES.iter().any(|prefix| {
        lower
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|rest| !rest.is_empty())
    })
}

/// Is this a module that can be played? Checks the name and then the file header, so
/// `go.mod` stays text and a camcorder `.mod` stays video. Reads at most 2 KiB.
pub fn is_module_file(path: &Path) -> bool {
    if !is_module_name(path) {
        return false;
    }
    let Ok(file) = crate::fs::launch::open_regular_file(path) else {
        return false;
    };
    has_header(&file)
}

pub(crate) fn has_header(file: &std::fs::File) -> bool {
    use std::os::unix::fs::FileExt;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut head = [0; 2048];
    let head = &mut head[..size.min(2048) as usize];
    if file.read_exact_at(head, 0).is_err() {
        return false;
    }
    match api() {
        Ok(api) => api.probe_header(head, size),
        Err(_) => known_signature(head),
    }
}

/// Signatures of the common formats, for machines without libopenmpt (mpv may still play
/// these through FFmpeg).
fn known_signature(head: &[u8]) -> bool {
    if head.starts_with(b"Extended Module: ") || head.starts_with(b"IMPM") {
        return true;
    }
    if head.get(44..48) == Some(b"SCRM") {
        return true;
    }
    let Some(tag) = head.get(1080..1084) else {
        return false;
    };
    let digit = |b: u8| b.is_ascii_digit();
    matches!(
        tag,
        b"M.K." | b"M!K!" | b"M&K!" | b"N.T." | b"FLT4" | b"FLT8" | b"CD81" | b"OKTA" | b"OCTA"
    ) || (digit(tag[0]) && &tag[1..] == b"CHN")
        || (digit(tag[0]) && digit(tag[1]) && matches!(&tag[2..], b"CH" | b"CN"))
}

// ---------------------------------------------------------------- libopenmpt C ABI

type LogFn = Option<unsafe extern "C" fn(*const c_char, *mut c_void)>;
type ErrFn = Option<unsafe extern "C" fn(c_int, *mut c_void) -> c_int>;
type Raw = *mut c_void;

/// `openmpt_module_ext_interface_interactive`: the field order is part of the C ABI.
#[repr(C)]
#[derive(Clone, Copy)]
struct Interactive {
    set_current_speed: unsafe extern "C" fn(Raw, i32) -> c_int,
    set_current_tempo: unsafe extern "C" fn(Raw, i32) -> c_int,
    set_tempo_factor: unsafe extern "C" fn(Raw, f64) -> c_int,
    get_tempo_factor: unsafe extern "C" fn(Raw) -> f64,
    set_pitch_factor: unsafe extern "C" fn(Raw, f64) -> c_int,
    get_pitch_factor: unsafe extern "C" fn(Raw) -> f64,
    set_global_volume: unsafe extern "C" fn(Raw, f64) -> c_int,
    get_global_volume: unsafe extern "C" fn(Raw) -> f64,
    set_channel_volume: unsafe extern "C" fn(Raw, i32, f64) -> c_int,
    get_channel_volume: unsafe extern "C" fn(Raw, i32) -> f64,
    set_channel_mute_status: unsafe extern "C" fn(Raw, i32, c_int) -> c_int,
    get_channel_mute_status: unsafe extern "C" fn(Raw, i32) -> c_int,
    set_instrument_mute_status: unsafe extern "C" fn(Raw, i32, c_int) -> c_int,
    get_instrument_mute_status: unsafe extern "C" fn(Raw, i32) -> c_int,
    play_note: unsafe extern "C" fn(Raw, i32, i32, f64, f64) -> i32,
    stop_note: unsafe extern "C" fn(Raw, i32) -> c_int,
}

struct Api {
    log_silent: unsafe extern "C" fn(*const c_char, *mut c_void),
    free_string: unsafe extern "C" fn(*const c_char),
    #[allow(clippy::type_complexity)]
    probe: unsafe extern "C" fn(
        u64,
        *const c_void,
        usize,
        u64,
        LogFn,
        Raw,
        ErrFn,
        Raw,
        *mut c_int,
        *mut *const c_char,
    ) -> c_int,
    #[allow(clippy::type_complexity)]
    create: unsafe extern "C" fn(
        *const c_void,
        usize,
        LogFn,
        Raw,
        ErrFn,
        Raw,
        *mut c_int,
        *mut *const c_char,
        *const c_void,
    ) -> Raw,
    destroy: unsafe extern "C" fn(Raw),
    get_module: unsafe extern "C" fn(Raw) -> Raw,
    get_interface: unsafe extern "C" fn(Raw, *const c_char, *mut c_void, usize) -> c_int,
    duration: unsafe extern "C" fn(Raw) -> f64,
    set_seconds: unsafe extern "C" fn(Raw, f64) -> f64,
    set_order_row: unsafe extern "C" fn(Raw, i32, i32) -> f64,
    read: unsafe extern "C" fn(Raw, i32, usize, *mut f32) -> usize,
    metadata: unsafe extern "C" fn(Raw, *const c_char) -> *const c_char,
    speed: unsafe extern "C" fn(Raw) -> i32,
    /// Since libopenmpt 0.7; older versions only have the whole-number tempo.
    tempo: Option<unsafe extern "C" fn(Raw) -> f64>,
    tempo_whole: unsafe extern "C" fn(Raw) -> i32,
    order: unsafe extern "C" fn(Raw) -> i32,
    pattern: unsafe extern "C" fn(Raw) -> i32,
    row: unsafe extern "C" fn(Raw) -> i32,
    vu: unsafe extern "C" fn(Raw, i32) -> f32,
    channels: unsafe extern "C" fn(Raw) -> i32,
    orders: unsafe extern "C" fn(Raw) -> i32,
    patterns: unsafe extern "C" fn(Raw) -> i32,
    instruments: unsafe extern "C" fn(Raw) -> i32,
    samples: unsafe extern "C" fn(Raw) -> i32,
    instrument_name: unsafe extern "C" fn(Raw, i32) -> *const c_char,
    sample_name: unsafe extern "C" fn(Raw, i32) -> *const c_char,
    order_pattern: unsafe extern "C" fn(Raw, i32) -> i32,
    pattern_rows: unsafe extern "C" fn(Raw, i32) -> i32,
    /// Since libopenmpt 0.8; without it every fourth row counts as a beat.
    rows_per_beat: Option<unsafe extern "C" fn(Raw, i32) -> i32>,
    command: unsafe extern "C" fn(Raw, i32, i32, i32, c_int) -> u8,
    format: unsafe extern "C" fn(Raw, i32, i32, i32, usize, c_int) -> *const c_char,
    highlight: unsafe extern "C" fn(Raw, i32, i32, i32, usize, c_int) -> *const c_char,
}

/// The library stays loaded for the life of the process: modules on other threads outlive
/// any one caller, and loading it again for each file would repeat its static setup.
fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref().map_err(Clone::clone)
}

/// Why modules have no pattern view on this machine, if libopenmpt cannot be used.
pub fn unavailable() -> Option<String> {
    api().err()
}

/// Is libopenmpt installed? (Tests skip the engine checks without it.)
#[cfg(test)]
pub(crate) fn available() -> bool {
    api().is_ok()
}

impl Api {
    fn load() -> Result<Self, String> {
        // RTLD_LOCAL keeps libopenmpt's symbols private to this handle.
        let library = unsafe {
            libc::dlopen(
                c"libopenmpt.so.0".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if library.is_null() {
            return Err("Install libopenmpt to see tracker patterns in the inspector".into());
        }
        /// Look up a function. `T` must be the function pointer type of that symbol.
        unsafe fn function<T: Copy>(library: *mut c_void, name: &str) -> Result<T, String> {
            assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
            let ptr = unsafe { libc::dlsym(library, name.as_ptr().cast()) };
            if ptr.is_null() {
                return Err(format!(
                    "libopenmpt is missing {}. Update libopenmpt to see tracker patterns",
                    name.trim_end_matches('\0')
                ));
            }
            Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
        }
        macro_rules! symbol {
            // The field types match libopenmpt's C ABI. Everything required here exists
            // since 0.3; newer functions are looked up as optional.
            ($name:literal) => {
                unsafe { function(library, concat!($name, "\0"))? }
            };
        }
        Ok(Self {
            log_silent: symbol!("openmpt_log_func_silent"),
            free_string: symbol!("openmpt_free_string"),
            probe: symbol!("openmpt_probe_file_header"),
            create: symbol!("openmpt_module_ext_create_from_memory"),
            destroy: symbol!("openmpt_module_ext_destroy"),
            get_module: symbol!("openmpt_module_ext_get_module"),
            get_interface: symbol!("openmpt_module_ext_get_interface"),
            duration: symbol!("openmpt_module_get_duration_seconds"),
            set_seconds: symbol!("openmpt_module_set_position_seconds"),
            set_order_row: symbol!("openmpt_module_set_position_order_row"),
            read: symbol!("openmpt_module_read_interleaved_float_stereo"),
            metadata: symbol!("openmpt_module_get_metadata"),
            speed: symbol!("openmpt_module_get_current_speed"),
            tempo: unsafe { function(library, "openmpt_module_get_current_tempo2\0") }.ok(),
            tempo_whole: symbol!("openmpt_module_get_current_tempo"),
            order: symbol!("openmpt_module_get_current_order"),
            pattern: symbol!("openmpt_module_get_current_pattern"),
            row: symbol!("openmpt_module_get_current_row"),
            vu: symbol!("openmpt_module_get_current_channel_vu_mono"),
            channels: symbol!("openmpt_module_get_num_channels"),
            orders: symbol!("openmpt_module_get_num_orders"),
            patterns: symbol!("openmpt_module_get_num_patterns"),
            instruments: symbol!("openmpt_module_get_num_instruments"),
            samples: symbol!("openmpt_module_get_num_samples"),
            instrument_name: symbol!("openmpt_module_get_instrument_name"),
            sample_name: symbol!("openmpt_module_get_sample_name"),
            order_pattern: symbol!("openmpt_module_get_order_pattern"),
            pattern_rows: symbol!("openmpt_module_get_pattern_num_rows"),
            rows_per_beat: unsafe {
                function(library, "openmpt_module_get_pattern_rows_per_beat\0")
            }
            .ok(),
            command: symbol!("openmpt_module_get_pattern_row_channel_command"),
            format: symbol!("openmpt_module_format_pattern_row_channel"),
            highlight: symbol!("openmpt_module_highlight_pattern_row_channel"),
        })
    }

    /// Could libopenmpt open a file that starts with `head`?
    fn probe_header(&self, head: &[u8], file_size: u64) -> bool {
        let result = unsafe {
            (self.probe)(
                3, // modules and containers
                head.as_ptr().cast(),
                head.len(),
                file_size,
                Some(self.log_silent),
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        // 1 = success. "Want more data" (-1) only happens for files cut short.
        result == 1
    }

    /// Copy and free a string that libopenmpt allocated.
    fn take(&self, ptr: *const c_char, max_chars: usize) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let text: String = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .chars()
            .take(max_chars)
            .collect();
        unsafe { (self.free_string)(ptr) };
        text
    }
}

// ---------------------------------------------------------------- module

/// What a pattern cell character is, for colouring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Empty,
    Note,
    Instrument,
    Volume,
    Effect,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Cell {
    /// `"C-5 01 v64 A04"`-style text, always [`CELL_CHARS`] ASCII characters.
    pub text: [u8; CELL_CHARS],
    parts: [u8; CELL_CHARS],
    /// Instrument (or sample) number, 0 when the cell names none.
    pub instrument: u8,
}

impl Cell {
    pub fn part(&self, index: usize) -> Part {
        match self.parts[index] {
            b'n' | b'm' => Part::Note,
            b'i' => Part::Instrument,
            b'u' | b'v' => Part::Volume,
            b'e' | b'f' => Part::Effect,
            _ => Part::Empty,
        }
    }
    pub fn is_empty(&self) -> bool {
        (0..CELL_CHARS).all(|i| self.part(i) == Part::Empty)
    }
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.text).unwrap_or("")
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Pattern {
    pub rows: usize,
    pub channels: usize,
    /// Rows that start a beat are drawn slightly lighter. Never zero.
    pub rows_per_beat: usize,
    cells: Vec<Cell>,
}

impl Pattern {
    pub fn cell(&self, row: usize, channel: usize) -> Option<&Cell> {
        (row < self.rows && channel < self.channels)
            .then(|| self.cells.get(row * self.channels + channel))
            .flatten()
    }
}

/// Facts about a module that do not change while it plays.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Info {
    pub title: String,
    /// Long format name, such as "ProTracker MOD (M.K.)".
    pub format: String,
    /// The program the song was made with, as far as the file tells.
    pub tracker: String,
    pub artist: String,
    pub message: String,
    pub channels: usize,
    /// Pattern played at each position of the order list; `None` for separators.
    pub orders: Vec<Option<u32>>,
    /// Start time of the leading orders in seconds; empty entries were not timed.
    pub order_starts: Vec<Option<f64>>,
    pub patterns: usize,
    pub samples: Vec<String>,
    /// Empty for sample-based formats such as MOD.
    pub instruments: Vec<String>,
    pub duration: f64,
    /// False when no pattern uses the volume column (MOD has none).
    pub volume_column: bool,
}

impl Info {
    /// Where to seek to show a position of the order list: just inside its first row,
    /// because the instant a row starts still belongs to the row before it.
    pub fn order_seek(&self, order: usize) -> Option<f64> {
        Some((*self.order_starts.get(order)?)? + 0.002)
    }

    /// The list that pattern cells number into.
    pub fn voices(&self) -> (&'static str, &[String]) {
        if self.instruments.is_empty() {
            ("Samples", &self.samples)
        } else {
            ("Instruments", &self.instruments)
        }
    }
}

struct Module {
    api: &'static Api,
    ext: Raw,
    raw: Raw,
    interactive: Option<Interactive>,
}

// A module is only touched while its `Stream` lock is held.
unsafe impl Send for Module {}

impl Drop for Module {
    fn drop(&mut self) {
        unsafe { (self.api.destroy)(self.ext) };
    }
}

impl Module {
    fn load(data: &[u8]) -> Result<Self, String> {
        let api = api()?;
        let ext = unsafe {
            (api.create)(
                data.as_ptr().cast(),
                data.len(),
                Some(api.log_silent),
                std::ptr::null_mut(),
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ext.is_null() {
            return Err("Not a tracker module that libopenmpt can read".into());
        }
        let raw = unsafe { (api.get_module)(ext) };
        let mut module = Self {
            api,
            ext,
            raw,
            interactive: None,
        };
        if raw.is_null() {
            return Err("libopenmpt returned no module".into());
        }
        let mut interface = std::mem::MaybeUninit::<Interactive>::uninit();
        let found = unsafe {
            (api.get_interface)(
                ext,
                c"interactive".as_ptr(),
                interface.as_mut_ptr().cast(),
                std::mem::size_of::<Interactive>(),
            )
        };
        if found != 0 {
            module.interactive = Some(unsafe { interface.assume_init() });
        }
        Ok(module)
    }

    fn metadata(&self, key: &CStr, max_chars: usize) -> String {
        self.api.take(
            unsafe { (self.api.metadata)(self.raw, key.as_ptr()) },
            max_chars,
        )
    }

    fn info(&mut self) -> Info {
        let api = self.api;
        let count = |n: i32| n.max(0) as usize;
        let channels = count(unsafe { (api.channels)(self.raw) });
        let patterns = count(unsafe { (api.patterns)(self.raw) });
        let orders: Vec<Option<u32>> = (0..count(unsafe { (api.orders)(self.raw) }))
            .map(|order| {
                let pattern = unsafe { (api.order_pattern)(self.raw, order as i32) };
                (pattern >= 0 && (pattern as usize) < patterns).then_some(pattern as u32)
            })
            .collect();
        let names = |n: i32, get: unsafe extern "C" fn(Raw, i32) -> *const c_char| {
            (0..count(n).min(MAX_NAMES))
                .map(|i| api.take(unsafe { get(self.raw, i as i32) }, MAX_NAME_CHARS))
                .collect::<Vec<_>>()
        };
        let samples = names(unsafe { (api.samples)(self.raw) }, api.sample_name);
        let instruments = names(unsafe { (api.instruments)(self.raw) }, api.instrument_name);

        // The volume column is hidden for songs that never use it. Bounded for huge files.
        let mut volume_column = false;
        let mut budget = 400_000usize;
        'scan: for pattern in 0..patterns {
            let rows = count(unsafe { (api.pattern_rows)(self.raw, pattern as i32) });
            for row in 0..rows {
                for channel in 0..channels {
                    if budget == 0 {
                        volume_column = true;
                        break 'scan;
                    }
                    budget -= 1;
                    let effect = unsafe {
                        (api.command)(self.raw, pattern as i32, row as i32, channel as i32, 2)
                    };
                    if effect != 0 {
                        volume_column = true;
                        break 'scan;
                    }
                }
            }
        }

        // Start times let a click on the order list seek. Each lookup replays the song's
        // timing, so stop when a pathological file makes that slow.
        let started = Instant::now();
        let mut order_starts = Vec::new();
        for (order, pattern) in orders.iter().enumerate().take(MAX_TIMED_ORDERS) {
            if started.elapsed() > Duration::from_millis(150) {
                break;
            }
            order_starts
                .push(pattern.map(|_| unsafe { (api.set_order_row)(self.raw, order as i32, 0) }));
        }
        unsafe { (api.set_seconds)(self.raw, 0.0) };

        let duration = unsafe { (api.duration)(self.raw) };
        Info {
            title: self.metadata(c"title", MAX_NAME_CHARS).trim().to_string(),
            format: self.metadata(c"type_long", MAX_NAME_CHARS),
            tracker: self.metadata(c"tracker", MAX_NAME_CHARS),
            artist: self.metadata(c"artist", MAX_NAME_CHARS).trim().to_string(),
            message: self
                .metadata(c"message_raw", MAX_MESSAGE_CHARS)
                .trim_end()
                .to_string(),
            channels,
            orders,
            order_starts,
            patterns,
            samples,
            instruments,
            duration: if duration.is_finite() {
                duration.clamp(0.0, 24.0 * 3600.0)
            } else {
                0.0
            },
            volume_column,
        }
    }

    /// Rows, channels and rows per beat of a pattern.
    fn pattern_shape(&self, index: u32) -> (usize, usize, usize) {
        let api = self.api;
        let rows = unsafe { (api.pattern_rows)(self.raw, index as i32) }.max(0) as usize;
        let channels = unsafe { (api.channels)(self.raw) }.max(0) as usize;
        let beat = match api.rows_per_beat {
            Some(rows_per_beat) => unsafe { rows_per_beat(self.raw, index as i32) },
            None => 0,
        };
        (rows, channels, if beat > 0 { beat as usize } else { 4 })
    }

    /// Append the formatted cells of some rows of a pattern.
    fn format_rows(
        &self,
        index: u32,
        rows: std::ops::Range<usize>,
        channels: usize,
        cells: &mut Vec<Cell>,
    ) {
        let api = self.api;
        let pattern = index as i32;
        let copy = |ptr: *const c_char, fill: u8| {
            let mut out = [fill; CELL_CHARS];
            if !ptr.is_null() {
                let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
                for (to, from) in out.iter_mut().zip(bytes) {
                    *to = if from.is_ascii_graphic() || *from == b' ' {
                        *from
                    } else {
                        b'?'
                    };
                }
                unsafe { (api.free_string)(ptr) };
            }
            out
        };
        for row in rows {
            let row = row as i32;
            for channel in 0..channels as i32 {
                let text = unsafe { (api.format)(self.raw, pattern, row, channel, CELL_CHARS, 1) };
                let parts =
                    unsafe { (api.highlight)(self.raw, pattern, row, channel, CELL_CHARS, 1) };
                cells.push(Cell {
                    text: copy(text, b' '),
                    parts: copy(parts, b' '),
                    instrument: unsafe { (api.command)(self.raw, pattern, row, channel, 1) },
                });
            }
        }
    }
}

// ---------------------------------------------------------------- stream

/// The song position that belongs to one stretch of the PCM stream.
#[derive(Clone, Debug)]
pub struct Mark {
    /// Stream offset in bytes where this stretch starts.
    pub offset: u64,
    pub order: usize,
    pub pattern: u32,
    pub row: usize,
    /// Ticks per row.
    pub speed: u32,
    /// The song's tempo setting, as trackers show it beside the speed.
    pub bpm: f32,
    /// Level of every channel, 0 to 255.
    pub levels: Arc<[u8]>,
}

struct State {
    module: Module,
    /// Stream offset just after the PCM rendered so far.
    rendered: u64,
    pending: Vec<u8>,
    pending_at: usize,
    scratch: Vec<f32>,
    ended: bool,
    marks: VecDeque<Mark>,
    patterns: VecDeque<(u32, Arc<Pattern>)>,
    muted: Vec<bool>,
}

/// A module as a seekable stream of interleaved stereo `f32` PCM at [`SAMPLE_RATE`].
pub struct Stream {
    info: Arc<Info>,
    size: u64,
    state: Mutex<State>,
}

impl Stream {
    /// Load a module from an open regular file.
    pub fn open(file: &std::fs::File) -> Result<Self, String> {
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if size > MAX_FILE {
            return Err("Module is too large to load".into());
        }
        let mut data = Vec::with_capacity(size as usize);
        file.take(MAX_FILE + 1)
            .read_to_end(&mut data)
            .map_err(|e| e.to_string())?;
        if data.len() as u64 > MAX_FILE {
            return Err("Module is too large to load".into());
        }
        Self::from_bytes(&data)
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        let mut module = Module::load(data)?;
        let info = module.info();
        let frames = (info.duration * SAMPLE_RATE as f64).round() as u64;
        let muted = vec![false; info.channels];
        let stream = Self {
            size: frames * FRAME_BYTES,
            info: Arc::new(info),
            state: Mutex::new(State {
                module,
                rendered: 0,
                pending: Vec::new(),
                pending_at: 0,
                scratch: vec![0.0; CHUNK_FRAMES * 2],
                ended: false,
                marks: VecDeque::new(),
                patterns: VecDeque::new(),
                muted,
            }),
        };
        stream.seek(0);
        Ok(stream)
    }

    pub fn info(&self) -> &Arc<Info> {
        &self.info
    }

    /// Length of the whole song in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fill `out` with PCM from the current position. Returns 0 at the end of the song.
    pub fn read(&self, out: &mut [u8]) -> usize {
        let mut state = self.lock();
        let mut written = 0;
        while written < out.len() {
            if state.pending_at == state.pending.len() && (state.ended || !state.render()) {
                break;
            }
            let from = state.pending_at;
            let n = (out.len() - written).min(state.pending.len() - from);
            out[written..written + n].copy_from_slice(&state.pending[from..from + n]);
            state.pending_at += n;
            written += n;
        }
        written
    }

    /// Continue reading from `offset` bytes into the song. Returns the new offset.
    pub fn seek(&self, offset: u64) -> u64 {
        let mut state = self.lock();
        let api = state.module.api;
        let raw = state.module.raw;
        let frame = offset / FRAME_BYTES;
        let target = frame as f64 / SAMPLE_RATE as f64;
        // libopenmpt seeks to the start of a row. Step back until that row starts at or
        // before the target, then render the rest silently, so the PCM at a given offset
        // does not depend on how the player got there. A row longer than the last step
        // (30 s) is the exception: playback then starts at the row after the target.
        let half_frame = 0.5 / SAMPLE_RATE as f64;
        let mut landed = unsafe { (api.set_seconds)(raw, target) };
        for back in [0.05, 0.25, 1.0, 5.0, 30.0] {
            if landed <= target + half_frame {
                break;
            }
            landed = unsafe { (api.set_seconds)(raw, (target - back).max(0.0)) };
        }
        state.ended = false;
        state.pending.clear();
        state.pending_at = 0;
        state.marks.clear();
        if landed <= target + half_frame {
            let mut skip = ((target - landed) * SAMPLE_RATE as f64).round().max(0.0) as usize;
            while skip > 0 {
                let frames = skip.min(CHUNK_FRAMES);
                let scratch = state.scratch.as_mut_ptr();
                let got = unsafe { (api.read)(raw, SAMPLE_RATE as i32, frames, scratch) };
                if got == 0 {
                    break;
                }
                skip -= got.min(skip);
            }
        }
        state.rendered = frame * FRAME_BYTES;
        // A mark right away, so a paused player shows the new position.
        let mark = state.mark(state.rendered, true);
        state.marks.push_back(mark);
        // Offsets inside a frame: render it and skip the bytes before the offset.
        let inside = (offset % FRAME_BYTES) as usize;
        if inside > 0 && state.render() {
            state.pending_at = inside.min(state.pending.len());
        }
        offset
    }

    /// The position audible at `offset` bytes into the stream.
    pub fn at(&self, offset: u64) -> Option<Mark> {
        let state = self.lock();
        let after = state.marks.partition_point(|mark| mark.offset <= offset);
        state.marks.get(after.saturating_sub(1)).cloned()
    }

    /// The pattern with this index, formatted on first use.
    pub fn pattern(&self, index: u32) -> Option<Arc<Pattern>> {
        if index as usize >= self.info.patterns {
            return None;
        }
        let (rows, channels, rows_per_beat) = {
            let mut state = self.lock();
            if let Some(at) = state.patterns.iter().position(|(i, _)| *i == index) {
                let entry = state.patterns.remove(at)?;
                state.patterns.push_back(entry.clone());
                return Some(entry.1);
            }
            state.module.pattern_shape(index)
        };
        // A slice at a time: the largest patterns take long enough to format that the
        // player reading PCM must get its turn in between.
        let slice = (FORMAT_CELLS_PER_LOCK / channels.max(1)).max(1);
        let mut cells = Vec::with_capacity(rows * channels);
        for start in (0..rows).step_by(slice) {
            let state = self.lock();
            let end = (start + slice).min(rows);
            state
                .module
                .format_rows(index, start..end, channels, &mut cells);
        }
        let pattern = Arc::new(Pattern {
            rows,
            channels,
            rows_per_beat,
            cells,
        });
        let mut state = self.lock();
        state.patterns.push_back((index, pattern.clone()));
        while state.patterns.len() > MAX_CACHED_PATTERNS {
            state.patterns.pop_front();
        }
        Some(pattern)
    }

    /// Silence or restore one channel. Takes effect in audio rendered from now on.
    pub fn set_muted(&self, channel: usize, muted: bool) {
        let mut state = self.lock();
        if channel >= state.muted.len() {
            return;
        }
        if let Some(interactive) = state.module.interactive {
            let ext = state.module.ext;
            unsafe { (interactive.set_channel_mute_status)(ext, channel as i32, muted as c_int) };
            state.muted[channel] = muted;
        }
    }

    pub fn muted(&self) -> Vec<bool> {
        self.lock().muted.clone()
    }

    pub fn can_mute(&self) -> bool {
        self.lock().module.interactive.is_some()
    }
}

impl State {
    /// Render the next chunk into `pending`. False at the end of the song.
    fn render(&mut self) -> bool {
        let api = self.module.api;
        let frames = unsafe {
            (api.read)(
                self.module.raw,
                SAMPLE_RATE as i32,
                CHUNK_FRAMES,
                self.scratch.as_mut_ptr(),
            )
        };
        self.pending.clear();
        self.pending_at = 0;
        if frames == 0 {
            self.ended = true;
            return false;
        }
        for sample in &self.scratch[..frames.min(CHUNK_FRAMES) * 2] {
            self.pending.extend_from_slice(&sample.to_le_bytes());
        }
        let mark = self.mark(self.rendered, false);
        self.rendered += self.pending.len() as u64;
        self.marks.push_back(mark);
        while self.marks.len() > MAX_MARKS {
            self.marks.pop_front();
        }
        true
    }

    fn mark(&self, offset: u64, silent: bool) -> Mark {
        let api = self.module.api;
        let raw = self.module.raw;
        let levels = (0..self.muted.len())
            .map(|channel| {
                if silent {
                    return 0;
                }
                let level = unsafe { (api.vu)(raw, channel as i32) };
                (level.clamp(0.0, 1.0) * 255.0) as u8
            })
            .collect();
        unsafe {
            Mark {
                offset,
                order: (api.order)(raw).max(0) as usize,
                pattern: (api.pattern)(raw).max(0) as u32,
                row: (api.row)(raw).max(0) as usize,
                speed: (api.speed)(raw).max(0) as u32,
                bpm: match api.tempo {
                    Some(tempo) => tempo(raw) as f32,
                    None => (api.tempo_whole)(raw) as f32,
                },
                levels,
            }
        }
    }
}

// ---------------------------------------------------------------- test module

/// A small, valid ProTracker module with generated samples: 4 patterns of 64 rows on
/// `channels` channels, played in the order 0 1 2 2 3. Speed 6 at 125 BPM, so every row
/// lasts 120 ms.
#[cfg(test)]
pub(crate) fn test_module(title: &str, channels: usize) -> Vec<u8> {
    const PERIODS: [u16; 12] = [428, 404, 381, 360, 339, 320, 302, 285, 269, 254, 240, 226];
    let mut out = Vec::new();
    let name = |out: &mut Vec<u8>, text: &str, len: usize| {
        let mut bytes = text.as_bytes().to_vec();
        bytes.resize(len, 0);
        out.extend_from_slice(&bytes);
    };
    name(&mut out, title, 20);
    let sample: Vec<u8> = (0..512u32)
        .map(|i| if i % 64 < 32 { 90 } else { 166 })
        .collect();
    for index in 0..31 {
        let (label, words, volume) = match index {
            0 => ("square", (sample.len() / 2) as u16, 64),
            1 => ("-- test song --", 0, 0),
            _ => ("", 0, 0),
        };
        name(&mut out, label, 22);
        out.extend_from_slice(&words.to_be_bytes());
        out.extend_from_slice(&[0, volume]);
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&if words > 0 { words } else { 1 }.to_be_bytes());
    }
    let orders = [0u8, 1, 2, 2, 3];
    out.push(orders.len() as u8);
    out.push(127);
    let mut table = orders.to_vec();
    table.resize(128, 0);
    out.extend_from_slice(&table);
    match channels {
        4 => out.extend_from_slice(b"M.K."),
        n if n < 10 => out.extend_from_slice(format!("{n}CHN").as_bytes()),
        n => out.extend_from_slice(format!("{n}CH").as_bytes()),
    }
    for pattern in 0..4usize {
        for row in 0..64usize {
            for channel in 0..channels {
                let mut cell = [0u8; 4];
                // channel 0 plays a note every fourth row; channel 1 slides volume on row 2
                if channel == 0 && row % 4 == 0 {
                    let period = PERIODS[(pattern + row / 4) % 12];
                    cell = [(period >> 8) as u8, period as u8, 0x10, 0];
                } else if channel == 1 && row == 2 {
                    cell = [0, 0, 0x0A, 0x04];
                }
                if pattern == 0 && row == 0 && channel == channels - 1 {
                    cell[2] |= 0x0F;
                    cell[3] = 6;
                }
                out.extend_from_slice(&cell);
            }
        }
    }
    out.extend_from_slice(&sample);
    out
}

/// A small FastTracker 2 module: 2 instruments, 8 channels and 2 patterns that use the
/// volume column. Speed 4 at 140 BPM.
#[cfg(test)]
pub(crate) fn test_module_xm(title: &str) -> Vec<u8> {
    let padded = |text: &str, len: usize, fill: u8| {
        let mut bytes = text.as_bytes().to_vec();
        bytes.resize(len, fill);
        bytes
    };
    let (channels, patterns, rows) = (8u16, 2u16, 32u16);
    let mut out = b"Extended Module: ".to_vec();
    out.extend(padded(title, 20, b' '));
    out.push(0x1A);
    out.extend(padded("filespace test", 20, b' '));
    out.extend(0x0104u16.to_le_bytes());
    out.extend(276u32.to_le_bytes());
    let orders = [0u8, 1, 0];
    for value in [orders.len() as u16, 0, channels, patterns, 2, 1, 4, 140] {
        out.extend(value.to_le_bytes());
    }
    out.extend(
        padded("", 256, 0)
            .iter()
            .enumerate()
            .map(|(i, _)| orders.get(i).copied().unwrap_or(0)),
    );
    for pattern in 0..patterns {
        let mut data = Vec::new();
        for row in 0..rows {
            for channel in 0..channels {
                // note, instrument, volume, effect, parameter
                data.extend(match (channel, row % 4) {
                    (0, 0) => [49 + (pattern + row / 4) as u8 % 12, 1, 0x50, 0, 0],
                    (1, 2) => [37, 2, 0x30, 0, 0],
                    (2, 3) => [0, 0, 0, 0x0A, 0x04],
                    _ => [0; 5],
                });
            }
        }
        out.extend(9u32.to_le_bytes());
        out.push(0);
        out.extend(rows.to_le_bytes());
        out.extend((data.len() as u16).to_le_bytes());
        out.extend(data);
    }
    for (index, name) in ["saw lead", "soft bass"].into_iter().enumerate() {
        out.extend(263u32.to_le_bytes());
        out.extend(padded(name, 22, 0));
        out.push(0);
        out.extend(1u16.to_le_bytes());
        out.extend(40u32.to_le_bytes());
        // sample map, envelopes, envelope settings, fade-out and reserved bytes
        out.extend(padded("", 96 + 48 + 48 + 14, 0));
        out.extend(0x400u16.to_le_bytes());
        out.extend(padded("", 22, 0));
        let wave: Vec<i8> = (0..256usize)
            .map(|i| (((i * (index + 1)) % 64) as i32 * 3 - 96) as i8)
            .collect();
        for value in [wave.len() as u32, 0, wave.len() as u32] {
            out.extend(value.to_le_bytes());
        }
        // volume, finetune, looping, panning, relative note, reserved
        out.extend([64, 0, 1, 128, 0, 0]);
        out.extend(padded("wave", 22, 0));
        let mut previous = 0i8;
        for value in wave {
            out.push(value.wrapping_sub(previous) as u8);
            previous = value;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruments_and_the_volume_column() {
        if !available() {
            return;
        }
        let stream = Stream::from_bytes(&test_module_xm("night bus")).unwrap();
        let info = stream.info();
        assert_eq!(info.title, "night bus");
        assert!(info.format.contains("FastTracker"), "{}", info.format);
        assert_eq!(info.tracker, "filespace test");
        assert_eq!((info.channels, info.patterns), (8, 2));
        assert_eq!(info.orders, [Some(0), Some(1), Some(0)]);
        assert!(info.volume_column);
        assert_eq!(info.voices(), ("Instruments", &info.instruments[..]));
        assert_eq!(info.instruments, ["saw lead", "soft bass"]);

        let pattern = stream.pattern(0).unwrap();
        assert_eq!((pattern.rows, pattern.channels), (32, 8));
        let note = pattern.cell(0, 0).unwrap();
        assert_eq!(note.text(), "C-5 01v40 ...");
        assert_eq!(note.part(6), Part::Volume);
        assert_eq!(note.part(8), Part::Volume);
        assert_eq!(pattern.cell(2, 1).unwrap().instrument, 2);
        assert_eq!(&pattern.cell(3, 2).unwrap().text()[10..], "A04");

        // The tempo is the song's setting, not a value scaled by the speed.
        let mut pcm = vec![0u8; BYTES_PER_SECOND as usize / 2];
        stream.read(&mut pcm);
        let mark = stream.at(BYTES_PER_SECOND / 4).unwrap();
        assert_eq!((mark.speed, mark.bpm), (4, 140.0));
        // rows last 2.5 / 140 × 4 seconds
        assert_eq!(mark.row, (0.25 / (2.5 / 140.0 * 4.0)) as usize);
    }

    #[test]
    fn names_follow_tracker_conventions() {
        for name in [
            "song.mod",
            "SONG.XM",
            "a.b.s3m",
            "tune.it",
            "mod.intro",
            "MOD.Title",
        ] {
            assert!(is_module_name(Path::new(name)), "{name}");
        }
        for name in ["song.mp3", "mod", "module", "notes.txt", "it", ".mod"] {
            assert!(!is_module_name(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn signatures_cover_the_common_formats() {
        let module = test_module("sig", 4);
        assert!(known_signature(&module));
        assert!(known_signature(&test_module("sig", 8)));
        assert!(known_signature(&test_module("sig", 16)));
        assert!(known_signature(b"Extended Module: tune"));
        assert!(known_signature(b"IMPM tune"));
        assert!(!known_signature(b"module example.com/tool\n\ngo 1.24\n"));
        assert!(!known_signature(&[0, 0, 1, 0xBA, 0x44]));
    }

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "filespace-tracker-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn text_and_video_named_like_modules_are_not_modules() {
        let go = temp_file("go.mod", b"module example.com/tool\n\ngo 1.24\n");
        assert!(!is_module_file(&go));
        let mut video = vec![0, 0, 1, 0xBA];
        video.resize(4096, 0x44);
        let video = temp_file("clip.mod", &video);
        assert!(!is_module_file(&video));
        let song = temp_file("song.mod", &test_module("song", 4));
        assert!(is_module_file(&song));
        // The MIME type follows: a module is audio, go.mod is text, the rest stays video.
        use crate::fs::launch::mime_of;
        assert_eq!(mime_of(&song), "audio/x-mod");
        assert_eq!(mime_of(&go), "text/plain");
        assert_eq!(mime_of(&video), "video/mpeg");
        let prefixed = temp_file("mod.song", &test_module("song", 4));
        assert_eq!(mime_of(&prefixed), "audio/x-mod");
        let _ = std::fs::remove_dir_all(song.parent().unwrap());
    }

    #[test]
    fn module_facts_and_pattern_text() {
        if !available() {
            return;
        }
        let stream = Stream::from_bytes(&test_module("test song", 4)).unwrap();
        let info = stream.info();
        assert_eq!(info.title, "test song");
        assert!(info.format.contains("ProTracker"), "{}", info.format);
        assert_eq!(info.channels, 4);
        assert_eq!(info.orders, [Some(0), Some(1), Some(2), Some(2), Some(3)]);
        assert_eq!(info.patterns, 4);
        assert!(!info.volume_column);
        assert!(info.instruments.is_empty());
        assert_eq!(info.voices().0, "Samples");
        assert_eq!(info.samples[0], "square");
        assert_eq!(info.samples[1], "-- test song --");
        // 5 orders of 64 rows at 120 ms per row
        assert!((info.duration - 38.4).abs() < 0.2, "{}", info.duration);
        assert_eq!(stream.size() % FRAME_BYTES, 0);
        let starts: Vec<_> = info.order_starts.iter().map(|s| s.unwrap()).collect();
        for (order, start) in starts.iter().enumerate() {
            assert!((start - order as f64 * 7.68).abs() < 0.01, "{starts:?}");
        }

        let pattern = stream.pattern(0).unwrap();
        assert_eq!((pattern.rows, pattern.channels), (64, 4));
        let note = pattern.cell(0, 0).unwrap();
        assert!(!note.is_empty());
        assert_eq!(note.instrument, 1);
        assert_eq!(&note.text()[..6], "C-5 01");
        assert_eq!(note.part(0), Part::Note);
        assert_eq!(note.part(4), Part::Instrument);
        let slide = pattern.cell(2, 1).unwrap();
        assert!(slide.part(0) == Part::Empty && !slide.is_empty());
        assert_eq!(&slide.text()[10..], "A04");
        assert_eq!(slide.part(10), Part::Effect);
        assert!(pattern.cell(1, 0).unwrap().is_empty());
        assert!(pattern.cell(64, 0).is_none());
        assert!(stream.pattern(4).is_none());
    }

    #[test]
    fn marks_follow_the_audio() {
        if !available() {
            return;
        }
        let stream = Stream::from_bytes(&test_module("marks", 4)).unwrap();
        let start = stream.at(0).unwrap();
        assert_eq!((start.order, start.row), (0, 0));

        // Two seconds of audio: rows last 120 ms, so 1.5 s in is row 12.
        let mut pcm = vec![0u8; 2 * BYTES_PER_SECOND as usize];
        assert_eq!(stream.read(&mut pcm), pcm.len());
        assert!(
            pcm.chunks_exact(4)
                .any(|s| f32::from_le_bytes(s.try_into().unwrap()) != 0.0)
        );
        let mark = stream.at(BYTES_PER_SECOND * 3 / 2).unwrap();
        assert_eq!((mark.order, mark.pattern, mark.row), (0, 0, 12));
        assert_eq!(mark.speed, 6);
        assert!((mark.bpm - 125.0).abs() < 1.0);
        assert_eq!(mark.levels.len(), 4);
        assert!(mark.levels[0] > 0, "the playing channel has a level");
        assert_eq!(mark.levels[2], 0, "a silent channel has none");

        // Seeking is exact: the PCM at an offset does not depend on the route to it.
        let offset = BYTES_PER_SECOND; // 1.0 s is inside row 8
        assert_eq!(stream.seek(offset), offset);
        let landed = stream.at(offset).unwrap();
        assert_eq!((landed.order, landed.row), (0, 8));
        let mut after_seek = vec![0u8; 4800];
        stream.read(&mut after_seek);
        stream.seek(0);
        let mut from_start = vec![0u8; offset as usize + 4800];
        stream.read(&mut from_start);
        assert_eq!(after_seek, from_start[offset as usize..]);
    }

    #[test]
    fn orders_are_reachable_and_the_song_ends() {
        if !available() {
            return;
        }
        let stream = Stream::from_bytes(&test_module("orders", 4)).unwrap();
        let info = stream.info().clone();
        for (order, start) in info.order_starts.iter().enumerate() {
            let offset = (start.unwrap() * SAMPLE_RATE as f64).round() as u64 * FRAME_BYTES;
            stream.seek(offset);
            let mark = stream.at(offset).unwrap();
            assert_eq!((mark.order, mark.row), (order, 0));
            assert_eq!(Some(mark.pattern), info.orders[order]);
        }
        // An offset inside a frame still yields aligned data afterwards.
        assert_eq!(stream.seek(8003), 8003);
        let mut bytes = [0u8; 13];
        assert_eq!(stream.read(&mut bytes), 13);

        stream.seek(stream.size().saturating_sub(BYTES_PER_SECOND / 2));
        let mut rest = vec![0u8; 4 * BYTES_PER_SECOND as usize];
        let read = stream.read(&mut rest);
        assert!(read < rest.len(), "the song ends");
        assert_eq!(stream.read(&mut rest), 0);
        // Seeking back makes it playable again.
        stream.seek(0);
        assert_eq!(stream.read(&mut rest), rest.len());
    }

    #[test]
    fn muting_silences_a_channel() {
        if !available() {
            return;
        }
        let stream = Stream::from_bytes(&test_module("mute", 4)).unwrap();
        assert!(stream.can_mute());
        let energy = |stream: &Stream| {
            stream.seek(0);
            let mut pcm = vec![0u8; BYTES_PER_SECOND as usize];
            stream.read(&mut pcm);
            pcm.chunks_exact(4)
                .map(|s| f32::from_le_bytes(s.try_into().unwrap()).abs() as f64)
                .sum::<f64>()
        };
        let loud = energy(&stream);
        assert!(loud > 1.0);
        stream.set_muted(0, true);
        assert_eq!(stream.muted(), [true, false, false, false]);
        assert!(energy(&stream) < loud / 100.0);
        stream.set_muted(0, false);
        stream.set_muted(9, true); // out of range: ignored
        assert!(energy(&stream) > loud / 2.0);
    }

    #[test]
    fn many_channels_and_garbage() {
        if !available() {
            return;
        }
        let wide = Stream::from_bytes(&test_module("wide", 16)).unwrap();
        assert_eq!(wide.info().channels, 16);
        assert_eq!(wide.pattern(3).unwrap().channels, 16);
        // The cache keeps recently used patterns only.
        for index in [0, 1, 2, 3, 0, 1, 2, 3] {
            wide.pattern(index).unwrap();
        }
        assert!(wide.lock().patterns.len() <= MAX_CACHED_PATTERNS);

        assert!(Stream::from_bytes(b"not a module at all").is_err());
        assert!(Stream::from_bytes(&[]).is_err());
        let mut cut = test_module("cut", 4);
        cut.truncate(1500);
        // A file cut short either loads with what is there or is refused; it never panics.
        if let Ok(stream) = Stream::from_bytes(&cut) {
            let mut pcm = vec![0u8; 4096];
            stream.read(&mut pcm);
        }
    }
}
