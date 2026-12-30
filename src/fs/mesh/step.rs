//! STEP (ISO 10303-21) preview: B-rep tessellation in a short-lived helper process.
//!
//! STEP files store exact surfaces that must be meshed by a CAD kernel ([truck]). That work can
//! take a long time on complex parts, cannot be interrupted, may allocate heavily and is not
//! hardened against hostile input, so it never runs inside the file manager. The Inspector
//! worker re-executes the running binary with [`HELPER_ARG`], streams the file to its stdin
//! and reads a triangle list from its stdout. The helper is niced, memory-limited, killed on
//! timeout or cancellation, and dies with its parent. It opens no files itself.
//!
//! [truck]: https://github.com/ricosjp/truck
use super::{MAX_TRIANGLES, Model};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// First argument that turns the `filespace` binary into the STEP helper.
pub const HELPER_ARG: &str = "--filespace-step-mesh-helper";
/// Largest STEP file previewed.
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
/// Wall-clock limit for one tessellation.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Address-space limit for the helper.
const MEMORY_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const MAGIC_OK: &[u8; 8] = b"CKSTEP1\0";
const MAGIC_ERR: &[u8; 8] = b"CKSTEPE\0";
/// Reply header: magic, then triangles, missing faces, faces, missing bodies, bodies and
/// flags (bit 0: assembly).
const HEADER: usize = 8 + 6 * 4;
/// Largest helper reply: the header and the maximum number of triangles.
const MAX_REPLY: usize = HEADER + MAX_TRIANGLES * 36;
/// Chordal tolerance as a fraction of the model's diagonal (0.2% keeps simple parts smooth).
const RELATIVE_TOLERANCE: f64 = 0.002;

/// Tessellate STEP `data` in the helper process.
pub(super) fn load(data: &[u8], cancel: &AtomicBool) -> Result<Model, String> {
    let reply = run_helper(
        Path::new("/proc/self/exe"),
        &[HELPER_ARG],
        data,
        TIMEOUT,
        cancel,
    )?;
    let t = decode(&reply)?;
    let note = t.note();
    let mut model = super::finish(t.triangles)?;
    model.note = note;
    Ok(model)
}

/// Entry point of the helper process; returns the exit code.
pub fn helper_main() -> i32 {
    // stderr is discarded by the parent; keep panics quiet and turn them into an error reply
    std::panic::set_hook(Box::new(|_| {}));
    let mut input = Vec::new();
    let read = std::io::stdin()
        .lock()
        .take(MAX_FILE + 1)
        .read_to_end(&mut input);
    let result = match read {
        Err(e) => Err(e.to_string()),
        Ok(_) if input.len() as u64 > MAX_FILE => Err("STEP file is too large".into()),
        Ok(_) => std::panic::catch_unwind(|| tessellate(&String::from_utf8_lossy(&input)))
            .unwrap_or_else(|_| Err("The STEP geometry could not be meshed".into())),
    };
    let mut out = std::io::stdout().lock();
    let written = out.write_all(&encode(&result)).and_then(|_| out.flush());
    if written.is_ok() { 0 } else { 1 }
}

// ------------------------------------------------------------------------------ tessellation

/// A meshed STEP model in world coordinates.
#[derive(Debug, PartialEq)]
pub struct Tessellation {
    pub triangles: Vec<[[f32; 3]; 3]>,
    /// Faces left out because they could not be meshed reliably.
    pub missing_faces: u32,
    pub faces: u32,
    /// Bodies (shells) left out because their geometry could not be read.
    pub missing_bodies: u32,
    pub bodies: u32,
    /// The file places parts in an assembly; placements are not applied.
    pub assembly: bool,
}

impl Tessellation {
    /// What is missing from the preview, if anything.
    fn note(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.missing_bodies > 0 {
            parts.push(format!("{} of {} bodies", self.missing_bodies, self.bodies));
        }
        if self.missing_faces > 0 {
            parts.push(format!("{} of {} faces", self.missing_faces, self.faces));
        }
        let missing = (!parts.is_empty()).then(|| {
            format!(
                "{} could not be meshed and {} not shown",
                parts.join(" and "),
                if parts.len() == 1 && self.missing_faces + self.missing_bodies == 1 {
                    "is"
                } else {
                    "are"
                }
            )
        });
        let assembly = self.assembly.then(|| {
            "Assembly: parts are shown at their own origins, not where they are placed".to_string()
        });
        match (missing, assembly) {
            (Some(m), Some(a)) => Some(format!("{m} · {a}")),
            (m, a) => m.or(a),
        }
    }
}

