//! Small bounded background cache, owned by the egui context.
use crate::{config::Config, fs::vcs::Repository};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
type Key = (PathBuf, [bool; 4]);
struct Entry {
    value: Option<Arc<Repository>>,
    checked: Instant,
    pending: bool,
}
struct Job {
    key: Key,
    ctx: egui::Context,
}
struct Service {
    cache: Arc<Mutex<HashMap<Key, Entry>>>,
    tx: mpsc::SyncSender<Job>,
}
impl Service {
    fn new() -> Self {
        let cache = Arc::new(Mutex::new(HashMap::<Key, Entry>::new()));
        let worker_cache = cache.clone();
        let (tx, rx) = mpsc::sync_channel::<Job>(8);
        std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                let value = crate::fs::vcs::inspect(&job.key.0, job.key.1).map(Arc::new);
                if let Some(entry) = worker_cache.lock().unwrap().get_mut(&job.key) {
                    *entry = Entry {
                        value,
                        checked: Instant::now(),
                        pending: false,
                    };
                }
                crate::ui::wake::request(&job.ctx);
            }
        });
        Self { cache, tx }
    }
}
pub fn get(ctx: &egui::Context, cfg: &Config, path: &Path) -> Option<Arc<Repository>> {
    let enabled = [cfg.vcs_git, cfg.vcs_jj, cfg.vcs_breezy, cfg.vcs_mercurial];
    if !enabled.iter().any(|v| *v) || crate::fs::starred::is_virtual(path) {
        return None;
    }
    let service = ctx.data_mut(|data| {
        data.get_temp_mut_or_insert_with(egui::Id::new("source-control-service"), || {
            Arc::new(Service::new())
        })
        .clone()
    });
    let key = (path.to_owned(), enabled);
    let mut cache = service.cache.lock().unwrap();
    if cache.len() >= 32 && !cache.contains_key(&key) {
        let oldest = cache
            .iter()
            .filter(|(_, e)| !e.pending)
            .min_by_key(|(_, e)| e.checked)
            .map(|(k, _)| k.clone());
        if let Some(oldest) = oldest {
            cache.remove(&oldest);
        } else {
            return None;
        }
    }
    let entry = cache.entry(key.clone()).or_insert_with(|| Entry {
        value: None,
        checked: Instant::now() - Duration::from_secs(10),
        pending: false,
    });
    if !entry.pending && entry.checked.elapsed() >= Duration::from_secs(5) {
        if service
            .tx
            .try_send(Job {
                key,
                ctx: ctx.clone(),
            })
            .is_ok()
        {
            entry.pending = true;
        }
    }
    ctx.request_repaint_after(Duration::from_secs(5));
    entry.value.clone()
}
