//! The root helper (`cockpit --root-helper`): headless, no config, no window, no thumbnailers
//! or launching. It serves listings (`DirService`) and file operations (`OpService`, without
//! trash) to its parent over stdin/stdout and exits when stdin closes.

use super::protocol::{self, Envelope, Frame, Request, Response};
use super::{allowed_owner, primary_gid, valid_path};
use crate::fs::dirload::{DirEvent, DirService};
use crate::fs::ops::{Handover, JobId, JobStatus, OpEvent, OpRequest, OpService};
use crate::model::{DirStats, ScanState};
use crate::workspace::TabId;
use crossbeam_channel::{RecvTimeoutError, unbounded};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Poll interval while work is in flight / while idle.
const TICK_BUSY: Duration = Duration::from_millis(10);
const TICK_IDLE: Duration = Duration::from_millis(100);
/// Partial (flatten) listings of a tab are sent at most this often: each is a full snapshot.
const PARTIAL_EVERY: Duration = Duration::from_millis(250);

/// Entry point of `cockpit --root-helper`; returns the exit code.
pub fn main() -> i32 {
    let pkexec_uid = std::env::var("PKEXEC_UID").ok().and_then(|v| v.parse().ok());
    serve(std::io::BufReader::new(std::io::stdin()), std::io::stdout().lock(), pkexec_uid)
}

struct RemoteJob {
    id: u64,
    last: Option<JobStatus>,
}

/// Serve requests from `input` until it ends; responses go to `output`.
pub fn serve<R: BufRead + Send + 'static, W: Write>(input: R, mut output: W, pkexec_uid: Option<u32>) -> i32 {
    let ctx = egui::Context::default();
    let mut dirs = DirService::new(ctx.clone());
    let mut ops = OpService::privileged(ctx);
    let me = super::current_uid();
    let (tx, rx) = unbounded::<Frame<Envelope>>();
    // detached: a blocked read must not keep the helper alive once it decided to stop
    std::thread::spawn(move || {
        let mut input = input;
        loop {
            let f = protocol::read_frame::<_, Envelope>(&mut input, protocol::MAX_REQUEST).unwrap_or(Frame::Eof);
            let eof = matches!(f, Frame::Eof);
            if tx.send(f).is_err() || eof {
                return;
            }
        }
    });
    {
        let mut send = |r: &Response| protocol::write_frame(&mut output, r).is_ok();
        if !send(&Response::Ready { version: protocol::VERSION, uid: me }) {
            return 1;
        }
        let mut jobs: HashMap<JobId, RemoteJob> = HashMap::new();
        let mut partial: HashMap<TabId, DirEvent> = HashMap::new();
        let mut partial_sent: HashMap<TabId, Instant> = HashMap::new();
        let mut busy_until = Instant::now();
        loop {
            let tick = if !jobs.is_empty() || !partial.is_empty() || Instant::now() < busy_until { TICK_BUSY } else { TICK_IDLE };
            let mut out: Vec<Response> = Vec::new();
            match rx.recv_timeout(tick) {
                Ok(Frame::Msg(env)) => {
                    busy_until = Instant::now() + Duration::from_secs(2);
                    if let Err(reason) = handle(env.req, env.id, &mut dirs, &mut ops, &mut jobs, pkexec_uid, me, &mut out) {
                        out.push(Response::Refused { request: env.id, reason });
                    }
                }
                Ok(Frame::Bad(reason)) => out.push(Response::Refused { request: 0, reason }),
                // the GUI is gone (or closed our stdin): stop, abandoning running work
                Ok(Frame::Eof) | Err(RecvTimeoutError::Disconnected) => return 0,
                Err(RecvTimeoutError::Timeout) => {}
            }
            for ev in dirs.poll() {
                match &ev {
                    DirEvent::Listing { tab, listing, .. } if listing.state == ScanState::Partial => {
                        partial.insert(*tab, ev);
                    }
                    DirEvent::Listing { tab, .. } => {
                        partial.remove(tab);
                        partial_sent.remove(tab);
                        out.push(Response::Dir(ev));
                    }
                    _ => out.push(Response::Dir(ev)),
                }
            }
            let now = Instant::now();
            partial.retain(|tab, ev| {
                if partial_sent.get(tab).is_some_and(|t| now.duration_since(*t) < PARTIAL_EVERY) {
                    return true;
                }
                partial_sent.insert(*tab, now);
                out.push(Response::Dir(ev.clone()));
                false
            });
            let statuses = ops.jobs();
            for (local, j) in jobs.iter_mut() {
                if let Some(st) = statuses.iter().find(|s| s.id == *local)
                    && j.last.as_ref() != Some(st)
                {
                    j.last = Some(st.clone());
                    out.push(Response::Job { job: j.id, status: st.clone() });
                }
            }
            for ev in ops.poll() {
                let OpEvent::Finished { id, state, touched_dirs, created, .. } = ev;
                let Some(j) = jobs.remove(&id) else { continue };
                if let Some(st) = ops.jobs().into_iter().find(|s| s.id == id) {
                    out.push(Response::Job { job: j.id, status: st });
                }
                out.push(Response::Finished { job: j.id, state, touched_dirs, created });
                ops.dismiss(id);
            }
            for r in &out {
                if !send(r) {
                    return 1;
                }
            }
        }
    }
}

