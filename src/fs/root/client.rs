//! GUI side of the root helper: starts it, forwards root tabs' listing requests and root
//! jobs, and feeds its replies into the app's `DirService` and `OpService` queues, so views
//! and the jobs UI treat root work like any other.

use super::protocol::{self, Envelope, Frame, Request, Response};
use crate::fs::dirload::{DirSink, LoadRequest, RemoteDirs};
use crate::fs::ops::{ConflictChoice, JobId, JobState, OpRequest, OpService, RemoteJobs};
use crate::workspace::TabId;
use crossbeam_channel::{Receiver, Sender, unbounded};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq)]
pub enum RootEvent {
    /// Authenticated; root tabs can be opened.
    Ready,
    /// Never became ready (authentication canceled or refused, start failure).
    Failed(String),
    /// Was ready and has exited.
    Stopped(String),
    /// A request was refused.
    Refused(String),
}

enum Ctl {
    Send(Envelope),
    Close,
}

pub struct RootHelper {
    out: Sender<Ctl>,
    next_id: Arc<AtomicU64>,
    /// Request id of each submitted job → its id in the local `OpService`.
    jobs: Arc<Mutex<HashMap<u64, JobId>>>,
    ready: Arc<AtomicBool>,
    /// The helper's uid (from `Ready`; 0 under pkexec).
    uid: Arc<AtomicU32>,
    alive: Arc<AtomicBool>,
    events: Receiver<RootEvent>,
    watched: Mutex<Vec<PathBuf>>,
}

/// Message for a helper that exited (`code`: its exit status, `None` if killed) before it
/// was ready, i.e. what pkexec reported.
pub fn failure_message(code: Option<i32>) -> String {
    match code {
        Some(126) => "Authentication was canceled".into(),
        Some(127) => "Not authorized to open as root (no authentication agent, or the password was not accepted)".into(),
        Some(c) => format!("The root helper could not start (exit status {c})"),
        None => "The root helper was stopped".into(),
    }
}

