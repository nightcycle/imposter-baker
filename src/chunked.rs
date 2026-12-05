//! Static geometry in Roblox's chunked FileMesh v6/v7 containers, raw or Draco-compressed.
use crate::geometry::{Geometry, Vertex};
use anyhow::{Context, Result, bail, ensure};
use glam::{Vec2, Vec3, Vec4};
use std::collections::BTreeMap;

const HEADER: usize = 13;
const LIMIT: usize = 2_000_000;
const VERTEX_BYTES: usize = 40;
const FACE_BYTES: usize = 12;

pub fn is_chunked(bytes: &[u8]) -> bool {
    bytes.starts_with(b"version 6.") || bytes.starts_with(b"version 7.")
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n).context("mesh size overflow")?;
        let out = self
            .data
            .get(self.at..end)
            .context("truncated mesh chunk")?;
        self.at = end;
        Ok(out)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn count(&mut self) -> Result<usize> {
        let n = self.u32()? as usize;
        ensure!(n <= LIMIT, "mesh count exceeds safety limit");
        Ok(n)
    }
    fn done(&self) -> bool {
        self.at >= self.data.len()
    }
}

fn float(bytes: &[u8], index: usize) -> f32 {
    f32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
}

fn raw(r: &mut Reader) -> Result<(Vec<Vertex>, Vec<[usize; 3]>)> {
    let n = r.count()?;
    let mut vertices = Vec::with_capacity(n.min(r.data.len() / VERTEX_BYTES));
    for _ in 0..n {
        let v = r.take(VERTEX_BYTES)?;
        vertices.push(Vertex {
            position: Vec3::new(float(v, 0), float(v, 1), float(v, 2)),
            normal: Vec3::new(float(v, 3), float(v, 4), float(v, 5)),
            uv: Vec2::new(float(v, 6), float(v, 7)),
            color: Vec4::new(v[36] as f32, v[37] as f32, v[38] as f32, v[39] as f32) / 255.0,
        });
    }
    let n = r.count()?;
    let mut faces = Vec::with_capacity(n.min(r.data.len() / FACE_BYTES));
    for _ in 0..n {
        faces.push([r.u32()? as usize, r.u32()? as usize, r.u32()? as usize]);
    }
    Ok((vertices, faces))
}

fn attribute(
    a: &draco_core::PointAttribute,
    i: usize,
    components: usize,
    kind: draco_core::DataType,
) -> Result<&[u8]> {
    ensure!(
        a.num_components() as usize == components && a.data_type() == kind,
        "unsupported Draco attribute layout"
    );
    let width = if kind == draco_core::DataType::Uint8 {
        1
    } else {
        4
    };
    let index = a.mapped_index(draco_core::PointIndex(i as u32)).0 as usize;
    let offset = index * a.byte_stride() as usize;
    a.buffer()
        .data()
        .get(offset..offset + components * width)
        .context("invalid Draco attribute range")
}

fn draco(bytes: &[u8]) -> Result<(Vec<Vertex>, Vec<[usize; 3]>)> {
    use draco_core::{DataType, DecoderBuffer, GeometryAttributeType as Kind, Mesh, MeshDecoder};
    let read = attribute;
    let mut mesh = Mesh::new();
    MeshDecoder::new()
        .decode(&mut DecoderBuffer::new(bytes), &mut mesh)
        .map_err(|e| anyhow::anyhow!("decoding Draco mesh: {e:?}"))?;
    ensure!(
        mesh.num_points() <= LIMIT && mesh.faces().len() <= LIMIT,
        "Draco mesh exceeds safety limit"
    );
    let positions = mesh
        .named_attribute(Kind::Position)
        .context("Draco mesh has no positions")?;
    let normals = mesh.named_attribute(Kind::Normal);
    let uvs = mesh.named_attribute(Kind::TexCoord);
    let colors = mesh.named_attribute(Kind::Color);
    let mut vertices = Vec::with_capacity(mesh.num_points());
    for i in 0..mesh.num_points() {
        let p = read(positions, i, 3, DataType::Float32)?;
        let mut vertex = Vertex {
            position: Vec3::new(float(p, 0), float(p, 1), float(p, 2)),
            normal: Vec3::ZERO,
            uv: Vec2::ZERO,
            color: Vec4::ONE,
        };
        if let Some(a) = normals {
            let n = read(a, i, 3, DataType::Float32)?;
            vertex.normal = Vec3::new(float(n, 0), float(n, 1), float(n, 2));
        }
        if let Some(a) = uvs {
            let t = read(a, i, 2, DataType::Float32)?;
            vertex.uv = Vec2::new(float(t, 0), float(t, 1));
        }
        if let Some(a) = colors {
            let c = read(a, i, 4, DataType::Uint8)?;
            vertex.color = Vec4::new(c[0] as f32, c[1] as f32, c[2] as f32, c[3] as f32) / 255.0;
        }
        vertices.push(vertex);
    }
    let faces = mesh
        .faces()
        .iter()
        .map(|f| f.map(|i| i.0 as usize))
        .collect();
    Ok((vertices, faces))
}

