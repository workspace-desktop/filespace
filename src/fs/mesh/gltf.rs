//! glTF 2.0 (`.gltf` JSON and binary `.glb`) geometry reader.
//!
//! Buffers come from the GLB binary chunk, `data:` URIs, or — for `.gltf` only — relative
//! files inside the model's folder. Images, textures and materials are never read.
use super::{MAX_FILE, Model, Triangles, finish, read_bounded};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};

/// Total bytes of external and `data:` URI buffers loaded for one model.
const MAX_BUFFERS: u64 = 64 * 1024 * 1024;
/// Deepest node hierarchy followed.
const MAX_DEPTH: usize = 64;
/// Vertices transformed across all mesh instances (nodes can reuse one mesh many times).
const MAX_INSTANCED_VERTICES: usize = 4 * super::MAX_VERTICES;
/// JSON objects and arrays accepted. Parsing expands each empty `{}` into a full glTF struct
/// (about 70 times its size), so a 32 MiB file of them could need gigabytes.
const MAX_JSON_CONTAINERS: usize = 200_000;
/// JSON values accepted in all. Every invalid index (`"nodes":[0,0,…]` with no nodes) becomes
/// a validation error with its own path, so millions of small scalars could need gigabytes.
const MAX_JSON_VALUES: usize = 1_000_000;
/// Buffers declared; real models use a handful.
const MAX_BUFFER_COUNT: usize = 1024;
/// Node visits; a malformed node graph can reference children many times at every level.
const MAX_VISITS: usize = 100_000;

/// Work left for one model.
struct Budget {
    vertices: usize,
    visits: usize,
}

