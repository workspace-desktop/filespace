//! 3MF (3D Manufacturing Format) geometry reader: meshes, components and build items,
//! including objects in other model parts (the production extension used by slicers).
use super::{MAX_VERTICES, Model, Triangles, finish};
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;
use std::io::Read;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Total decompressed bytes read from one archive (guards against zip bombs).
const MAX_UNPACKED: u64 = 128 * 1024 * 1024;
/// Deepest component nesting followed (also stops reference cycles).
const MAX_DEPTH: usize = 16;
/// Object instances visited (components can reuse objects many times at every level).
const MAX_INSTANCES: usize = 100_000;
const ROOT_FALLBACK: &str = "3D/3dmodel.model";

/// Affine transform `p' = a·p + t`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Affine {
    a: [[f32; 3]; 3],
    t: [f32; 3],
}

const IDENTITY: Affine = Affine {
    a: [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
    t: [0.; 3],
};

impl Affine {
    /// 3MF's `m00 m01 m02 m10 … m32` row-vector matrix.
    fn parse(text: &str) -> Result<Self, String> {
        let m: Vec<f32> = text
            .split_whitespace()
            .take(13) // one more than needed shows the value is too long
            .map(|v| v.parse().map_err(|_| "Invalid 3MF transform".to_string()))
            .collect::<Result<_, _>>()?;
        if m.len() != 12 {
            return Err("Invalid 3MF transform".into());
        }
        Ok(Self {
            a: std::array::from_fn(|r| std::array::from_fn(|c| m[c * 3 + r])),
            t: [m[9], m[10], m[11]],
        })
    }
    fn apply(&self, p: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|r| (0..3).map(|c| self.a[r][c] * p[c]).sum::<f32>() + self.t[r])
    }
    /// `self ∘ inner`: apply `inner` first.
    fn then_inner(&self, inner: &Affine) -> Affine {
        Affine {
            a: std::array::from_fn(|r| {
                std::array::from_fn(|c| (0..3).map(|k| self.a[r][k] * inner.a[k][c]).sum())
            }),
            t: self.apply(inner.t),
        }
    }
}

#[derive(Default)]
struct Object {
    vertices: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    /// (model part, object id, transform)
    components: Vec<(Rc<str>, u32, Affine)>,
}

#[derive(Default)]
struct Part {
    objects: HashMap<u32, Object>,
    build: Vec<(Rc<str>, u32, Affine)>,
}

struct Archive {
    zip: zip::ZipArchive<std::io::Cursor<Vec<u8>>>,
    /// Entry index by exact and by ASCII-lowercased name, built once: looking a missing or
    /// differently cased name up in the archive scans every entry.
    exact: HashMap<String, usize>,
    folded: HashMap<String, usize>,
    unpacked: u64,
    parts: HashMap<String, Part>,
    counts: Counts,
    instances: usize,
}

/// Entries stored across all parts of one package.
#[derive(Default)]
struct Counts {
    vertices: usize,
    references: usize,
    /// Part names, shared by every reference to the part: copying a long name per component
    /// or build item would let a small package allocate gigabytes.
    names: HashMap<String, Rc<str>>,
}

impl Counts {
    fn name(&mut self, part: &str) -> Rc<str> {
        let part = part.trim_start_matches('/');
        if let Some(name) = self.names.get(part) {
            return name.clone();
        }
        let name: Rc<str> = part.into();
        self.names.insert(part.to_string(), name.clone());
        name
    }
}

impl Archive {
    fn read(&mut self, name: &str) -> Result<Vec<u8>, String> {
        let name = name.trim_start_matches('/');
        // part names are case-insensitive in OPC packages
        let index = self
            .exact
            .get(name)
            .or_else(|| self.folded.get(&name.to_ascii_lowercase()))
            .copied()
            .ok_or_else(|| format!("3MF part {name} is missing"))?;
        let entry = self.zip.by_index(index).map_err(|e| e.to_string())?;
        let budget = MAX_UNPACKED - self.unpacked;
        let mut data = Vec::new();
        entry
            .take(budget + 1)
            .read_to_end(&mut data)
            .map_err(|e| format!("Could not unpack 3MF: {e}"))?;
        self.unpacked += data.len() as u64;
        if self.unpacked > MAX_UNPACKED {
            return Err("3MF contents exceed the preview limit".into());
        }
        Ok(data)
    }

