//! Local lights listed per world cell, so a surface walks only the lights
//! that can reach it instead of every light in the frame (shader.wgsl
//! `light_span`). Studio's Future lighting clusters its lights too; this
//! grid is rustudio's own: a box of cells around the camera, each listing
//! the lights whose reach (Range, plus a SurfaceLight's face) overlaps it.
//! Outside the box a surface walks every light, as before.
//!
//! The buffer (`light_cells` in shader.wgsl, u32 words):
//! - 0..3: the box's first corner (f32 bits), 3: cell size in studs (f32
//!   bits; 0 = no grid, walk every light), 4..7: cells along x, y, z, 7:
//!   where the cull records start;
//! - then one start per cell and one end: the positions in this same
//!   buffer of that cell's light indices, which follow;
//! - then one cull record per listing, in the same order (`CULL_WORDS`
//!   f32s: centre, reach, cone axis and cosine; shader.wgsl `light_culled`).

use crate::render::LightRaw;
use rustudio_core::mech::{LIGHT_CELL_DIMS, LIGHT_CELL_MAX_ENTRIES, LIGHT_CELL_STUDS};

pub const HEADER: usize = 8;
/// Words per listing's cull record.
pub const CULL_WORDS: usize = 8;

fn cells() -> usize {
    LIGHT_CELL_DIMS[0] * LIGHT_CELL_DIMS[1] * LIGHT_CELL_DIMS[2]
}

/// The buffer's size in words: header, starts and the end, indices and
/// their cull records.
pub fn capacity_words() -> usize {
    HEADER + cells() + 1 + (1 + CULL_WORDS) * LIGHT_CELL_MAX_ENTRIES
}

/// A header that turns the grid off (every surface walks every light).
pub fn disabled() -> [u32; HEADER] {
    [0; HEADER]
}

/// How far a light reaches from its position: its Range, and a
/// SurfaceLight lights from anywhere on its face (shader.wgsl light_point).
fn reach(l: &LightRaw) -> f32 {
    let mut r = l.pos_range[3];
    if l.color[3] > 1.5 {
        r += (l.surface_u[3] * l.surface_u[3] + l.surface_v[3] * l.surface_v[3]).sqrt();
    }
    r
}

