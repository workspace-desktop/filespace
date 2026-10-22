//! Serde helpers for values that cross the root helper pipe (see `fs::root`). JSON strings
//! must be Unicode, but Linux paths are bytes: a path is sent as a string when it is valid
//! UTF-8 and as a byte array otherwise. Times before the epoch are kept too.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

struct E<'a>(&'a Path);

impl Serialize for E<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0.to_str() {
            Some(t) => s.serialize_str(t),
            None => s.collect_seq(self.0.as_os_str().as_bytes()),
        }
    }
}

fn enc(p: &Path) -> E<'_> {
    E(p)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum P {
    S(String),
    B(Vec<u8>),
}

fn dec(p: P) -> PathBuf {
    match p {
        P::S(s) => PathBuf::from(s),
        P::B(b) => PathBuf::from(OsString::from_vec(b)),
    }
}

/// `#[serde(with = "crate::wire::path")]`
pub mod path {
    use super::*;
    pub fn serialize<S: Serializer>(p: &Path, s: S) -> Result<S::Ok, S::Error> {
        enc(p).serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        P::deserialize(d).map(dec)
    }
}

pub mod opt_path {
    use super::*;
    pub fn serialize<S: Serializer>(p: &Option<PathBuf>, s: S) -> Result<S::Ok, S::Error> {
        p.as_deref().map(enc).serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
        Option::<P>::deserialize(d).map(|o| o.map(dec))
    }
}

pub mod paths {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[PathBuf], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().map(|p| enc(p)))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PathBuf>, D::Error> {
        Vec::<P>::deserialize(d).map(|v| v.into_iter().map(dec).collect())
    }
}

/// `Vec<(PathBuf, String)>` (rename items, per-item errors).
pub mod path_strs {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[(PathBuf, String)], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().map(|(p, t)| (enc(p), t)))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<(PathBuf, String)>, D::Error> {
        Vec::<(P, String)>::deserialize(d).map(|v| v.into_iter().map(|(p, t)| (dec(p), t)).collect())
    }
}

/// `Option<SystemTime>` as (seconds, nanoseconds) since the epoch, floored: seconds are
/// signed and the nanoseconds always count forward (epoch − 0.5 s is `(-1, 500_000_000)`).
pub mod opt_time {
    use super::*;
    pub fn serialize<S: Serializer>(t: &Option<SystemTime>, s: S) -> Result<S::Ok, S::Error> {
        t.map(|t| match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                match d.subsec_nanos() {
                    0 => (-(d.as_secs() as i64), 0),
                    n => (-(d.as_secs() as i64) - 1, 1_000_000_000 - n),
                }
            }
        })
        .serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SystemTime>, D::Error> {
        Ok(Option::<(i64, u32)>::deserialize(d)?.map(|(secs, nanos)| {
            let base = if secs < 0 {
                SystemTime::UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs())
            } else {
                SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64)
            };
            base + Duration::from_nanos(nanos.min(999_999_999) as u64)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_around_the_epoch_round_trip() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct W(#[serde(with = "opt_time")] Option<SystemTime>);
        let e = SystemTime::UNIX_EPOCH;
        for t in [e, e - Duration::from_millis(500), e - Duration::from_millis(1500), e - Duration::from_secs(3), e + Duration::from_millis(1500)] {
            let json = serde_json::to_string(&W(Some(t))).unwrap();
            assert_eq!(serde_json::from_str::<W>(&json).unwrap(), W(Some(t)), "{json}");
        }
        assert_eq!(serde_json::to_string(&W(Some(e - Duration::from_millis(500)))).unwrap(), "[-1,500000000]");
    }

    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct T {
        #[serde(with = "path")]
        p: PathBuf,
        #[serde(with = "paths")]
        v: Vec<PathBuf>,
        #[serde(with = "opt_path")]
        o: Option<PathBuf>,
        #[serde(with = "opt_time")]
        t: Option<SystemTime>,
        #[serde(with = "opt_time")]
        old: Option<SystemTime>,
    }

    #[test]
    fn non_utf8_paths_and_old_times_round_trip() {
        let odd = PathBuf::from(OsString::from_vec(b"/tmp/\xff\xfe name".to_vec()));
        let t = T {
            p: odd.clone(),
            v: vec!["/a b".into(), odd.clone()],
            o: Some(odd),
            t: Some(SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 5)),
            old: Some(SystemTime::UNIX_EPOCH - Duration::from_secs(86_400)),
        };
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("\"/a b\""));
        assert_eq!(serde_json::from_str::<T>(&json).unwrap(), t);
    }
}