    fn part(&mut self, name: &str, cancel: &AtomicBool) -> Result<&Part, String> {
        let key = name.trim_start_matches('/').to_string();
        if !self.parts.contains_key(&key) {
            let data = self.read(&key)?;
            let part = parse_part(&data, &key, &mut self.counts, cancel)?;
            self.parts.insert(key.clone(), part);
        }
        Ok(&self.parts[&key])
    }

    fn emit(
        &mut self,
        part: &str,
        id: u32,
        transform: Affine,
        depth: usize,
        out: &mut Triangles,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("3MF components are nested too deeply".into());
        }
        self.instances += 1;
        if self.instances > MAX_INSTANCES {
            return Err("3MF components exceed the preview limit".into());
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let key = part.trim_start_matches('/').to_string();
        let object = self
            .part(&key, cancel)?
            .objects
            .get(&id)
            .ok_or("3MF build references a missing object")?;
        for t in &object.triangles {
            let p = t.map(|i| transform.apply(object.vertices[i as usize]));
            out.push(p)?;
        }
        // Copy one component at a time: holding a copy of the whole list at every nesting
        // level would multiply its memory by the depth.
        for i in 0..object.components.len() {
            let (part, child, local) = self.parts[&key].objects[&id].components[i].clone();
            self.emit(
                &part,
                child,
                transform.then_inner(&local),
                depth + 1,
                out,
                cancel,
            )?;
        }
        Ok(())
    }
}

pub(super) fn parse(data: &[u8], cancel: &AtomicBool) -> Result<Model, String> {
    let zip = zip::ZipArchive::new(std::io::Cursor::new(data.to_vec()))
        .map_err(|e| format!("Not a 3MF package: {e}"))?;
    let (mut exact, mut folded) = (HashMap::new(), HashMap::new());
    for i in 0..zip.len() {
        if let Some(Ok(name)) = zip.name_for_index(i) {
            folded.entry(name.to_ascii_lowercase()).or_insert(i);
            exact.entry(name.into_owned()).or_insert(i);
        }
    }
    let mut archive = Archive {
        zip,
        exact,
        folded,
        unpacked: 0,
        parts: HashMap::new(),
        counts: Counts::default(),
        instances: 0,
    };
    let root = archive
        .read("_rels/.rels")
        .ok()
        .and_then(|rels| root_part(&rels))
        .unwrap_or_else(|| ROOT_FALLBACK.to_string());
    let build = archive.part(&root, cancel)?.build.clone();
    if build.is_empty() {
        return Err("3MF has no build items".into());
    }
    let mut triangles = Triangles::new();
    for (part, id, transform) in build {
        archive.emit(&part, id, transform, 0, &mut triangles, cancel)?;
    }
    finish(triangles.0)
}

/// The 3D model part named by the package relationships.
fn root_part(rels: &[u8]) -> Option<String> {
    let mut reader = quick_xml::Reader::from_reader(rels);
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "Relationship" => {
                let ty = attr(&e, "Type").unwrap_or_default();
                if ty.ends_with("/3dmodel") {
                    return attr(&e, "Target");
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
}

/// Unescaped value of the attribute whose local name is `name` (namespace prefix ignored).
fn attr(e: &BytesStart, name: &str) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        let key: &str = a.key.as_ref();
        let local = key.rsplit(':').next().unwrap_or(key);
        (local == name).then(|| {
            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        })?
    })
}

fn number<T: std::str::FromStr>(e: &BytesStart, name: &str) -> Result<T, String> {
    attr(e, name)
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| format!("Invalid 3MF {name} attribute"))
}

fn transform(e: &BytesStart) -> Result<Affine, String> {
    attr(e, "transform").map_or(Ok(IDENTITY), |t| Affine::parse(&t))
}

