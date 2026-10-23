//! Wire protocol between the GUI and the root helper: one JSON object per line on the
//! helper's stdin (requests) and stdout (responses). The set of messages is closed; the
//! helper refuses anything else.

use crate::fs::dirload::{DirEvent, LoadRequest};
use crate::fs::ops::{ConflictChoice, JobState, JobStatus, OpRequest};
use crate::workspace::TabId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;

pub const VERSION: u32 = 1;
/// Longest request line the helper accepts (a submit with many sources stays far below).
pub const MAX_REQUEST: u64 = 64 << 20;
/// Longest response line the GUI accepts (a huge flattened listing).
pub const MAX_RESPONSE: u64 = 1 << 30;

/// A request and the id that later responses about it refer to. For `Submit`, the id also
/// names the job in `Job`, `Finished`, `Resolve` and `CancelJob`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub id: u64,
    pub req: Request,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    /// List a root tab's folder (also flattened / search listings).
    Load(LoadRequest),
    /// List a folder expanded in Tree or Columns view.
    Children {
        tab: TabId,
        generation: u64,
        #[serde(with = "crate::wire::path")]
        dir: PathBuf,
    },
    /// Stop a running scan of a tab.
    Cancel { tab: TabId },
    /// Watch exactly these folders and report changes.
    Watch {
        #[serde(with = "crate::wire::paths")]
        dirs: Vec<PathBuf>,
    },
    Stats {
        #[serde(with = "crate::wire::path")]
        dir: PathBuf,
    },
    InvalidateStats {
        #[serde(with = "crate::wire::path")]
        dir: PathBuf,
    },
    /// Run a file operation. `owner`: hand everything it places to this uid (and its primary
    /// group): the destination is a folder of the user, not a root location.
    Submit { op: OpRequest, owner: Option<u32> },
    Resolve { job: u64, choice: ConflictChoice, all: bool },
    CancelJob { job: u64 },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Response {
    /// First line after start: the helper runs (with `uid` 0 under pkexec).
    Ready { version: u32, uid: u32 },
    Dir(DirEvent),
    /// Progress snapshot of the job submitted with request id `job`.
    Job { job: u64, status: JobStatus },
    Finished {
        job: u64,
        state: JobState,
        #[serde(with = "crate::wire::paths")]
        touched_dirs: Vec<PathBuf>,
        #[serde(with = "crate::wire::paths")]
        created: Vec<PathBuf>,
    },
    /// The request with this id was not understood or not allowed (0: unparsable).
    Refused { request: u64, reason: String },
}

/// Write one message as a line and flush.
pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(msg).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

/// What reading one line produced.
pub enum Frame<T> {
    Msg(T),
    /// A complete line that is not a valid message (or longer than the limit).
    Bad(String),
    Eof,
}