impl RootHelper {
    /// Start `pkexec <this exe> --root-helper` (or the `COCKPIT_ROOT_HELPER_LAUNCHER`
    /// override). Returns at once; `RootEvent::Ready` / `Failed` follow.
    pub fn spawn(ops: RemoteJobs, sink: DirSink, ctx: egui::Context) -> std::io::Result<RootHelper> {
        let exe = std::env::current_exe()?;
        // the override skips the binary check below, so in release builds it may only start the
        // helper directly as the user (empty prefix); a prefix could smuggle in `pkexec <other>`
        let launcher = std::env::var(super::LAUNCHER_ENV).ok().filter(|l| cfg!(debug_assertions) || l.trim().is_empty());
        // pkexec runs this very file as root: refuse one the user (or malware as the user) can swap
        if launcher.is_none()
            && let Some(why) = super::exe_tamper_risk(&exe)
        {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, why));
        }
        let (program, args) = super::launch_command(&exe, launcher.as_deref());
        // the helper trusts whatever arrives on its stdin: keep other programs running as the
        // user from opening our end of the pipe through /proc/<pid>/fd or ptrace (the pipes
        // themselves are close-on-exec, so programs Cockpit launches don't inherit them)
        // SAFETY: plain prctl with integer arguments
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut child = Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::Error::other("no pipes to the root helper"));
        };
        Ok(Self::connect(BufReader::new(stdout), stdin, Some(child), ops, sink, ctx))
    }

    /// Talk to a helper over `input`/`output` (its stdout/stdin).
    pub fn connect<R, W>(input: R, output: W, child: Option<Child>, ops: RemoteJobs, sink: DirSink, ctx: egui::Context) -> RootHelper
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
    {
        let (out, out_rx) = unbounded::<Ctl>();
        let (ev_tx, events) = unbounded();
        let jobs: Arc<Mutex<HashMap<u64, JobId>>> = Arc::default();
        let ready = Arc::new(AtomicBool::new(false));
        let uid = Arc::new(AtomicU32::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        std::thread::Builder::new()
            .name("cockpit-root-out".into())
            .spawn(move || {
                let mut output = output;
                for c in out_rx {
                    match c {
                        Ctl::Send(env) => {
                            if protocol::write_frame(&mut output, &env).is_err() {
                                return;
                            }
                        }
                        // closing stdin is what stops the helper
                        Ctl::Close => return,
                    }
                }
            })
            .expect("spawn root writer");
        let reader = Reader { jobs: jobs.clone(), ready: ready.clone(), uid: uid.clone(), alive: alive.clone(), events: ev_tx, out: out.clone(), ops, sink, ctx };
        std::thread::Builder::new()
            .name("cockpit-root-in".into())
            .spawn(move || reader.run(input, child))
            .expect("spawn root reader");
        RootHelper { out, next_id: Arc::new(AtomicU64::new(1)), jobs, ready, uid, alive, events, watched: Mutex::default() }
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && self.alive()
    }

    /// The helper's uid once ready: 0 under pkexec (the user's own when started directly).
    pub fn uid(&self) -> u32 {
        self.uid.load(Ordering::Acquire)
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Lifecycle events since the last call.
    pub fn poll(&self) -> Vec<RootEvent> {
        self.events.try_iter().collect()
    }

    /// Root jobs still running.
    pub fn busy(&self) -> bool {
        !self.jobs.lock().is_empty()
    }

    fn send(&self, req: Request) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let _ = self.out.send(Ctl::Send(Envelope { id, req }));
        id
    }

    /// Run `op` in the helper as a job shown in `ops` (cancel and conflict prompts work as
    /// for local jobs). `owner`: see [`Request::Submit`].
    pub fn submit(&self, ops: &mut OpService, op: OpRequest, owner: Option<u32>) -> JobId {
        let (local, decisions) = ops.begin_remote(format!("As root: {}", op.title()));
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.jobs.lock().insert(id, local);
        let _ = self.out.send(Ctl::Send(Envelope { id, req: Request::Submit { op, owner } }));
        let (out, next) = (self.out.clone(), self.next_id.clone());
        // forward the user's decisions; ends when the job's slot is gone
        std::thread::spawn(move || {
            for (choice, all) in decisions.iter() {
                let req = if choice == ConflictChoice::Cancel { Request::CancelJob { job: id } } else { Request::Resolve { job: id, choice, all } };
                if out.send(Ctl::Send(Envelope { id: next.fetch_add(1, Ordering::Relaxed), req })).is_err() {
                    return;
                }
            }
        });
        local
    }

    /// Watch exactly `dirs` (folders of root tabs); unchanged sets are not resent.
    pub fn watch(&self, mut dirs: Vec<PathBuf>) {
        dirs.sort();
        let mut w = self.watched.lock();
        if *w != dirs {
            *w = dirs.clone();
            drop(w);
            self.send(Request::Watch { dirs });
        }
    }
}

impl Drop for RootHelper {
    fn drop(&mut self) {
        let _ = self.out.send(Ctl::Close);
    }
}

impl RemoteDirs for RootHelper {
    fn load(&self, req: LoadRequest) {
        self.send(Request::Load(req));
    }
    fn load_children(&self, tab: TabId, generation: u64, dir: PathBuf) {
        self.send(Request::Children { tab, generation, dir });
    }
    fn cancel(&self, tab: TabId) {
        self.send(Request::Cancel { tab });
    }
    fn request_stats(&self, dir: &Path) {
        self.send(Request::Stats { dir: dir.to_path_buf() });
    }
    fn invalidate_stats(&self, dir: &Path) {
        self.send(Request::InvalidateStats { dir: dir.to_path_buf() });
    }
}

struct Reader {
    jobs: Arc<Mutex<HashMap<u64, JobId>>>,
    ready: Arc<AtomicBool>,
    uid: Arc<AtomicU32>,
    alive: Arc<AtomicBool>,
    events: Sender<RootEvent>,
    out: Sender<Ctl>,
    ops: RemoteJobs,
    sink: DirSink,
    ctx: egui::Context,
}

