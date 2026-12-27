//! Placed models on a map: buildings, trees, signs and other props that
//! sit in each map chunk's object section.
//!
//! A chunk (a/0/0/8) is a tagged wrapper: tag, u16 section count n, then
//! n + 1 u32 offsets (section starts, then the end). The object section is
//! the last one: a u32 count, then 16-byte records of fx32 x, y, z
//! relative to the chunk centre (z negated), u16 rotation (65536 is a full
//! turn) and the model id stored high byte first (aletheia
//! `ov021/field_buildmodel.c`, `field_g3d_map_block.c`). Models come from
//! the area's member of a/2/3/0 (outdoors) or a/2/2/9 (indoors).

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::bridge::{Bridge, Error, Member};
use crate::zonemap;

const CHUNKS: u16 = 8;
const ZONE_HEADERS: u16 = 12;
const BUILDINGS_OUTDOOR: u16 = 230;
const BUILDINGS_INDOOR: u16 = 229;
const CHUNK_TILES: f32 = 32.0;
const TILE: f32 = 16.0;
const RECORD: usize = 16;

fn rd16(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|x| u16::from_le_bytes([x[0], x[1]]))
}

fn rd32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
}

/// One placed model. Positions are in map tiles of the zone (as
/// `zone_map` lays them out), fractional; `y` in tiles; `rot` in degrees.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prop {
    pub chunk: usize,
    pub index: usize,
    pub x: f32,
    pub z: f32,
    pub y: f32,
    pub rot: f32,
    pub model: u16,
}

/// The object section of a chunk: (start, end) byte offsets.
fn section(bytes: &[u8]) -> Option<(usize, usize, usize)> {
    let n = rd16(bytes, 2)? as usize;
    if n == 0 {
        return None;
    }
    let start = rd32(bytes, 4 + (n - 1) * 4)? as usize;
    let end = rd32(bytes, 4 + n * 4)? as usize;
    (start + 4 <= end && end <= bytes.len()).then_some((n, start, end))
}

fn fx(v: f32) -> u32 {
    (v * 4096.0).round() as i32 as u32
}

fn unfx(v: u32) -> f32 {
    v as i32 as f32 / 4096.0
}

/// Every placed model of a zone.
pub fn props(bridge: &Bridge, zone: usize) -> Result<Vec<Prop>, Error> {
    let mut out = Vec::new();
    for (cx, cz, chunk) in zonemap::zone_chunks(bridge, zone)? {
        let Ok(bytes) = bridge.member(Member {
            arc: CHUNKS,
            index: chunk,
        }) else {
            continue;
        };
        let Some((_, start, end)) = section(&bytes) else {
            continue;
        };
        let count = rd32(&bytes, start).unwrap_or(0) as usize;
        let (ox, oz) = (
            cx as f32 * CHUNK_TILES + CHUNK_TILES / 2.0,
            cz as f32 * CHUNK_TILES + CHUNK_TILES / 2.0,
        );
        for index in 0..count.min((end - start - 4) / RECORD) {
            let at = start + 4 + index * RECORD;
            let (Some(x), Some(y), Some(z), Some(rot), Some(id)) = (
                rd32(&bytes, at),
                rd32(&bytes, at + 4),
                rd32(&bytes, at + 8),
                rd16(&bytes, at + 12),
                rd16(&bytes, at + 14),
            ) else {
                continue;
            };
            out.push(Prop {
                chunk,
                index,
                x: ox + unfx(x) / TILE,
                z: oz - unfx(z) / TILE,
                y: unfx(y) / TILE,
                rot: rot as f32 / 65536.0 * 360.0,
                model: id.swap_bytes(),
            });
        }
    }
    Ok(out)
}

/// The chunk under a map tile and its cell origin (in tiles).
fn chunk_at(bridge: &Bridge, zone: usize, x: f32, z: f32) -> Result<(usize, f32, f32), Error> {
    let (cx, cz) = ((x / CHUNK_TILES).floor(), (z / CHUNK_TILES).floor());
    zonemap::zone_chunks(bridge, zone)?
        .into_iter()
        .find(|&(a, b, _)| a as f32 == cx && b as f32 == cz)
        .map(|(a, b, c)| (c, a as f32 * CHUNK_TILES, b as f32 * CHUNK_TILES))
        .ok_or_else(|| Error::Missing("no map piece there".into()))
}

