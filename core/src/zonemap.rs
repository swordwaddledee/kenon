//! A zone's map, tile by tile, with everything placed on it: the per-tile
//! terrain grid of its map chunks and the events of its event file
//! (people and trainers, warps, signs and hidden items, step triggers).
//! Layouts from docs/game-data-map.md ("Map matrix and map chunks",
//! "Event data and trainer locations").
//!
//! ```text
//! matrix  a/0/0/9 member matrixId: u16 mode, u16, u16 width, u16 height,
//!         width*height u32 chunk ids (0xFFFFFFFF empty), then in mode 1
//!         width*height u32 zone ids
//! chunk   a/0/0/8 member: tag "WB"/"GC"/"RD" with the tile grid at the
//!         u32 at 8 ("NG" has none); grid u16 width, u16 height, then 8-byte
//!         records: u16 surface, u16 height index, u32 attribute (bits 0-15
//!         terrain id, bits 16-30 flags)
//! ```

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::bridge::{Bridge, Error, Member};
use crate::tables::{self, Field, Value};
use crate::world::{self, Zone};

const MATRICES: u16 = 9;
const OBJECT_CODES: u16 = 48;
const CHUNKS: u16 = 8;
const EVENT_FILES: u16 = 125;
const ZONE_HEADERS: u16 = 12;
const ZONE_RECORD: usize = 48;
const CHUNK_TILES: usize = 32;
const TILE_RECORD: usize = 8;

fn rd16(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|x| u16::from_le_bytes([x[0], x[1]]))
}

fn rd32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|x| u32::from_le_bytes(x.try_into().unwrap()))
}

/// The byte offset of the first tile record of a chunk, and the grid size.
pub(crate) fn chunk_grid(bytes: &[u8]) -> Option<(usize, u16, u16)> {
    match bytes.get(..2)? {
        b"WB" | b"GC" | b"RD" => {
            let grid = rd32(bytes, 8)? as usize;
            Some((grid + 4, rd16(bytes, grid)?, rd16(bytes, grid + 2)?))
        }
        _ => None,
    }
}

fn prop_footprint_fits(
    prop: &crate::props::Prop,
    footprint: &crate::maprender::PropInfo,
    map_width: f32,
    map_height: f32,
) -> bool {
    if !prop.x.is_finite() || !prop.z.is_finite() || !prop.rot.is_finite() {
        return false;
    }
    let angle = prop.rot.to_radians();
    let (sin, cos) = (angle.sin(), angle.cos());
    let x0 = footprint.min[0] / 16.0;
    let x1 = footprint.max[0] / 16.0;
    let z0 = footprint.min[2] / 16.0;
    let z1 = footprint.max[2] / 16.0;
    if ![x0, x1, z0, z1].iter().all(|value| value.is_finite()) {
        return false;
    }

    // Include both rotation signs. The archive stores a model rotation but
    // not an origin convention; the union safely handles either handedness.
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut top = f32::INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    for x in [x0, x1] {
        for z in [z0, z1] {
            for sign in [-1.0f32, 1.0] {
                let rx = x * cos - sign * z * sin;
                let rz = sign * x * sin + z * cos;
                left = left.min(prop.x + rx);
                right = right.max(prop.x + rx);
                top = top.min(prop.z + rz);
                bottom = bottom.max(prop.z + rz);
            }
        }
    }
    left >= -0.001 && top >= -0.001 && right <= map_width + 0.001 && bottom <= map_height + 0.001
}

/// Check a zone-header start coordinate in both observed map-coordinate
/// conventions: zone-local world units and absolute matrix world units.
/// Their ranges can overlap when the matrix offset is smaller than the old
/// map extent. In that ambiguous range, reject a shrink if either interpretation
/// would move the start outside the new footprint rather than guessing.
fn start_axis_fits(value: i32, origin_chunks: usize, old_chunks: usize, new_chunks: usize) -> bool {
    if value < 0 {
        return true; // rail maps use these fields for rail coordinates
    }
    let units_per_tile = 16i64;
    let origin = (origin_chunks * CHUNK_TILES) as i64 * units_per_tile;
    let old_extent = (old_chunks * CHUNK_TILES) as i64 * units_per_tile;
    let new_extent = (new_chunks * CHUNK_TILES) as i64 * units_per_tile;
    let value = value as i64;
    if value < old_extent && value >= new_extent {
        return false;
    }
    if value >= origin && value < origin + old_extent && value - origin >= new_extent {
        return false;
    }
    // Values outside either map-coordinate range are treated as rail metadata.
    true
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// "npc", "warp", "pos" (step trigger) or "bg" (sign, hidden item).
    pub kind: String,
    pub index: usize,
    /// Tile position on the zone's map (matrix tiles), and size in tiles.
    pub x: i32,
    pub z: i32,
    pub w: i32,
    pub h: i32,
    /// The trainer an NPC battles, when it is one.
    pub trainer: Option<u16>,
    /// For a warp: the zone it leads to.
    pub to_zone: Option<u16>,
    pub values: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ZoneMap {
    pub zone: Zone,
    /// Matrix tile of the map's top-left corner.
    pub origin_x: i32,
    pub origin_z: i32,
    pub width: usize,
    pub height: usize,
    /// Per tile: terrain id (-1 where no chunk is), flags.
    pub terrain: Vec<i32>,
    pub flags: Vec<u16>,
    pub events: Vec<Event>,
}

struct Matrix {
    mode: u16,
    width: usize,
    height: usize,
    chunks: Vec<u32>,
    zones: Vec<u32>,
}

fn matrix(bridge: &Bridge, id: u16) -> Result<Matrix, Error> {
    let b = bridge.member(Member {
        arc: MATRICES,
        index: id as usize,
    })?;
    let bad = || Error::Format(format!("matrix {id}"));
    let mode = rd16(&b, 0).ok_or_else(bad)?;
    let (w, h) = (
        rd16(&b, 4).ok_or_else(bad)? as usize,
        rd16(&b, 6).ok_or_else(bad)? as usize,
    );
    let read = |start: usize| -> Vec<u32> {
        (0..w * h)
            .map(|i| rd32(&b, start + i * 4).unwrap_or(u32::MAX))
            .collect()
    };
    Ok(Matrix {
        mode,
        width: w,
        height: h,
        chunks: read(8),
        zones: if mode == 1 {
            read(8 + 4 * w * h)
        } else {
            Vec::new()
        },
    })
}

/// The event file layout from schemas.json.
fn event_arrays() -> &'static [tables::EventArray] {
    tables::table("eventData")
        .ok()
        .and_then(|t| t.arrays.as_deref())
        .unwrap_or(&[])
}

/// (start offset, count) of each event array, in file order.
fn array_spans(file: &[u8]) -> Vec<(usize, usize)> {
    let mut at = 8;
    event_arrays()
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let count = file.get(4 + i).copied().unwrap_or(0) as usize;
            let span = (at, count);
            at += count * a.record_size;
            span
        })
        .collect()
}

fn field<'a>(fields: &'a [Field], name: &str) -> Option<&'a Field> {
    fields.iter().find(|f| f.name == name)
}

fn get(file: &[u8], base: usize, fields: &[Field], name: &str) -> i64 {
    field(fields, name)
        .and_then(|f| tables::read_field(file, base, f))
        .unwrap_or(0)
}

/// The map chunks a zone owns: (cell x, cell z) relative to the zone's
/// top-left cell, and the chunk member.
pub fn zone_chunks(bridge: &Bridge, zone_id: usize) -> Result<Vec<(usize, usize, usize)>, Error> {
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let m = matrix(bridge, zone.matrix)?;
    let cells: Vec<(usize, usize, usize)> = (0..m.width * m.height)
        .filter(|&i| m.chunks[i] != u32::MAX)
        .filter(|&i| m.mode != 1 || m.zones.get(i) == Some(&(zone_id as u32)))
        .map(|i| (i % m.width, i / m.width, m.chunks[i] as usize))
        .collect();
    let cx0 = cells.iter().map(|c| c.0).min().unwrap_or(0);
    let cz0 = cells.iter().map(|c| c.1).min().unwrap_or(0);
    Ok(cells
        .into_iter()
        .map(|(x, z, c)| (x - cx0, z - cz0, c))
        .collect())
}

/// Whether editing placed objects in this map needs a private copy of its
/// ground chunks. Mode 0 matrices are visible in full to every zone that
/// references them; mode 1 matrices are isolated by their per-cell zone IDs.
/// Reused chunk members must be detached in either mode.
fn chunks_need_private_copies(
    matrix_mode: u16,
    matrix_shared_by_other_zone: bool,
    own_chunks: &[usize],
    other_chunks: &HashSet<usize>,
) -> bool {
    if matrix_mode != 1 && matrix_shared_by_other_zone {
        return true;
    }
    let mut seen = HashSet::new();
    own_chunks.iter().any(|chunk| {
        !seen.insert(*chunk) || other_chunks.contains(chunk)
    })
}

/// Build a private mode-0 matrix with the same dimensions and sparse cell
/// layout as its source. Placements are (original cell index, new chunk ID).
fn private_matrix_bytes(
    width: usize,
    height: usize,
    source: &[u8],
    placements: &[(usize, u32)],
) -> Result<Vec<u8>, Error> {
    if source.len() < 8 {
        return Err(Error::Format("map matrix header is truncated".into()));
    }
    let cell_count = width
        .checked_mul(height)
        .ok_or_else(|| Error::Format("map matrix cell count overflows".into()))?;
    let len = 8usize
        .checked_add(
            cell_count
                .checked_mul(4)
                .ok_or_else(|| Error::Format("map matrix size overflows".into()))?,
        )
        .ok_or_else(|| Error::Format("map matrix size overflows".into()))?;
    let width = u16::try_from(width)
        .map_err(|_| Error::Format("map matrix width exceeds 16 bits".into()))?;
    let height = u16::try_from(height)
        .map_err(|_| Error::Format("map matrix height exceeds 16 bits".into()))?;

    let mut bytes = vec![0u8; len];
    bytes[8..].fill(0xFF);
    if let Some(reserved) = rd16(source, 2) {
        bytes[2..4].copy_from_slice(&reserved.to_le_bytes());
    }
    // Mode 0 exposes exactly the non-empty cells listed in this new matrix.
    bytes[0..2].copy_from_slice(&0u16.to_le_bytes());
    bytes[4..6].copy_from_slice(&width.to_le_bytes());
    bytes[6..8].copy_from_slice(&height.to_le_bytes());

    let mut seen = HashSet::new();
    for &(cell, chunk) in placements {
        if cell >= cell_count || chunk == u32::MAX || !seen.insert(cell) {
            return Err(Error::Format("private map matrix placement is invalid".into()));
        }
        let at = 8 + cell * 4;
        bytes[at..at + 4].copy_from_slice(&chunk.to_le_bytes());
    }
    Ok(bytes)
}