/// `path` is the `.gltf` file's location (for relative buffers); `None` for `.glb`.
pub(super) fn parse(
    data: &[u8],
    path: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<Model, String> {
    let (containers, values) = json_shape(json_chunk(data));
    if containers > MAX_JSON_CONTAINERS || values > MAX_JSON_VALUES {
        return Err("glTF structure exceeds the preview limit".into());
    }
    // Validation does work proportional to the data it checks, without a way to cancel it:
    // for every primitive it copies the POSITION accessor's min/max arrays. Parse first,
    // refuse shapes no valid model has, then validate.
    let unchecked = ::gltf::Gltf::from_slice_without_validation(data).map_err(gltf_error)?;
    let json = unchecked.document.as_json();
    // a bound holds one number per component; MAT4, the largest type, has 16. Nested arrays
    // or strings would be cloned in full for every primitive, so only plain numbers pass.
    let short = |v: &Option<::gltf::json::Value>| {
        v.as_ref().is_none_or(|v| {
            v.as_array()
                .is_some_and(|a| a.len() <= 16 && a.iter().all(|n| n.is_number()))
        })
    };
    if !json
        .accessors
        .iter()
        .all(|a| short(&a.min) && short(&a.max))
    {
        return Err("Invalid glTF: accessor bounds are not a short list of numbers".into());
    }
    let primitives: usize = json.meshes.iter().map(|m| m.primitives.len()).sum();
    if primitives > MAX_VISITS {
        return Err("glTF declares too many primitives".into());
    }
    let gltf = ::gltf::Gltf {
        document: ::gltf::Document::from_json(unchecked.document.into_json())
            .map_err(gltf_error)?,
        blob: unchecked.blob,
    };
    if gltf.document.buffers().len() > MAX_BUFFER_COUNT {
        return Err("glTF declares too many buffers".into());
    }
    let mut loaded = 0u64;
    let mut dependencies = Vec::new();
    // Buffer data is stored once and referenced by index: buffers may name the same file, and
    // the GLB binary chunk (`None`) is shared rather than copied.
    let mut store: Vec<Vec<u8>> = Vec::new();
    let mut slots: Vec<Option<usize>> = Vec::new();
    // external files already read, by resolved path, with their index in `store`
    let mut files: Vec<(std::path::PathBuf, usize)> = Vec::new();
    for buffer in gltf.document.buffers() {
        let bytes = match buffer.source() {
            ::gltf::buffer::Source::Bin => {
                let blob = gltf.blob.as_deref().ok_or("glTF binary chunk is missing")?;
                if blob.len() < buffer.length() {
                    return Err("glTF buffer is shorter than declared".into());
                }
                slots.push(None);
                continue;
            }
            ::gltf::buffer::Source::Uri(uri) => {
                if let Some(rest) = uri.strip_prefix("data:") {
                    let (_, payload) = rest
                        .split_once(";base64,")
                        .ok_or("Unsupported glTF data URI")?;
                    base64(payload).ok_or("Invalid glTF data URI")?
                } else {
                    let dir = path
                        .and_then(Path::parent)
                        .ok_or("GLB files cannot reference external buffers")?;
                    let rel =
                        relative_uri(uri).ok_or("glTF buffer is outside the model's folder")?;
                    // resolve symlinks too: the buffer must really live inside the folder
                    let listed = dir.join(rel);
                    let file = listed
                        .canonicalize()
                        .map_err(|e| format!("glTF buffer: {e}"))?;
                    let root = dir.canonicalize().map_err(|e| e.to_string())?;
                    if !file.starts_with(&root) {
                        return Err("glTF buffer is outside the model's folder".into());
                    }
                    if let Some(&(_, index)) = files.iter().find(|(f, _)| *f == file) {
                        if store[index].len() < buffer.length() {
                            return Err("glTF buffer is shorter than declared".into());
                        }
                        slots.push(Some(index));
                        continue;
                    }
                    files.push((file.clone(), store.len()));
                    // recorded as the folder listing names it, so edits refresh the preview
                    dependencies.extend(super::Dependency::of(&listed));
                    read_bounded(&file, MAX_FILE)?
                }
            }
        };
        loaded += bytes.len() as u64;
        if loaded > MAX_BUFFERS {
            return Err("glTF buffers exceed the preview limit".into());
        }
        if bytes.len() < buffer.length() {
            return Err("glTF buffer is shorter than declared".into());
        }
        slots.push(Some(store.len()));
        store.push(bytes);
    }
    let blob = gltf.blob.as_deref().unwrap_or_default();
    let buffers: Vec<&[u8]> = slots
        .iter()
        .map(|slot| slot.map_or(blob, |i| store[i].as_slice()))
        .collect();
    let mut triangles = Triangles::new();
    let mut budget = Budget {
        vertices: MAX_INSTANCED_VERTICES,
        visits: MAX_VISITS,
    };
    let roots: Vec<_> = match gltf
        .document
        .default_scene()
        .or_else(|| gltf.document.scenes().next())
    {
        Some(scene) => scene.nodes().collect(),
        // no scenes: draw every mesh once, untransformed
        None => {
            for mesh in gltf.document.meshes() {
                add_mesh(
                    &mesh,
                    IDENTITY,
                    &buffers,
                    &mut triangles,
                    &mut budget,
                    cancel,
                )?;
            }
            Vec::new()
        }
    };
    for node in roots {
        visit(
            &node,
            IDENTITY,
            0,
            &buffers,
            &mut triangles,
            &mut budget,
            cancel,
        )?;
    }
    let mut model = finish(triangles.0)?;
    model.dependencies = dependencies;
    Ok(model)
}

type Mat4 = [[f32; 4]; 4];
const IDENTITY: Mat4 = [
    [1., 0., 0., 0.],
    [0., 1., 0., 0.],
    [0., 0., 1., 0.],
    [0., 0., 0., 1.],
];

/// Column-major product `a * b`, as glTF stores matrices.
fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.; 4]; 4];
    for (c, col) in out.iter_mut().enumerate() {
        for (r, v) in col.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[k][r] * b[c][k]).sum();
        }
    }
    out
}

fn apply(m: &Mat4, p: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|r| m[0][r] * p[0] + m[1][r] * p[1] + m[2][r] * p[2] + m[3][r])
}

fn visit(
    node: &::gltf::Node,
    parent: Mat4,
    depth: usize,
    buffers: &[&[u8]],
    out: &mut Triangles,
    budget: &mut Budget,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("glTF node hierarchy is too deep".into());
    }
    budget.visits = budget
        .visits
        .checked_sub(1)
        .ok_or("glTF node hierarchy exceeds the preview limit")?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let world = mul(&parent, &node.transform().matrix());
    if let Some(mesh) = node.mesh() {
        add_mesh(&mesh, world, buffers, out, budget, cancel)?;
    }
    for child in node.children() {
        visit(&child, world, depth + 1, buffers, out, budget, cancel)?;
    }
    Ok(())
}

