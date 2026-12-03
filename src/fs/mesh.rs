//! Bounded geometry-only 3D model readers for the Inspector preview.
//!
//! OBJ, STL, PLY, glTF/GLB and 3MF are parsed in-process with explicit size, vertex and
//! triangle limits. STEP files describe exact (B-rep) geometry that must be tessellated, which
//! is done in a short-lived helper process (see [`step`]). No material files, textures or
//! other external assets are opened, except the same-folder buffers of a `.gltf` file.
use std::{
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
mod gltf;
mod ply;
pub mod step;
mod threemf;

pub const MAX_TRIANGLES: usize = 20_000;
const MAX_VERTICES: usize = 100_000;
/// Largest model file read for a preview.
const MAX_FILE: u64 = 32 * 1024 * 1024;

#[derive(Debug)]
pub struct Model {
    pub triangles: Vec<[[f32; 3]; 3]>,
    /// Caveat shown with the preview, e.g. faces that could not be meshed.
    pub note: Option<String>,
    /// Other files the geometry was read from (a `.gltf` file's buffers), so the preview can
    /// be refreshed when they change.
    pub dependencies: Vec<Dependency>,
}

/// A file a model was read from, with its size and modification time at that point (as a
/// folder listing reports them).
#[derive(Debug, Clone, PartialEq)]
pub struct Dependency {
    pub path: std::path::PathBuf,
    pub modified: Option<std::time::SystemTime>,
    pub size: Option<u64>,
}

impl Dependency {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let entry = crate::model::Entry::from_path(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            modified: entry.modified,
            size: entry.size,
        })
    }
}

impl Model {
    /// Whether a dependency changed, judged by `listed` (the current listing's size and
    /// modification time for a path, if it lists the path). Unlisted files are not judged.
    pub fn dependency_changed(
        &self,
        listed: impl Fn(&Path) -> Option<(Option<std::time::SystemTime>, Option<u64>)>,
    ) -> bool {
        self.dependencies.iter().any(|d| {
            listed(&d.path).is_some_and(|(modified, size)| modified != d.modified || size != d.size)
        })
    }
}
impl Model {
    pub fn estimated_bytes(&self) -> u64 {
        (self.triangles.capacity() * std::mem::size_of::<[[f32; 3]; 3]>()) as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Obj,
    Stl,
    Ply,
    Gltf,
    Glb,
    ThreeMf,
    Step,
}

fn format_of(path: &Path) -> Option<Format> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "obj" => Format::Obj,
        "stl" => Format::Stl,
        "ply" => Format::Ply,
        "gltf" => Format::Gltf,
        "glb" => Format::Glb,
        "3mf" => Format::ThreeMf,
        "step" | "stp" => Format::Step,
        _ => return None,
    })
}

/// Files the Inspector can show as a 3D model (by extension).
pub fn is_model_path(path: &Path) -> bool {
    format_of(path).is_some()
}

pub fn load(path: &Path, cancel: &AtomicBool) -> Result<Model, String> {
    let format = format_of(path).ok_or("Not a supported 3D model")?;
    if format == Format::Step {
        let data = read_bounded(path, step::MAX_FILE)?;
        return step::load(&data, cancel);
    }
    let data = read_bounded(path, MAX_FILE)?;
    // The parsers index into untrusted data; a bug there must not take down the Inspector
    // worker, so a panic becomes an ordinary "cannot preview" result.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match format {
        Format::Obj => parse(&data, false, cancel),
        Format::Stl => parse(&data, true, cancel),
        Format::Ply => ply::parse(&data, cancel),
        Format::Gltf => gltf::parse(&data, Some(path), cancel),
        Format::Glb => gltf::parse(&data, None, cancel),
        Format::ThreeMf => threemf::parse(&data, cancel),
        Format::Step => unreachable!(),
    }))
    .unwrap_or_else(|_| Err("This model could not be read".into()))
}

/// Read a regular file, refusing anything larger than `limit` bytes.
fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = super::launch::open_regular_file(path).map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > limit {
        return Err(format!(
            "Model exceeds the {} preview limit",
            crate::query::format_size(limit)
        ));
    }
    Ok(data)
}

/// Collects triangles while enforcing [`MAX_TRIANGLES`].
pub(crate) struct Triangles(Vec<[[f32; 3]; 3]>);
impl Triangles {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }
    pub(crate) fn push(&mut self, tri: [[f32; 3]; 3]) -> Result<(), String> {
        if self.0.len() >= MAX_TRIANGLES {
            return Err(too_many_triangles());
        }
        self.0.push(tri);
        Ok(())
    }
    /// Fan-triangulate a convex polygon.
    pub(crate) fn polygon(&mut self, points: &[[f32; 3]]) -> Result<(), String> {
        if points.len() < 3 {
            return Err("Face has fewer than three vertices".into());
        }
        for i in 1..points.len() - 1 {
            self.push([points[0], points[i], points[i + 1]])?;
        }
        Ok(())
    }
}

fn too_many_triangles() -> String {
    format!("Model exceeds the {MAX_TRIANGLES} triangle preview limit")
}