impl Reader {
    fn run<R: BufRead>(self, mut input: R, child: Option<Child>) {
        let mut problem: Option<String> = None;
        loop {
            match protocol::read_frame::<_, Response>(&mut input, protocol::MAX_RESPONSE) {
                Ok(Frame::Msg(r)) => {
                    if let Err(msg) = self.handle(r) {
                        problem = Some(msg);
                        break;
                    }
                }
                Ok(Frame::Bad(msg)) => {
                    problem = Some(format!("The root helper sent an invalid message ({msg})"));
                    break;
                }
                Ok(Frame::Eof) | Err(_) => break,
            }
        }
        drop(input);
        // close its stdin too: a helper we stopped listening to (bad message) may still be waiting
        let _ = self.out.send(Ctl::Close);
        let code = child.and_then(|mut c| c.wait().ok()).and_then(|s| s.code());
        self.alive.store(false, Ordering::Release);
        let was_ready = self.ready.load(Ordering::Acquire);
        let msg = problem.unwrap_or_else(|| if was_ready { "The root helper stopped".into() } else { failure_message(code) });
        for (_, local) in self.jobs.lock().drain() {
            self.ops.finish(local, JobState::Failed(format!("{msg}; the operation may be incomplete")), Vec::new(), Vec::new());
        }
        let _ = self.events.send(if was_ready { RootEvent::Stopped(msg) } else { RootEvent::Failed(msg) });
        crate::ui::wake::request(&self.ctx);
    }

