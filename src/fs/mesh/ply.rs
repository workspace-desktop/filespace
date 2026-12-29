//! Bounded PLY (Stanford polygon file) reader: ASCII and binary, vertex positions and faces.
use super::{MAX_VERTICES, Model, Triangles, finish};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    Ascii,
    Little,
    Big,
}

#[derive(Clone, Copy)]
enum Scalar {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl Scalar {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "char" | "int8" => Self::I8,
            "uchar" | "uint8" => Self::U8,
            "short" | "int16" => Self::I16,
            "ushort" | "uint16" => Self::U16,
            "int" | "int32" => Self::I32,
            "uint" | "uint32" => Self::U32,
            "float" | "float32" => Self::F32,
            "double" | "float64" => Self::F64,
            _ => return None,
        })
    }
    fn size(self) -> usize {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }
}

struct Property {
    name: String,
    /// `Some(count type)` for list properties.
    list: Option<Scalar>,
    value: Scalar,
}

struct Element {
    name: String,
    count: usize,
    props: Vec<Property>,
}

/// Reads scalar values from the body in either encoding.
struct Body<'a> {
    data: &'a [u8],
    pos: usize,
    encoding: Encoding,
}

impl Body<'_> {
    fn next(&mut self, ty: Scalar) -> Result<f64, String> {
        if self.encoding == Encoding::Ascii {
            let rest = &self.data[self.pos..];
            let start = rest
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .ok_or("Unexpected end of PLY data")?;
            let len = rest[start..]
                .iter()
                .position(|b| b.is_ascii_whitespace())
                .unwrap_or(rest.len() - start);
            self.pos += start + len;
            return std::str::from_utf8(&rest[start..start + len])
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .ok_or_else(|| "Invalid PLY value".into());
        }
        let n = ty.size();
        let bytes = self
            .data
            .get(self.pos..self.pos + n)
            .ok_or("Unexpected end of PLY data")?;
        self.pos += n;
        let mut b = [0u8; 8];
        b[..n].copy_from_slice(bytes);
        if self.encoding == Encoding::Big {
            b[..n].reverse();
        }
        Ok(match ty {
            Scalar::I8 => b[0] as i8 as f64,
            Scalar::U8 => b[0] as f64,
            Scalar::I16 => i16::from_le_bytes([b[0], b[1]]) as f64,
            Scalar::U16 => u16::from_le_bytes([b[0], b[1]]) as f64,
            Scalar::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Scalar::U32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Scalar::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Scalar::F64 => f64::from_le_bytes(b),
        })
    }

    fn index(&mut self, ty: Scalar) -> Result<usize, String> {
        let v = self.next(ty)?;
        if v < 0. || v.fract() != 0. || v > u32::MAX as f64 {
            return Err("Invalid PLY index".into());
        }
        Ok(v as usize)
    }
}