fn parse(data: &[u8], stl: bool, cancel: &AtomicBool) -> Result<Model, String> {
    let mut triangles = Vec::new();
    if stl
        && data.len() >= 84
        && 84u64 + u32::from_le_bytes(data[80..84].try_into().unwrap()) as u64 * 50
            == data.len() as u64
    {
        let n = (data.len() - 84) / 50;
        if n > MAX_TRIANGLES {
            return Err(too_many_triangles());
        }
        for facet in data[84..].chunks_exact(50) {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let mut tri = [[0.; 3]; 3];
            for (i, vertex) in tri.iter_mut().enumerate() {
                for (j, value) in vertex.iter_mut().enumerate() {
                    let offset = 12 + i * 12 + j * 4;
                    *value = f32::from_le_bytes(facet[offset..offset + 4].try_into().unwrap());
                }
            }
            triangles.push(tri);
        }
    } else {
        let text = std::str::from_utf8(data).map_err(|_| "Not a supported OBJ or STL model")?;
        let mut vertices = Vec::<[f32; 3]>::new();
        let mut facet = Vec::new();
        for line in text.lines() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let mut fields = line.split('#').next().unwrap_or("").split_whitespace();
            match fields.next() {
                Some("v") if !stl => {
                    if vertices.len() >= MAX_VERTICES {
                        return Err("Model exceeds the 100,000 vertex preview limit".into());
                    }
                    vertices.push(vertex(&mut fields)?);
                }
                Some("vertex") if stl => {
                    facet.push(vertex(&mut fields)?);
                    if facet.len() == 3 {
                        triangles.push([facet[0], facet[1], facet[2]]);
                        facet.clear();
                    }
                }
                Some("f") if !stl => {
                    let mut face = Vec::new();
                    for field in fields {
                        if face.len() >= 1024 {
                            return Err("Polygon has too many vertices".into());
                        }
                        let index: i64 = field
                            .split('/')
                            .next()
                            .unwrap_or("")
                            .parse()
                            .map_err(|_| "Invalid face index")?;
                        let index = if index > 0 {
                            index - 1
                        } else if index < 0 {
                            vertices.len() as i64 + index
                        } else {
                            -1
                        };
                        face.push(
                            *vertices
                                .get(usize::try_from(index).map_err(|_| "Invalid face index")?)
                                .ok_or("Face references a missing vertex")?,
                        );
                    }
                    if face.len() < 3 {
                        return Err("Face has fewer than three vertices".into());
                    }
                    for i in 1..face.len() - 1 {
                        triangles.push([face[0], face[i], face[i + 1]]);
                    }
                }
                _ => {}
            }
            if triangles.len() > MAX_TRIANGLES {
                return Err(too_many_triangles());
            }
        }
        if !facet.is_empty() {
            return Err("Incomplete STL triangle".into());
        }
    }
    finish(triangles)
}

/// Validate coordinates and center the model in a unit cube.
pub(crate) fn finish(mut triangles: Vec<[[f32; 3]; 3]>) -> Result<Model, String> {
    if triangles.is_empty() {
        return Err("No polygon geometry found in this model".into());
    }
    if triangles.len() > MAX_TRIANGLES {
        return Err(too_many_triangles());
    }
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for p in triangles.iter().flatten() {
        for i in 0..3 {
            if !p[i].is_finite() || p[i].abs() > 1e20 {
                return Err("Invalid model coordinates".into());
            }
            min[i] = min[i].min(p[i]);
            max[i] = max[i].max(p[i]);
        }
    }
    let side = (0..3).map(|i| max[i] - min[i]).fold(0., f32::max);
    if side <= f32::EPSILON {
        return Err("Model has no visible extent".into());
    }
    for p in triangles.iter_mut().flatten() {
        for i in 0..3 {
            p[i] = (p[i] - (max[i] + min[i]) * 0.5) / side;
        }
    }
    Ok(Model {
        triangles,
        note: None,
        dependencies: Vec::new(),
    })
}

fn vertex<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Result<[f32; 3], String> {
    let mut p = [0.; 3];
    for v in &mut p {
        *v = fields
            .next()
            .ok_or("Incomplete vertex")?
            .parse()
            .map_err(|_| "Invalid vertex")?;
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn obj_faces_indices_bounds_and_cancellation() {
        let cancel = AtomicBool::new(false);
        let obj = b"v 0 0 0\nv 2 0 0\nv 2 2 0\nv 0 2 0\nf -4/1 -3/2 -2/3 -1/4\n";
        let model = parse(obj, false, &cancel).unwrap();
        assert_eq!(model.triangles.len(), 2);
        assert_eq!(model.triangles[0][0], [-0.5, -0.5, 0.]);
        assert!(parse(b"v NaN 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3", false, &cancel).is_err());
        assert!(parse(b"v 0 0 0\nf 1 2 3", false, &cancel).is_err());
        assert!(parse(obj, false, &AtomicBool::new(true)).is_err());
        let big = format!(
            "v 0 0 0\nv 1 0 0\nv 0 1 0\n{}",
            "f 1 2 3\n".repeat(MAX_TRIANGLES + 1)
        );
        assert!(parse(big.as_bytes(), false, &cancel).is_err());
    }
    #[test]
    fn binary_and_ascii_stl() {
        let cancel = AtomicBool::new(false);
        let ascii = b"solid a\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid";
        let a = parse(ascii, true, &cancel).unwrap();
        let mut binary = vec![0; 80];
        binary.extend(1u32.to_le_bytes());
        for n in [0f32, 0., 1., 0., 0., 0., 1., 0., 0., 0., 1., 0.] {
            binary.extend(n.to_le_bytes());
        }
        binary.extend([0, 0]);
        let b = parse(&binary, true, &cancel).unwrap();
        assert_eq!(a.triangles, b.triangles);
        binary.truncate(100);
        assert!(parse(&binary, true, &cancel).is_err());
    }
}
