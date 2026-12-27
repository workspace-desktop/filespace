use crate::fs::clipboard::percent_decode;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

/// Accept plain paths and `file://` URIs (desktop launchers pass `%U`).
pub fn arg_to_path(arg: OsString) -> PathBuf {
    let s = arg.to_string_lossy();
    if let Some(rest) = s.strip_prefix("file://") {
        // strip an optional host ("file://localhost/x")
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or(rest);
        return OsString::from_vec(percent_decode(path)).into();
    }
    PathBuf::from(arg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_args() {
        assert_eq!(
            arg_to_path("file:///home/a%20b".into()),
            PathBuf::from("/home/a b")
        );
        assert_eq!(
            arg_to_path("file://localhost/tmp".into()),
            PathBuf::from("/tmp")
        );
        assert_eq!(arg_to_path("/x/%41".into()), PathBuf::from("/x/%41"));
        for name in ["/x%", "/x%4", "/x%aé", "/x%+5"] {
            let uri = format!("file://{name}");
            assert_eq!(arg_to_path(uri.into()), PathBuf::from(name));
        }
    }
}