/// Share of faces (or bodies) that may be left out before the whole preview is refused.
const MAX_MISSING_SHARE: f64 = 0.25;

/// Parse and mesh a STEP file into world-space triangles, coarsening the tolerance until the
/// result fits [`MAX_TRIANGLES`]. Faces whose mesh does not follow their surface are left out
/// (see [`face_follows_surface`]); if too many are, the preview is refused rather than showing
/// misleading geometry.
pub fn tessellate(text: &str) -> Result<Tessellation, String> {
    use truck_meshalgo::prelude::*;
    use truck_stepio::r#in::Table;

    let text = fix_empty_lists(text);
    let exchange = ruststep::parser::parse(&text)
        .map_err(|_| "This STEP file uses syntax the 3D preview does not support".to_string())?;
    let section = exchange
        .data
        .first()
        .ok_or("STEP file has no data section")?;
    let table = Table::from_data_section(section);
    // truck reads each part's shape but not the transforms that place parts in an assembly
    let places = |r: &ruststep::ast::Record| {
        r.name
            .eq_ignore_ascii_case("NEXT_ASSEMBLY_USAGE_OCCURRENCE")
            || r.name.eq_ignore_ascii_case("ITEM_DEFINED_TRANSFORMATION")
    };
    let assembly = section.entities.iter().any(|e| match e {
        ruststep::ast::EntityInstance::Simple { record, .. } => places(record),
        ruststep::ast::EntityInstance::Complex { subsuper, .. } => subsuper.0.iter().any(places),
    });
    let mut ids: Vec<_> = table.shell.keys().copied().collect();
    ids.sort_unstable();
    let shells: Vec<_> = ids
        .iter()
        .filter_map(|id| table.to_compressed_shell(&table.shell[id]).ok())
        .collect();
    if ids.is_empty() {
        return Err("No solid or surface geometry found in this STEP file".into());
    }
    let missing_bodies = ids.len() - shells.len();
    if shells.is_empty() || missing_bodies as f64 > ids.len() as f64 * MAX_MISSING_SHARE {
        return Err("This STEP file uses geometry the 3D preview does not support".into());
    }
    // Size the tolerance from the model: topological vertices first, else a coarse mesh
    // (a sphere or torus can have no vertices at all).
    let mut bbox = BoundingBox::new();
    for shell in &shells {
        for p in &shell.vertices {
            bbox.push(*p);
        }
    }
    let mut diameter = if bbox.is_empty() { 0. } else { bbox.diameter() };
    if !(diameter.is_finite() && diameter > 1e-9) {
        let mut coarse = BoundingBox::new();
        for shell in &shells {
            for p in shell.robust_triangulation(1.0).to_polygon().positions() {
                coarse.push(*p);
            }
        }
        diameter = if coarse.is_empty() {
            0.
        } else {
            coarse.diameter()
        };
    }
    if !(diameter.is_finite() && diameter > 1e-9) {
        return Err("STEP geometry has no visible extent".into());
    }
    let faces: usize = shells.iter().map(|s| s.faces.len()).sum();
    let mut tol = diameter * RELATIVE_TOLERANCE;
    for _ in 0..6 {
        let mut kept = Vec::new();
        let mut missing = 0;
        for shell in &shells {
            let meshed = shell.robust_triangulation(tol);
            for (face, mesh) in shell.faces.iter().zip(&meshed.faces) {
                match &mesh.surface {
                    Some(poly) if face_follows_surface(&face.surface, poly, tol) => {
                        kept.push(poly.clone())
                    }
                    _ => missing += 1,
                }
            }
        }
        if missing as f64 > faces as f64 * MAX_MISSING_SHARE || kept.is_empty() {
            return Err("The STEP geometry could not be meshed reliably".into());
        }
        let count: usize = kept.iter().map(|p| p.faces().triangle_iter().count()).sum();
        if count <= MAX_TRIANGLES {
            let mut triangles = Vec::with_capacity(count);
            for poly in &kept {
                let pos = poly.positions();
                for tri in poly.faces().triangle_iter() {
                    triangles.push(tri.map(|v| {
                        let p = pos[v.pos];
                        [p.x as f32, p.y as f32, p.z as f32]
                    }));
                }
            }
            if triangles.is_empty() {
                return Err("The STEP geometry could not be meshed".into());
            }
            return Ok(Tessellation {
                triangles,
                missing_faces: missing as u32,
                faces: faces as u32,
                missing_bodies: missing_bodies as u32,
                bodies: ids.len() as u32,
                assembly,
            });
        }
        // triangle count falls roughly with 1/tolerance
        tol *= (count as f64 / MAX_TRIANGLES as f64 * 1.3).max(1.5);
    }
    Err(super::too_many_triangles())
}