fn check(p: &std::path::Path) -> Result<(), String> {
    if valid_path(p) { Ok(()) } else { Err(format!("invalid path {}", p.display())) }
}

#[allow(clippy::too_many_arguments)]
fn handle(
    req: Request,
    id: u64,
    dirs: &mut DirService,
    ops: &mut OpService,
    jobs: &mut HashMap<JobId, RemoteJob>,
    pkexec_uid: Option<u32>,
    me: u32,
    out: &mut Vec<Response>,
) -> Result<(), String> {
    let local_of = |jobs: &HashMap<JobId, RemoteJob>, job: u64| jobs.iter().find(|(_, j)| j.id == job).map(|(l, _)| *l);
    match req {
        Request::Load(mut req) => {
            check(&req.path)?;
            // virtual collections (Recent, Starred) belong to the user's session
            req.starred.clear();
            dirs.load(req);
        }
        Request::Children { tab, generation, dir } => {
            check(&dir)?;
            dirs.load_children(tab, generation, dir, true);
        }
        Request::Cancel { tab } => dirs.cancel(tab),
        Request::Watch { dirs: list } => {
            let set: HashSet<PathBuf> = list.into_iter().filter(|p| valid_path(p)).collect();
            dirs.set_watched(&set);
        }
        // every stats request ends with a final result, or the GUI would wait for it
        Request::Stats { dir } => {
            let done = if valid_path(&dir) { dirs.stats(&dir).filter(|s| s.done) } else { Some(DirStats { done: true, errors: 1, ..Default::default() }) };
            match done {
                Some(stats) => out.push(Response::Dir(DirEvent::Stats { dir, stats })),
                None => dirs.request_stats(&dir),
            }
        }
        Request::InvalidateStats { dir } => {
            check(&dir)?;
            dirs.invalidate_stats(&dir);
        }
        Request::Submit { op, owner } => {
            for p in op.paths() {
                check(p)?;
            }
            match &op {
                OpRequest::Trash { .. } => return Err("no Trash for root operations".into()),
                OpRequest::Extract { .. } | OpRequest::Compress { .. } => return Err("archive programs are not run as root".into()),
                _ => {}
            }
            let owner = match allowed_owner(owner, pkexec_uid, me)? {
                Some(uid) => Some(Handover::ToUser(uid, primary_gid(uid).ok_or_else(|| format!("unknown user {uid}"))?)),
                // into a root location: nothing placed stays the user's (moves keep their owner)
                None => pkexec_uid.filter(|&u| me == 0 && u != 0).map(Handover::Take),
            };
            if jobs.values().any(|j| j.id == id) {
                return Err("duplicate job id".into());
            }
            let local = ops.submit_owned(op, owner);
            jobs.insert(local, RemoteJob { id, last: None });
        }
        // a job that already finished needs no decision
        Request::Resolve { job, choice, all } => {
            if let Some(local) = local_of(jobs, job) {
                ops.resolve(local, choice, all);
            }
        }
        Request::CancelJob { job } => {
            if let Some(local) = local_of(jobs, job) {
                ops.cancel(local);
            }
        }
    }
    Ok(())
}