/// Lists `lights` in the cells of a box around `camera` into `out`
/// (cleared first). With more listings than the buffer holds, writes only a
/// disabled header.
pub fn build(lights: &[LightRaw], camera: [f32; 3], out: &mut Vec<u32>) {
    out.clear();
    let size = LIGHT_CELL_STUDS;
    let dims = LIGHT_CELL_DIMS.map(|d| d as i64);
    let n = cells();
    // The box's first corner, on the cell grid, with the camera's cell in the middle.
    let origin: [f32; 3] = std::array::from_fn(|a| ((camera[a] / size).floor() - (dims[a] / 2) as f32) * size);
    // Each light's range of cells, clamped to the box (None: outside it),
    // with its position in the box and its reach.
    let spans: Vec<Option<([i64; 3], [i64; 3], [f32; 3], f32)>> = lights
        .iter()
        .map(|l| {
            let r = reach(l);
            if !(r > 0.0) {
                return None;
            }
            let mut lo = [0i64; 3];
            let mut hi = [0i64; 3];
            let p: [f32; 3] = std::array::from_fn(|a| l.pos_range[a] - origin[a]);
            for a in 0..3 {
                lo[a] = (((p[a] - r) / size).floor() as i64).max(0);
                hi[a] = (((p[a] + r) / size).floor() as i64).min(dims[a] - 1);
                if lo[a] > hi[a] {
                    return None;
                }
            }
            Some((lo, hi, p, r))
        })
        .collect();
    // A cell lists a light when the light's sphere of reach meets the cell
    // (not every cell of the sphere's bounding box: its corners are about
    // half of them).
    let meets = |p: [f32; 3], r: f32, c: [i64; 3]| {
        let d2: f32 = (0..3)
            .map(|a| {
                let lo = c[a] as f32 * size;
                let d = (lo - p[a]).max(p[a] - (lo + size)).max(0.0);
                d * d
            })
            .sum();
        // (a stud's margin against rounding: listing more is only slower)
        d2 <= (r + 1.0) * (r + 1.0)
    };
    let index = |x: i64, y: i64, z: i64| (x + dims[0] * (y + dims[1] * z)) as usize;
    let mut counts = vec![0u32; n];
    let mut total = 0usize;
    for &(lo, hi, p, r) in spans.iter().flatten() {
        for z in lo[2]..=hi[2] {
            for y in lo[1]..=hi[1] {
                for x in lo[0]..=hi[0] {
                    if meets(p, r, [x, y, z]) {
                        counts[index(x, y, z)] += 1;
                        total += 1;
                    }
                }
            }
        }
    }
    if total > LIGHT_CELL_MAX_ENTRIES {
        out.extend_from_slice(&disabled());
        return;
    }
    out.reserve(HEADER + n + 1 + total * (1 + CULL_WORDS));
    out.extend(origin.iter().map(|v| v.to_bits()));
    out.push(size.to_bits());
    out.extend(dims.iter().map(|&d| d as u32));
    out.push(0); // (where the cull records start: set below)
    // Starts: positions in `out` of each cell's indices (after the starts and the end).
    let first = (HEADER + n + 1) as u32;
    let mut at = first;
    for &c in &counts {
        out.push(at);
        at += c;
    }
    out.push(at);
    out.resize(HEADER + n + 1 + total, 0);
    let mut fill: Vec<u32> = out[HEADER..HEADER + n].to_vec();
    for (i, span) in spans.iter().enumerate() {
        let Some((lo, hi, p, r)) = *span else { continue };
        for z in lo[2]..=hi[2] {
            for y in lo[1]..=hi[1] {
                for x in lo[0]..=hi[0] {
                    if meets(p, r, [x, y, z]) {
                        let c = index(x, y, z);
                        out[fill[c] as usize] = i as u32;
                        fill[c] += 1;
                    }
                }
            }
        }
    }
    // Each listing's cull record after the indices, in the same order, so
    // the shader can reject a light without the indirection: centre and
    // reach (negative for a SurfaceLight, whose light comes from its face),
    // the cone's axis and cosine (−2 for a point light: no cone).
    let base = out.len() as u32;
    out[7] = base;
    for k in 0..total {
        let l = &lights[out[first as usize + k] as usize];
        let surface = l.color[3] > 1.5;
        let r = (reach(l) * 1.0001 + 1e-3) * if surface { -1.0 } else { 1.0 };
        let cone = if l.color[3] > 0.5 && !surface { l.dir[3] } else { -2.0 };
        out.extend([l.pos_range[0], l.pos_range[1], l.pos_range[2], r, l.dir[0], l.dir[1], l.dir[2], cone].map(f32::to_bits));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn light(pos: [f32; 3], range: f32) -> LightRaw {
        LightRaw { pos_range: [pos[0], pos[1], pos[2], range], color: [1.0, 1.0, 1.0, 0.0], ..Default::default() }
    }

    /// The lights a point's cell lists, as the shader reads them.
    fn listed(buf: &[u32], p: [f32; 3]) -> Option<Vec<u32>> {
        let size = f32::from_bits(buf[3]);
        if size <= 0.0 {
            return None;
        }
        let o = [f32::from_bits(buf[0]), f32::from_bits(buf[1]), f32::from_bits(buf[2])];
        let d = [buf[4] as i64, buf[5] as i64, buf[6] as i64];
        let c: Vec<i64> = (0..3).map(|a| ((p[a] - o[a]) / size).floor() as i64).collect();
        if (0..3).any(|a| c[a] < 0 || c[a] >= d[a]) {
            return None;
        }
        let i = HEADER + (c[0] + d[0] * (c[1] + d[1] * c[2])) as usize;
        Some(buf[buf[i] as usize..buf[i + 1] as usize].to_vec())
    }

    #[test]
    fn a_cell_lists_only_the_lights_that_reach_it() {
        let lights = [light([0.0, 5.0, 0.0], 20.0), light([100.0, 5.0, 0.0], 10.0)];
        let mut buf = Vec::new();
        build(&lights, [0.0, 5.0, 0.0], &mut buf);
        assert!(buf.len() <= capacity_words());
        assert_eq!(listed(&buf, [1.0, 5.0, 1.0]), Some(vec![0]));
        assert_eq!(listed(&buf, [100.0, 5.0, 1.0]), Some(vec![1]));
        assert_eq!(listed(&buf, [50.0, 5.0, 1.0]), Some(vec![]));
        // Every point a light reaches is in a cell that lists it.
        for p in [[19.0, 5.0, 0.0], [0.0, -14.0, 0.0], [-13.0, 13.0, 13.0]] {
            assert!(listed(&buf, p).unwrap().contains(&0), "{p:?}");
        }
    }

    #[test]
    fn a_surface_light_reaches_past_its_range_by_its_face() {
        let mut l = light([0.0, 0.0, 0.0], 4.0);
        l.color[3] = 2.0;
        l.surface_u = [1.0, 0.0, 0.0, 30.0];
        let mut buf = Vec::new();
        build(&[l], [0.0, 0.0, 0.0], &mut buf);
        assert_eq!(listed(&buf, [33.0, 0.0, 0.0]), Some(vec![0]));
    }

    #[test]
    fn outside_the_box_there_is_no_list() {
        let mut buf = Vec::new();
        build(&[light([0.0, 0.0, 0.0], 10.0)], [0.0, 0.0, 0.0], &mut buf);
        assert_eq!(listed(&buf, [10_000.0, 0.0, 0.0]), None);
    }

    #[test]
    fn a_light_skips_the_cells_its_sphere_misses() {
        // A Range-40 light at a cell's centre: its bounding box spans two
        // cells each way; its sphere misses the cell two out on every axis
        // (62 studs off) and reaches the one two out along x (36 studs).
        let c = LIGHT_CELL_STUDS * 0.5;
        let two = LIGHT_CELL_STUDS * 2.0 + 1.0;
        let mut buf = Vec::new();
        build(&[light([c, c, c], 40.0)], [c, c, c], &mut buf);
        assert_eq!(listed(&buf, [c + two, c + two, c + two]), Some(vec![]));
        assert_eq!(listed(&buf, [c + two, c, c]), Some(vec![0]));
    }

    #[test]
    fn each_listing_has_its_lights_cull_record() {
        let mut spot = light([5.0, 10.0, 5.0], 30.0);
        spot.color[3] = 1.0;
        spot.dir = [0.0, -1.0, 0.0, 0.5];
        let mut surface = light([-5.0, 10.0, 5.0], 8.0);
        surface.color[3] = 2.0;
        surface.surface_u = [1.0, 0.0, 0.0, 3.0];
        surface.surface_v = [0.0, 0.0, 1.0, 4.0];
        let mut buf = Vec::new();
        build(&[light([0.0, 5.0, 0.0], 20.0), spot, surface], [0.0, 5.0, 0.0], &mut buf);
        assert!(buf.len() <= capacity_words());
        let first = HEADER + LIGHT_CELL_DIMS.iter().product::<usize>() + 1;
        let base = buf[7] as usize;
        let total = base - first;
        assert_eq!(buf.len(), base + total * CULL_WORDS);
        for k in 0..total {
            let rec: Vec<f32> = buf[base + k * CULL_WORDS..base + (k + 1) * CULL_WORDS].iter().map(|w| f32::from_bits(*w)).collect();
            match buf[first + k] {
                0 => assert_eq!((rec[0], rec[1], rec[3] >= 20.0, rec[7]), (0.0, 5.0, true, -2.0)),
                1 => assert_eq!((rec[1], rec[3] >= 30.0, rec[5], rec[7]), (10.0, true, -1.0, 0.5)),
                // (a SurfaceLight's reach is its range and its face's half diagonal, negated)
                _ => assert!(rec[3] <= -13.0 && rec[7] == -2.0, "{rec:?}"),
            }
        }
    }
}