/// Whether a face's mesh lies on its surface. The kernel can mis-trim faces on periodic
/// surfaces, producing triangles that cut straight through the part; their centroid is far from
/// the surface point at the triangle's mean parameter, while a correct triangle stays within
/// the meshing tolerance. Faces without parameter coordinates cannot be checked and pass.
fn face_follows_surface(
    surface: &truck_stepio::r#in::alias::Surface,
    poly: &truck_meshalgo::prelude::PolygonMesh,
    tol: f64,
) -> bool {
    use truck_meshalgo::prelude::*;
    let (pos, uv) = (poly.positions(), poly.uv_coords());
    poly.faces().triangle_iter().all(|t| {
        let (Some(a), Some(b), Some(c)) = (t[0].uv, t[1].uv, t[2].uv) else {
            return true;
        };
        let [p, q, r] = t.map(|v| pos[v.pos]);
        let centroid = Point3::from_vec((p.to_vec() + q.to_vec() + r.to_vec()) / 3.);
        let mean = (uv[a] + uv[b] + uv[c]) / 3.;
        let deviation = surface.subs(mean.x, mean.y).distance(centroid);
        let edge = p.distance(q).max(q.distance(r)).max(r.distance(p));
        deviation <= 4. * tol || deviation <= 0.1 * edge
    })
}

/// Replace empty aggregates `()` in parameter lists with `$` (unset). They are valid STEP —
/// CAD exporters write `STYLED_ITEM('',(),#5)` — but the parser rejects them. Typed empty
/// parameter lists such as `PLANE_ANGLE_UNIT()` follow a keyword and are kept.
fn fix_empty_lists(text: &str) -> std::borrow::Cow<'_, str> {
    let b = text.as_bytes();
    let mut out: Option<Vec<u8>> = None;
    let (mut in_string, mut in_comment) = (false, false);
    let mut last = 0u8; // last significant byte outside strings and comments
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if in_comment {
            if c == b'*' && b.get(i + 1) == Some(&b'/') {
                in_comment = false;
                if let Some(o) = out.as_mut() {
                    o.extend_from_slice(b"*/");
                }
                i += 2;
                continue;
            }
        } else if in_string {
            if c == b'\'' {
                in_string = false; // a doubled quote reopens on the next byte
            }
        } else if c == b'\'' {
            in_string = true;
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            in_comment = true;
            if let Some(o) = out.as_mut() {
                o.extend_from_slice(b"/*");
            }
            i += 2;
            continue;
        } else if c == b'(' && matches!(last, b'(' | b',') {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) == Some(&b')') {
                let o = out.get_or_insert_with(|| b[..i].to_vec());
                o.push(b'$');
                last = b'$';
                i = j + 1;
                continue;
            }
        }
        if !in_comment && !in_string && !c.is_ascii_whitespace() {
            last = c;
        }
        if let Some(o) = out.as_mut() {
            o.push(c);
        }
        i += 1;
    }
    match out {
        // only ASCII bytes were replaced, so the text is still valid UTF-8
        Some(o) => String::from_utf8(o).map_or(std::borrow::Cow::Borrowed(text), Into::into),
        None => std::borrow::Cow::Borrowed(text),
    }
}