fn record(x: f32, y: f32, z: f32, rot: f32, model: u16, ox: f32, oz: f32) -> [u8; RECORD] {
    let half = CHUNK_TILES / 2.0;
    let mut r = [0u8; RECORD];
    r[0..4].copy_from_slice(&fx((x - ox - half) * TILE).to_le_bytes());
    r[4..8].copy_from_slice(&fx(y * TILE).to_le_bytes());
    r[8..12].copy_from_slice(&fx(-(z - oz - half) * TILE).to_le_bytes());
    let turn = (rot.rem_euclid(360.0) / 360.0 * 65536.0).round() as u32 as u16;
    r[12..14].copy_from_slice(&turn.to_le_bytes());
    r[14..16].copy_from_slice(&model.swap_bytes().to_le_bytes());
    r
}

fn load(bridge: &Bridge, chunk: usize) -> Result<Vec<u8>, Error> {
    bridge.member(Member {
        arc: CHUNKS,
        index: chunk,
    })
}

fn store(bridge: &Bridge, chunk: usize, bytes: &[u8]) -> Result<(), Error> {
    crate::catalog::write_member(
        bridge,
        Member {
            arc: CHUNKS,
            index: chunk,
        },
        bytes,
    )
}

/// Appends a record to a chunk's object section; returns its index.
fn append(bytes: &mut Vec<u8>, rec: &[u8; RECORD]) -> Result<usize, Error> {
    let (n, start, end) =
        section(bytes).ok_or_else(|| Error::Format("map piece has no object list".into()))?;
    let count = rd32(bytes, start).unwrap_or(0) as usize;
    let at = start + 4 + count * RECORD;
    if at > end {
        return Err(Error::Format("object list is short".into()));
    }
    bytes.splice(at..at, rec.iter().copied());
    bytes[start..start + 4].copy_from_slice(&((count + 1) as u32).to_le_bytes());
    // The object section is the last: only the end offset moves.
    let new_end = (end + RECORD) as u32;
    bytes[4 + n * 4..8 + n * 4].copy_from_slice(&new_end.to_le_bytes());
    Ok(count)
}

fn drop_record(bytes: &mut Vec<u8>, index: usize) -> Result<(), Error> {
    let (n, start, end) =
        section(bytes).ok_or_else(|| Error::Format("map piece has no object list".into()))?;
    let count = rd32(bytes, start).unwrap_or(0) as usize;
    if index >= count {
        return Err(Error::Missing(format!("object {index}")));
    }
    let at = start + 4 + index * RECORD;
    bytes.drain(at..at + RECORD);
    bytes[start..start + 4].copy_from_slice(&((count - 1) as u32).to_le_bytes());
    let new_end = (end - RECORD) as u32;
    bytes[4 + n * 4..8 + n * 4].copy_from_slice(&new_end.to_le_bytes());
    Ok(())
}

/// Moves, turns or raises a placed model. When it moves into another map
/// piece it changes lists; the result names where it is now.
pub fn set_prop(
    bridge: &Bridge,
    zone: usize,
    prop: &Prop,
    x: f32,
    z: f32,
    y: f32,
    rot: f32,
) -> Result<(usize, usize), Error> {
    let (target, ox, oz) = chunk_at(bridge, zone, x, z)?;
    let rec = record(x, y, z, rot, prop.model, ox, oz);
    if target == prop.chunk {
        let mut bytes = load(bridge, prop.chunk)?;
        let (_, start, _) =
            section(&bytes).ok_or_else(|| Error::Format("map piece has no object list".into()))?;
        let at = start + 4 + prop.index * RECORD;
        bytes
            .get_mut(at..at + RECORD)
            .ok_or_else(|| Error::Missing(format!("object {}", prop.index)))?
            .copy_from_slice(&rec);
        store(bridge, prop.chunk, &bytes)?;
        return Ok((prop.chunk, prop.index));
    }
    let mut from = load(bridge, prop.chunk)?;
    drop_record(&mut from, prop.index)?;
    let mut to = load(bridge, target)?;
    let index = append(&mut to, &rec)?;
    store(bridge, prop.chunk, &from)?;
    store(bridge, target, &to)?;
    Ok((target, index))
}

/// Places a model at a map tile; returns (chunk, index).
pub fn add_prop(
    bridge: &Bridge,
    zone: usize,
    model: u16,
    x: f32,
    z: f32,
    y: f32,
    rot: f32,
) -> Result<(usize, usize), Error> {
    let (chunk, ox, oz) = chunk_at(bridge, zone, x, z)?;
    let mut bytes = load(bridge, chunk)?;
    let index = append(&mut bytes, &record(x, y, z, rot, model, ox, oz))?;
    store(bridge, chunk, &bytes)?;
    Ok((chunk, index))
}

/// Removes a placed model. Later ones in its list move down one index.
pub fn remove_prop(bridge: &Bridge, chunk: usize, index: usize) -> Result<(), Error> {
    let mut bytes = load(bridge, chunk)?;
    drop_record(&mut bytes, index)?;
    store(bridge, chunk, &bytes)
}