/// Copy a zone's chunk references into a private mode-0 matrix without
/// filling empty cells or changing the original matrix coordinates.
fn detach_zone_chunks(bridge: &Bridge, zone_id: usize) -> Result<(), Error> {
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let old_matrix = matrix(bridge, zone.matrix)?;
    let old_matrix_member = Member {
        arc: MATRICES,
        index: zone.matrix as usize,
    };
    let old_matrix_bytes = bridge.member(old_matrix_member)?;
    let cell_count = old_matrix
        .width
        .checked_mul(old_matrix.height)
        .ok_or_else(|| Error::Format("map matrix cell count overflows".into()))?;
    let chunk_table_len = 8usize
        .checked_add(
            cell_count
                .checked_mul(4)
                .ok_or_else(|| Error::Format("map matrix chunk table size overflows".into()))?,
        )
        .ok_or_else(|| Error::Format("map matrix chunk table size overflows".into()))?;
    let complete_matrix_len = if old_matrix.mode == 1 {
        chunk_table_len
            .checked_add(
                cell_count.checked_mul(4).ok_or_else(|| {
                    Error::Format("map matrix zone table size overflows".into())
                })?,
            )
            .ok_or_else(|| Error::Format("map matrix size overflows".into()))?
    } else {
        chunk_table_len
    };
    if old_matrix_bytes.len() < complete_matrix_len {
        return Err(Error::Format("map matrix tables are truncated".into()));
    }

    let mut owned = Vec::new();
    for cell in 0..cell_count {
        let chunk = *old_matrix
            .chunks
            .get(cell)
            .ok_or_else(|| Error::Format("map matrix chunk table is truncated".into()))?;
        if chunk == u32::MAX {
            continue;
        }
        if old_matrix.mode == 1
            && old_matrix.zones.get(cell) != Some(&(zone_id as u32))
        {
            continue;
        }
        owned.push((cell, chunk as usize));
    }
    if owned.is_empty() {
        return Err(Error::BadPath(
            "this map has no ground chunks to make independent".into(),
        ));
    }

    let matrix_shared = zones
        .iter()
        .any(|other| other.id != zone_id && other.matrix == zone.matrix);
    // Mode-1 matrices have per-cell ownership; unique mode-0 matrices already
    // belong only to this zone. Both can update their own pointers in place.
    // Only a shared mode-0 matrix needs a separate matrix ID.
    let needs_private_matrix = matrix_requires_copy(old_matrix.mode, matrix_shared);
    let new_matrix_id = if needs_private_matrix {
        Some(next_free_matrix_member(bridge, &[])?)
    } else {
        None
    };

    let next_chunk = next_archive_member(bridge, CHUNKS)?;
    let chunk_end = next_chunk
        .checked_add(owned.len())
        .ok_or_else(|| Error::BadPath("ground chunk member index overflows".into()))?;
    if chunk_end > u32::MAX as usize {
        return Err(Error::BadPath(
            "no free ground chunk member indices remain".into(),
        ));
    }
    let project = bridge
        .project()
        .cloned()
        .ok_or_else(|| Error::BadPath("no project is open: changes need a mod to go in".into()))?;

    let placements: Vec<(usize, u32)> = owned
        .iter()
        .enumerate()
        .map(|(offset, (cell, _))| (*cell, (next_chunk + offset) as u32))
        .collect();
    let mut matrix_bytes = if needs_private_matrix {
        private_matrix_bytes(
            old_matrix.width,
            old_matrix.height,
            &old_matrix_bytes,
            &placements,
        )?
    } else {
        old_matrix_bytes.clone()
    };
    if !needs_private_matrix {
        for &(cell, chunk) in &placements {
            let at = 8 + cell * 4;
            let slot = matrix_bytes
                .get_mut(at..at + 4)
                .ok_or_else(|| Error::Format("map matrix chunk pointer is missing".into()))?;
            slot.copy_from_slice(&chunk.to_le_bytes());
        }
    }

    let headers_member = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(headers_member)?;
    let header_at = zone_id
        .checked_mul(ZONE_RECORD)
        .and_then(|base| base.checked_add(4))
        .ok_or_else(|| Error::BadPath("zone matrix header offset overflows".into()))?;
    let header_slot = if needs_private_matrix {
        Some(
            headers
                .get_mut(header_at..header_at + 2)
                .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?,
        )
    } else {
        None
    };

    // Copy source members byte-for-byte so mixed raw/LZ archive entries keep
    // their own storage form. Each owned cell receives a distinct new member.
    for (offset, (_, source)) in owned.iter().enumerate() {
        let stored = bridge.member_stored(Member {
            arc: CHUNKS,
            index: *source,
        })?;
        project
            .write_member(CHUNKS, next_chunk + offset, &stored)
            .map_err(|error| Error::Missing(error.to_string()))?;
    }

    // Complete all chunk and matrix writes before redirecting a shared header.
    let target_matrix_member = Member {
        arc: MATRICES,
        index: new_matrix_id.unwrap_or(zone.matrix as usize),
    };
    crate::catalog::write_member(bridge, target_matrix_member, &matrix_bytes)?;
    if let (Some(matrix_id), Some(slot)) = (new_matrix_id, header_slot) {
        slot.copy_from_slice(&(matrix_id as u16).to_le_bytes());
        crate::catalog::write_member(bridge, headers_member, &headers)?;
    }
    Ok(())
}
/// Ensure prop edits cannot mutate a chunk still referenced by another cell
/// or map. This is idempotent: the expensive clone is made only when sharing
/// is present, and subsequent editor opens leave the private chunks alone.
/// Returns true if the map had to be detached.
pub fn ensure_private_chunks(bridge: &Bridge, zone_id: usize) -> Result<bool, Error> {
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let current = matrix(bridge, zone.matrix)?;
    let cells = zone_chunks(bridge, zone_id)?;
    if cells.is_empty() {
        return Err(Error::BadPath(
            "this map has no ground chunks to make independent".into(),
        ));
    }

    let own_chunks: Vec<usize> = cells.iter().map(|(_, _, chunk)| *chunk).collect();
    let own_set: HashSet<usize> = own_chunks.iter().copied().collect();
    let matrix_shared = zones
        .iter()
        .any(|other| other.id != zone_id && other.matrix == zone.matrix);
    let mut other_chunks = HashSet::new();
    if current.mode == 1 || !matrix_shared {
        // In a mode-1 matrix, another zone may share a chunk member even
        // though its matrix cells are distinct. Also catch chunk reuse across
        // otherwise independent matrices.
        for other in zones.iter().filter(|other| other.id != zone_id) {
            for (_, _, chunk) in zone_chunks(bridge, other.id)? {
                if own_set.contains(&chunk) {
                    other_chunks.insert(chunk);
                }
            }
            if other_chunks.len() == own_set.len() {
                break;
            }
        }
    }

    if !chunks_need_private_copies(current.mode, matrix_shared, &own_chunks, &other_chunks) {
        return Ok(false);
    }

    // Preserve the exact existing matrix footprint, including internal holes.
    detach_zone_chunks(bridge, zone_id)?;
    Ok(true)
}

/// The byte range occupied by a chunk's final object section.
pub(crate) fn chunk_object_span(bytes: &[u8]) -> Result<(usize, usize, usize), Error> {
    let n = rd16(bytes, 2).ok_or_else(|| Error::Format("map chunk has no section count".into()))?
        as usize;
    if n == 0 {
        return Err(Error::Format("map chunk has no object section".into()));
    }
    let start = rd32(bytes, 4 + (n - 1) * 4)
        .ok_or_else(|| Error::Format("map chunk object section has no start".into()))?
        as usize;
    let end = rd32(bytes, 4 + n * 4)
        .ok_or_else(|| Error::Format("map chunk object section has no end".into()))?
        as usize;
    if start.checked_add(4).is_none_or(|v| v > end) || end > bytes.len() {
        return Err(Error::Format(
            "map chunk object section is out of bounds".into(),
        ));
    }
    let count = rd32(bytes, start)
        .ok_or_else(|| Error::Format("map chunk object count is missing".into()))?
        as usize;
    let record_bytes = count
        .checked_mul(16)
        .and_then(|size| start.checked_add(4)?.checked_add(size))
        .ok_or_else(|| Error::Format("map chunk object list size overflows".into()))?;
    if record_bytes > end {
        return Err(Error::Format("map chunk object list is truncated".into()));
    }
    Ok((n, start, end))
}

/// Use the source chunk's mesh and tile attributes but preserve the objects
/// already placed in the destination cell. Object coordinates are local to
/// the chunk, so the records remain valid when the chunk is replaced.
fn ground_with_destination_objects(ground: &[u8], destination: &[u8]) -> Result<Vec<u8>, Error> {
    let (ground_sections, ground_start, ground_end) = chunk_object_span(ground)?;
    let (_, destination_start, destination_end) = chunk_object_span(destination)?;
    let objects = &destination[destination_start..destination_end];
    let mut out = Vec::with_capacity(ground.len() - (ground_end - ground_start) + objects.len());
    out.extend_from_slice(&ground[..ground_start]);
    out.extend_from_slice(objects);
    out.extend_from_slice(&ground[ground_end..]);
    let new_end = ground_start + objects.len();
    let end_at = 4 + ground_sections * 4;
    out[end_at..end_at + 4].copy_from_slice(&(new_end as u32).to_le_bytes());
    Ok(out)
}

fn next_archive_member(bridge: &Bridge, arc: u16) -> Result<usize, Error> {
    let base = bridge.base_archive(arc)?.len();
    let project_next = bridge
        .project()
        .and_then(|project| project.last_member(arc))
        .map_or(0, |last| last.saturating_add(1));
    Ok(base.max(project_next))
}

/// Select an unused Black/White matrix slot. The NARC has 255 addressable
/// matrix IDs; appending member 255 is not a valid substitute for a free slot.
/// A shared mode-0 matrix needs a separate ID. Mode-1 matrices have
/// per-cell zone ownership; a unique mode-0 matrix is already isolated.
fn matrix_requires_copy(mode: u16, shared: bool) -> bool {
    mode != 1 && shared
}

fn choose_free_matrix_id(
    used: &HashSet<u16>,
    reserved: &HashSet<u16>,
    project_overrides: &HashSet<usize>,
) -> Option<u16> {
    (0u16..=254).find(|id| {
        !used.contains(id)
            && !reserved.contains(id)
            && !project_overrides.contains(&(*id as usize))
    })
}

/// A matrix slot is reusable only when no zone points at it, the mod has not
/// already written data there, and the editor's undo stack does not refer to it.
fn next_free_matrix_member(
    bridge: &Bridge,
    reserved_ids: &[u16],
) -> Result<usize, Error> {
    let zones = world::zones(bridge)?;
    let used: HashSet<u16> = zones.iter().map(|zone| zone.matrix).collect();
    let reserved: HashSet<u16> = reserved_ids.iter().copied().collect();
    let project_overrides: HashSet<usize> = bridge
        .project()
        .map(|project| project.members(MATRICES).into_iter().collect())
        .unwrap_or_default();
    choose_free_matrix_id(&used, &reserved, &project_overrides)
        .map(|id| id as usize)
        .ok_or_else(|| {
            Error::BadPath(
                "all 255 Black/White map matrix slots are in use, modified by this project, or reserved by undo history".into(),
            )
        })
}

