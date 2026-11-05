use std::path::PathBuf;

/// Accept plain paths and `file://` URIs (desktop launchers pass `%U`).
pub fn arg_to_path(arg: std::ffi::OsString) -> PathBuf {
    let s = arg.to_string_lossy();
    if let Some(rest) = s.strip_prefix("file://") {
        // strip an optional host ("file://localhost/x")
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or(rest);
        return PathBuf::from(percent_decode(path));
    }
    PathBuf::from(arg)
}

fn percent_decode(s: &str) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    std::ffi::OsString::from_vec(out)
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
        assert_eq!(arg_to_path("file:///x%".into()), PathBuf::from("/x%"));
    }
}