/// The raw record of a placed model, to restore it after a delete.
pub fn prop_record(bridge: &Bridge, chunk: usize, index: usize) -> Result<Vec<u8>, Error> {
    let bytes = load(bridge, chunk)?;
    let (_, start, end) =
        section(&bytes).ok_or_else(|| Error::Format("map piece has no object list".into()))?;
    let count = rd32(&bytes, start).unwrap_or(0) as usize;
    let at = start + 4 + index * RECORD;
    if index >= count || at + RECORD > end {
        return Err(Error::Missing(format!("object {index}")));
    }
    Ok(bytes[at..at + RECORD].to_vec())
}

/// Puts a removed record back at its index in a chunk's object list.
pub fn insert_prop(
    bridge: &Bridge,
    chunk: usize,
    index: usize,
    record: &[u8],
) -> Result<(), Error> {
    if record.len() != RECORD {
        return Err(Error::Format(format!("object record is {RECORD} bytes")));
    }
    let mut bytes = load(bridge, chunk)?;
    let (n, start, end) =
        section(&bytes).ok_or_else(|| Error::Format("map piece has no object list".into()))?;
    let count = rd32(&bytes, start).unwrap_or(0) as usize;
    if index > count || start + 4 + count * RECORD > end {
        return Err(Error::Missing(format!("object {index}")));
    }
    let at = start + 4 + index * RECORD;
    bytes.splice(at..at, record.iter().copied());
    bytes[start..start + 4].copy_from_slice(&((count + 1) as u32).to_le_bytes());
    let new_end = (end + RECORD) as u32;
    bytes[4 + n * 4..8 + n * 4].copy_from_slice(&new_end.to_le_bytes());
    store(bridge, chunk, &bytes)
}

/// The building set member a zone's area uses.
fn building_set(bridge: &Bridge, zone: usize) -> Result<Vec<u8>, Error> {
    let headers = bridge.member(Member {
        arc: ZONE_HEADERS,
        index: 0,
    })?;
    let area = rd16(&headers, zone * 48 + 2).unwrap_or(0);
    // A custom Januz environment edits this table in the project. Reading
    // from the original ROM here would lose its indoor/outdoor selection.
    let area_file = bridge.read_file("a/0/1/3")?;
    let area_start = area as usize * 10;
    let area_record = area_file
        .get(area_start..area_start + 10)
        .ok_or_else(|| Error::Missing(format!("area {area}")))?;
    let indoor = area_record[6] != 0;
    let arc = if indoor {
        BUILDINGS_INDOOR
    } else {
        BUILDINGS_OUTDOOR
    };
    // Count project-added archive members too: custom environments append
    // their model set beyond the ROM archive's original length.
    let count = visible_member_count(bridge, arc)?;
    let member = building_member_for_area(area, count);
    let bytes = bridge.member(Member { arc, index: member })?;
    Ok(bytes)
}

/// Model IDs are part of the building-set definition table, not the model
/// payload. Keep IDs from entries whose BMD0 payload this editor cannot parse:
/// reusing one would silently redirect any existing placement with that ID.
fn model_ids(bytes: &[u8]) -> Vec<u16> {
    let count = bytes.get(2).copied().unwrap_or(0) as usize / 2;
    (0..count)
        .filter_map(|i| {
            let definition = rd32(bytes, 4 + i * 4)? as usize;
            rd16(bytes, definition)
        })
        .collect()
}

/// The models a zone's area offers, by id (the ids props use).
pub fn prop_models(bridge: &Bridge, zone: usize) -> Result<Vec<u16>, Error> {
    Ok(model_ids(&building_set(bridge, zone)?))
}

/// The area's models with the name stored in each model file (pc01,
/// stair_u01, ...), by id.
pub fn prop_model_names(bridge: &Bridge, zone: usize) -> Result<Vec<(u16, String)>, Error> {
    let bytes = building_set(bridge, zone)?;
    let n = bytes.get(2).copied().unwrap_or(0) as usize / 2;
    Ok((0..n)
        .filter_map(|i| {
            let id = rd16(&bytes, rd32(&bytes, 4 + i * 4)? as usize)?;
            let file = rd32(&bytes, 4 + (n + i) * 4)? as usize;
            let name = crate::nsbmd::parse(bytes.get(file..)?)
                .map(|m| m.name)
                .unwrap_or_default();
            Some((id, name))
        })
        .collect())
}