/// Clone a chunk while clearing only its placed-object section. The geometry,
/// materials, collision grid and any trailing sections remain unchanged.
fn chunk_without_objects(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let (sections, start, end) = chunk_object_span(bytes)?;
    let new_end = start
        .checked_add(4)
        .ok_or_else(|| Error::Format("empty object section offset overflows".into()))?;
    let mut out = Vec::with_capacity(bytes.len() - (end - start) + 4);
    out.extend_from_slice(&bytes[..new_end]);
    out[start..start + 4].copy_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&bytes[end..]);
    let end_at = 4 + sections * 4;
    let pointer = out
        .get_mut(end_at..end_at + 4)
        .ok_or_else(|| Error::Format("map chunk object end pointer is missing".into()))?;
    pointer.copy_from_slice(&(new_end as u32).to_le_bytes());
    Ok(out)
}

/// Resizes one selected zone to a rectangular grid of 32x32 map chunks.
/// Every cell receives its own chunk copy, so painting or placing objects in
/// one cell cannot alter another cell or a source asset used by another map.
/// Existing chunks are retained inside the new bounds; new cells clone the
/// map's ground geometry and material layout, but start with no placed objects.
/// Returns the previous matrix ID.
pub fn resize_zone(
    bridge: &Bridge,
    zone_id: usize,
    width_chunks: usize,
    height_chunks: usize,
) -> Result<u16, Error> {
    const MAX_CHUNKS: usize = 30;
    if width_chunks == 0
        || height_chunks == 0
        || width_chunks > MAX_CHUNKS
        || height_chunks > MAX_CHUNKS
    {
        return Err(Error::BadPath(format!(
            "map dimensions must be between 1 and {MAX_CHUNKS} chunks per side"
        )));
    }
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let old_matrix_id = zone.matrix;
    let old_matrix = matrix(bridge, old_matrix_id)?;
    let old_bytes = bridge.member(Member {
        arc: MATRICES,
        index: old_matrix_id as usize,
    })?;

    let mut owned = Vec::new();
    for i in 0..old_matrix.width.saturating_mul(old_matrix.height) {
        let Some(&chunk) = old_matrix.chunks.get(i) else {
            continue;
        };
        if chunk == u32::MAX {
            continue;
        }
        if old_matrix.mode == 1 && old_matrix.zones.get(i) != Some(&(zone_id as u32)) {
            continue;
        }
        owned.push((i % old_matrix.width, i / old_matrix.width, chunk as usize));
    }
    if owned.is_empty() {
        return Err(Error::BadPath(
            "this map has no existing 3D ground chunk to use as a template".into(),
        ));
    }
    let min_x = owned.iter().map(|p| p.0).min().unwrap_or(0);
    let min_z = owned.iter().map(|p| p.1).min().unwrap_or(0);
    let old_max_x = owned.iter().map(|p| p.0).max().unwrap_or(min_x);
    let old_max_z = owned.iter().map(|p| p.1).max().unwrap_or(min_z);
    let old_width = old_max_x + 1 - min_x;
    let old_height = old_max_z + 1 - min_z;

    // Keep the current matrix offset so the zone's event coordinates and
    // header spawn position remain in the same coordinate system.
    let matrix_width = min_x
        .checked_add(width_chunks)
        .ok_or_else(|| Error::BadPath("map matrix width overflows".into()))?;
    let matrix_height = min_z
        .checked_add(height_chunks)
        .ok_or_else(|| Error::BadPath("map matrix height overflows".into()))?;
    if matrix_width > MAX_CHUNKS || matrix_height > MAX_CHUNKS {
        return Err(Error::BadPath(format!(
            "this map's existing matrix offset leaves room for at most {}x{} chunks",
            MAX_CHUNKS.saturating_sub(min_x),
            MAX_CHUNKS.saturating_sub(min_z)
        )));
    }

    // Do not let a smaller footprint strand an NPC, warp, sign, trigger,
    // placed model or the player's start location.
    if width_chunks < old_width || height_chunks < old_height {
        let current_map = zone_map(bridge, zone_id)?;
        let new_width = (width_chunks * CHUNK_TILES) as i32;
        let new_height = (height_chunks * CHUNK_TILES) as i32;
        for event in &current_map.events {
            if event.x < 0 || event.z < 0 {
                continue; // Rail-position events do not use the tile grid.
            }
            let right = event.x.saturating_add(event.w.max(1));
            let bottom = event.z.saturating_add(event.h.max(1));
            if right > new_width || bottom > new_height {
                return Err(Error::BadPath(format!(
                    "cannot shrink this map: {} event {} would fall outside the new footprint",
                    event.kind,
                    event.index + 1
                )));
            }
        }

        for prop in crate::props::props(bridge, zone_id)? {
            let footprint = crate::maprender::prop_info(bridge, zone_id, prop.model)
                .map_err(|error| Error::BadPath(format!(
                    "cannot safely shrink this map: could not determine the footprint of placed model {} ({error})",
                    prop.model
                )))?;
            if !prop_footprint_fits(&prop, &footprint, new_width as f32, new_height as f32) {
                return Err(Error::BadPath(format!(
                    "cannot shrink this map: placed model {} at ({:.1}, {:.1}) would fall outside the new footprint",
                    prop.model, prop.x, prop.z
                )));
            }
        }

        let headers = bridge.member(Member {
            arc: ZONE_HEADERS,
            index: 0,
        })?;
        let header_at = zone_id * ZONE_RECORD;
        let start_x = rd32(&headers, header_at + 0x24).unwrap_or(u32::MAX) as i32;
        let start_z = rd32(&headers, header_at + 0x2C).unwrap_or(u32::MAX) as i32;
        if start_x >= 0
            && start_z >= 0
            && (!start_axis_fits(start_x, min_x, old_width, width_chunks)
                || !start_axis_fits(start_z, min_z, old_height, height_chunks))
        {
            return Err(Error::BadPath(format!(
                "cannot shrink this map: the player start position ({start_x}, {start_z}) would fall outside the new footprint"
            )));
        }
    }

    // A valid 32x32 mesh is required for every output cell. Search the
    // current map for one, rather than guessing an asset from another area.
    let mut template = None;
    for &(_, _, source_id) in &owned {
        let Ok(bytes) = bridge.member(Member {
            arc: CHUNKS,
            index: source_id,
        }) else {
            continue;
        };
        if chunk_grid(&bytes)
            .is_some_and(|(_, w, h)| w == CHUNK_TILES as u16 && h == CHUNK_TILES as u16)
            && chunk_object_span(&bytes).is_ok()
        {
            template = Some(bytes);
            break;
        }
    }
    let template = template.ok_or_else(|| {
        Error::BadPath("this map has no valid 32x32 ground chunk that can be cloned".into())
    })?;
    let empty_template = chunk_without_objects(&template)?;

    let cell_count = matrix_width
        .checked_mul(matrix_height)
        .ok_or_else(|| Error::BadPath("map matrix cell count overflows".into()))?;
    let matrix_len = 8usize
        .checked_add(
            cell_count
                .checked_mul(4)
                .ok_or_else(|| Error::BadPath("map matrix size overflows".into()))?,
        )
        .ok_or_else(|| Error::BadPath("map matrix size overflows".into()))?;
    let mut matrix_bytes = vec![0u8; matrix_len];
    // 0xFFFFFFFF is the game's empty-cell marker; zero would point at chunk 0.
    matrix_bytes[8..].fill(0xFF);
    // Mode 0 is a private, single-zone matrix: it contains only chunk IDs.
    // Keep the reserved word from the previous matrix where possible.
    if let Some(reserved) = rd16(&old_bytes, 2) {
        matrix_bytes[2..4].copy_from_slice(&reserved.to_le_bytes());
    }
    matrix_bytes[0..2].copy_from_slice(&0u16.to_le_bytes());
    matrix_bytes[4..6].copy_from_slice(&(matrix_width as u16).to_le_bytes());
    matrix_bytes[6..8].copy_from_slice(&(matrix_height as u16).to_le_bytes());

    // Build a source lookup in zone-local coordinates. Cells are copied
    // independently even when the source ROM reused a chunk in many places.
    let mut sources = HashMap::new();
    for (x, z, source) in owned {
        let local_x = x - min_x;
        let local_z = z - min_z;
        if local_x < width_chunks && local_z < height_chunks {
            sources.insert(local_z * width_chunks + local_x, source);
        }
    }

    // Matrix IDs are a fixed 0..254 space, not an append-only archive.
    let new_matrix_id = next_free_matrix_member(bridge, &[])?;
    let mut next_chunk = next_archive_member(bridge, CHUNKS)?;
    for local_z in 0..height_chunks {
        for local_x in 0..width_chunks {
            let local_cell = local_z * width_chunks + local_x;
            let matrix_cell = (min_z + local_z) * matrix_width + min_x + local_x;
            let chunk_bytes = match sources.get(&local_cell).copied() {
                Some(source) => {
                    let bytes = bridge.member(Member {
                        arc: CHUNKS,
                        index: source,
                    })?;
                    let Some((_, w, h)) = chunk_grid(&bytes) else {
                        return Err(Error::BadPath(format!(
                            "source map chunk {source} has no editable ground grid"
                        )));
                    };
                    if (w, h) != (CHUNK_TILES as u16, CHUNK_TILES as u16)
                        || chunk_object_span(&bytes).is_err()
                    {
                        return Err(Error::BadPath(format!(
                            "source map chunk {source} is not a valid 32x32 editable chunk"
                        )));
                    }
                    bytes
                }
                None => empty_template.clone(),
            };
            if next_chunk >= u32::MAX as usize {
                return Err(Error::BadPath(
                    "no free ground chunk member index remains".into(),
                ));
            }
            let chunk_id = next_chunk;
            next_chunk += 1;
            crate::catalog::write_member(
                bridge,
                Member {
                    arc: CHUNKS,
                    index: chunk_id,
                },
                &chunk_bytes,
            )?;
            let at = 8 + matrix_cell * 4;
            matrix_bytes[at..at + 4].copy_from_slice(&(chunk_id as u32).to_le_bytes());
        }
    }

    crate::catalog::write_member(
        bridge,
        Member {
            arc: MATRICES,
            index: new_matrix_id,
        },
        &matrix_bytes,
    )?;
    let headers_member = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(headers_member)?;
    let at = zone_id * ZONE_RECORD + 4;
    let slot = headers
        .get_mut(at..at + 2)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    slot.copy_from_slice(&(new_matrix_id as u16).to_le_bytes());
    crate::catalog::write_member(bridge, headers_member, &headers)?;
    Ok(old_matrix_id)
}

#[derive(Debug, Clone, Copy)]
pub struct GroundChunkStamp {
    pub zone_id: usize,
    pub target_x: usize,
    pub target_z: usize,
    pub source_zone: usize,
    pub source_x: usize,
    pub source_z: usize,
    pub season: usize,
    /// Matrix IDs held by the editor's undo history.
    pub reserved_matrix_ids: Vec<u16>,
}

