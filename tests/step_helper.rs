//! The STEP preview helper is the `filespace` binary itself; run it the way the Inspector does.
use std::io::Write;
use std::process::{Command, Stdio};

fn helper(input: &[u8]) -> Vec<u8> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_filespace"))
        .arg("--filespace-step-mesh-helper")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    out.stdout
}

#[test]
fn meshes_a_step_file_without_a_display() {
    let reply = helper(include_bytes!("../src/fs/mesh/testdata/cylinder.step"));
    assert_eq!(&reply[..8], b"CKSTEP1\0");
    let count = u32::from_le_bytes(reply[8..12].try_into().unwrap()) as usize;
    assert!(count > 50, "{count} triangles");
    let word = |i: usize| u32::from_le_bytes(reply[8 + i * 4..12 + i * 4].try_into().unwrap());
    // nothing left out of the one-body, five-face cylinder
    assert_eq!(
        (word(1), word(2), word(3), word(4), word(5)),
        (0, 5, 0, 1, 0)
    );
    assert_eq!(reply.len(), 32 + count * 36);
}

#[test]
fn reports_unreadable_input_as_an_error_reply() {
    let reply = helper(b"this is not a STEP file");
    assert_eq!(&reply[..8], b"CKSTEPE\0");
    assert!(!reply[8..].is_empty());
}