// ------------------------------------------------------------------------------ protocol

fn encode(result: &Result<Tessellation, String>) -> Vec<u8> {
    match result {
        Ok(t) => {
            let mut out = Vec::with_capacity(HEADER + t.triangles.len() * 36);
            out.extend_from_slice(MAGIC_OK);
            let counts = [
                t.triangles.len() as u32,
                t.missing_faces,
                t.faces,
                t.missing_bodies,
                t.bodies,
                u32::from(t.assembly),
            ];
            for n in counts {
                out.extend(n.to_le_bytes());
            }
            for v in t.triangles.iter().flatten().flatten() {
                out.extend(v.to_le_bytes());
            }
            out
        }
        Err(message) => {
            let mut out = MAGIC_ERR.to_vec();
            out.extend(message.bytes().take(512));
            out
        }
    }
}

fn decode(reply: &[u8]) -> Result<Tessellation, String> {
    if let Some(message) = reply.strip_prefix(MAGIC_ERR) {
        return Err(String::from_utf8_lossy(message).into_owned());
    }
    let invalid = || "The STEP helper sent an invalid reply".to_string();
    let body = reply
        .strip_prefix(MAGIC_OK)
        .filter(|b| b.len() >= HEADER - MAGIC_OK.len())
        .ok_or_else(invalid)?;
    let word = |i: usize| u32::from_le_bytes(body[i * 4..i * 4 + 4].try_into().unwrap());
    let count = word(0) as usize;
    let (missing_faces, faces, missing_bodies, bodies) = (word(1), word(2), word(3), word(4));
    let flags = word(5);
    let data = &body[HEADER - MAGIC_OK.len()..];
    if count > MAX_TRIANGLES
        || data.len() != count * 36
        || missing_faces > faces
        || missing_bodies > bodies
        || flags > 1
    {
        return Err(invalid());
    }
    let floats: Vec<f32> = data
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    Ok(Tessellation {
        triangles: floats
            .chunks_exact(9)
            .map(|t| [[t[0], t[1], t[2]], [t[3], t[4], t[5]], [t[6], t[7], t[8]]])
            .collect(),
        missing_faces,
        faces,
        missing_bodies,
        bodies,
        assembly: flags & 1 != 0,
    })
}