/// Replace one 32 by 32 cell with a reusable chunk from any other map.
/// The chunk is copied into a new NARC member and a private matrix is made
/// for this zone, so other locations sharing the original matrix are safe.
/// Returns the old matrix id for an undo operation.
/// Data needed to undo a ground-chunk stamp.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StampUndo {
    /// Matrix ID referenced by the zone before the stamp.
    pub previous_matrix: u16,
    /// Matrix ID referenced by the zone after the stamp.
    pub current_matrix: u16,
    /// Chunk referenced by the destination cell before the stamp.
    pub previous_chunk: u32,
    /// Chunk referenced by the destination cell after the stamp.
    pub current_chunk: u32,
}

/// Replace one 32 by 32 cell with a reusable chunk from any other map.
/// A shared mode-0 matrix is detached; mode-1 or unique mode-0 matrices are
/// updated in place and can be undone by restoring the previous cell pointer.
pub fn stamp_ground_chunk(bridge: &Bridge, stamp: GroundChunkStamp) -> Result<StampUndo, Error> {
    let GroundChunkStamp {
        zone_id,
        target_x,
        target_z,
        source_zone,
        source_x,
        source_z,
        season,
        reserved_matrix_ids,
    } = stamp;
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let source_chunks = zone_chunks(bridge, source_zone)?;
    let source_chunk = source_chunks
        .iter()
        .find(|(x, z, _)| *x == source_x && *z == source_z)
        .map(|(_, _, chunk)| *chunk)
        .ok_or_else(|| {
            Error::Missing(format!("ground chunk {source_zone}:{source_x},{source_z}"))
        })?;

    let old_matrix = zone.matrix;
    let current_matrix = matrix(bridge, old_matrix)?;
    let owned: Vec<(usize, usize)> = (0..current_matrix.width * current_matrix.height)
        .filter(|&i| current_matrix.chunks[i] != u32::MAX)
        .filter(|&i| {
            current_matrix.mode != 1 || current_matrix.zones.get(i) == Some(&(zone_id as u32))
        })
        .map(|i| (i % current_matrix.width, i / current_matrix.width))
        .collect();
    let cx0 = owned
        .iter()
        .map(|p| p.0)
        .min()
        .ok_or_else(|| Error::Format(format!("zone {zone_id} has no map chunks")))?;
    let cz0 = owned
        .iter()
        .map(|p| p.1)
        .min()
        .ok_or_else(|| Error::Format(format!("zone {zone_id} has no map chunks")))?;
    let width = owned.iter().map(|p| p.0).max().unwrap_or(cx0) + 1 - cx0;
    let height = owned.iter().map(|p| p.1).max().unwrap_or(cz0) + 1 - cz0;
    if target_x >= width || target_z >= height {
        return Err(Error::BadPath(
            "ground stamp is outside this map's chunk grid".into(),
        ));
    }
    let matrix_cell = (cz0 + target_z) * current_matrix.width + (cx0 + target_x);
    if current_matrix.chunks.get(matrix_cell).copied() == Some(u32::MAX)
        || (current_matrix.mode == 1
            && current_matrix.zones.get(matrix_cell) != Some(&(zone_id as u32)))
    {
        return Err(Error::BadPath(
            "there is no map chunk at the selected destination cell".into(),
        ));
    }
    let previous_chunk = current_matrix.chunks[matrix_cell];
    let ground = bridge.member(Member {
        arc: CHUNKS,
        index: source_chunk,
    })?;
    let destination = bridge.member(Member {
        arc: CHUNKS,
        index: previous_chunk as usize,
    })?;
    let Some((_, gw, gh)) = chunk_grid(&ground) else {
        return Err(Error::Format(
            "source chunk has no 32 by 32 ground grid".into(),
        ));
    };
    let Some((_, dw, dh)) = chunk_grid(&destination) else {
        return Err(Error::Format(
            "destination chunk has no editable ground grid".into(),
        ));
    };
    if (gw, gh) != (CHUNK_TILES as u16, CHUNK_TILES as u16)
        || (dw, dh) != (CHUNK_TILES as u16, CHUNK_TILES as u16)
    {
        return Err(Error::BadPath(
            "ground stamps require 32 by 32 source and destination chunks".into(),
        ));
    }
    let merged = ground_with_destination_objects(&ground, &destination)?;

    // Only a shared mode-0 matrix needs a new matrix ID. Mode-1 matrices
    // retain their per-cell owner table, and a unique mode-0 matrix is already
    // isolated, so both can update just this cell's pointer in place.
    let matrix_shared = zones
        .iter()
        .any(|other| other.id != zone_id && other.matrix == old_matrix);
    let detached_matrix = if matrix_requires_copy(current_matrix.mode, matrix_shared) {
        Some(next_free_matrix_member(bridge, &reserved_matrix_ids)? as u16)
    } else {
        None
    };

    let new_chunk = next_archive_member(bridge, CHUNKS)?;
    if new_chunk >= u32::MAX as usize {
        return Err(Error::BadPath("no free chunk member index remains".into()));
    }
    let mut matrix_bytes = bridge.member(Member {
        arc: MATRICES,
        index: old_matrix as usize,
    })?;
    let chunk_at = 8 + matrix_cell * 4;
    let chunk_slot = matrix_bytes
        .get_mut(chunk_at..chunk_at + 4)
        .ok_or_else(|| Error::Format("map matrix chunk table is truncated".into()))?;
    chunk_slot.copy_from_slice(&(new_chunk as u32).to_le_bytes());

    let headers_member = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(headers_member)?;
    let header_slot = if detached_matrix.is_some() {
        let at = zone_id
            .checked_mul(ZONE_RECORD)
            .and_then(|base| base.checked_add(4))
            .ok_or_else(|| Error::BadPath("zone matrix header offset overflows".into()))?;
        Some(
            headers
                .get_mut(at..at + 2)
                .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?,
        )
    } else {
        None
    };

    // Dependencies are written first; neither the chunk nor matrix pointer
    // can become reachable before the destination texture banks contain them.
    crate::map_assets::import_ground_chunk_textures(
        bridge,
        zone_id,
        source_zone,
        source_chunk,
        season,
    )?;
    crate::catalog::write_member(
        bridge,
        Member {
            arc: CHUNKS,
            index: new_chunk,
        },
        &merged,
    )?;
    let target_matrix = detached_matrix.unwrap_or(old_matrix);
    crate::catalog::write_member(
        bridge,
        Member {
            arc: MATRICES,
            index: target_matrix as usize,
        },
        &matrix_bytes,
    )?;
    if let (Some(new_matrix), Some(slot)) = (detached_matrix, header_slot) {
        slot.copy_from_slice(&new_matrix.to_le_bytes());
        crate::catalog::write_member(bridge, headers_member, &headers)?;
    }
    Ok(StampUndo {
        previous_matrix: old_matrix,
        current_matrix: target_matrix as u16,
        previous_chunk,
        current_chunk: new_chunk as u32,
    })
}

/// Restore one matrix cell only when it still points to the chunk created
/// by the stamp being undone. All other cells and header/ownership data stay
/// byte-for-byte unchanged.
fn restore_chunk_pointer_bytes(
    matrix_bytes: &mut [u8],
    cell: usize,
    expected_chunk: u32,
    previous_chunk: u32,
) -> Result<(), Error> {
    if previous_chunk == u32::MAX {
        return Err(Error::BadPath("cannot restore an empty ground chunk pointer".into()));
    }
    let at = 8usize
        .checked_add(
            cell.checked_mul(4)
                .ok_or_else(|| Error::Format("map matrix pointer offset overflows".into()))?,
        )
        .ok_or_else(|| Error::Format("map matrix pointer offset overflows".into()))?;
    let end = at
        .checked_add(4)
        .ok_or_else(|| Error::Format("map matrix pointer offset overflows".into()))?;
    let current = rd32(matrix_bytes, at)
        .ok_or_else(|| Error::Format("map matrix chunk pointer is missing".into()))?;
    if current != expected_chunk {
        return Err(Error::BadPath(
            "cannot undo ground stamp because its destination cell has changed".into(),
        ));
    }
    let slot = matrix_bytes
        .get_mut(at..end)
        .ok_or_else(|| Error::Format("map matrix chunk pointer is missing".into()))?;
    slot.copy_from_slice(&previous_chunk.to_le_bytes());
    Ok(())
}

/// Restore a ground-chunk pointer changed by an in-place stamp. Refuses
/// to overwrite a cell which has changed since the stamp being undone.
pub fn restore_ground_chunk_pointer(
    bridge: &Bridge,
    zone_id: usize,
    target_x: usize,
    target_z: usize,
    expected_chunk: u32,
    previous_chunk: u32,
) -> Result<(), Error> {
    bridge.member(Member {
        arc: CHUNKS,
        index: previous_chunk as usize,
    })?;
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let current = matrix(bridge, zone.matrix)?;
    let matrix_shared = zones
        .iter()
        .any(|other| other.id != zone_id && other.matrix == zone.matrix);
    if matrix_requires_copy(current.mode, matrix_shared) {
        return Err(Error::BadPath(
            "cannot undo an in-place stamp because this map's matrix is now shared".into(),
        ));
    }
    let owned: Vec<(usize, usize)> = (0..current.width * current.height)
        .filter(|&i| current.chunks[i] != u32::MAX)
        .filter(|&i| current.mode != 1 || current.zones.get(i) == Some(&(zone_id as u32)))
        .map(|i| (i % current.width, i / current.width))
        .collect();
    let cx0 = owned
        .iter()
        .map(|p| p.0)
        .min()
        .ok_or_else(|| Error::Format(format!("zone {zone_id} has no map chunks")))?;
    let cz0 = owned
        .iter()
        .map(|p| p.1)
        .min()
        .ok_or_else(|| Error::Format(format!("zone {zone_id} has no map chunks")))?;
    let cx = cx0
        .checked_add(target_x)
        .ok_or_else(|| Error::BadPath("ground chunk x coordinate overflows".into()))?;
    let cz = cz0
        .checked_add(target_z)
        .ok_or_else(|| Error::BadPath("ground chunk z coordinate overflows".into()))?;
    if cx >= current.width || cz >= current.height {
        return Err(Error::BadPath("ground stamp undo is outside the current map".into()));
    }
    let cell = cz * current.width + cx;
    if current.mode == 1 && current.zones.get(cell) != Some(&(zone_id as u32)) {
        return Err(Error::BadPath("ground stamp undo cell is not owned by this zone".into()));
    }
    let member = Member {
        arc: MATRICES,
        index: zone.matrix as usize,
    };
    let mut bytes = bridge.member(member)?;
    restore_chunk_pointer_bytes(&mut bytes, cell, expected_chunk, previous_chunk)?;
    crate::catalog::write_member(bridge, member, &bytes)
}

