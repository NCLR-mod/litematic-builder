//! 把扫描到的方块区域写成标准 `.litematic`（Litematica v6，gzip NBT）。

use std::io::Write;

use flate2::Compression;
use flate2::write::GzEncoder;

fn put_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len().min(u16::MAX as usize) as u16).to_be_bytes());
    out.extend_from_slice(&bytes[..bytes.len().min(u16::MAX as usize)]);
}

fn tag_header(out: &mut Vec<u8>, kind: u8, name: &str) {
    out.push(kind);
    put_str(out, name);
}

fn put_int(out: &mut Vec<u8>, name: &str, v: i32) {
    tag_header(out, 3, name);
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_long(out: &mut Vec<u8>, name: &str, v: i64) {
    tag_header(out, 4, name);
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_string(out: &mut Vec<u8>, name: &str, v: &str) {
    tag_header(out, 8, name);
    put_str(out, v);
}

fn put_xyz(out: &mut Vec<u8>, name: &str, v: [i32; 3]) {
    tag_header(out, 10, name);
    put_int(out, "x", v[0]);
    put_int(out, "y", v[1]);
    put_int(out, "z", v[2]);
    out.push(0);
}

fn put_empty_list(out: &mut Vec<u8>, name: &str) {
    tag_header(out, 9, name);
    out.push(10);
    out.extend_from_slice(&0i32.to_be_bytes());
}

/// 把方块状态串 `minecraft:oak_stairs[facing=north,half=bottom]` 拆成 (名字, 属性)
fn parse_state(state: &str) -> (&str, Vec<(String, String)>) {
    let base = state.split('[').next().unwrap_or(state).trim();
    let mut props = Vec::new();
    if let Some(inner) = state.split('[').nth(1) {
        let inner = inner.trim_end_matches(']');
        for pair in inner.split(',') {
            if let Some((k, v)) = pair.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if !k.is_empty() {
                    props.push((k.to_string(), v.to_string()));
                }
            }
        }
    }
    props.sort();
    (base, props)
}

fn write_palette(out: &mut Vec<u8>, palette: &[String]) {
    tag_header(out, 9, "BlockStatePalette");
    out.push(10);
    out.extend_from_slice(&(palette.len() as i32).to_be_bytes());
    for state in palette {
        let (name, props) = parse_state(state);
        put_string(out, "Name", name);
        if !props.is_empty() {
            tag_header(out, 10, "Properties");
            for (k, v) in &props {
                put_string(out, k, v);
            }
            out.push(0);
        }
        out.push(0);
    }
}

/// 按 Litematica 的紧凑位打包（每格 bits = max(2, ceil(log2(palette))))
fn pack_longs(grid: &[u16], palette_len: usize) -> Vec<i64> {
    let mut bits = 2u32;
    while (1usize << bits) < palette_len.max(1) {
        bits += 1;
    }
    let total_bits = grid.len() * bits as usize;
    let mut longs = vec![0u64; total_bits.div_ceil(64).max(1)];
    for (i, value) in grid.iter().enumerate() {
        let v = (*value as u64) & ((1u64 << bits) - 1);
        let bit = i * bits as usize;
        let li = bit / 64;
        let off = bit % 64;
        longs[li] |= v << off;
        if off + bits as usize > 64 {
            longs[li + 1] |= v >> (64 - off);
        }
    }
    longs.into_iter().map(|v| v as i64).collect()
}

/// 生成 `.litematic` 的 gzip 字节。
/// `grid` 按 Litematica 的索引顺序 `(y * size_z + z) * size_x + x` 存放调色板下标。
pub fn build_litematic(
    name: &str,
    data_version: i32,
    size: [i32; 3],
    palette: &[String],
    grid: &[u16],
) -> Vec<u8> {
    let volume = (size[0].max(1) as i64) * (size[1].max(1) as i64) * (size[2].max(1) as i64);
    let non_air = grid
        .iter()
        .filter(|&&i| {
            palette
                .get(i as usize)
                .map(|s| {
                    let base = s.split('[').next().unwrap_or(s).trim();
                    let base = base.strip_prefix("minecraft:").unwrap_or(base);
                    !matches!(base, "air" | "cave_air" | "void_air" | "structure_void")
                })
                .unwrap_or(false)
        })
        .count() as i32;

    let mut root = Vec::new();
    // root: 无名 Compound
    root.push(10);
    put_str(&mut root, "");
    put_int(&mut root, "MinecraftDataVersion", data_version);
    put_int(&mut root, "Version", 6);
    put_int(&mut root, "SubVersion", 0);

    // Metadata
    tag_header(&mut root, 10, "Metadata");
    put_string(&mut root, "Name", name.trim_end_matches(".litematic"));
    put_string(&mut root, "Author", "LitematicBuilder");
    put_string(&mut root, "Description", "Saved by 投影搭建器");
    put_int(&mut root, "RegionCount", 1);
    put_int(&mut root, "TotalBlocks", non_air);
    put_int(&mut root, "TotalVolume", volume.min(i32::MAX as i64) as i32);
    put_xyz(&mut root, "EnclosingSize", size);
    put_long(&mut root, "TimeCreated", 0);
    put_long(&mut root, "TimeModified", 0);
    root.push(0);

    // Regions
    tag_header(&mut root, 10, "Regions");
    tag_header(&mut root, 10, "Main");
    put_xyz(&mut root, "Position", [0, 0, 0]);
    put_xyz(&mut root, "Size", size);
    write_palette(&mut root, palette);
    let longs = pack_longs(grid, palette.len());
    tag_header(&mut root, 12, "BlockStates");
    root.extend_from_slice(&(longs.len() as i32).to_be_bytes());
    for v in longs {
        root.extend_from_slice(&v.to_be_bytes());
    }
    put_empty_list(&mut root, "PendingBlockTicks");
    put_empty_list(&mut root, "PendingFluidTicks");
    put_empty_list(&mut root, "Entities");
    put_empty_list(&mut root, "TileEntities");
    root.push(0); // Region
    root.push(0); // Regions
    root.push(0); // root

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    if encoder.write_all(&root).is_err() {
        return Vec::new();
    }
    encoder.finish().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_palette() {
        let grid = vec![0u16, 1, 0, 1];
        let bytes = build_litematic("t", 3955, [2, 1, 2], &["minecraft:air".into(), "minecraft:stone".into()], &grid);
        assert!(!bytes.is_empty());
        let parsed=crate::litematic::parse(&bytes).expect("real saved blueprint must parse");
        assert_eq!(parsed.region_boxes,Some(vec![([0,0,0],[1,0,1])]));
    }
}