/// Run `program args…` with `input` on stdin and return its stdout (at most [`MAX_REPLY`]
/// bytes). Niced, memory-limited, in its own process group, killed with its parent thread,
/// on `timeout` and on cancellation.
fn run_helper(
    program: &Path,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("RAYON_NUM_THREADS", "4")
        .env("MALLOC_ARENA_MAX", "2")
        .process_group(0);
    // SAFETY: only async-signal-safe syscalls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            // Niceness is best effort; the kill-with-parent and memory limits are not: if one
            // cannot be set, the helper does not start.
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            let fail = || Err(std::io::Error::last_os_error());
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return fail();
            }
            // never raise a lower limit the user already has (that would fail with EPERM)
            let mut memory = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_AS, &mut memory) != 0 {
                return fail();
            }
            let cap = (MEMORY_LIMIT as libc::rlim_t).min(memory.rlim_max);
            memory.rlim_cur = cap;
            memory.rlim_max = cap;
            let no_core = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &memory) != 0
                || libc::setrlimit(libc::RLIMIT_CORE, &no_core) != 0
            {
                return fail();
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start the STEP helper: {e}"))?;
    let pid = child.id() as i32;
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let overflow = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Feed and drain on helper threads so neither pipe can stall the wait below; killing
        // the child closes both pipes and ends these threads.
        scope.spawn(move || {
            if let Some(stdin) = stdin.as_mut() {
                let _ = stdin.write_all(input);
            }
            drop(stdin);
        });
        let overflow = &overflow;
        let reader = scope.spawn(move || {
            let mut reply = Vec::new();
            if let Some(stdout) = stdout {
                let _ = stdout.take(MAX_REPLY as u64 + 1).read_to_end(&mut reply);
            }
            if reply.len() > MAX_REPLY {
                overflow.store(true, Ordering::Relaxed);
            }
            reply
        });
        let start = Instant::now();
        let mut sleep = Duration::from_millis(5);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => break Err(e.to_string()),
            }
            let cancelled = cancel.load(Ordering::Relaxed);
            let flooded = overflow.load(Ordering::Relaxed);
            if cancelled || flooded || start.elapsed() >= timeout {
                // SAFETY: plain kill(2) on the child's own process group.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                break Err(if cancelled {
                    "Cancelled".into()
                } else if flooded {
                    "The STEP helper sent an invalid reply".into()
                } else {
                    "Meshing this STEP file took too long".into()
                });
            }
            std::thread::sleep(sleep);
            sleep = (sleep * 2).min(Duration::from_millis(50));
        };
        let reply = reader.join().unwrap_or_default();
        let status = status?;
        if reply.len() > MAX_REPLY {
            return Err("The STEP helper sent an invalid reply".into());
        }
        if !status.success() && !reply.starts_with(MAGIC_ERR) {
            return Err("The STEP geometry could not be meshed".into());
        }
        Ok(reply)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A truck-exported cylinder with an empty style list as written by commercial exporters.
    pub(crate) const CYLINDER: &str = include_str!("testdata/cylinder.step");

    #[test]
    fn empty_lists_become_unset() {
        assert_eq!(
            fix_empty_lists("#1=STYLED_ITEM('',(),#2);"),
            "#1=STYLED_ITEM('',$,#2);"
        );
        assert_eq!(fix_empty_lists("#1=A(( ),( ) , #2);"), "#1=A($,$ , #2);");
        assert_eq!(fix_empty_lists("#1=A((()));"), "#1=A(($));");
        // typed empty parameter lists, strings and comments are untouched
        for keep in [
            "#3=(NAMED_UNIT(*)PLANE_ANGLE_UNIT()SI_UNIT($,.RADIAN.));",
            "#1=A('x,()','it''s (),',#2);",
            "/* (,()) */ #1=A(#2);",
        ] {
            assert_eq!(fix_empty_lists(keep), keep);
        }
        assert!(matches!(
            fix_empty_lists("#1=A(#2);"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn tessellates_a_cylinder() {
        assert!(
            CYLINDER.contains(",(),"),
            "fixture must keep the empty list"
        );
        let t = tessellate(CYLINDER).unwrap();
        assert_eq!(
            (t.missing_faces, t.faces, t.missing_bodies, t.bodies),
            (0, 5, 0, 1)
        );
        assert_eq!(t.note(), None);
        // an assembly usage marks the model, since its placements are not applied
        let assembly = CYLINDER.replace(
            "ENDSEC;\nEND-ISO",
            "#9998 = NEXT_ASSEMBLY_USAGE_OCCURRENCE('','','',#5,#5,$);\nENDSEC;\nEND-ISO",
        );
        assert!(assembly.contains("#9998"));
        assert!(tessellate(&assembly).unwrap().assembly);
        let tris = t.triangles;
        assert!(
            tris.len() > 50 && tris.len() <= MAX_TRIANGLES,
            "{}",
            tris.len()
        );
        // radius 1, height 2 around the y axis
        let (mut min, mut max) = ([f32::MAX; 3], [f32::MIN; 3]);
        for p in tris.iter().flatten() {
            for i in 0..3 {
                min[i] = min[i].min(p[i]);
                max[i] = max[i].max(p[i]);
            }
        }
        for (i, (lo, hi)) in [(-1., 1.), (0., 2.), (-1., 1.)].into_iter().enumerate() {
            assert!(
                (min[i] - lo).abs() < 0.02 && (max[i] - hi).abs() < 0.02,
                "{min:?} {max:?}"
            );
        }
        let empty = "ISO-10303-21;\nHEADER;\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n";
        assert!(tessellate(empty).is_err());
        assert!(tessellate("not step").is_err());
    }

    #[test]
    fn meshes_that_leave_their_surface_are_detected() {
        use truck_meshalgo::prelude::*;
        let text = fix_empty_lists(CYLINDER);
        let exchange = ruststep::parser::parse(&text).unwrap();
        let table = truck_stepio::r#in::Table::from_data_section(&exchange.data[0]);
        let shell = table
            .to_compressed_shell(table.shell.values().next().unwrap())
            .unwrap();
        let tol = 0.01;
        let meshed = shell.robust_triangulation(tol);
        // the curved side wall: the face with the most triangles
        let (face, mesh) = shell
            .faces
            .iter()
            .zip(&meshed.faces)
            .max_by_key(|(_, m)| m.surface.as_ref().map_or(0, |p| p.faces().len()))
            .unwrap();
        let mut poly = mesh.surface.clone().unwrap();
        assert!(face_follows_surface(&face.surface, &poly, tol));
        // Move one vertex to the far side of the cylinder, as a mis-trimmed face would: its
        // triangles now cut through the solid.
        let p = poly.positions()[0];
        poly.positions_mut()[0] = Point3::new(-p.x, p.y, -p.z);
        assert!(!face_follows_surface(&face.surface, &poly, tol));
    }

    #[test]
    fn protocol_round_trip_and_validation() {
        let t = Tessellation {
            triangles: vec![[[0., 1., 2.], [3., 4., 5.], [6., 7., 8.]]],
            missing_faces: 1,
            faces: 7,
            missing_bodies: 2,
            bodies: 9,
            assembly: true,
        };
        assert_eq!(
            t.note().unwrap(),
            "2 of 9 bodies and 1 of 7 faces could not be meshed and are not shown · \
             Assembly: parts are shown at their own origins, not where they are placed"
        );
        let encoded = encode(&Ok(t));
        let decoded = decode(&encoded).unwrap();
        assert_eq!(
            (
                decoded.missing_faces,
                decoded.faces,
                decoded.missing_bodies,
                decoded.bodies
            ),
            (1, 7, 2, 9)
        );
        assert!(decoded.assembly);
        assert_eq!(decoded.triangles[0][2], [6., 7., 8.]);
        assert_eq!(decode(&encode(&Err("nope".into()))).unwrap_err(), "nope");
        let mut bad = encoded.clone();
        bad.pop();
        assert!(decode(&bad).is_err());
        assert!(decode(b"garbage").is_err());
        let mut lying = MAGIC_OK.to_vec();
        for n in [u32::MAX, 0, 0, 0, 0, 0] {
            lying.extend(n.to_le_bytes());
        }
        assert!(decode(&lying).is_err());
        let mut more_missing = encoded;
        more_missing[12..16].copy_from_slice(&9u32.to_le_bytes());
        assert!(decode(&more_missing).is_err());
    }

    #[test]
    fn helper_runner_limits() {
        let sh = Path::new("/bin/sh");
        let cancel = AtomicBool::new(false);
        // stdin reaches the child and stdout comes back
        let echo = run_helper(sh, &["-c", "cat"], b"hello", TIMEOUT, &cancel).unwrap();
        assert_eq!(echo, b"hello");
        // a large input does not deadlock against a child that never reads it
        let big = vec![b'x'; 4 * 1024 * 1024];
        assert!(run_helper(sh, &["-c", "exit 3"], &big, TIMEOUT, &cancel).is_err());
        // timeout and cancellation kill the child promptly
        let t = Instant::now();
        let slow = run_helper(
            sh,
            &["-c", "sleep 30"],
            b"",
            Duration::from_millis(200),
            &cancel,
        );
        assert_eq!(slow.unwrap_err(), "Meshing this STEP file took too long");
        let cancelled = run_helper(
            sh,
            &["-c", "sleep 30"],
            b"",
            TIMEOUT,
            &AtomicBool::new(true),
        );
        assert_eq!(cancelled.unwrap_err(), "Cancelled");
        assert!(t.elapsed() < Duration::from_secs(15));
        // oversized replies are rejected without waiting for the timeout
        let flood = format!("head -c {} /dev/zero", MAX_REPLY + 10);
        let flooded = run_helper(sh, &["-c", &flood], b"", TIMEOUT, &cancel);
        assert_eq!(
            flooded.unwrap_err(),
            "The STEP helper sent an invalid reply"
        );
        assert!(t.elapsed() < Duration::from_secs(15));
    }
}