/// Restore a zone's prior matrix reference. Used by the editor's undo stack;
/// the old matrix and its chunk members are never modified by stamping.
pub fn set_zone_matrix(bridge: &Bridge, zone_id: usize, matrix_id: u16) -> Result<(), Error> {
    let member = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(member)?;
    let at = zone_id * ZONE_RECORD + 4;
    if at + 2 > headers.len() {
        return Err(Error::Missing(format!("zone {zone_id}")));
    }
    headers[at..at + 2].copy_from_slice(&matrix_id.to_le_bytes());
    crate::catalog::write_member(bridge, member, &headers)
}

/// Undo a stamp that detached a shared mode-0 matrix. Restore the zone's
/// original matrix and remove the now-unreferenced override created by the stamp,
/// returning that scarce 0..254 matrix ID to the allocator.
pub fn restore_stamped_matrix(
    bridge: &Bridge,
    zone_id: usize,
    expected_current: u16,
    previous_matrix: u16,
) -> Result<(), Error> {
    if expected_current == previous_matrix {
        return Err(Error::BadPath(
            "matrix undo was requested for a stamp that did not detach a matrix".into(),
        ));
    }
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    if zones
        .iter()
        .any(|other| other.id != zone_id && other.matrix == expected_current)
    {
        return Err(Error::BadPath(
            "cannot undo this stamp: its detached matrix is now referenced by another zone".into(),
        ));
    }

    let project = bridge
        .project()
        .cloned()
        .ok_or_else(|| Error::BadPath("no project is open: changes need a mod to go in".into()))?;
    let has_override = project
        .member(MATRICES, expected_current as usize)
        .is_some();

    if zone.matrix == expected_current {
        if !has_override {
            return Err(Error::BadPath(
                "cannot undo this stamp: the detached matrix override is missing".into(),
            ));
        }
        set_zone_matrix(bridge, zone_id, previous_matrix)?;
    } else if zone.matrix != previous_matrix {
        return Err(Error::BadPath(
            "cannot undo this stamp because the zone matrix has changed since the stamp".into(),
        ));
    }

    // If a previous undo attempt restored the header but failed during cleanup,
    // retrying is safe: a missing override means the slot is already released.
    if has_override {
        crate::catalog::revert(
            bridge,
            Member {
                arc: MATRICES,
                index: expected_current as usize,
            },
        )?;
    }
    Ok(())
}

/// Convert a grid-position event to a tile rectangle. Rail records reuse
/// the same byte offsets for railIndex/lineGrid/widthGrid/lineSize/widthSize;
/// those values are not map tiles and must not participate in map bounds.
fn event_grid_bounds(
    kind: &str,
    rail: bool,
    value: impl Fn(&str) -> i64,
) -> (i64, i64, i64, i64) {
    if rail {
        return (-1, -1, 0, 0);
    }
    match kind {
        "npc" => (value("gridX"), value("gridZ"), 1, 1),
        "bg" => (value("x"), value("z"), 1, 1),
        // Warp positions are stored in sixteenths of a tile.
        "warp" => (
            value("x") >> 4,
            value("z") >> 4,
            value("sizeX").max(1),
            value("sizeZ").max(1),
        ),
        "pos" => (
            value("x"),
            value("z"),
            value("sizeX").max(1),
            value("sizeZ").max(1),
        ),
        _ => (-1, -1, 0, 0),
    }
}

/// A zone's map and events.
pub fn zone_map(bridge: &Bridge, zone_id: usize) -> Result<ZoneMap, Error> {
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .cloned()
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let m = matrix(bridge, zone.matrix)?;
    // The cells this zone owns: in a shared matrix (mode 1) those that
    // name it, otherwise every cell with a chunk.
    let cells: Vec<(usize, usize)> = (0..m.width * m.height)
        .filter(|&i| m.chunks[i] != u32::MAX)
        .filter(|&i| m.mode != 1 || m.zones.get(i) == Some(&(zone_id as u32)))
        .map(|i| (i % m.width, i / m.width))
        .collect();
    let (cx0, cz0) = (
        cells.iter().map(|c| c.0).min().unwrap_or(0),
        cells.iter().map(|c| c.1).min().unwrap_or(0),
    );
    let (cx1, cz1) = (
        cells.iter().map(|c| c.0).max().unwrap_or(0),
        cells.iter().map(|c| c.1).max().unwrap_or(0),
    );
    let (wc, hc) = (cx1 + 1 - cx0, cz1 + 1 - cz0);
    let (width, height) = (wc * CHUNK_TILES, hc * CHUNK_TILES);
    let mut terrain = vec![-1i32; width * height];
    let mut flags = vec![0u16; width * height];
    for &(cx, cz) in &cells {
        let chunk = m.chunks[cz * m.width + cx] as usize;
        let Ok(bytes) = bridge.member(Member {
            arc: CHUNKS,
            index: chunk,
        }) else {
            continue;
        };
        let Some((first, gw, gh)) = chunk_grid(&bytes) else {
            continue;
        };
        for tz in 0..(gh as usize).min(CHUNK_TILES) {
            for tx in 0..(gw as usize).min(CHUNK_TILES) {
                let at = first + (tz * gw as usize + tx) * TILE_RECORD;
                let Some(attr) = rd32(&bytes, at + 4) else {
                    continue;
                };
                let i = ((cz - cz0) * CHUNK_TILES + tz) * width + (cx - cx0) * CHUNK_TILES + tx;
                terrain[i] = (attr & 0xFFFF) as i32;
                flags[i] = ((attr >> 16) & 0x7FFF) as u16;
            }
        }
    }

    let file = bridge.member(Member {
        arc: EVENT_FILES,
        index: zone.event_data as usize,
    })?;
    let mut events = Vec::new();
    for (array, (start, count)) in event_arrays().iter().zip(array_spans(&file)) {
        for index in 0..count {
            let base = start + index * array.record_size;
            let f = &array.fields;
            let g = |n: &str| get(&file, base, f, n);
            let rail = g("posType") != 0;
            let (x, z, w, h) = event_grid_bounds(&array.name, rail, &g);
            let event_id = g("eventId") as u16;
            let trainer = (array.name == "npc")
                .then(|| match event_id {
                    3000..=4999 => Some(event_id - 3000),
                    5000..=6999 => Some(event_id - 5000),
                    _ => None,
                })
                .flatten();
            events.push(Event {
                kind: array.name.clone(),
                index,
                x: x as i32 - (cx0 * CHUNK_TILES) as i32,
                z: z as i32 - (cz0 * CHUNK_TILES) as i32,
                w: w as i32,
                h: h as i32,
                trainer,
                to_zone: (array.name == "warp").then(|| g("zoneId") as u16),
                values: tables::values(&file, base, f),
            });
        }
    }
    Ok(ZoneMap {
        zone,
        origin_x: (cx0 * CHUNK_TILES) as i32,
        origin_z: (cz0 * CHUNK_TILES) as i32,
        width,
        height,
        terrain,
        flags,
        events,
    })
}

fn event_file(bridge: &Bridge, zone_id: usize) -> Result<(Member, Vec<u8>), Error> {
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let m = Member {
        arc: EVENT_FILES,
        index: zone.event_data as usize,
    };
    Ok((m, bridge.member(m)?))
}

fn event_data_shared_elsewhere(zones: &[Zone], zone_id: usize, event_data: u16) -> bool {
    zones
        .iter()
        .any(|other| other.id != zone_id && other.event_data == event_data)
}

/// Detach a shared event-data NARC member before editing this zone. A number
/// of Black/White locations reuse the same event file; writes to that member
/// would otherwise change NPCs, doors or triggers in all of them.
/// Returns true only when a private archive member was created.
pub fn ensure_private_events(bridge: &Bridge, zone_id: usize) -> Result<bool, Error> {
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    if !event_data_shared_elsewhere(&zones, zone_id, zone.event_data) {
        return Ok(false);
    }

    let source_member = Member {
        arc: EVENT_FILES,
        index: zone.event_data as usize,
    };
    // Preserve the exact on-disk representation. Event-file archive members
    // are not guaranteed to share one compression form, while the generic
    // writer's appended-member fallback follows the archive's last member.
    let source_stored = bridge.member_stored(source_member)?;
    let new_index = next_archive_member(bridge, EVENT_FILES)?;
    let new_event_data = u16::try_from(new_index).map_err(|_| {
        Error::BadPath("no free event-data archive IDs remain (valid IDs are 0..65535)".into())
    })?;

    let headers_member = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(headers_member)?;
    let header_at = zone_id
        .checked_mul(ZONE_RECORD)
        .and_then(|base| base.checked_add(0x16))
        .ok_or_else(|| Error::BadPath("zone event-data header offset overflows".into()))?;
    let slot = headers
        .get_mut(header_at..header_at + 2)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;

    // Store the exact packed bytes at the new index before redirecting the
    // zone header. This preserves LZ10, LZ11, and raw members individually.
    let project = bridge
        .project()
        .ok_or_else(|| Error::BadPath("no project is open: changes need a mod to go in".into()))?;
    project
        .write_member(EVENT_FILES, new_index, &source_stored)
        .map_err(|error| Error::Missing(error.to_string()))?;
    bridge.invalidate();
    slot.copy_from_slice(&new_event_data.to_le_bytes());
    crate::catalog::write_member(bridge, headers_member, &headers)?;
    Ok(true)
}

/// The names of the maps whose people include one that looks like `code`.
pub fn zones_placing(bridge: &Bridge, code: u16) -> Result<Vec<String>, Error> {
    let zones = world::zones(bridge)?;
    let mut seen: HashSet<u16> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for zone in zones.iter() {
        if !seen.insert(zone.event_data) {
            continue;
        }
        let Ok(file) = bridge.member(Member {
            arc: EVENT_FILES,
            index: zone.event_data as usize,
        }) else {
            continue;
        };
        for (array, (start, count)) in event_arrays().iter().zip(array_spans(&file)) {
            if array.name != "npc" {
                continue;
            }
            let places = (0..count).any(|i| {
                get(
                    &file,
                    start + i * array.record_size,
                    &array.fields,
                    "objCode",
                ) == code as i64
            });
            if places && !out.contains(&zone.name) {
                out.push(zone.name.clone());
            }
        }
    }
    Ok(out)
}

fn array_index(kind: &str) -> Result<usize, Error> {
    event_arrays()
        .iter()
        .position(|a| a.name == kind)
        .ok_or_else(|| Error::BadPath(format!("no event kind {kind}")))
}

/// Writes the given fields of one record in an event file buffer.
fn apply_values(
    file: &mut [u8],
    a: usize,
    index: usize,
    values: &HashMap<String, i64>,
) -> Result<(), Error> {
    let array = &event_arrays()[a];
    let (start, count) = array_spans(file)[a];
    if index >= count {
        return Err(Error::Missing(format!("{} {index}", array.name)));
    }
    let base = start + index * array.record_size;
    for f in &array.fields {
        if let Some(&v) = values.get(&f.name) {
            if f.when
                .as_ref()
                .is_none_or(|w| get(file, base, &array.fields, &w.field) == w.equals)
            {
                let (min, max) = tables::range(f);
                tables::write_field(file, base, f, v.clamp(min, max));
            }
        }
    }
    Ok(())
}