fn add_mesh(
    mesh: &::gltf::Mesh,
    world: Mat4,
    buffers: &[&[u8]],
    out: &mut Triangles,
    budget: &mut Budget,
    cancel: &AtomicBool,
) -> Result<(), String> {
    use ::gltf::mesh::Mode;
    for primitive in mesh.primitives() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        // primitives count as visits: a mesh with many skipped primitives, instanced by
        // many nodes, would otherwise cost time without using any other budget
        budget.visits = budget
            .visits
            .checked_sub(1)
            .ok_or("glTF node hierarchy exceeds the preview limit")?;
        let mode = primitive.mode();
        if !matches!(
            mode,
            Mode::Triangles | Mode::TriangleStrip | Mode::TriangleFan
        ) {
            continue; // points and lines have no surface to shade
        }
        let reader = primitive.reader(|b| buffers.get(b.index()).copied());
        let Some(positions) = reader.read_positions() else {
            continue;
        };
        if positions.len() > super::MAX_VERTICES {
            return Err(format!(
                "Model exceeds the {} vertex preview limit",
                super::MAX_VERTICES
            ));
        }
        budget.vertices = budget
            .vertices
            .checked_sub(positions.len())
            .ok_or("glTF instances exceed the preview limit")?;
        let points: Vec<[f32; 3]> = positions.map(|p| apply(&world, p)).collect();
        // Accessor counts are declared, not backed by data (sparse accessors need none), so
        // bound them before reading: a strip or fan needs at most two more indices than triangles.
        let max_indices = 3 * super::MAX_TRIANGLES + 2;
        let indices: Vec<u32> = match reader.read_indices() {
            Some(indices) => indices.into_u32().take(max_indices + 1).collect(),
            None => (0..points.len() as u32).take(max_indices + 1).collect(),
        };
        if indices.len() > max_indices {
            return Err(super::too_many_triangles());
        }
        let get = |i: u32| {
            points
                .get(i as usize)
                .copied()
                .ok_or_else(|| "glTF index references a missing vertex".to_string())
        };
        match mode {
            Mode::Triangles => {
                for t in indices.chunks_exact(3) {
                    out.push([get(t[0])?, get(t[1])?, get(t[2])?])?;
                }
            }
            Mode::TriangleStrip => {
                for (i, t) in indices.windows(3).enumerate() {
                    let (a, b) = if i % 2 == 0 {
                        (t[0], t[1])
                    } else {
                        (t[1], t[0])
                    };
                    out.push([get(a)?, get(b)?, get(t[2])?])?;
                }
            }
            _ => {
                for t in indices.windows(2).skip(1) {
                    out.push([get(indices[0])?, get(t[0])?, get(t[1])?])?;
                }
            }
        }
    }
    Ok(())
}

/// A one-line message for a glTF error. Validation lists every invalid object; only the
/// first is formatted.
fn gltf_error(e: ::gltf::Error) -> String {
    // validation lists every invalid object; format only the first
    let first = match &e {
        ::gltf::Error::Validation(errors) => errors
            .first()
            .map(|(path, error)| format!("{path}: {error}"))
            .unwrap_or_default(),
        other => other.to_string(),
    };
    format!(
        "Invalid glTF: {}",
        first
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>()
    )
}

/// The JSON part of a `.gltf` file or GLB container (the whole input if it is not a GLB).
fn json_chunk(data: &[u8]) -> &[u8] {
    if data.len() >= 20 && data.starts_with(b"glTF") && &data[16..20] == b"JSON" {
        let len = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
        return &data[20..data.len().min(20usize.saturating_add(len))];
    }
    data
}

/// Objects and arrays, and all values, in JSON text: `{`/`[` outside strings, plus the
/// separating commas (each value after the first in a container follows one).
fn json_shape(json: &[u8]) -> (usize, usize) {
    let (mut containers, mut commas) = (0, 0);
    let (mut in_string, mut escaped) = (false, false);
    for &b in json {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' | b'[' => containers += 1,
                b',' => commas += 1,
                _ => {}
            }
        }
    }
    (containers, containers + commas)
}