/// A reusable model from any building set in the ROM. The source area is
/// retained because model IDs are local to a building set, not global.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PropAsset {
    pub source_area: u16,
    pub model: u16,
    pub name: String,
    pub source_name: String,
    /// An existing environment which supports the current map and this model.
    pub environment_area: Option<u16>,
    pub compatible: bool,
    /// Every required model texture exists and decodes in the source bank.
    pub importable: bool,
    /// Why this model cannot be imported, when its source dependencies are incomplete or unsupported.
    pub import_blocker: Option<String>,
    /// Textures that will be added to the current map's building texture bank.
    pub requires_texture_import: Vec<String>,
    /// Exact material palette names that will be imported.
    pub requires_palette_import: Vec<String>,
    /// Required textures absent even from the source model's own bank.
    pub missing_source_textures: Vec<String>,
    /// Required material palettes absent even from the source model's own bank.
    pub missing_source_palettes: Vec<String>,
    pub missing_textures: Vec<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct BuildingLocation {
    pub(crate) model_archive: u16,
    pub(crate) model_member: usize,
    pub(crate) texture_archive: u16,
    pub(crate) texture_member: usize,
}

fn area_for_zone(bridge: &Bridge, zone: usize) -> Result<u16, Error> {
    let headers = bridge.member(Member {
        arc: ZONE_HEADERS,
        index: 0,
    })?;
    rd16(&headers, zone * 48 + 2).ok_or_else(|| Error::Missing(format!("zone {zone}")))
}

fn building_member_for_area(area: u16, visible_count: usize) -> usize {
    let wanted = if area >= 0xD2 {
        area as usize - 0xD2
    } else if area >= 2 {
        (area as usize - 2) / 4
    } else {
        0
    };
    if wanted < visible_count { wanted } else { 0 }
}

fn visible_member_count(bridge: &Bridge, archive: u16) -> Result<usize, Error> {
    let base = bridge.base_archive(archive)?.len();
    let project = bridge
        .project()
        .and_then(|project| project.last_member(archive))
        .map_or(0, |last| last.saturating_add(1));
    Ok(base.max(project))
}

/// Archive pair selected by field_buildmodel.c from the area's
/// ZONEDATA_GetAreaInnerOuter flag: 0xE5/0xB0 for inner, 0xE6/0xB1 for outer.
fn building_archives(indoor: bool) -> (u16, u16) {
    if indoor {
        (BUILDINGS_INDOOR, 176)
    } else {
        (BUILDINGS_OUTDOOR, 177)
    }
}

pub(crate) fn building_location(bridge: &Bridge, area: u16) -> Result<BuildingLocation, Error> {
    let area_file = bridge.read_file("a/0/1/3")?;
    let rec = area_file
        .get(area as usize * 10..area as usize * 10 + 10)
        .ok_or_else(|| Error::Missing(format!("area {area}")))?;
    let indoor = rec[6] != 0;
    let (model_archive, texture_archive) = building_archives(indoor);
    let count = visible_member_count(bridge, model_archive)?;
    let member = building_member_for_area(area, count);
    Ok(BuildingLocation {
        model_archive,
        model_member: member,
        texture_archive,
        texture_member: member,
    })
}

fn texture_names(bridge: &Bridge, archive: u16, member: usize) -> Result<HashSet<String>, Error> {
    let key = format!("map-asset-textures/{archive}/{member}");
    bridge
        .cached(&key, || {
            let bytes = bridge.member(Member {
                arc: archive,
                index: member,
            })?;
            let mut names = HashSet::new();
            for block in crate::g3d::find_tex0(&bytes) {
                if let Some(tex) = crate::g3d::Tex0::parse(block) {
                    // A name alone is not enough: verify that texels and a usable
                    // palette can actually be decoded by the same code as preview.
                    for (index, info) in tex.textures.iter().enumerate() {
                        if tex.decode(index).is_some() {
                            names.insert(info.name.clone());
                        }
                    }
                }
            }
            Ok(names)
        })
        .map(|names| names.as_ref().clone())
}

fn texture_resources(
    bridge: &Bridge,
    archive: u16,
    member: usize,
) -> Result<(HashSet<String>, HashSet<String>), Error> {
    let key = format!("map-asset-texture-resources/{archive}/{member}");
    bridge
        .cached(&key, || {
            let bytes = bridge.member(Member {
                arc: archive,
                index: member,
            })?;
            let mut textures = HashSet::new();
            let mut palettes = HashSet::new();
            for block in crate::g3d::find_tex0(&bytes) {
                if let Some(tex) = crate::g3d::Tex0::parse(block) {
                    textures.extend(tex.textures.iter().map(|info| info.name.clone()));
                    palettes.extend(tex.palettes.iter().map(|info| info.name.clone()));
                }
            }
            Ok((textures, palettes))
        })
        .map(|resources| resources.as_ref().clone())
}

struct ModelRecord {
    id: u16,
    name: String,
    bytes: Vec<u8>,
    textures: HashSet<String>,
    palette_pairs: HashSet<(String, String)>,
}