/// Changes fields of one event and writes the zone's event file.
pub fn save_event(
    bridge: &Bridge,
    zone_id: usize,
    kind: &str,
    index: usize,
    values: &HashMap<String, i64>,
) -> Result<(), Error> {
    let (m, mut file) = event_file(bridge, zone_id)?;
    apply_values(&mut file, array_index(kind)?, index, values)?;
    crate::catalog::write_member(bridge, m, &file)
}

/// Adds an event at a map tile (copying the zone's first event of that
/// kind as a template, or zeros), and returns its index.
pub fn add_event(
    bridge: &Bridge,
    zone_id: usize,
    kind: &str,
    x: i32,
    z: i32,
) -> Result<usize, Error> {
    let map = zone_map(bridge, zone_id)?;
    let (m, mut file) = event_file(bridge, zone_id)?;
    let a = array_index(kind)?;
    let array = &event_arrays()[a];
    let (start, count) = array_spans(&file)[a];
    if count >= 255 {
        return Err(Error::BadPath(
            "this zone holds the most events of that kind".into(),
        ));
    }
    let size = array.record_size;
    let mut record = if count > 0 {
        file[start..start + size].to_vec()
    } else {
        vec![0; size]
    };
    let (mx, mz) = ((x + map.origin_x) as i64, (z + map.origin_z) as i64);
    let set = |rec: &mut Vec<u8>, name: &str, v: i64| {
        if let Some(f) = field(&array.fields, name) {
            tables::write_field(rec, 0, f, v);
        }
    };
    set(&mut record, "posType", 0);
    match kind {
        "npc" => {
            set(&mut record, "gridX", mx);
            set(&mut record, "gridZ", mz);
            set(&mut record, "objId", count as i64);
            // A plain person: no script, no trainer, always present.
            set(&mut record, "eventType", 0);
            set(&mut record, "eventId", 0);
            set(&mut record, "eventFlag", 0);
        }
        "warp" => {
            set(&mut record, "x", mx << 4);
            set(&mut record, "z", mz << 4);
            set(&mut record, "sizeX", 1);
            set(&mut record, "sizeZ", 1);
        }
        _ => {
            set(&mut record, "x", mx);
            set(&mut record, "z", mz);
            set(&mut record, "sizeX", 1);
            set(&mut record, "sizeZ", 1);
            set(&mut record, "scriptId", 0);
        }
    }
    let at = start + count * size;
    file.splice(at..at, record);
    file[4 + a] = (count + 1) as u8;
    // The header's offset of what follows the arrays moves with them.
    let trailer = rd32(&file, 0).unwrap_or(0) + size as u32;
    file[0..4].copy_from_slice(&trailer.to_le_bytes());
    crate::catalog::write_member(bridge, m, &file)?;
    Ok(count)
}

/// Removes an event. Later events of the kind move down one index.
pub fn remove_event(
    bridge: &Bridge,
    zone_id: usize,
    kind: &str,
    index: usize,
) -> Result<(), Error> {
    let (m, mut file) = event_file(bridge, zone_id)?;
    let a = array_index(kind)?;
    let size = event_arrays()[a].record_size;
    let (start, count) = array_spans(&file)[a];
    if index >= count {
        return Err(Error::Missing(format!("{kind} {index}")));
    }
    let at = start + index * size;
    file.drain(at..at + size);
    file[4 + a] = (count - 1) as u8;
    let trailer = rd32(&file, 0).unwrap_or(0).saturating_sub(size as u32);
    file[0..4].copy_from_slice(&trailer.to_le_bytes());
    crate::catalog::write_member(bridge, m, &file)
}

/// The raw bytes of one event record.
pub fn event_record(
    bridge: &Bridge,
    zone_id: usize,
    kind: &str,
    index: usize,
) -> Result<Vec<u8>, Error> {
    let (_, file) = event_file(bridge, zone_id)?;
    let a = array_index(kind)?;
    let size = event_arrays()[a].record_size;
    let (start, count) = array_spans(&file)[a];
    if index >= count {
        return Err(Error::Missing(format!("{kind} {index}")));
    }
    Ok(file[start + index * size..start + (index + 1) * size].to_vec())
}

/// Puts a removed record back at its index (`record` comes from
/// `event_record`). Later events of the kind move up one index.
pub fn insert_event(
    bridge: &Bridge,
    zone_id: usize,
    kind: &str,
    index: usize,
    record: &[u8],
) -> Result<(), Error> {
    let (m, mut file) = event_file(bridge, zone_id)?;
    let a = array_index(kind)?;
    let size = event_arrays()[a].record_size;
    let (start, count) = array_spans(&file)[a];
    if record.len() != size {
        return Err(Error::Format(format!("{kind} record is {size} bytes")));
    }
    if index > count || count >= 255 {
        return Err(Error::BadPath(format!("no room for {kind} {index}")));
    }
    let at = start + index * size;
    file.splice(at..at, record.iter().copied());
    file[4 + a] = (count + 1) as u8;
    let trailer = rd32(&file, 0).unwrap_or(0) + size as u32;
    file[0..4].copy_from_slice(&trailer.to_le_bytes());
    crate::catalog::write_member(bridge, m, &file)
}

/// One tile change: map tile (as `zone_map` lays them out), terrain id
/// and flags.
pub type TileWrite = (usize, usize, u16, u16);

/// Writes tiles, each with its own terrain and flags, writing each map
/// chunk once.
pub fn write_tiles(bridge: &Bridge, zone_id: usize, tiles: &[TileWrite]) -> Result<(), Error> {
    write_tiles_with_reserved_matrices(bridge, zone_id, tiles, &[])
}