/// A percent-decoded relative path with only normal components, or `None`.
fn relative_uri(uri: &str) -> Option<std::path::PathBuf> {
    let mut bytes = Vec::with_capacity(uri.len());
    let mut it = uri.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex = [it.next()?, it.next()?];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    let decoded = String::from_utf8(bytes).ok()?;
    if decoded.contains(':') || decoded.contains('\\') || decoded.contains('\0') {
        return None; // URL schemes, Windows paths
    }
    let path = Path::new(&decoded);
    // `./scene.bin` is as local as `scene.bin`; `..`, roots and prefixes are not
    let path: std::path::PathBuf = path
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    path.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then(|| path.to_path_buf())
        .filter(|p| p.components().next().is_some())
}

/// Standard base64 (padding optional, whitespace ignored).
fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            c if c.is_ascii_whitespace() => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One quad (two triangles) as 4 positions + 6 u16 indices.
    fn quad_buffer() -> Vec<u8> {
        let mut b = Vec::new();
        for p in [[0f32, 0., 0.], [2., 0., 0.], [2., 2., 0.], [0., 2., 0.]] {
            for v in p {
                b.extend(v.to_le_bytes());
            }
        }
        for i in [0u16, 1, 2, 0, 2, 3] {
            b.extend(i.to_le_bytes());
        }
        b
    }

    fn json(uri: Option<&str>, translate: bool) -> String {
        let uri = uri.map(|u| format!(r#","uri":"{u}""#)).unwrap_or_default();
        let node = if translate {
            r#"{"mesh":0,"translation":[10,0,0]},{"mesh":0}"#
        } else {
            r#"{"mesh":0}"#
        };
        let nodes = if translate { "[0,1]" } else { "[0]" };
        format!(
            r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":{nodes}}}],
            "nodes":[{node}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1}}]}}],
            "buffers":[{{"byteLength":60{uri}}}],
            "bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":48}},
                           {{"buffer":0,"byteOffset":48,"byteLength":12}}],
            "accessors":[{{"bufferView":0,"componentType":5126,"count":4,"type":"VEC3",
                           "min":[0,0,0],"max":[2,2,0]}},
                         {{"bufferView":1,"componentType":5123,"count":6,"type":"SCALAR"}}]}}"#
        )
    }

    fn encode64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for c in bytes.chunks(3) {
            let n = c
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
            for i in 0..4 {
                s.push(if i <= c.len() {
                    A[(n >> (18 - 6 * i)) as usize & 63] as char
                } else {
                    '='
                });
            }
        }
        s
    }

    fn glb(json: &str, bin: &[u8]) -> Vec<u8> {
        let mut j = json.as_bytes().to_vec();
        while !j.len().is_multiple_of(4) {
            j.push(b' ');
        }
        let mut b = bin.to_vec();
        while !b.len().is_multiple_of(4) {
            b.push(0);
        }
        let mut out = b"glTF".to_vec();
        out.extend(2u32.to_le_bytes());
        out.extend(((12 + 8 + j.len() + 8 + b.len()) as u32).to_le_bytes());
        out.extend((j.len() as u32).to_le_bytes());
        out.extend(b"JSON");
        out.extend(j);
        out.extend((b.len() as u32).to_le_bytes());
        out.extend(b"BIN\0");
        out.extend(b);
        out
    }

    #[test]
    fn embedded_binary_and_external_buffers_agree() {
        let cancel = AtomicBool::new(false);
        let data_uri = format!(
            "data:application/octet-stream;base64,{}",
            encode64(&quad_buffer())
        );
        let embedded = parse(json(Some(&data_uri), false).as_bytes(), None, &cancel).unwrap();
        assert_eq!(embedded.triangles.len(), 2);
        assert_eq!(embedded.triangles[0][0], [-0.5, -0.5, 0.]);
        let binary = parse(&glb(&json(None, false), &quad_buffer()), None, &cancel).unwrap();
        assert_eq!(embedded.triangles, binary.triangles);

        let d = std::env::temp_dir().join(format!("cockpit-gltf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        std::fs::write(d.join("bin/quad data.bin"), quad_buffer()).unwrap();
        let file = d.join("m.gltf");
        let text = json(Some("bin/quad%20data.bin"), false);
        let external = parse(text.as_bytes(), Some(&file), &cancel).unwrap();
        assert_eq!(embedded.triangles, external.triangles);
        // the buffer is recorded so the Inspector can refresh when it changes
        assert_eq!(external.dependencies.len(), 1);
        let dep = &external.dependencies[0];
        assert_eq!(dep.path, d.join("bin/quad data.bin"));
        assert_eq!(dep.size, Some(60));
        assert!(!external.dependency_changed(|_| Some((dep.modified, dep.size))));
        assert!(external.dependency_changed(|_| Some((dep.modified, Some(61)))));
        assert!(
            !external.dependency_changed(|_| None),
            "unlisted files are not judged"
        );
        assert!(embedded.dependencies.is_empty());
        // buffers naming the same file share one read and one dependency
        let shared = text.replace(
            r#""buffers":[{"byteLength":60,"uri":"bin/quad%20data.bin"}]"#,
            &format!(
                r#""buffers":[{}]"#,
                vec![r#"{"byteLength":60,"uri":"bin/quad%20data.bin"}"#; 1000].join(",")
            ),
        );
        assert!(shared.contains("[{\"byteLength\":60,\"uri\":\"bin/quad%20data.bin\"},"));
        let model = parse(shared.as_bytes(), Some(&file), &cancel).unwrap();
        assert_eq!(model.dependencies.len(), 1);
        let too_many = text.replace(
            r#""buffers":[{"byteLength":60,"uri":"bin/quad%20data.bin"}]"#,
            &format!(
                r#""buffers":[{}]"#,
                vec![r#"{"byteLength":60,"uri":"bin/quad%20data.bin"}"#; MAX_BUFFER_COUNT + 1]
                    .join(",")
            ),
        );
        assert!(parse(too_many.as_bytes(), Some(&file), &cancel).is_err());
        // nothing outside the folder, and GLB files never read external files
        let dotted = json(Some("./bin/quad%20data.bin"), false);
        assert_eq!(
            parse(dotted.as_bytes(), Some(&file), &cancel)
                .unwrap()
                .triangles,
            embedded.triangles
        );
        for uri in [
            "./",
            "../m.bin",
            "/etc/passwd",
            "file:///etc/passwd",
            "bin/../../x",
        ] {
            assert!(
                parse(json(Some(uri), false).as_bytes(), Some(&file), &cancel).is_err(),
                "{uri}"
            );
        }
        assert!(parse(text.as_bytes(), None, &cancel).is_err());
        // a symlink inside the folder that points out of it is refused
        let outside =
            std::env::temp_dir().join(format!("cockpit-gltf-out-{}.bin", std::process::id()));
        std::fs::write(&outside, quad_buffer()).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("link.bin")).unwrap();
        let linked = parse(
            json(Some("link.bin"), false).as_bytes(),
            Some(&file),
            &cancel,
        );
        assert_eq!(
            linked.unwrap_err(),
            "glTF buffer is outside the model's folder"
        );
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn node_transforms_and_bad_input() {
        let cancel = AtomicBool::new(false);
        let model = parse(&glb(&json(None, true), &quad_buffer()), None, &cancel).unwrap();
        assert_eq!(model.triangles.len(), 4);
        // translated copy at x = 10..12 makes the model 12 wide, centered at x = 6
        assert_eq!(model.triangles[0][0][0], (10. - 6.) / 12.);
        // buffer shorter than declared, truncated GLB, garbage
        assert!(
            parse(
                &glb(&json(None, false), &quad_buffer()[..40]),
                None,
                &cancel
            )
            .is_err()
        );
        assert!(
            parse(
                &glb(&json(None, false), &quad_buffer())[..30],
                None,
                &cancel
            )
            .is_err()
        );
        assert!(parse(b"{}", None, &cancel).is_err());
        // many buffers sharing the binary chunk are not copied, and node fan-out is bounded
        let shared = json(None, false).replace(
            r#""buffers":[{"byteLength":60}]"#,
            &format!(
                r#""buffers":[{}]"#,
                vec![r#"{"byteLength":60}"#; 1000].join(",")
            ),
        );
        assert!(parse(&glb(&shared, &quad_buffer()), None, &cancel).is_ok());
        let mut nodes = vec![r#"{"mesh":0}"#.to_string()];
        for i in 1..=40 {
            nodes.push(format!(r#"{{"children":[{},{}]}}"#, i - 1, i - 1));
        }
        let fan = json(None, false)
            .replace(
                r#""nodes":[{"mesh":0}]"#,
                &format!(r#""nodes":[{}]"#, nodes.join(",")),
            )
            .replace(
                r#""scenes":[{"nodes":[0]}]"#,
                r#""scenes":[{"nodes":[40]}]"#,
            );
        let t = std::time::Instant::now();
        let err = parse(&glb(&fan, &quad_buffer()), None, &cancel).unwrap_err();
        assert!(err.contains("exceed"), "{err}");
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        // a sparse index accessor declares a huge count without data: refused, not allocated
        let sparse = json(None, false).replace(
            r#"{"bufferView":1,"componentType":5123,"count":6,"type":"SCALAR"}"#,
            r#"{"componentType":5123,"count":1099511627776,"type":"SCALAR",
               "sparse":{"count":1,"indices":{"bufferView":1,"componentType":5123},
                         "values":{"bufferView":1,"componentType":5123}}}"#,
        );
        assert!(sparse.contains("1099511627776"));
        assert!(parse(&glb(&sparse, &quad_buffer()), None, &cancel).is_err());
        // structure that would expand to gigabytes is refused before parsing, and the
        // validation error shown to the user stays short
        let nodes = format!(
            r#"{{"asset":{{"version":"2.0"}},"nodes":[{}]}}"#,
            vec!["{}"; MAX_JSON_CONTAINERS].join(",")
        );
        assert_eq!(
            parse(nodes.as_bytes(), None, &cancel).unwrap_err(),
            "glTF structure exceeds the preview limit"
        );
        // so are millions of scalar references, which validation would turn into errors
        let refs = format!(
            r#"{{"asset":{{"version":"2.0"}},"scenes":[{{"nodes":[{}]}}]}}"#,
            vec!["0"; MAX_JSON_VALUES].join(",")
        );
        assert_eq!(
            parse(refs.as_bytes(), None, &cancel).unwrap_err(),
            "glTF structure exceeds the preview limit"
        );
        assert_eq!(json_shape(br#"{"a":["{[,",{"b":"\"{,"},1]}"#), (3, 5));
        assert_eq!(
            json_shape(json_chunk(&glb(&json(None, false), b"{{{{[[[[,,,,"))),
            json_shape(json(None, false).as_bytes())
        );
        let invalid = format!(
            r#"{{"asset":{{"version":"2.0"}},"accessors":[{}]}}"#,
            vec![r#"{"componentType":5126,"count":1,"type":"VEC3","bufferView":99}"#; 2000]
                .join(",")
        );
        let err = parse(invalid.as_bytes(), None, &cancel).unwrap_err();
        assert!(
            err.len() < 300 && err.starts_with("Invalid glTF"),
            "{} bytes",
            err.len()
        );
        // long accessor bounds shared by many primitives would make validation slow
        let long_bounds = json(None, false)
            .replace(
                r#""min":[0,0,0],"max":[2,2,0]"#,
                &format!(r#""min":[{0}],"max":[{0}]"#, vec!["0"; 100_000].join(",")),
            )
            .replace(
                r#""meshes":[{"primitives":[{"attributes":{"POSITION":0},"indices":1}]}]"#,
                &format!(
                    r#""meshes":[{{"primitives":[{}]}}]"#,
                    vec![r#"{"attributes":{"POSITION":0},"indices":1}"#; 300].join(",")
                ),
            );
        assert!(long_bounds.contains(&"0,".repeat(1000)));
        assert_eq!(long_bounds.matches("POSITION").count(), 300);
        let t = std::time::Instant::now();
        let err = parse(&glb(&long_bounds, &quad_buffer()), None, &cancel).unwrap_err();
        assert!(err.contains("accessor bounds"), "{err}");
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        // so are short bounds that nest a long array or a long string inside
        for inner in [
            format!("[{}]", vec!["0"; 100_000].join(",")),
            format!("\"{}\"", "x".repeat(1_000_000)),
        ] {
            let nested = long_bounds.replace(
                &format!(r#""min":[{0}],"max":[{0}]"#, vec!["0"; 100_000].join(",")),
                &format!(r#""min":[{inner},0,0],"max":[2,2,0]"#),
            );
            assert!(nested.contains(&inner));
            let t = std::time::Instant::now();
            let err = parse(&glb(&nested, &quad_buffer()), None, &cancel).unwrap_err();
            assert!(err.contains("accessor bounds"), "{err}");
            assert!(t.elapsed() < std::time::Duration::from_secs(1));
        }
        assert_eq!(base64("aGk=").unwrap(), b"hi");
        assert!(base64("a*").is_none());
    }
}