pub fn read_frame<R: BufRead, T: DeserializeOwned>(r: &mut R, max: u64) -> io::Result<Frame<T>> {
    let mut line = Vec::new();
    let n = r.by_ref().take(max + 1).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(Frame::Eof);
    }
    if line.last() != Some(&b'\n') {
        if n as u64 > max {
            // skip the rest of the oversized line without buffering it
            loop {
                let buf = r.fill_buf()?;
                let (n, end) = buf.iter().position(|&b| b == b'\n').map_or((buf.len(), buf.is_empty()), |i| (i + 1, true));
                r.consume(n);
                if end {
                    return Ok(Frame::Bad("message too long".into()));
                }
            }
        }
        return Ok(Frame::Eof); // truncated by the other side exiting
    }
    Ok(match serde_json::from_slice(&line) {
        Ok(m) => Frame::Msg(m),
        Err(e) => Frame::Bad(format!("malformed message: {e}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DirStats, Entry, Listing, ScanState};
    use std::sync::Arc;

    fn round_trip<T: Serialize + DeserializeOwned>(msg: &T) -> T {
        let mut buf = Vec::new();
        write_frame(&mut buf, msg).unwrap();
        assert_eq!(buf.iter().filter(|&&b| b == b'\n').count(), 1, "one line per message");
        match read_frame(&mut &buf[..], MAX_RESPONSE).unwrap() {
            Frame::Msg(m) => m,
            _ => panic!("not read back"),
        }
    }

    fn json<T: Serialize>(v: &T) -> String {
        serde_json::to_string(v).unwrap()
    }

    #[test]
    fn requests_round_trip() {
        let reqs = vec![
            Request::Load(LoadRequest {
                tab: TabId(3),
                generation: 9,
                path: "/root".into(),
                flatten: true,
                show_hidden: false,
                ignore: vec![".git".into()],
                starred: vec![],
            }),
            Request::Children { tab: TabId(3), generation: 9, dir: "/root/a".into() },
            Request::Cancel { tab: TabId(3) },
            Request::Watch { dirs: vec!["/etc".into(), "/root".into()] },
            Request::Stats { dir: "/var".into() },
            Request::InvalidateStats { dir: "/var".into() },
            Request::Submit {
                op: OpRequest::Rename { items: vec![("/root/a\nb".into(), "c".into())] },
                owner: Some(1000),
            },
            Request::Submit { op: OpRequest::Copy { sources: vec!["/etc/x".into()], dest_dir: "/home/u".into() }, owner: None },
            Request::Resolve { job: 4, choice: ConflictChoice::KeepBoth, all: true },
            Request::CancelJob { job: 4 },
        ];
        for (i, req) in reqs.into_iter().enumerate() {
            let env = Envelope { id: i as u64 + 1, req };
            let back = round_trip(&env);
            assert_eq!(back.id, env.id);
            assert_eq!(json(&back), json(&env));
        }
    }

    #[test]
    fn responses_round_trip() {
        let mut e = Entry::from_path(std::path::Path::new("/")).unwrap();
        e.rel_parent = Some("x".into());
        let listing = Listing { entries: Arc::new(vec![e.clone()]), state: ScanState::Error("Permission denied".into()), error_count: 2, dir: Some(e) };
        let status = JobStatus {
            id: 7,
            title: "Copying".into(),
            state: JobState::AwaitingDecision(crate::fs::ops::Conflict {
                source: "/a".into(),
                dest: "/b".into(),
                source_is_dir: true,
                dest_is_dir: false,
            }),
            total_bytes: 10,
            done_bytes: 5,
            total_items: 2,
            done_items: 1,
            current: "a".into(),
            errors: vec![("/a/x".into(), "Permission denied".into())],
            skipped: vec!["/a/y".into()],
        };
        let resps = vec![
            Response::Ready { version: VERSION, uid: 0 },
            Response::Dir(DirEvent::Listing { tab: TabId(1), generation: 2, path: "/".into(), listing: listing.clone() }),
            Response::Dir(DirEvent::TreeChildren { tab: TabId(1), generation: 2, dir: "/".into(), listing }),
            Response::Dir(DirEvent::Changed("/etc".into())),
            Response::Dir(DirEvent::Stats { dir: "/etc".into(), stats: DirStats { bytes: 1, files: 2, dirs: 3, done: true, errors: 0 } }),
            Response::Job { job: 5, status: status.clone() },
            Response::Finished { job: 5, state: JobState::Failed("x".into()), touched_dirs: vec!["/".into()], created: vec![] },
            Response::Refused { request: 6, reason: "no".into() },
        ];
        for r in resps {
            assert_eq!(json(&round_trip(&r)), json(&r));
        }
        let Response::Job { status: back, .. } = round_trip(&Response::Job { job: 5, status: status.clone() }) else { panic!() };
        assert_eq!(back, status);
    }

    #[test]
    fn unknown_and_oversized_messages_are_bad_frames() {
        let input = b"{\"id\":1,\"req\":{\"Exec\":{\"cmd\":\"sh\"}}}\n{\"id\":2,\"req\":{\"Cancel\":{\"tab\":1}},\"extra\":1}\nnot json\n";
        let mut r = &input[..];
        for _ in 0..3 {
            assert!(matches!(read_frame::<_, Envelope>(&mut r, MAX_REQUEST).unwrap(), Frame::Bad(_)));
        }
        assert!(matches!(read_frame::<_, Envelope>(&mut r, MAX_REQUEST).unwrap(), Frame::Eof));
        let long = format!("{}\n{{\"id\":3,\"req\":{{\"Cancel\":{{\"tab\":1}}}}}}\n", "x".repeat(100));
        let mut r = long.as_bytes();
        assert!(matches!(read_frame::<_, Envelope>(&mut r, 50).unwrap(), Frame::Bad(_)));
        assert!(matches!(read_frame::<_, Envelope>(&mut r, 50).unwrap(), Frame::Msg(Envelope { id: 3, .. })));
        // a tail far beyond the limit is drained in buffer-sized chunks, then reading resumes
        let mut r = io::BufReader::new(io::Read::chain(io::repeat(b'x').take(8 << 20), &b"\n{\"id\":4,\"req\":{\"Cancel\":{\"tab\":1}}}\n"[..]));
        assert!(matches!(read_frame::<_, Envelope>(&mut r, 50).unwrap(), Frame::Bad(_)));
        assert!(matches!(read_frame::<_, Envelope>(&mut r, 50).unwrap(), Frame::Msg(Envelope { id: 4, .. })));
        let mut r = io::BufReader::new(io::repeat(b'x').take(1 << 20));
        assert!(matches!(read_frame::<_, Envelope>(&mut r, 50).unwrap(), Frame::Bad(_)));
    }
}