/// Writes tiles without reusing matrix IDs that still occur in the editor's
/// undo history.
pub fn write_tiles_with_reserved_matrices(
    bridge: &Bridge,
    zone_id: usize,
    tiles: &[TileWrite],
    reserved_matrix_ids: &[u16],
) -> Result<(), Error> {
    if tiles.is_empty() {
        return Ok(());
    }
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let map = zone_map(bridge, zone_id)?;
    let current = matrix(bridge, zone.matrix)?;
    let matrix_shared = zones
        .iter()
        .any(|other| other.id != zone_id && other.matrix == zone.matrix);
    let detached_matrix = if matrix_requires_copy(current.mode, matrix_shared) {
        Some(next_free_matrix_member(bridge, reserved_matrix_ids)?)
    } else {
        None
    };
    let mut matrix_bytes = bridge.member(Member {
        arc: MATRICES,
        index: zone.matrix as usize,
    })?;
    let needed = 8usize
        .checked_add(
            current
                .width
                .saturating_mul(current.height)
                .saturating_mul(4),
        )
        .ok_or_else(|| Error::Format("map matrix size overflows".into()))?;
    if matrix_bytes.len() < needed {
        return Err(Error::Format("map matrix chunk table is truncated".into()));
    }

    // Key by matrix cell, not by source chunk ID: a ROM can deliberately
    // reuse one chunk in several places. Every painted cell gets a private
    // copy before its tile attributes are changed.
    let mut changed: HashMap<usize, (usize, Vec<u8>)> = HashMap::new();
    let mut next_chunk = next_archive_member(bridge, CHUNKS)?;
    for &(x, z, terrain, flags) in tiles {
        if x >= map.width || z >= map.height {
            return Err(Error::BadPath(format!(
                "tile ({x},{z}) is outside this map's {}x{} footprint",
                map.width, map.height
            )));
        }
        let (mx, mz) = (x + map.origin_x as usize, z + map.origin_z as usize);
        let (cx, cz) = (mx / CHUNK_TILES, mz / CHUNK_TILES);
        if cx >= current.width || cz >= current.height {
            return Err(Error::BadPath("tile is outside the map matrix".into()));
        }
        let cell = cz * current.width + cx;
        if current.mode == 1 && current.zones.get(cell) != Some(&(zone_id as u32)) {
            return Err(Error::BadPath("tile is not owned by this zone".into()));
        }
        let source_id = current.chunks.get(cell).copied().unwrap_or(u32::MAX);
        if source_id == u32::MAX {
            return Err(Error::BadPath(
                "there is no ground chunk at this tile".into(),
            ));
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = changed.entry(cell) {
            if next_chunk >= u32::MAX as usize {
                return Err(Error::BadPath(
                    "no free ground chunk member index remains".into(),
                ));
            }
            let bytes = bridge.member(Member {
                arc: CHUNKS,
                index: source_id as usize,
            })?;
            let (_, gw, gh) = chunk_grid(&bytes)
                .ok_or_else(|| Error::Format("map chunk has no editable ground grid".into()))?;
            if (mx % CHUNK_TILES) >= gw as usize || (mz % CHUNK_TILES) >= gh as usize {
                return Err(Error::BadPath(
                    "tile falls outside the ground grid in its chunk".into(),
                ));
            }
            entry.insert((next_chunk, bytes));
            next_chunk += 1;
            let ptr = matrix_bytes
                .get_mut(8 + cell * 4..12 + cell * 4)
                .ok_or_else(|| Error::Format("map matrix chunk pointer is missing".into()))?;
            let new_chunk_id = (next_chunk - 1) as u32;
            ptr.copy_from_slice(&new_chunk_id.to_le_bytes());
        }
        let (_, bytes) = changed
            .get_mut(&cell)
            .ok_or_else(|| Error::Format("changed map chunk was not staged".into()))?;
        let (first, gw, gh) = chunk_grid(bytes)
            .ok_or_else(|| Error::Format("map chunk has no editable ground grid".into()))?;
        let local_x = mx % CHUNK_TILES;
        let local_z = mz % CHUNK_TILES;
        if local_x >= gw as usize || local_z >= gh as usize {
            return Err(Error::BadPath(
                "tile falls outside the ground grid in its chunk".into(),
            ));
        }
        let at = first + (local_z * gw as usize + local_x) * TILE_RECORD + 4;
        let old = rd32(bytes, at)
            .ok_or_else(|| Error::Format("tile attribute record is truncated".into()))?;
        // Bit 31 belongs to the slope search, not the attribute: keep it.
        let attr = (old & 0x8000_0000) | ((flags as u32 & 0x7FFF) << 16) | terrain as u32;
        bytes[at..at + 4].copy_from_slice(&attr.to_le_bytes());
    }

    for (_, (index, bytes)) in changed {
        crate::catalog::write_member(bridge, Member { arc: CHUNKS, index }, &bytes)?;
    }
    if let Some(new_matrix) = detached_matrix {
        crate::catalog::write_member(
            bridge,
            Member {
                arc: MATRICES,
                index: new_matrix,
            },
            &matrix_bytes,
        )?;
        set_zone_matrix(bridge, zone_id, new_matrix as u16)?;
    } else {
        crate::catalog::write_member(
            bridge,
            Member {
                arc: MATRICES,
                index: zone.matrix as usize,
            },
            &matrix_bytes,
        )?;
    }
    Ok(())
}

/// Sets many tiles to one terrain id and flags.
pub fn set_tiles(
    bridge: &Bridge,
    zone_id: usize,
    tiles: &[(usize, usize)],
    terrain: u16,
    flags: u16,
) -> Result<(), Error> {
    let writes: Vec<TileWrite> = tiles.iter().map(|&(x, z)| (x, z, terrain, flags)).collect();
    write_tiles(bridge, zone_id, &writes)
}

/// Sets a tile's terrain id and flags.
pub fn set_tile(
    bridge: &Bridge,
    zone_id: usize,
    x: usize,
    z: usize,
    terrain: u16,
    flags: u16,
) -> Result<(), Error> {
    write_tiles(bridge, zone_id, &[(x, z, terrain, flags)])
}

/// The fields that put an event's corner on map tile (x, z), in each
/// kind's own units (warps keep their sixteenths within the tile).
fn move_values(
    map: &ZoneMap,
    kind: &str,
    index: usize,
    x: i32,
    z: i32,
) -> Result<HashMap<String, i64>, Error> {
    let ev = map
        .events
        .iter()
        .find(|e| e.kind == kind && e.index == index)
        .ok_or_else(|| Error::Missing(format!("{kind} {index}")))?;
    let (mx, mz) = ((x + map.origin_x) as i64, (z + map.origin_z) as i64);
    let value = |key: &str| {
        ev.values
            .iter()
            .find(|v| v.key == key)
            .map_or(0, |v| v.value)
    };
    let mut values = HashMap::new();
    match kind {
        "npc" => {
            values.insert("gridX".to_string(), mx);
            values.insert("gridZ".to_string(), mz);
        }
        "warp" => {
            values.insert("x".to_string(), (mx << 4) | (value("x") & 15));
            values.insert("z".to_string(), (mz << 4) | (value("z") & 15));
        }
        _ => {
            values.insert("x".to_string(), mx);
            values.insert("z".to_string(), mz);
        }
    }
    Ok(values)
}

/// Moves an event so its corner is on map tile (x, z).
pub fn move_event(
    bridge: &Bridge,
    zone_id: usize,
    kind: &str,
    index: usize,
    x: i32,
    z: i32,
) -> Result<(), Error> {
    let map = zone_map(bridge, zone_id)?;
    let values = move_values(&map, kind, index, x, z)?;
    save_event(bridge, zone_id, kind, index, &values)
}

/// One event move: kind, index and the map tile its corner goes to.
pub type EventMove = (String, usize, i32, i32);

/// Moves several events in one write.
pub fn move_events(bridge: &Bridge, zone_id: usize, moves: &[EventMove]) -> Result<(), Error> {
    let map = zone_map(bridge, zone_id)?;
    let (m, mut file) = event_file(bridge, zone_id)?;
    for (kind, index, x, z) in moves {
        let values = move_values(&map, kind, *index, *x, *z)?;
        apply_values(&mut file, array_index(kind)?, *index, &values)?;
    }
    crate::catalog::write_member(bridge, m, &file)
}

/// Makes a person battle a trainer (or stop battling, with `None`).
pub fn set_trainer(
    bridge: &Bridge,
    zone_id: usize,
    index: usize,
    trainer: Option<u16>,
) -> Result<(), Error> {
    let mut values = HashMap::new();
    match trainer {
        Some(t) => {
            values.insert("eventType".to_string(), 1);
            values.insert("eventId".to_string(), 3000 + t as i64);
        }
        None => {
            values.insert("eventType".to_string(), 0);
            values.insert("eventId".to_string(), 0);
        }
    }
    save_event(bridge, zone_id, "npc", index, &values)
}

/// Copies an event to map tile (x, z) and returns the copy's index.
pub fn copy_event(
    bridge: &Bridge,
    zone_id: usize,
    kind: &str,
    index: usize,
    x: i32,
    z: i32,
) -> Result<usize, Error> {
    let (m, mut file) = event_file(bridge, zone_id)?;
    let a = array_index(kind)?;
    let size = event_arrays()[a].record_size;
    let (start, count) = array_spans(&file)[a];
    if index >= count {
        return Err(Error::Missing(format!("{kind} {index}")));
    }
    if count >= 255 {
        return Err(Error::BadPath(
            "this zone holds the most events of that kind".into(),
        ));
    }
    let record = file[start + index * size..start + (index + 1) * size].to_vec();
    let at = start + count * size;
    file.splice(at..at, record);
    file[4 + a] = (count + 1) as u8;
    let trailer = rd32(&file, 0).unwrap_or(0) + size as u32;
    file[0..4].copy_from_slice(&trailer.to_le_bytes());
    crate::catalog::write_member(bridge, m, &file)?;
    move_event(bridge, zone_id, kind, count, x, z)?;
    Ok(count)
}

/// Sets a zone's seasonal music (zone header 0x0C..0x14), in place in the
/// one-member zone header archive.
pub fn set_music(bridge: &Bridge, zone_id: usize, music: [u16; 4]) -> Result<(), Error> {
    let m = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(m)?;
    let at = zone_id * 48 + 0x0C;
    if at + 8 > headers.len() {
        return Err(Error::Missing(format!("zone {zone_id}")));
    }
    for (i, v) in music.iter().enumerate() {
        headers[at + i * 2..at + i * 2 + 2].copy_from_slice(&v.to_le_bytes());
    }
    crate::catalog::write_member(bridge, m, &headers)
}

/// A character's picture: how many frames it has.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sprite {
    pub frames: u16,
}

/// The frame showing a facing (0 up, 1 down, 2 left, 3 right) and whether
/// it is drawn mirrored. Sheets hold walk cycles of 3 (12 or more frames)
/// or 2 (7 frames); with fewer than 16 the right side is the left mirrored.
pub fn sprite_frame(frames: u16, dir: i64) -> (usize, bool) {
    let dir = dir.clamp(0, 3) as usize;
    match frames {
        16.. => ([0, 3, 6, 9][dir], false),
        12..=15 => ([0, 3, 6, 6][dir], dir == 3),
        7..=11 => ([0, 2, 4, 4][dir], dir == 3),
        _ => (0, false),
    }
}

/// For each object code, its billboard picture with its frame count: the
/// game's, or the mod's from overworld.txt (crate::overworld), new codes
/// included. Draw one with `overworld::frame` (asset `character/<code>/<frame>`).
pub fn object_sprites(bridge: &Bridge) -> Result<std::sync::Arc<Vec<Option<Sprite>>>, Error> {
    bridge.cached("objsprites", || {
        let mut out: Vec<Option<Sprite>> = Vec::new();
        for c in crate::overworld::list(bridge)? {
            if c.frames == 0 {
                continue;
            }
            let code = c.code as usize;
            if out.len() <= code {
                out.resize(code + 1, None);
            }
            out[code] = Some(Sprite {
                frames: c.frames as u16,
            });
        }
        Ok(out)
    })
}

/// For each object code (a/0/4/8), the a/0/4/9 member of its billboard
/// texture: one 32x32 frame per texture, three per facing (up, down,
/// left, right). `None` for codes drawn another way.
pub fn object_textures(bridge: &Bridge) -> Result<Vec<Option<u16>>, Error> {
    let table = bridge.member(Member {
        arc: OBJECT_CODES,
        index: 0,
    })?;
    // A u32 count, then 28-byte records that start with their code.
    let count = rd32(&table, 0).unwrap_or(0) as usize;
    let mut out: Vec<Option<u16>> = Vec::new();
    for i in 0..count {
        let at = 4 + i * 28;
        let (Some(code), Some(&draw), Some(tex)) =
            (rd16(&table, at), table.get(at + 2), rd16(&table, at + 0x10))
        else {
            break;
        };
        // drawType 1: a billboard with a frame texture.
        if draw == 1 {
            let code = code as usize;
            if out.len() <= code {
                out.resize(code + 1, None);
            }
            out[code] = Some(tex);
        }
    }
    Ok(out)
}

/// The places whose maps use a chunk, as (zone, place name), one per
/// place name.
pub fn chunk_places(bridge: &Bridge, chunk: usize) -> Vec<(usize, String)> {
    let Ok(zones) = world::zones(bridge) else {
        return Vec::new();
    };
    let mut seen: HashMap<u16, Option<Matrix>> = HashMap::new();
    let mut out: Vec<(usize, String)> = Vec::new();
    for z in zones.iter() {
        let m = seen
            .entry(z.matrix)
            .or_insert_with(|| matrix(bridge, z.matrix).ok());
        let Some(m) = m else { continue };
        let uses = (0..m.chunks.len()).any(|i| {
            m.chunks[i] as usize == chunk && (m.mode != 1 || m.zones.get(i) == Some(&(z.id as u32)))
        });
        if uses && !out.iter().any(|(_, p)| *p == z.place) {
            out.push((z.id, z.place.clone()));
        }
    }
    out
}

/// A chunk's tile grid: width, height and (terrain id, flags) per tile.
pub type ChunkTiles = (usize, usize, Vec<(u16, u16)>);

/// Reads a chunk's tile grid.
pub fn chunk_tiles(bytes: &[u8]) -> Option<ChunkTiles> {
    let (first, w, h) = chunk_grid(bytes)?;
    let (w, h) = (w as usize, h as usize);
    let tiles = (0..w * h)
        .map(|i| {
            let attr = rd32(bytes, first + i * TILE_RECORD + 4).unwrap_or(0);
            ((attr & 0xFFFF) as u16, ((attr >> 16) & 0x7FFF) as u16)
        })
        .collect();
    Some((w, h, tiles))
}

/// How many tile records differ between two versions of a map chunk.
pub fn changed_tiles(base: &[u8], current: &[u8]) -> usize {
    let (Some((fa, wa, ha)), Some((fb, _, _))) = (chunk_grid(base), chunk_grid(current)) else {
        return 0;
    };
    (0..wa as usize * ha as usize)
        .filter(|i| {
            let (a, b) = (fa + i * TILE_RECORD, fb + i * TILE_RECORD);
            base.get(a..a + TILE_RECORD) != current.get(b..b + TILE_RECORD)
        })
        .count()
}