fn model_records(bytes: &[u8]) -> Vec<ModelRecord> {
    let count = bytes.get(2).copied().unwrap_or(0) as usize / 2;
    (0..count)
        .filter_map(|i| {
            let def = rd32(bytes, 4 + i * 4)? as usize;
            let file = rd32(bytes, 4 + (count + i) * 4)? as usize;
            let id = rd16(bytes, def)?;
            let size = rd32(bytes, file + 8)? as usize;
            if size < 16 {
                return None;
            }
            let model_bytes = bytes.get(file..file.checked_add(size)?)?.to_vec();
            let model = crate::nsbmd::parse(&model_bytes)?;
            let textures = model
                .materials
                .iter()
                .filter_map(|material| material.texture.clone())
                .collect();
            let palette_pairs = model
                .materials
                .iter()
                .filter_map(|material| Some((material.texture.clone()?, material.palette.clone()?)))
                .collect();
            Some(ModelRecord {
                id,
                name: model.name,
                bytes: model_bytes,
                textures,
                palette_pairs,
            })
        })
        .collect()
}

/// Models from every outdoor and indoor building set whose named material
/// textures all exist in this map's building texture archive.
pub fn prop_library(bridge: &Bridge, zone: usize) -> Result<Vec<PropAsset>, Error> {
    let key = format!("map-asset-prop-library/{zone}");
    bridge
        .cached(&key, || prop_library_uncached(bridge, zone))
        .map(|assets| assets.as_ref().clone())
}

fn prop_library_uncached(bridge: &Bridge, zone: usize) -> Result<Vec<PropAsset>, Error> {
    let target_area = area_for_zone(bridge, zone)?;
    let current_target = building_location(bridge, target_area)?;
    let (current_texture_resources, current_palette_resources) = texture_resources(
        bridge,
        current_target.texture_archive,
        current_target.texture_member,
    )?;
    let candidate_themes: Vec<crate::map_assets::MapTheme> =
        crate::map_assets::themes(bridge, zone)?
            .into_iter()
            .filter(|theme| theme.compatible)
            .collect();
    let preferred_area = crate::map_assets::canonical_area(target_area);
    let mut target_textures_by_area = Vec::new();
    for theme in &candidate_themes {
        let location = building_location(bridge, theme.area)?;
        if let Ok(available) =
            texture_names(bridge, location.texture_archive, location.texture_member)
        {
            target_textures_by_area.push((theme.area, available));
        }
    }
    let area_file = bridge
        .source()
        .read("a/0/1/3")
        .map_err(|e| Error::Missing(format!("a/0/1/3: {e}")))?;
    let area_count = area_file.len() / 10;
    let zones = crate::world::zones(bridge)?;
    let mut names_by_area = BTreeMap::<u16, String>::new();
    for z in zones.iter() {
        let area = if (2..0xD2).contains(&z.area) {
            2 + ((z.area - 2) / 4) * 4
        } else {
            z.area
        };
        names_by_area.entry(area).or_insert_with(|| z.name.clone());
    }

    let mut areas = std::collections::BTreeSet::new();
    areas.insert(0u16);
    areas.insert(1u16);
    for area in (2..0xD2).step_by(4) {
        areas.insert(area);
    }
    for area in 0xD2..area_count {
        areas.insert(area as u16);
    }
    areas.insert(if (2..0xD2).contains(&target_area) {
        2 + ((target_area - 2) / 4) * 4
    } else {
        target_area
    });

    let mut out = Vec::new();
    for area in areas {
        let Ok(location) = building_location(bridge, area) else {
            continue;
        };
        let Ok(set) = bridge.member(Member {
            arc: location.model_archive,
            index: location.model_member,
        }) else {
            continue;
        };
        let source_name = names_by_area
            .get(&area)
            .cloned()
            .unwrap_or_else(|| format!("Area {area}"));
        let source_texture_bank = bridge
            .member(Member {
                arc: location.texture_archive,
                index: location.texture_member,
            })
            .ok();
        let (source_textures, source_palettes) =
            texture_resources(bridge, location.texture_archive, location.texture_member)
                .unwrap_or_default();
        for model in model_records(&set) {
            let missing_source_textures: Vec<String> = {
                let mut missing: Vec<String> = model
                    .textures
                    .iter()
                    .filter(|name| !source_textures.contains(*name))
                    .cloned()
                    .collect();
                missing.sort();
                missing.dedup();
                missing
            };
            let missing_source_palettes: Vec<String> = {
                let mut missing: Vec<String> = model
                    .palette_pairs
                    .iter()
                    .map(|(_, palette)| palette)
                    .filter(|name| !source_palettes.contains(*name))
                    .cloned()
                    .collect();
                missing.sort();
                missing.dedup();
                missing
            };
            let missing_current: Vec<String> = {
                let mut missing: Vec<String> = model
                    .textures
                    .iter()
                    .filter(|name| !current_texture_resources.contains(*name))
                    .cloned()
                    .collect();
                missing.sort();
                missing.dedup();
                missing
            };
            let requires_palette_import: Vec<String> = {
                let mut missing: Vec<String> = model
                    .palette_pairs
                    .iter()
                    .map(|(_, palette)| palette)
                    .filter(|name| !current_palette_resources.contains(*name))
                    .cloned()
                    .collect();
                missing.sort();
                missing.dedup();
                missing
            };
            let mut source_blockers = Vec::new();
            if !missing_source_textures.is_empty() {
                source_blockers.push(format!(
                    "missing source textures: {}",
                    missing_source_textures.join(", ")
                ));
            }
            if !missing_source_palettes.is_empty() {
                source_blockers.push(format!(
                    "missing source palettes: {}",
                    missing_source_palettes.join(", ")
                ));
            }
            let mut import_blocker =
                (!source_blockers.is_empty()).then(|| source_blockers.join("; "));
            if import_blocker.is_none() && !model.textures.is_empty() {
                let required: Vec<String> = model.textures.iter().cloned().collect();
                let pairs: Vec<(String, String)> = model.palette_pairs.iter().cloned().collect();
                import_blocker = match &source_texture_bank {
                    Some(bank) => {
                        crate::g3d::validate_btx0_dependencies(bank, &required, &pairs).err()
                    }
                    None => Some("could not read the source building texture bank".into()),
                };
            }
            let mut environment_area = None;
            for (candidate_area, available) in &target_textures_by_area {
                if model.textures.iter().all(|name| available.contains(name)) {
                    environment_area = Some(*candidate_area);
                    if *candidate_area == preferred_area {
                        break;
                    }
                }
            }
            out.push(PropAsset {
                source_area: area,
                model: model.id,
                name: model.name,
                source_name: source_name.clone(),
                environment_area,
                compatible: environment_area.is_some(),
                importable: import_blocker.is_none(),
                import_blocker,
                requires_texture_import: missing_current.clone(),
                requires_palette_import,
                missing_source_textures,
                missing_source_palettes,
                missing_textures: if environment_area.is_some() {
                    Vec::new()
                } else {
                    missing_current
                },
            });
        }
    }
    out.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.source_area.cmp(&b.source_area))
            .then_with(|| a.model.cmp(&b.model))
    });
    Ok(out)
}