fn parse_part(
    data: &[u8],
    name: &str,
    counts: &mut Counts,
    cancel: &AtomicBool,
) -> Result<Part, String> {
    let mut reader = quick_xml::Reader::from_reader(data);
    let mut part = Part::default();
    let mut current: Option<(u32, Object)> = None;
    let mut events = 0usize;
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("Invalid 3MF model: {e}"))?;
        events += 1;
        if events.is_multiple_of(8192) && cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        match event {
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                "object" => {
                    counts.references += 1;
                    if counts.references > MAX_INSTANCES {
                        return Err("3MF components exceed the preview limit".into());
                    }
                    current = Some((number(&e, "id")?, Object::default()));
                }
                "vertex" => {
                    let (_, object) = current.as_mut().ok_or("3MF vertex outside an object")?;
                    counts.vertices += 1;
                    if counts.vertices > MAX_VERTICES {
                        return Err(format!(
                            "Model exceeds the {MAX_VERTICES} vertex preview limit"
                        ));
                    }
                    object
                        .vertices
                        .push([number(&e, "x")?, number(&e, "y")?, number(&e, "z")?]);
                }
                "triangle" => {
                    let (_, object) = current.as_mut().ok_or("3MF triangle outside an object")?;
                    let t: [u32; 3] = [number(&e, "v1")?, number(&e, "v2")?, number(&e, "v3")?];
                    if t.iter().any(|&i| i as usize >= object.vertices.len()) {
                        return Err("3MF triangle references a missing vertex".into());
                    }
                    if object.triangles.len() >= super::MAX_TRIANGLES {
                        return Err(super::too_many_triangles());
                    }
                    object.triangles.push(t);
                }
                "component" => {
                    let (_, object) = current.as_mut().ok_or("3MF component outside an object")?;
                    counts.references += 1;
                    if counts.references > MAX_INSTANCES {
                        return Err("3MF components exceed the preview limit".into());
                    }
                    let target = counts.name(attr(&e, "path").as_deref().unwrap_or(name));
                    object
                        .components
                        .push((target, number(&e, "objectid")?, transform(&e)?));
                }
                "item" => {
                    counts.references += 1;
                    if counts.references > MAX_INSTANCES {
                        return Err("3MF components exceed the preview limit".into());
                    }
                    let target = counts.name(attr(&e, "path").as_deref().unwrap_or(name));
                    part.build
                        .push((target, number(&e, "objectid")?, transform(&e)?));
                }
                _ => {}
            },
            Event::End(e) if e.local_name().as_ref() == "object" => {
                if let Some((id, object)) = current.take() {
                    part.objects.insert(id, object);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(part)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_time::Work;
    use std::io::Write;

    const CUBE_ISH: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<model unit="millimeter" xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
 <resources>
  <object id="1" type="model"><mesh>
   <vertices><vertex x="0" y="0" z="0"/><vertex x="2" y="0" z="0"/><vertex x="2" y="2" z="0"/><vertex x="0" y="2" z="0"/></vertices>
   <triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="2" v3="3"/></triangles>
  </mesh></object>
 </resources>
 <build><item objectid="1"/></build>
</model>"#;

    fn package(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, body) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn plain_and_production_packages() {
        let cancel = AtomicBool::new(false);
        let plain = parse(&package(&[("3D/3dmodel.model", CUBE_ISH)]), &cancel).unwrap();
        assert_eq!(plain.triangles.len(), 2);
        assert_eq!(plain.triangles[0][0], [-0.5, -0.5, 0.]);

        // Slicer style: the root model only places components stored in another part.
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
          <Relationship Target="/3D/main.model" Id="r0" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/></Relationships>"#;
        let root = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"
            xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06">
          <resources><object id="7"><components>
            <component p:path="/3D/Objects/part.model" objectid="1"/>
            <component p:path="/3D/Objects/part.model" objectid="1" transform="1 0 0 0 1 0 0 0 1 10 0 0"/>
          </components></object></resources>
          <build><item objectid="7" transform="1 0 0 0 1 0 0 0 1 0 0 5"/></build></model>"#;
        let slicer = package(&[
            ("_rels/.rels", rels),
            ("3D/main.model", root),
            ("3D/Objects/part.model", CUBE_ISH),
        ]);
        let model = parse(&slicer, &cancel).unwrap();
        // part names match regardless of case
        let shouting = package(&[
            (
                "_rels/.rels",
                &rels.replace("/3D/main.model", "/3d/MAIN.model"),
            ),
            ("3D/main.model", root),
            ("3D/Objects/part.model", CUBE_ISH),
        ]);
        assert_eq!(
            parse(&shouting, &cancel).unwrap().triangles,
            model.triangles
        );
        assert_eq!(model.triangles.len(), 4);
        // copies at x = 0..2 and 10..12: 12 wide, centered at x = 6
        assert_eq!(model.triangles[2][0][0], (10. - 6.) / 12.);
    }

    #[test]
    fn references_share_part_names() {
        let long = format!("3D/{}.model", "n".repeat(60_000));
        let xml = format!(
            r#"<model><resources><object id="1"><components>
                <component objectid="2"/><component p:path="/{long}" objectid="2"/>
            </components></object></resources>
            <build><item objectid="1"/><item objectid="1"/><item p:path="{long}" objectid="1"/></build></model>"#
        );
        let mut counts = Counts::default();
        let part = parse_part(xml.as_bytes(), &long, &mut counts, &AtomicBool::new(false)).unwrap();
        let first = &part.build[0].0;
        assert_eq!(&**first, long.as_str());
        // implicit and explicit references to the part all point at one allocation
        assert!(
            part.build
                .iter()
                .all(|(name, _, _)| Rc::ptr_eq(name, first))
        );
        let components = &part.objects[&1].components;
        assert!(
            components
                .iter()
                .all(|(name, _, _)| Rc::ptr_eq(name, first))
        );
    }

    #[test]
    fn transforms_compose() {
        let rot = Affine::parse("0 1 0 -1 0 0 0 0 1 0 0 0").unwrap(); // 90° about z
        let shift = Affine::parse("1 0 0 0 1 0 0 0 1 5 0 0").unwrap();
        assert_eq!(rot.apply([1., 0., 0.]), [0., 1., 0.]);
        // shift first, then rotate
        assert_eq!(rot.then_inner(&shift).apply([0., 0., 0.]), [0., 5., 0.]);
        assert!(Affine::parse("1 2 3").is_err());
        assert!(Affine::parse(&"1 ".repeat(1_000_000)).is_err());
    }

    #[test]
    fn rejects_cycles_missing_parts_and_bad_indices() {
        let cancel = AtomicBool::new(false);
        let cycle = r#"<model><resources><object id="1"><components><component objectid="1"/></components></object></resources>
            <build><item objectid="1"/></build></model>"#;
        assert!(parse(&package(&[("3D/3dmodel.model", cycle)]), &cancel).is_err());
        let missing = r#"<model><resources><object id="1"><components><component p:path="/3D/none.model" objectid="1"/></components></object></resources>
            <build><item objectid="1"/></build></model>"#;
        assert!(parse(&package(&[("3D/3dmodel.model", missing)]), &cancel).is_err());
        let bad = CUBE_ISH.replace(r#"v3="3""#, r#"v3="9""#);
        assert!(parse(&package(&[("3D/3dmodel.model", &bad)]), &cancel).is_err());
        assert!(parse(b"not a zip", &cancel).is_err());
        // ten levels of ten empty components each: 10^10 visits unless bounded
        let mut levels =
            String::from(r#"<object id="0"><mesh><vertices/><triangles/></mesh></object>"#);
        for level in 1..=10 {
            let child = format!(r#"<component objectid="{}"/>"#, level - 1).repeat(10);
            levels.push_str(&format!(
                r#"<object id="{level}"><components>{child}</components></object>"#
            ));
        }
        let fan = format!(
            r#"<model><resources>{levels}</resources><build><item objectid="10"/></build></model>"#
        );
        let t = Work::now();
        let err = parse(&package(&[("3D/3dmodel.model", &fan)]), &cancel).unwrap_err();
        assert!(err.contains("exceed"), "{err}");
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        // a flat list of self-references is refused while parsing
        let many = format!(
            r#"<model><resources><object id="1"><components>{}</components></object></resources>
            <build><item objectid="1"/></build></model>"#,
            r#"<component objectid="1"/>"#.repeat(MAX_INSTANCES + 1)
        );
        let err = parse(&package(&[("3D/3dmodel.model", &many)]), &cancel).unwrap_err();
        assert!(err.contains("exceed"), "{err}");
    }
}