pub(super) fn parse(data: &[u8], cancel: &AtomicBool) -> Result<Model, String> {
    let end = find(data, b"end_header").ok_or("Not a PLY model")?;
    let header = std::str::from_utf8(&data[..end]).map_err(|_| "Invalid PLY header")?;
    let mut body_start = end + b"end_header".len();
    // the header ends with a single line break (LF or CRLF)
    if data.get(body_start) == Some(&b'\r') {
        body_start += 1;
    }
    if data.get(body_start) == Some(&b'\n') {
        body_start += 1;
    }
    let mut lines = header.lines();
    if lines.next().map(str::trim) != Some("ply") {
        return Err("Not a PLY model".into());
    }
    let mut encoding = None;
    let mut elements: Vec<Element> = Vec::new();
    for line in lines {
        let mut f = line.split_whitespace();
        match f.next() {
            Some("format") => {
                encoding = Some(match f.next() {
                    Some("ascii") => Encoding::Ascii,
                    Some("binary_little_endian") => Encoding::Little,
                    Some("binary_big_endian") => Encoding::Big,
                    _ => return Err("Unsupported PLY format".into()),
                })
            }
            Some("element") => {
                let name = f.next().ok_or("Invalid PLY element")?.to_string();
                let count = f
                    .next()
                    .and_then(|c| c.parse().ok())
                    .ok_or("Invalid PLY element")?;
                elements.push(Element {
                    name,
                    count,
                    props: Vec::new(),
                });
            }
            Some("property") => {
                let element = elements
                    .last_mut()
                    .ok_or("PLY property outside an element")?;
                let ty = f.next().ok_or("Invalid PLY property")?;
                let (list, value) = if ty == "list" {
                    let count = f.next().and_then(Scalar::parse);
                    let value = f.next().and_then(Scalar::parse);
                    (
                        Some(count.ok_or("Invalid PLY list")?),
                        value.ok_or("Invalid PLY list")?,
                    )
                } else {
                    (None, Scalar::parse(ty).ok_or("Unknown PLY property type")?)
                };
                let name = f.next().ok_or("Invalid PLY property")?.to_string();
                element.props.push(Property { name, list, value });
            }
            _ => {}
        }
    }
    let encoding = encoding.ok_or("PLY format line is missing")?;
    let mut body = Body {
        data,
        pos: body_start,
        encoding,
    };
    let mut vertices: Vec<[f32; 3]> = Vec::new();
    let mut triangles = Triangles::new();
    for element in &elements {
        let is_vertex = element.name == "vertex";
        let is_face = element.name == "face";
        if is_vertex && vertices.len().saturating_add(element.count) > MAX_VERTICES {
            return Err(format!(
                "Model exceeds the {MAX_VERTICES} vertex preview limit"
            ));
        }
        let axis = |p: &Property| match p.name.as_str() {
            "x" => Some(0),
            "y" => Some(1),
            "z" => Some(2),
            _ => None,
        };
        if is_vertex
            && (0..3).any(|i| {
                !element
                    .props
                    .iter()
                    .any(|p| p.list.is_none() && axis(p) == Some(i))
            })
        {
            return Err("PLY vertices have no x, y and z".into());
        }
        // Skipping an unused binary element without lists is a single bounds check.
        if !is_vertex
            && !is_face
            && encoding != Encoding::Ascii
            && element.props.iter().all(|p| p.list.is_none())
        {
            let row: usize = element.props.iter().map(|p| p.value.size()).sum();
            body.pos = row
                .checked_mul(element.count)
                .and_then(|n| n.checked_add(body.pos))
                .filter(|&n| n <= data.len())
                .ok_or("Unexpected end of PLY data")?;
            continue;
        }
        if element.props.is_empty() {
            continue; // rows without properties occupy no data
        }
        for row in 0..element.count {
            if row % 4096 == 0 && cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let mut point = [0f32; 3];
            for prop in &element.props {
                match prop.list {
                    None => {
                        let v = body.next(prop.value)?;
                        if is_vertex && let Some(i) = axis(prop) {
                            point[i] = v as f32;
                        }
                    }
                    Some(count_ty) => {
                        let n = body.index(count_ty)?;
                        if n > 1024 {
                            return Err("Polygon has too many vertices".into());
                        }
                        let face = is_face
                            && matches!(prop.name.as_str(), "vertex_indices" | "vertex_index");
                        let mut points = Vec::with_capacity(if face { n } else { 0 });
                        for _ in 0..n {
                            if face {
                                let i = body.index(prop.value)?;
                                points.push(
                                    *vertices.get(i).ok_or("Face references a missing vertex")?,
                                );
                            } else {
                                body.next(prop.value)?;
                            }
                        }
                        if face {
                            triangles.polygon(&points)?;
                        }
                    }
                }
            }
            if is_vertex {
                vertices.push(point);
            }
        }
    }
    finish(triangles.0)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    // the header is short; don't scan a large binary body for it
    let head = &haystack[..haystack.len().min(64 * 1024)];
    head.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_time::Work;

    const ASCII: &str = "ply\nformat ascii 1.0\ncomment made by hand\nelement vertex 4\n\
        property float x\nproperty float y\nproperty float z\nproperty uchar red\n\
        element face 1\nproperty list uchar int vertex_indices\nend_header\n\
        0 0 0 255\n2 0 0 0\n2 2 0 0\n0 2 0 0\n4 0 1 2 3\n";

    fn binary(big: bool) -> Vec<u8> {
        let order = if big { "big" } else { "little" };
        let mut v = format!(
            "ply\r\nformat binary_{order}_endian 1.0\r\nelement vertex 4\r\n\
             property double x\r\nproperty float y\r\nproperty float z\r\n\
             element edge 1\r\nproperty int a\r\nproperty int b\r\n\
             element face 1\r\nproperty list uchar uint vertex_indices\r\nend_header\r\n"
        )
        .into_bytes();
        let f32b = |x: f32| {
            if big {
                x.to_be_bytes()
            } else {
                x.to_le_bytes()
            }
        };
        let f64b = |x: f64| {
            if big {
                x.to_be_bytes()
            } else {
                x.to_le_bytes()
            }
        };
        let u32b = |x: u32| {
            if big {
                x.to_be_bytes()
            } else {
                x.to_le_bytes()
            }
        };
        for [x, y, z] in [[0., 0., 0.], [2., 0., 0.], [2., 2., 0.], [0., 2., 0.]] {
            v.extend(f64b(x));
            v.extend(f32b(y as f32));
            v.extend(f32b(z as f32));
        }
        v.extend(u32b(0));
        v.extend(u32b(1));
        v.push(4);
        for i in 0..4 {
            v.extend(u32b(i));
        }
        v
    }

    #[test]
    fn ascii_and_binary_agree() {
        let cancel = AtomicBool::new(false);
        let a = parse(ASCII.as_bytes(), &cancel).unwrap();
        assert_eq!(a.triangles.len(), 2);
        assert_eq!(a.triangles[0][0], [-0.5, -0.5, 0.]);
        for big in [false, true] {
            let b = parse(&binary(big), &cancel).unwrap();
            assert_eq!(a.triangles, b.triangles, "big endian: {big}");
        }
    }

    #[test]
    fn rejects_truncated_and_out_of_range() {
        let cancel = AtomicBool::new(false);
        let mut data = binary(false);
        data.truncate(data.len() - 3);
        assert!(parse(&data, &cancel).is_err());
        let bad = ASCII.replace("4 0 1 2 3", "3 0 1 9");
        assert!(parse(bad.as_bytes(), &cancel).is_err());
        let huge = ASCII.replace("element vertex 4", "element vertex 4000000000");
        assert!(parse(huge.as_bytes(), &cancel).is_err());
        assert!(parse(b"not a ply", &cancel).is_err());
        // a huge element without properties is skipped, not iterated
        let empty = ASCII.replace(
            "element face 1",
            "element nothing 4000000000\nelement face 1",
        );
        let t = Work::now();
        assert_eq!(parse(empty.as_bytes(), &cancel).unwrap().triangles.len(), 2);
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        assert!(parse(ASCII.as_bytes(), &AtomicBool::new(true)).is_err());
    }
}