/// Returns the models and their names for an area, used to keep existing
/// placed object IDs stable when the map's area theme is changed.
pub fn prop_model_names_for_area(bridge: &Bridge, area: u16) -> Result<Vec<(u16, String)>, Error> {
    let location = building_location(bridge, area)?;
    let bytes = bridge.member(Member {
        arc: location.model_archive,
        index: location.model_member,
    })?;
    Ok(model_records(&bytes)
        .into_iter()
        .map(|m| (m.id, m.name))
        .collect())
}

/// Checks whether the model IDs used by placed objects still identify the
/// exact same geometry and valid texture dependencies in another area.
pub fn model_compatibility_issues(
    bridge: &Bridge,
    source_area: u16,
    target_area: u16,
    placed: &[Prop],
) -> Result<Vec<String>, Error> {
    let source_location = building_location(bridge, source_area)?;
    let target_location = building_location(bridge, target_area)?;
    let source_set = bridge.member(Member {
        arc: source_location.model_archive,
        index: source_location.model_member,
    })?;
    let target_set = bridge.member(Member {
        arc: target_location.model_archive,
        index: target_location.model_member,
    })?;
    let target_texture_bank = bridge.member(Member {
        arc: target_location.texture_archive,
        index: target_location.texture_member,
    })?;
    if placed.is_empty() {
        return Ok(Vec::new());
    }
    let source_models = model_records(&source_set);
    let target_models = model_records(&target_set);
    let mut issues = Vec::new();
    for prop in placed {
        let source = source_models.iter().find(|m| m.id == prop.model);
        let target = target_models.iter().find(|m| m.id == prop.model);
        let label = source
            .map(|m| m.name.clone())
            .unwrap_or_else(|| format!("model {}", prop.model));
        let same_model = source.zip(target).is_some_and(|(a, b)| a.bytes == b.bytes);
        let textures_ok = target.is_some_and(|m| {
            let required: Vec<String> = m.textures.iter().cloned().collect();
            let pairs: Vec<(String, String)> = m.palette_pairs.iter().cloned().collect();
            crate::g3d::validate_btx0_dependencies(&target_texture_bank, &required, &pairs).is_ok()
        });
        if !same_model || !textures_ok {
            issues.push(label);
        }
    }
    issues.sort();
    issues.dedup();
    Ok(issues)
}