/// Area-weighted normals for vertices whose file carries none.
fn fill_normals(vertices: &mut [Vertex], faces: &[[usize; 3]]) {
    if vertices.iter().all(|v| v.normal.length_squared() > 1e-12) {
        return;
    }
    let mut sums = vec![Vec3::ZERO; vertices.len()];
    for f in faces {
        if f.iter().any(|i| *i >= vertices.len()) {
            continue;
        }
        let [a, b, c] = f.map(|i| vertices[i].position);
        let n = (b - a).cross(c - a);
        for i in f {
            sums[*i] += n;
        }
    }
    for (v, n) in vertices.iter_mut().zip(sums) {
        if v.normal.length_squared() <= 1e-12 {
            v.normal = n.try_normalize().unwrap_or(Vec3::Y);
        }
    }
}

pub fn decode(bytes: &[u8]) -> Result<Geometry> {
    let mut r = Reader {
        data: bytes.get(HEADER..).context("truncated mesh header")?,
        at: 0,
    };
    let mut chunks = BTreeMap::new();
    while !r.done() {
        let tag = std::str::from_utf8(r.take(8)?)?
            .trim_end_matches('\0')
            .to_owned();
        let version = r.u32()?;
        let n = r.u32()? as usize;
        let content = r.take(n)?;
        ensure!(
            chunks.insert(tag.clone(), (version, content)).is_none(),
            "duplicate mesh chunk {tag}"
        );
    }
    let (version, core) = chunks.remove("COREMESH").context("missing COREMESH")?;
    let mut r = Reader { data: core, at: 0 };
    let (mut vertices, mut faces) = match version {
        1 => raw(&mut r)?,
        2 => {
            let n = r.u32()? as usize;
            draco(r.take(n)?)?
        }
        _ => bail!("unsupported COREMESH version {version}"),
    };
    ensure!(r.done(), "trailing COREMESH bytes");
    if let Some((version, data)) = chunks.get("LODS") {
        ensure!(*version == 1, "unsupported LODS version {version}");
        let mut r = Reader { data, at: 0 };
        r.take(3)?;
        let n = r.count()?;
        for i in 0..n {
            let offset = r.u32()? as usize;
            if i == 1 && offset > 0 {
                ensure!(offset <= faces.len(), "invalid mesh LOD range");
                faces.truncate(offset);
            }
        }
    }
    fill_normals(&mut vertices, &faces);
    Ok(Geometry { vertices, faces })
}

#[cfg(test)]
mod tests {
    use crate::geometry;
    use glam::{Vec2, Vec3};

    fn container(version: u32, core: &[u8], format: u32) -> Vec<u8> {
        let mut out = format!("version {format}.00\n").into_bytes();
        out.extend(b"COREMESH");
        out.extend(version.to_le_bytes());
        out.extend((core.len() as u32).to_le_bytes());
        out.extend(core);
        out
    }