    fn handle(&self, r: Response) -> Result<(), String> {
        match r {
            Response::Ready { version, uid } => {
                if version != protocol::VERSION {
                    return Err("The root helper is a different version of Cockpit".into());
                }
                self.uid.store(uid, Ordering::Release);
                self.ready.store(true, Ordering::Release);
                let _ = self.events.send(RootEvent::Ready);
                crate::ui::wake::request(&self.ctx);
            }
            Response::Dir(ev) => self.sink.send(ev),
            Response::Job { job, status } => {
                if let Some(&local) = self.jobs.lock().get(&job) {
                    self.ops.update(local, status);
                }
            }
            Response::Finished { job, state, touched_dirs, created } => {
                if let Some(local) = self.jobs.lock().remove(&job) {
                    self.ops.finish(local, state, touched_dirs, created);
                }
            }
            Response::Refused { request, reason } => match self.jobs.lock().remove(&request) {
                Some(local) => self.ops.finish(local, JobState::Failed(format!("Refused by the root helper: {reason}")), Vec::new(), Vec::new()),
                None => {
                    let _ = self.events.send(RootEvent::Refused(reason));
                    crate::ui::wake::request(&self.ctx);
                }
            },
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::dirload::{DirEvent, DirService};
    use crate::model::ScanState;
    use std::fs;
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let p = std::env::temp_dir().join(format!("cockpit-root-{tag}-{}-{}", std::process::id(), crate::workspace::next_id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            // the helper only works through folders no one else can change (`guard`)
            fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            TempDir(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Rig {
        dirs: DirService,
        ops: OpService,
        root: Arc<RootHelper>,
    }

    /// A helper served in this process over pipes (as the same user).
    fn in_process() -> Rig {
        let ctx = egui::Context::default();
        let mut dirs = DirService::new(ctx.clone());
        let ops = OpService::new(ctx.clone());
        let (req_r, req_w) = std::io::pipe().unwrap();
        let (resp_r, resp_w) = std::io::pipe().unwrap();
        std::thread::spawn(move || super::super::helper::serve(BufReader::new(req_r), resp_w, None));
        let root = Arc::new(RootHelper::connect(BufReader::new(resp_r), req_w, None, ops.remote(), dirs.sink(), ctx));
        let tabs = [TabId(77)].into_iter().collect();
        dirs.set_remote(Some((root.clone() as Arc<dyn RemoteDirs>, tabs, Default::default(), Default::default())));
        Rig { dirs, ops, root }
    }

    fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn list(rig: &mut Rig, generation: u64, dir: &Path) -> Vec<String> {
        rig.dirs.load(LoadRequest {
            tab: TabId(77),
            generation,
            path: dir.to_path_buf(),
            flatten: false,
            show_hidden: true,
            ignore: vec![],
            starred: vec![],
        });
        let listing = until("listing", || {
            rig.dirs.poll().into_iter().find_map(|e| match e {
                DirEvent::Listing { generation: g, listing, .. } if g == generation => Some(listing),
                _ => None,
            })
        });
        assert_eq!(listing.state, ScanState::Done);
        let mut names: Vec<String> = listing.entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        names
    }

    fn run(rig: &mut Rig, op: OpRequest, owner: Option<u32>) -> (JobState, Vec<PathBuf>) {
        let id = rig.root.submit(&mut rig.ops, op, owner);
        until("job", || {
            rig.ops.poll().into_iter().find_map(|crate::fs::ops::OpEvent::Finished { id: f, state, created, .. }| (f == id).then_some((state, created)))
        })
    }

    #[test]
    fn helper_serves_listings_and_operations() {
        let t = TempDir::new("serve");
        let (a, b) = (t.0.join("a"), t.0.join("b"));
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("one.txt"), "1").unwrap();
        fs::write(a.join("sub/two.txt"), "22").unwrap();
        let mut rig = in_process();
        until("ready", || rig.root.poll().contains(&RootEvent::Ready).then_some(()));
        assert!(rig.root.is_ready());

        assert_eq!(list(&mut rig, 1, &a), vec!["one.txt", "sub"]);

        let (state, created) = run(&mut rig, OpRequest::Copy { sources: vec![a.join("sub")], dest_dir: b.clone() }, None);
        assert_eq!(state, JobState::Completed);
        assert_eq!(created, vec![b.join("sub")]);
        assert_eq!(fs::read_to_string(b.join("sub/two.txt")).unwrap(), "22");

        // copied into a user folder: handed to the user (here: ourselves, a no-op chown)
        let me = super::super::current_uid();
        let (state, _) = run(&mut rig, OpRequest::Copy { sources: vec![a.join("one.txt")], dest_dir: b.clone() }, Some(me));
        assert_eq!(state, JobState::Completed);
        let (state, _) = run(&mut rig, OpRequest::Move { sources: vec![b.join("one.txt")], dest_dir: b.join("sub") }, None);
        assert_eq!(state, JobState::Completed);
        assert_eq!(list(&mut rig, 2, &b.join("sub")), vec!["one.txt", "two.txt"]);

        let (state, _) = run(&mut rig, OpRequest::Delete { paths: vec![b.join("sub")] }, None);
        assert_eq!(state, JobState::Completed);
        assert!(!b.join("sub").exists());
        assert!(rig.ops.jobs().iter().any(|j| j.title.starts_with("As root: Deleting")));

        // refused: trash, archives, foreign owners, relative paths
        for (op, owner) in [
            (OpRequest::Trash { paths: vec![a.join("one.txt")] }, None),
            (OpRequest::Extract { archives: vec![a.join("x.zip")], dest_dir: b.clone() }, None),
            (OpRequest::Copy { sources: vec![a.join("one.txt")], dest_dir: b.clone() }, Some(me + 1)),
            (OpRequest::Delete { paths: vec!["relative".into()] }, None),
            (OpRequest::Delete { paths: vec![a.join("../b")] }, None),
        ] {
            let (state, _) = run(&mut rig, op, owner);
            assert!(matches!(state, JobState::Failed(ref m) if m.starts_with("Refused")), "{state:?}");
        }
        assert!(a.join("one.txt").exists() && b.exists());
        assert!(!rig.root.busy());
    }

    #[test]
    fn helper_refuses_jobs_through_folders_others_can_change() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new("chain");
        let (open, mine) = (t.0.join("open"), t.0.join("mine"));
        fs::create_dir_all(open.join("sub")).unwrap();
        fs::create_dir_all(&mine).unwrap();
        fs::write(open.join("f"), "1").unwrap();
        fs::write(mine.join("g"), "2").unwrap();
        fs::set_permissions(&mine, fs::Permissions::from_mode(0o755)).unwrap();
        // "changeable by others": writable by group and everyone
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        let mut rig = in_process();
        until("ready", || rig.root.poll().contains(&RootEvent::Ready).then_some(()));
        for op in [
            OpRequest::Copy { sources: vec![open.join("f")], dest_dir: mine.clone() },
            OpRequest::Copy { sources: vec![mine.join("g")], dest_dir: open.clone() },
            OpRequest::Move { sources: vec![open.join("f")], dest_dir: mine.clone() },
            OpRequest::Delete { paths: vec![open.join("f")] },
            OpRequest::Rename { items: vec![(open.join("f"), "h".into())] },
            OpRequest::CreateFile { path: open.join("new") },
            OpRequest::Copy { sources: vec![t.0.clone()], dest_dir: mine.join("..").join("mine") },
        ] {
            let (state, _) = run(&mut rig, op.clone(), None);
            assert!(matches!(state, JobState::Failed(ref m) if m.contains("supported yet") || m.starts_with("Refused")), "{op:?}: {state:?}");
        }
        // a copy of a folder with a shared folder inside is refused as a whole
        let (state, _) = run(&mut rig, OpRequest::Copy { sources: vec![t.0.clone()], dest_dir: mine.clone() }, None);
        assert!(matches!(state, JobState::Failed(ref m) if m.contains("open can be changed by other users")), "{state:?}");
        assert!(open.join("f").exists() && !open.join("new").exists() && !mine.join("f").exists());
        assert_eq!(fs::read_dir(&mine).unwrap().count(), 1);
        // through folders only we (and root) control, it runs
        let (state, _) = run(&mut rig, OpRequest::Copy { sources: vec![mine.join("g")], dest_dir: t.0.clone() }, None);
        assert_eq!(state, JobState::Completed);
    }

    #[test]
    fn every_stats_request_gets_a_final_answer() {
        let t = TempDir::new("stats");
        fs::write(t.0.join("one.txt"), "1").unwrap();
        let mut rig = in_process();
        until("ready", || rig.root.poll().contains(&RootEvent::Ready).then_some(()));
        let mut answer = |dir: &Path| {
            rig.root.request_stats(dir);
            until("stats", || {
                rig.dirs.poll().into_iter().find_map(|e| match e {
                    DirEvent::Stats { dir: d, stats } if d == dir && stats.done => Some(stats),
                    _ => None,
                })
            })
        };
        let first = answer(&t.0);
        assert_eq!((first.files, first.errors), (1, 0));
        // asked again (e.g. after the GUI's retry): answered from the helper's cache
        assert_eq!(answer(&t.0), first);
        // a refused path still ends, as an error
        assert_eq!(answer(Path::new("relative")).errors, 1);
    }

    #[test]
    fn conflicts_are_resolved_through_the_pipe() {
        let t = TempDir::new("conflict");
        fs::write(t.0.join("f.txt"), "new").unwrap();
        fs::create_dir(t.0.join("d")).unwrap();
        fs::write(t.0.join("d/f.txt"), "old").unwrap();
        let mut rig = in_process();
        let id = rig.root.submit(&mut rig.ops, OpRequest::Copy { sources: vec![t.0.join("f.txt")], dest_dir: t.0.join("d") }, None);
        until("conflict", || rig.ops.jobs().iter().any(|j| j.id == id && matches!(j.state, JobState::AwaitingDecision(_))).then_some(()));
        rig.ops.resolve(id, ConflictChoice::Overwrite, false);
        let state = until("job", || rig.ops.poll().into_iter().find_map(|crate::fs::ops::OpEvent::Finished { id: f, state, .. }| (f == id).then_some(state)));
        // root has no trash: the replaced file is deleted, without a warning
        assert_eq!(state, JobState::Completed);
        assert_eq!(fs::read_to_string(t.0.join("d/f.txt")).unwrap(), "new");

        fs::write(t.0.join("d/f.txt"), "old").unwrap();
        let id = rig.root.submit(&mut rig.ops, OpRequest::Copy { sources: vec![t.0.join("f.txt")], dest_dir: t.0.join("d") }, None);
        until("conflict", || rig.ops.jobs().iter().any(|j| j.id == id && matches!(j.state, JobState::AwaitingDecision(_))).then_some(()));
        rig.ops.cancel(id);
        let state = until("job", || rig.ops.poll().into_iter().find_map(|crate::fs::ops::OpEvent::Finished { id: f, state, .. }| (f == id).then_some(state)));
        assert_eq!(state, JobState::Canceled);
        assert_eq!(fs::read_to_string(t.0.join("d/f.txt")).unwrap(), "old");
    }

    #[test]
    fn closing_the_connection_stops_the_helper() {
        let ctx = egui::Context::default();
        let dirs = DirService::new(ctx.clone());
        let mut ops = OpService::new(ctx.clone());
        let (req_r, req_w) = std::io::pipe().unwrap();
        let (resp_r, resp_w) = std::io::pipe().unwrap();
        let served = std::thread::spawn(move || super::super::helper::serve(BufReader::new(req_r), resp_w, None));
        let root = RootHelper::connect(BufReader::new(resp_r), req_w, None, ops.remote(), dirs.sink(), ctx);
        until("ready", || root.poll().contains(&RootEvent::Ready).then_some(()));
        drop(root);
        assert_eq!(served.join().unwrap(), 0);
        let _ = ops.poll();
    }

    #[test]
    fn a_helper_that_dies_fails_its_jobs() {
        let ctx = egui::Context::default();
        let dirs = DirService::new(ctx.clone());
        let mut ops = OpService::new(ctx.clone());
        let (resp_r, resp_w) = std::io::pipe().unwrap();
        let (_req_r, req_w) = std::io::pipe().unwrap();
        let mut w = resp_w;
        protocol::write_frame(&mut w, &Response::Ready { version: protocol::VERSION, uid: 0 }).unwrap();
        let root = RootHelper::connect(BufReader::new(resp_r), req_w, None, ops.remote(), dirs.sink(), ctx);
        until("ready", || root.poll().contains(&RootEvent::Ready).then_some(()));
        let id = root.submit(&mut ops, OpRequest::Delete { paths: vec!["/nonexistent-cockpit".into()] }, None);
        drop(w);
        let state = until("job", || ops.poll().into_iter().find_map(|crate::fs::ops::OpEvent::Finished { id: f, state, .. }| (f == id).then_some(state)));
        assert!(matches!(state, JobState::Failed(_)));
        until("stopped", || root.poll().into_iter().find(|e| matches!(e, RootEvent::Stopped(_))));
        assert!(!root.alive());
    }

    #[test]
    fn a_helper_sending_garbage_is_stopped() {
        let ctx = egui::Context::default();
        let dirs = DirService::new(ctx.clone());
        let ops = OpService::new(ctx.clone());
        // stays alive until its stdin closes, like a helper of another version would
        let mut child = Command::new("sh").args(["-c", "echo garbage; cat >/dev/null"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let root = RootHelper::connect(BufReader::new(stdout), stdin, Some(child), ops.remote(), dirs.sink(), ctx);
        let ev = until("failed", || root.poll().into_iter().find(|e| matches!(e, RootEvent::Failed(_))));
        assert!(matches!(ev, RootEvent::Failed(m) if m.contains("invalid message")));
        assert!(!root.alive());
    }

    #[test]
    fn pkexec_exit_codes() {
        assert_eq!(failure_message(Some(126)), "Authentication was canceled");
        assert!(failure_message(Some(127)).starts_with("Not authorized"));
        assert!(failure_message(Some(1)).contains("exit status 1"));
    }

    /// The real binary through the launcher override (as the same user, no pkexec).
    #[test]
    fn spawned_binary_via_launcher_override() {
        // cargo builds the binary next to the test harness (target/<profile>/cockpit)
        let Some(bin) = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.parent()?.join("cockpit"))).filter(|p| p.is_file()) else {
            eprintln!("cockpit binary not built; skipping");
            return;
        };
        let t = TempDir::new("spawn");
        fs::write(t.0.join("x"), "x").unwrap();
        let ctx = egui::Context::default();
        let mut dirs = DirService::new(ctx.clone());
        let ops = OpService::new(ctx.clone());
        let (program, args) = super::super::launch_command(&bin, Some(""));
        let mut child = Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let root = Arc::new(RootHelper::connect(BufReader::new(stdout), stdin, Some(child), ops.remote(), dirs.sink(), ctx));
        dirs.set_remote(Some((root.clone() as Arc<dyn RemoteDirs>, [TabId(77)].into_iter().collect(), Default::default(), Default::default())));
        let mut rig = Rig { dirs, ops, root };
        until("ready", || rig.root.poll().contains(&RootEvent::Ready).then_some(()));
        assert_eq!(list(&mut rig, 1, &t.0), vec!["x"]);
        let (state, _) = run(&mut rig, OpRequest::Delete { paths: vec![t.0.join("x")] }, None);
        assert_eq!(state, JobState::Completed);
        assert!(!t.0.join("x").exists());
        // dropping the last handle closes stdin: the helper exits
        rig.dirs.set_remote(None);
        let root = rig.root;
        drop(root);
        drop(rig.ops);
    }
}