/// Add a model from another area to this map's building set. Required
/// named texture and palette resources are merged into the destination
/// building texture bank before the model is written. Its model ID is
/// reassigned to a free ID so existing placements are never redirected.
pub fn import_prop_model(
    bridge: &Bridge,
    zone: usize,
    source_area: u16,
    source_model: u16,
) -> Result<u16, Error> {
    let source_location = building_location(bridge, source_area)?;
    let target_area = area_for_zone(bridge, zone)?;
    let target_location = building_location(bridge, target_area)?;
    let source_set = bridge.member(Member {
        arc: source_location.model_archive,
        index: source_location.model_member,
    })?;
    let target_set = bridge.member(Member {
        arc: target_location.model_archive,
        index: target_location.model_member,
    })?;
    let source = model_records(&source_set)
        .into_iter()
        .find(|m| m.id == source_model)
        .ok_or_else(|| Error::Missing(format!("model {source_model} in area {source_area}")))?;
    let source_texture_bank = bridge.member(Member {
        arc: source_location.texture_archive,
        index: source_location.texture_member,
    })?;
    let target_texture_member = Member {
        arc: target_location.texture_archive,
        index: target_location.texture_member,
    };
    let target_texture_bank = bridge.member(target_texture_member)?;
    let mut required: Vec<String> = source.textures.iter().cloned().collect();
    required.sort();
    let mut palette_pairs: Vec<(String, String)> = source.palette_pairs.iter().cloned().collect();
    palette_pairs.sort();
    let merged_textures = crate::g3d::merge_btx0_with_palettes(
        &target_texture_bank,
        &source_texture_bank,
        &required,
        &palette_pairs,
    )
    .map_err(Error::BadPath)?;

    // Prepare the model-set change before writing either resource. Texture
    // dependencies are written first so a visible model never points at a
    // texture bank that has not yet been updated.
    let existing = model_records(&target_set);
    let existing_id = existing
        .iter()
        .find(|m| m.bytes == source.bytes)
        .map(|m| m.id);
    let updated_model_set = if existing_id.is_none() {
        let used: HashSet<u16> = model_ids(&target_set).into_iter().collect();
        let new_id = (1u32..=u16::MAX as u32)
            .map(|id| id as u16)
            .find(|id| !used.contains(id))
            .ok_or_else(|| {
                Error::BadPath("the destination building set has no free model IDs".into())
            })?;
        Some((
            new_id,
            append_model_set(&target_set, new_id, &source.bytes)?,
        ))
    } else {
        None
    };

    if let Some(updated) = &merged_textures {
        crate::catalog::write_member(bridge, target_texture_member, updated)?;
    }
    if let Some((new_id, updated)) = &updated_model_set {
        if let Err(error) = crate::catalog::write_member(
            bridge,
            Member {
                arc: target_location.model_archive,
                index: target_location.model_member,
            },
            updated,
        ) {
            if merged_textures.is_some() {
                // Best-effort rollback: do not leave newly appended texture
                // resources behind when the model-set write itself fails.
                let _ = crate::catalog::write_member(
                    bridge,
                    target_texture_member,
                    &target_texture_bank,
                );
            }
            return Err(error);
        }
        Ok(*new_id)
    } else {
        Ok(existing_id.expect("the existing model id was checked above"))
    }
}