    fn triangle() -> Vec<u8> {
        let mut core = 3u32.to_le_bytes().to_vec();
        for position in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for value in position.into_iter().chain([0.0, 0.0, 1.0, 0.25, 0.75]) {
                core.extend(value.to_le_bytes());
            }
            core.extend([0, 0, 0, 0, 255, 128, 0, 255]);
        }
        core.extend(1u32.to_le_bytes());
        for index in [0u32, 1, 2] {
            core.extend(index.to_le_bytes());
        }
        core
    }

    #[test]
    fn raw_chunked_geometry_and_malformed_sizes() {
        for format in [6, 7] {
            let mut data = container(1, &triangle(), format);
            let g = geometry::decode(&data).unwrap();
            assert_eq!(g.faces, vec![[0, 1, 2]]);
            assert_eq!(g.vertices[1].position, Vec3::X);
            assert_eq!(g.vertices[0].normal, Vec3::Z);
            assert_eq!(g.vertices[2].uv, Vec2::new(0.25, 0.75));
            assert!((g.vertices[0].color.y - 128.0 / 255.0).abs() < 1e-6);
            data.pop();
            assert!(geometry::decode(&data).is_err());
        }
    }

    #[test]
    fn junk_vertices_drop_their_triangles_only() {
        let mut core = triangle();
        let faces = core.len() - 16;
        let mut vertices = core[4..faces].to_vec();
        let mut tail = core.split_off(faces);
        core[0..4].copy_from_slice(&4u32.to_le_bytes());
        vertices.truncate(40);
        for byte in vertices.iter_mut().take(32) {
            *byte = 0xff;
        }
        core.extend(vertices);
        tail[0..4].copy_from_slice(&2u32.to_le_bytes());
        for index in [0u32, 1, 3] {
            tail.extend(index.to_le_bytes());
        }
        core.extend(tail);
        let g = geometry::decode(&container(1, &core, 7)).unwrap();
        assert_eq!(g.faces, vec![[0, 1, 2]]);
        assert!(g.vertices.iter().all(|v| v.position.is_finite()));
        let mut only = container(1, &core, 7);
        let at = only.len() - 24;
        only[at..at + 12].copy_from_slice(&[3, 0, 0, 0, 3, 0, 0, 0, 3, 0, 0, 0]);
        assert!(geometry::decode(&only).is_err());
    }

    #[test]
    fn lod_chunk_keeps_the_first_level() {
        let mut core = triangle();
        let faces = core.len() - 16;
        core[faces..faces + 4].copy_from_slice(&2u32.to_le_bytes());
        for index in [2u32, 1, 0] {
            core.extend(index.to_le_bytes());
        }
        let mut data = container(1, &core, 7);
        data.extend(b"LODS\0\0\0\0");
        data.extend(1u32.to_le_bytes());
        data.extend(19u32.to_le_bytes());
        data.extend([0, 0, 0]);
        data.extend(3u32.to_le_bytes());
        for offset in [0u32, 1, 2] {
            data.extend(offset.to_le_bytes());
        }
        assert_eq!(geometry::decode(&data).unwrap().faces, vec![[0, 1, 2]]);
    }

    #[test]
    fn draco_chunk_preserves_positions_uvs_and_colors() {
        use draco_core::{
            DataType, EncoderBuffer, EncoderOptions, GeometryAttributeType as Kind, Mesh,
            MeshEncoder, PointAttribute, PointIndex,
        };
        let mut mesh = Mesh::new();
        mesh.set_num_points(3);
        for (id, kind, components, values) in [
            (
                0,
                Kind::Position,
                3,
                vec![0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            ),
            (2, Kind::TexCoord, 2, vec![0.0, 0.0, 1.0, 0.0, 0.0, 1.0]),
        ] {
            let mut a = PointAttribute::new();
            a.init(kind, components, DataType::Float32, false, 3);
            a.set_unique_id(id);
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
            a.buffer_mut().update(&bytes, Some(0));
            mesh.add_attribute_preserve_unique_id(a);
        }
        let mut a = PointAttribute::new();
        a.init(Kind::Color, 4, DataType::Uint8, false, 3);
        a.set_unique_id(4);
        a.buffer_mut()
            .update(&[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255], Some(0));
        mesh.add_attribute_preserve_unique_id(a);
        mesh.add_face([PointIndex(0), PointIndex(1), PointIndex(2)]);
        let mut encoder = MeshEncoder::new();
        encoder.set_mesh(mesh);
        let mut encoded = EncoderBuffer::new();
        encoder
            .encode(&EncoderOptions::new(), &mut encoded)
            .unwrap();
        let mut core = (encoded.data().len() as u32).to_le_bytes().to_vec();
        core.extend(encoded.data());
        let g = geometry::decode(&container(2, &core, 7)).unwrap();
        assert_eq!(g.faces.len(), 1);
        assert!(g.vertices.iter().any(|v| v.position == Vec3::X));
        assert!(g.vertices.iter().any(|v| v.uv == Vec2::X));
        assert!(
            g.vertices
                .iter()
                .any(|v| v.color.truncate() == Vec3::Y && v.color.w == 1.0)
        );
        assert!(g.vertices.iter().all(|v| v.normal == Vec3::Z));
    }
}