/// The events that differ between two versions of an event file:
/// (what, the game's, the mod's).
pub fn diff_events(base: &[u8], current: &[u8]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let (sa, sb) = (array_spans(base), array_spans(current));
    for (a, array) in event_arrays().iter().enumerate() {
        let ((ba, ca), (bb, cb)) = (sa[a], sb[a]);
        let (label, many) = match array.name.as_str() {
            "npc" => ("Person", "People"),
            "warp" => ("Warp", "Warps"),
            "pos" => ("Trigger", "Triggers"),
            _ => ("Sign", "Signs"),
        };
        if ca != cb {
            out.push((many.to_string(), ca.to_string(), cb.to_string()));
        }
        for i in 0..ca.min(cb) {
            let (x, y) = (ba + i * array.record_size, bb + i * array.record_size);
            let (Some(ra), Some(rb)) = (
                base.get(x..x + array.record_size),
                current.get(y..y + array.record_size),
            ) else {
                continue;
            };
            if ra == rb {
                continue;
            }
            let va = tables::values(ra, 0, &array.fields);
            let vb = tables::values(rb, 0, &array.fields);
            for (p, q) in va.iter().zip(&vb) {
                if p.value != q.value {
                    out.push((
                        format!("{label} {}: {}", i + 1, q.label),
                        p.value.to_string(),
                        q.value.to_string(),
                    ));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod ground_stamp_tests {
    use super::*;

    fn stub_chunk(objects: &[u8], trailing: &[u8]) -> Vec<u8> {
        // WB chunks use section pointers at 0x0C and 0x10 for the object list.
        let start = 20usize;
        let end = start + objects.len();
        let mut bytes = vec![0u8; end + trailing.len()];
        bytes[..2].copy_from_slice(b"WB");
        bytes[2..4].copy_from_slice(&3u16.to_le_bytes());
        bytes[4..8].copy_from_slice(&12u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&16u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&(start as u32).to_le_bytes());
        bytes[16..20].copy_from_slice(&(end as u32).to_le_bytes());
        bytes[start..end].copy_from_slice(objects);
        bytes[end..].copy_from_slice(trailing);
        bytes
    }

    #[test]
    fn chunk_pointer_undo_changes_only_the_expected_cell() {
        let mut matrix = vec![0u8; 8 + 4 * 4];
        matrix[0..2].copy_from_slice(&1u16.to_le_bytes());
        matrix[4..6].copy_from_slice(&2u16.to_le_bytes());
        matrix[6..8].copy_from_slice(&2u16.to_le_bytes());
        for (cell, chunk) in [10u32, 20, 30, 40].iter().enumerate() {
            matrix[8 + cell * 4..12 + cell * 4].copy_from_slice(&chunk.to_le_bytes());
        }
        let before_other_cells = [
            rd32(&matrix, 8).unwrap(),
            rd32(&matrix, 16).unwrap(),
            rd32(&matrix, 20).unwrap(),
        ];
        restore_chunk_pointer_bytes(&mut matrix, 1, 20, 11).unwrap();
        assert_eq!(rd32(&matrix, 8), Some(before_other_cells[0]));
        assert_eq!(rd32(&matrix, 12), Some(11));
        assert_eq!(rd32(&matrix, 16), Some(before_other_cells[1]));
        assert_eq!(rd32(&matrix, 20), Some(before_other_cells[2]));

        let snapshot = matrix.clone();
        assert!(restore_chunk_pointer_bytes(&mut matrix, 1, 99, 20).is_err());
        assert_eq!(matrix, snapshot);
        assert!(restore_chunk_pointer_bytes(&mut matrix, 1, 11, u32::MAX).is_err());
        assert_eq!(matrix, snapshot);
    }

    #[test]
    fn mode_one_shared_matrix_and_unique_mode_zero_can_update_in_place() {
        assert!(!matrix_requires_copy(1, true));
        assert!(!matrix_requires_copy(1, false));
        assert!(!matrix_requires_copy(0, false));
        assert!(matrix_requires_copy(0, true));
    }

    #[test]
    fn free_matrix_allocator_skips_used_reserved_and_project_owned_slots() {
        let used: HashSet<u16> = (0..254).collect();
        let reserved = HashSet::from([254u16]);
        assert_eq!(choose_free_matrix_id(&used, &reserved, &HashSet::new()), None);

        let used = HashSet::from([0u16, 1]);
        let reserved = HashSet::from([2u16]);
        let overrides = HashSet::from([3usize]);
        assert_eq!(
            choose_free_matrix_id(&used, &reserved, &overrides),
            Some(4)
        );
    }

    #[test]
    fn private_matrix_serialization_preserves_sparse_cells_and_dimensions() {
        let width = 3usize;
        let height = 2usize;
        let mut source = vec![0u8; 8 + width * height * 8];
        source[0..2].copy_from_slice(&1u16.to_le_bytes());
        source[2..4].copy_from_slice(&0xA55Au16.to_le_bytes());
        source[4..6].copy_from_slice(&(width as u16).to_le_bytes());
        source[6..8].copy_from_slice(&(height as u16).to_le_bytes());
        let placements = [(0usize, 700u32), (4usize, 701u32)];
        let private = private_matrix_bytes(width, height, &source, &placements).unwrap();

        assert_eq!(rd16(&private, 0), Some(0));
        assert_eq!(rd16(&private, 2), Some(0xA55A));
        assert_eq!(rd16(&private, 4), Some(3));
        assert_eq!(rd16(&private, 6), Some(2));
        assert_eq!(rd32(&private, 8), Some(700));
        assert_eq!(rd32(&private, 12), Some(u32::MAX));
        assert_eq!(rd32(&private, 16), Some(u32::MAX));
        assert_eq!(rd32(&private, 20), Some(u32::MAX));
        assert_eq!(rd32(&private, 24), Some(701));
        assert_eq!(rd32(&private, 28), Some(u32::MAX));
    }

    #[test]
    fn event_data_sharing_is_zone_specific() {
        let zone = |id, event_data| Zone {
            id,
            place: String::new(),
            name: format!("Zone {id}"),
            place_id: 0,
            area: 0,
            matrix: 0,
            event_data,
            encounters: None,
            music: [0; 4],
            text_bank: 0,
        };
        let zones = vec![zone(0, 3), zone(1, 3), zone(2, 4)];
        assert!(event_data_shared_elsewhere(&zones, 0, 3));
        assert!(event_data_shared_elsewhere(&zones, 1, 3));
        assert!(!event_data_shared_elsewhere(&zones, 2, 4));
        assert!(!event_data_shared_elsewhere(&zones, 0, 9));
    }

    #[test]
    fn shared_chunk_detection_requires_private_prop_copies() {
        let no_shared = HashSet::new();
        assert!(chunks_need_private_copies(0, true, &[1, 2], &no_shared));
        assert!(chunks_need_private_copies(1, false, &[1, 1], &no_shared));
        assert!(chunks_need_private_copies(1, true, &[1, 2], &HashSet::from([2])));
        assert!(!chunks_need_private_copies(1, true, &[1, 2], &no_shared));
        assert!(!chunks_need_private_copies(0, false, &[1, 2], &no_shared));
    }

    #[test]
    fn rail_event_positions_are_not_treated_as_grid_tiles() {
        // For rail triggers these overlapping fields actually mean
        // railIndex, lineGrid, widthGrid, lineSize and widthSize.
        let rail_value = |name: &str| match name {
            "x" => 12,
            "z" => 9,
            "sizeX" => 4,
            "sizeZ" => 3,
            _ => 0,
        };
        for kind in ["npc", "bg", "warp", "pos"] {
            assert_eq!(
                event_grid_bounds(kind, true, rail_value),
                (-1, -1, 0, 0),
                "{kind} rail coordinates must not be treated as map tiles"
            );
        }

        // The grid form remains visible to the resize bounds check.
        assert_eq!(
            event_grid_bounds("pos", false, |name| match name {
                "x" => 12,
                "z" => 9,
                "sizeX" => 4,
                "sizeZ" => 3,
                _ => 0,
            }),
            (12, 9, 4, 3)
        );
    }

    #[test]
    fn rotated_prop_bounds_cannot_be_cut_off_by_resize() {
        let prop = crate::props::Prop {
            chunk: 0,
            index: 0,
            x: 29.0,
            z: 16.0,
            y: 0.0,
            rot: 0.0,
            model: 1,
        };
        let footprint = crate::maprender::PropInfo {
            zone: 0,
            model: 1,
            width: 4.0,
            depth: 2.0,
            height: 1.0,
            min: [0.0, 0.0, -16.0],
            max: [64.0, 16.0, 16.0],
        };
        assert!(!prop_footprint_fits(&prop, &footprint, 32.0, 32.0));
        let safe = crate::props::Prop {
            x: 10.0,
            z: 10.0,
            ..prop
        };
        assert!(prop_footprint_fits(&safe, &footprint, 32.0, 32.0));
    }

    #[test]
    fn start_coordinates_are_checked_in_world_units_and_matrix_space() {
        // One tile is 16 world units; the old footprint is 64 tiles and
        // the new footprint is 32 tiles.
        assert!(start_axis_fits(5 * 16, 1, 2, 1));
        assert!(!start_axis_fits(40 * 16, 1, 2, 1));
        // An absolute coordinate with a non-overlapping matrix origin is
        // distinguishable from a zone-local coordinate.
        assert!(start_axis_fits(3 * 32 * 16 + 20 * 16, 3, 2, 1));
        assert!(!start_axis_fits(3 * 32 * 16 + 40 * 16, 3, 2, 1));
        // With a one-chunk origin the ranges overlap: this value is safe as an
        // absolute coordinate but outside the local footprint, so reject it
        // conservatively instead of guessing which convention the ROM uses.
        assert!(!start_axis_fits(512 + 20 * 16, 1, 2, 1));
        assert!(start_axis_fits(-1, 1, 2, 1));
        assert!(start_axis_fits(2000, 1, 2, 1)); // outside both map ranges: likely rail metadata
    }

    #[test]
    fn blank_chunk_clears_objects_but_keeps_trailing_data() {
        let mut objects = Vec::new();
        objects.extend_from_slice(&1u32.to_le_bytes());
        objects.extend_from_slice(&(0u8..16).collect::<Vec<_>>());
        let chunk = stub_chunk(&objects, &[0xAA, 0xBB]);
        let blank = chunk_without_objects(&chunk).unwrap();
        let (sections, start, end) = chunk_object_span(&blank).unwrap();
        assert_eq!(sections, 3);
        assert_eq!(rd32(&blank, start), Some(0));
        assert_eq!(end, start + 4);
        assert_eq!(&blank[blank.len() - 2..], &[0xAA, 0xBB]);
    }

    #[test]
    fn ground_stamp_keeps_destination_objects_and_source_tail() {
        let ground = stub_chunk(&0u32.to_le_bytes(), &[0xAA, 0xBB]);
        let mut destination_objects = Vec::new();
        destination_objects.extend_from_slice(&1u32.to_le_bytes());
        destination_objects.extend_from_slice(&(0u8..16).collect::<Vec<_>>());
        let destination = stub_chunk(&destination_objects, &[]);
        let stamped = ground_with_destination_objects(&ground, &destination).unwrap();

        assert_eq!(rd32(&stamped, 16), Some(40));
        assert_eq!(rd32(&stamped, 20), Some(1));
        assert_eq!(&stamped[24..40], &(0u8..16).collect::<Vec<_>>());
        assert_eq!(&stamped[40..], &[0xAA, 0xBB]);
    }

    #[test]
    fn ground_stamp_rejects_truncated_object_sections() {
        let broken = [
            b'W', b'B', 3, 0, 12, 0, 0, 0, 16, 0, 0, 0, 20, 0, 0, 0, 19, 0, 0, 0,
        ];
        assert!(chunk_object_span(&broken).is_err());
    }
}