/// The building-set member stores 2*n in byte 2, followed by n definition
/// offsets and n BMD0 offsets. Inserting one table entry grows that offset
/// table by eight bytes, so every old absolute offset is advanced by eight.
fn append_model_set(set: &[u8], id: u16, model: &[u8]) -> Result<Vec<u8>, Error> {
    let doubled = *set
        .get(2)
        .ok_or_else(|| Error::Format("building set has no model count".into()))?
        as usize;
    if doubled % 2 != 0 {
        return Err(Error::Format("building set model count is not even".into()));
    }
    let count = doubled / 2;
    if count >= 127 {
        return Err(Error::BadPath(
            "this building set cannot hold another model record".into(),
        ));
    }
    let old_header = 4 + count * 8;
    if set.len() < old_header {
        return Err(Error::Format(
            "building set offset table is truncated".into(),
        ));
    }
    let defs = (0..count)
        .map(|i| {
            rd32(set, 4 + i * 4)
                .ok_or_else(|| Error::Format("building set definition offset is missing".into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let files = (0..count)
        .map(|i| {
            rd32(set, 4 + (count + i) * 4)
                .ok_or_else(|| Error::Format("building set model offset is missing".into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if defs
        .iter()
        .chain(files.iter())
        .any(|&offset| (offset as usize) < old_header || (offset as usize) >= set.len())
    {
        return Err(Error::Format(
            "building set contains an invalid model offset".into(),
        ));
    }

    let new_count = count + 1;
    let new_header = 4 + new_count * 8;
    let old_data = &set[old_header..];
    let new_def = new_header + old_data.len();
    let after_def = new_def + 2;
    let new_file = (after_def + 3) & !3;
    let mut out = Vec::with_capacity(new_file + model.len());
    out.resize(new_header, 0);
    out[..4].copy_from_slice(&set[..4]);
    out[2] = (new_count * 2) as u8;

    for (i, offset) in defs.iter().enumerate() {
        out[4 + i * 4..8 + i * 4].copy_from_slice(&(*offset + 8).to_le_bytes());
    }
    out[4 + count * 4..8 + count * 4].copy_from_slice(&(new_def as u32).to_le_bytes());
    for (i, offset) in files.iter().enumerate() {
        let at = 4 + (new_count + i) * 4;
        out[at..at + 4].copy_from_slice(&(*offset + 8).to_le_bytes());
    }
    let new_file_slot = 4 + (new_count + count) * 4;
    out[new_file_slot..new_file_slot + 4].copy_from_slice(&(new_file as u32).to_le_bytes());

    out.extend_from_slice(old_data);
    out.extend_from_slice(&id.to_le_bytes());
    out.resize(new_file, 0);
    out.extend_from_slice(model);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inner_outer_flag_selects_the_matching_model_and_texture_archives() {
        assert_eq!(building_archives(true), (229, 176));
        assert_eq!(building_archives(false), (230, 177));
    }

    #[test]
    fn project_appended_building_sets_are_resolved_by_the_prop_picker() {
        // Area 266 maps to appended building member 56. The visible archive
        // count includes this override even though the retail archive ended
        // before that index.
        assert_eq!(building_member_for_area(266, 57), 56);
        assert_eq!(building_member_for_area(266, 56), 0);
        // Seasonal built-in areas continue to share their four-season set.
        assert_eq!(building_member_for_area(206, 52), 51);
    }

    #[test]
    fn unparseable_model_payloads_still_reserve_their_definition_ids() {
        // The model definition is valid, but the referenced BMD0 payload is
        // outside this editor's supported subset. Its ID still belongs to ROM.
        let mut set = vec![0u8; 24];
        set[2] = 2;
        set[4..8].copy_from_slice(&12u32.to_le_bytes());
        set[8..12].copy_from_slice(&16u32.to_le_bytes());
        set[12..14].copy_from_slice(&37u16.to_le_bytes());
        set[16..20].copy_from_slice(b"NOT0");
        assert_eq!(model_ids(&set), vec![37]);
        assert!(model_records(&set).is_empty());
    }

    #[test]
    fn building_set_append_preserves_old_entries_and_adds_unique_id() {
        let mut set = vec![0u8; 32];
        set[2] = 2; // one model, count is stored as 2*n
        set[4..8].copy_from_slice(&12u32.to_le_bytes());
        set[8..12].copy_from_slice(&16u32.to_le_bytes());
        set[12..14].copy_from_slice(&7u16.to_le_bytes());
        set[16..20].copy_from_slice(b"BMD0");
        set[24..28].copy_from_slice(&16u32.to_le_bytes());
        let model = b"BMD0\0\0\0\0\x10\0\0\0\0\0\0";
        let out = append_model_set(&set, 19, model).unwrap();
        assert_eq!(out[2], 4);
        assert_eq!(rd32(&out, 4), Some(20));
        assert_eq!(rd32(&out, 8), Some(40));
        assert_eq!(rd32(&out, 12), Some(24));
        assert_eq!(rd32(&out, 16), Some(44));
        assert_eq!(rd16(&out, 20), Some(7));
        assert_eq!(rd16(&out, 40), Some(19));
        assert_eq!(&out[44..], model);
    }

    #[test]
    fn record_round_trip() {
        let r = record(40.5, 1.0, 20.25, 90.0, 0x1234, 32.0, 0.0);
        let (x, y, z) = (
            unfx(rd32(&r, 0).unwrap()),
            unfx(rd32(&r, 4).unwrap()),
            unfx(rd32(&r, 8).unwrap()),
        );
        assert_eq!(32.0 + 16.0 + x / TILE, 40.5);
        assert_eq!(16.0 - z / TILE, 20.25);
        assert_eq!(y / TILE, 1.0);
        assert_eq!(rd16(&r, 12), Some(16384));
        assert_eq!(rd16(&r, 14).map(u16::swap_bytes), Some(0x1234));
    }
}
