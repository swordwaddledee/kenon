//! Compatible environment and model assets for the map builder.
//!
//! Black/White ground is a 3D chunk mesh plus an area-selected BTX0 texture
//! archive. A candidate environment is offered only when every material used
//! by the current map exists in all of that area's seasonal texture sets.
//! The same check is made for placed models so an environment swap cannot
//! silently make existing buildings disappear.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::bridge::{Bridge, Error, Member};
use crate::{nsbmd, props, world, zonemap};

const ZONE_HEADERS: u16 = 12;
const CHUNKS: u16 = 8;
const GROUND_TEXTURES: u16 = 14;
const AREA_RECORD: usize = 10;
const AREA_RECORD_COUNT: usize = 282;
const ZONE_RECORD: usize = 48;
const AREA_SEASON_END: u16 = 0xD2;

fn rd16(bytes: &[u8], at: usize) -> Option<u16> {
    bytes
        .get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn rd32(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

/// Areas 2..0xD1 are four seasonal records for one environment. Use the
/// first record as the stable ID; later areas have one record each.
pub fn canonical_area(area: u16) -> u16 {
    if (2..AREA_SEASON_END).contains(&area) {
        2 + ((area - 2) / 4) * 4
    } else {
        area
    }
}

fn texture_names(bridge: &Bridge, set: usize) -> Result<HashSet<String>, Error> {
    let key = format!("map-asset-textures/{GROUND_TEXTURES}/{set}");
    bridge
        .cached(&key, || {
            let bytes = bridge.member(Member {
                arc: GROUND_TEXTURES,
                index: set,
            })?;
            let mut names = HashSet::new();
            for block in crate::g3d::find_tex0(&bytes) {
                if let Some(tex) = crate::g3d::Tex0::parse(block) {
                    names.extend(tex.textures.iter().map(|info| info.name.clone()));
                }
            }
            Ok(names)
        })
        .map(|names| names.as_ref().clone())
}

/// Texture names referenced by the current zone's ground chunk models.
fn ground_chunk_materials(bridge: &Bridge, chunk_id: usize) -> Result<HashSet<String>, Error> {
    let key = format!("map-asset-ground-materials/{chunk_id}");
    bridge
        .cached(&key, || {
            let bytes = bridge.member(Member {
                arc: CHUNKS,
                index: chunk_id,
            })?;
            let model_at = rd32(&bytes, 4)
                .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has no model offset")))?
                as usize;
            let model_bytes = bytes.get(model_at..).ok_or_else(|| {
                Error::Format(format!("map chunk {chunk_id} has an invalid model offset"))
            })?;
            let model = nsbmd::parse(model_bytes).ok_or_else(|| {
                Error::Format(format!("map chunk {chunk_id} has an invalid 3D model"))
            })?;
            Ok(model
                .materials
                .iter()
                .filter_map(|material| material.texture.clone())
                .collect::<HashSet<_>>())
        })
        .map(|names| names.as_ref().clone())
}

/// The exact palette names paired with each ground model's material texture.
fn ground_chunk_palette_pairs(
    bridge: &Bridge,
    chunk_id: usize,
) -> Result<HashSet<(String, String)>, Error> {
    let key = format!("map-asset-ground-palette-pairs/{chunk_id}");
    bridge
        .cached(&key, || {
            let bytes = bridge.member(Member {
                arc: CHUNKS,
                index: chunk_id,
            })?;
            let model_at = rd32(&bytes, 4)
                .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has no model offset")))?
                as usize;
            let model_bytes = bytes.get(model_at..).ok_or_else(|| {
                Error::Format(format!("map chunk {chunk_id} has an invalid model offset"))
            })?;
            let model = nsbmd::parse(model_bytes).ok_or_else(|| {
                Error::Format(format!("map chunk {chunk_id} has an invalid 3D model"))
            })?;
            Ok(model
                .materials
                .iter()
                .filter_map(|material| Some((material.texture.clone()?, material.palette.clone()?)))
                .collect::<HashSet<_>>())
        })
        .map(|pairs| pairs.as_ref().clone())
}

/// Texture names required by every chunk in the selected map.
fn ground_materials(bridge: &Bridge, zone: usize) -> Result<HashSet<String>, Error> {
    let mut names = HashSet::new();
    for (_, _, chunk_id) in zonemap::zone_chunks(bridge, zone)? {
        names.extend(ground_chunk_materials(bridge, chunk_id)?);
    }
    Ok(names)
}

fn ground_palette_pairs(bridge: &Bridge, zone: usize) -> Result<HashSet<(String, String)>, Error> {
    let mut pairs = HashSet::new();
    for (_, _, chunk_id) in zonemap::zone_chunks(bridge, zone)? {
        pairs.extend(ground_chunk_palette_pairs(bridge, chunk_id)?);
    }
    Ok(pairs)
}

fn palette_names(bridge: &Bridge, set: usize) -> Result<HashSet<String>, Error> {
    let key = format!("map-asset-palette-names/{GROUND_TEXTURES}/{set}");
    bridge
        .cached(&key, || {
            let bytes = bridge.member(Member {
                arc: GROUND_TEXTURES,
                index: set,
            })?;
            let mut names = HashSet::new();
            for block in crate::g3d::find_tex0(&bytes) {
                if let Some(tex) = crate::g3d::Tex0::parse(block) {
                    names.extend(tex.palettes.iter().map(|palette| palette.name.clone()));
                }
            }
            Ok(names)
        })
        .map(|names| names.as_ref().clone())
}

fn seasonal_texture_sets_for_area(bridge: &Bridge, area: u16) -> Result<Vec<usize>, Error> {
    let area = canonical_area(area);
    let area_file = bridge.read_file("a/0/1/3")?;
    let areas: Vec<u16> = if (2..AREA_SEASON_END).contains(&area) {
        (0..4).map(|season| area + season).collect()
    } else {
        vec![area]
    };
    let mut sets = Vec::new();
    for id in areas {
        let at = id as usize * AREA_RECORD;
        let rec = area_file
            .get(at..at + AREA_RECORD)
            .ok_or_else(|| Error::Missing(format!("area record {id}")))?;
        sets.push(rd16(rec, 2).unwrap_or(0) as usize);
    }
    Ok(sets)
}

fn building_slot_index(area: u16) -> usize {
    if area >= AREA_SEASON_END {
        (area - AREA_SEASON_END) as usize
    } else if area >= 2 {
        ((area - 2) / 4) as usize
    } else {
        0
    }
}

fn archive_visible_count(bridge: &Bridge, archive: u16) -> Result<usize, Error> {
    let base = bridge.base_archive(archive)?.len();
    let project_next = bridge
        .project()
        .and_then(|project| project.last_member(archive))
        .map_or(0, |last| last.saturating_add(1));
    Ok(base.max(project_next))
}

fn next_member_index(bridge: &Bridge, archive: u16) -> Result<usize, Error> {
    archive_visible_count(bridge, archive)
}

/// Give one zone an independent area record and independent ground/building
/// texture and model banks. The game's area table is fixed at 282 records;
/// a dedicated area can only use an unreferenced building-set slot that the
/// game already has. No existing zone is allowed to share that slot.
pub fn create_custom_environment(
    bridge: &Bridge,
    zone_id: usize,
    season: usize,
) -> Result<u16, Error> {
    if season > 3 {
        return Err(Error::BadPath(
            "season must be between 0 (spring) and 3 (winter)".into(),
        ));
    }
    let project = bridge.project().ok_or_else(|| {
        Error::BadPath("open a Januz mod project before creating a custom environment".into())
    })?;
    let zones = world::zones(bridge)?;
    let zone = zones
        .get(zone_id)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    let source_area = zone.area;
    let source_record_id = if (2..AREA_SEASON_END).contains(&source_area) {
        canonical_area(source_area) + season as u16
    } else {
        source_area
    };

    let mut area_file = bridge.read_file("a/0/1/3")?;
    let base_area_file = bridge
        .source()
        .read("a/0/1/3")
        .map_err(|error| Error::Missing(format!("base area table: {error}")))?;
    if area_file.len() != AREA_RECORD_COUNT * AREA_RECORD
        || base_area_file.len() != AREA_RECORD_COUNT * AREA_RECORD
    {
        return Err(Error::Format(format!(
            "area table must contain exactly {AREA_RECORD_COUNT} records of {AREA_RECORD} bytes"
        )));
    }
    let source_at = source_record_id as usize * AREA_RECORD;
    let source_record = area_file
        .get(source_at..source_at + AREA_RECORD)
        .ok_or_else(|| Error::Missing(format!("source area record {source_record_id}")))?;
    let source_record = source_record.to_vec();
    let source_ground_set = rd16(&source_record, 2)
        .ok_or_else(|| Error::Format("source area has no ground texture-set id".into()))?;
    let source_location = props::building_location(bridge, source_area)?;
    let model_archive = source_location.model_archive;
    let texture_archive = source_location.texture_archive;

    // A slot is separate for indoor and outdoor archives. Seasonal siblings
    // share it, while an indoor use does not reserve the corresponding outdoor
    // member (and vice versa).
    let target_indoor = source_record[6] != 0;
    let used_slots: HashSet<usize> = zones
        .iter()
        .filter_map(|entry| {
            let at = entry.area as usize * AREA_RECORD;
            let is_indoor = area_file
                .get(at..at + AREA_RECORD)
                .map(|record| record[6] != 0)
                .unwrap_or(true); // Unknown records are reserved conservatively.
            (is_indoor == target_indoor).then(|| building_slot_index(entry.area))
        })
        .collect();
    let model_count = archive_visible_count(bridge, model_archive)?;
    let texture_count = archive_visible_count(bridge, texture_archive)?;
    let first_appended_slot = model_count.max(texture_count);
    let slot_limit = AREA_RECORD_COUNT - AREA_SEASON_END as usize;
    let mut chosen_slot = None;
    const RESERVED_AREA_IDS: [u16; 5] = [210, 211, 212, 244, 256];
    // Never replace an original model/texture member, even when no map
    // currently uses it. Custom environments append only new paired members.
    for slot in first_appended_slot..slot_limit {
        let candidate_area = AREA_SEASON_END + slot as u16;
        // The field code has special cases for these house/center/gate IDs.
        if RESERVED_AREA_IDS.contains(&candidate_area)
            || used_slots.contains(&slot)
            || zones.iter().any(|entry| entry.area == candidate_area)
        {
            continue;
        }
        // The slot is beyond the visible archive ends; a same-index loose
        // override is nevertheless a user-owned asset and must not be taken.
        if project.member(model_archive, slot).is_some()
            || project.member(texture_archive, slot).is_some()
        {
            continue;
        }
        let candidate_at = (candidate_area as usize) * AREA_RECORD;
        let target_row = area_file.get(candidate_at..candidate_at + AREA_RECORD);
        let base_row = base_area_file.get(candidate_at..candidate_at + AREA_RECORD);
        if target_row.is_none() || target_row != base_row {
            continue; // Preserve a custom area row already edited by the user.
        }
        chosen_slot = Some(slot);
        break;
    }
    let slot = chosen_slot.ok_or_else(|| Error::BadPath(
        "no unused building-set slot remains. Independent environments need an unreferenced slot among Black/White's 282 fixed area records.".into()
    ))?;
    let area_id = AREA_SEASON_END as usize + slot;
    if area_id >= AREA_RECORD_COUNT {
        return Err(Error::BadPath(
            "no dedicated area-table record remains".into(),
        ));
    }

    let placed = props::props(bridge, zone_id)?;
    let incompatible_models =
        props::model_compatibility_issues(bridge, source_area, source_area, &placed)?;
    if !incompatible_models.is_empty() {
        return Err(Error::BadPath(format!(
            "cannot copy this environment because placed models have unresolved source textures: {}",
            incompatible_models.into_iter().take(4).collect::<Vec<_>>().join(", ")
        )));
    }

    // The copied ground bank must render every mesh already on this map.
    // Imported ground chunks are included because their texture names are
    // discovered from the current chunk members.
    let mut required_ground: Vec<String> = ground_materials(bridge, zone_id)?.into_iter().collect();
    required_ground.sort();
    required_ground.dedup();
    let mut required_ground_palettes: Vec<(String, String)> =
        ground_palette_pairs(bridge, zone_id)?.into_iter().collect();
    required_ground_palettes.sort();
    let ground_bank = bridge.member(Member {
        arc: GROUND_TEXTURES,
        index: source_ground_set as usize,
    })?;
    if !crate::g3d::find_tex0(&ground_bank)
        .iter()
        .any(|block| crate::g3d::Tex0::parse(block).is_some())
    {
        return Err(Error::Format(
            "selected season's ground texture set is not a readable BTX0".into(),
        ));
    }
    crate::g3d::validate_btx0_dependencies(
        &ground_bank,
        &required_ground,
        &required_ground_palettes,
    )
    .map_err(|reason| {
        Error::BadPath(format!(
            "the selected season's ground texture bank cannot render this map: {reason}"
        ))
    })?;

    let source_models = bridge.member(Member {
        arc: model_archive,
        index: source_location.model_member,
    })?;
    let source_building_textures = bridge.member(Member {
        arc: texture_archive,
        index: source_location.texture_member,
    })?;
    if !crate::g3d::find_tex0(&source_building_textures)
        .iter()
        .any(|block| crate::g3d::Tex0::parse(block).is_some())
    {
        return Err(Error::Format(
            "source building texture set is not a readable BTX0".into(),
        ));
    }
    let new_ground_set = next_member_index(bridge, GROUND_TEXTURES)?;
    let new_ground_set_u16 = u16::try_from(new_ground_set)
        .map_err(|_| Error::BadPath("no additional ground texture-set IDs remain".into()))?;

    // The new area ID is in 0xD2..281, which the game treats as a
    // non-seasonal area. Preserve the chosen season's animation, lighting,
    // indoor/outdoor and other flags as the starting environment.
    let record_at = area_id * AREA_RECORD;
    area_file[record_at..record_at + AREA_RECORD].copy_from_slice(&source_record);
    // Keep the area record's modelSetId consistent with the appended slot,
    // even though the retail field loader also derives this member from areaId.
    let model_set_id = u16::try_from(slot).map_err(|_| {
        Error::BadPath("building model-set slot exceeds the area's 16-bit field".into())
    })?;
    area_file[record_at..record_at + 2].copy_from_slice(&model_set_id.to_le_bytes());
    area_file[record_at + 2..record_at + 4].copy_from_slice(&new_ground_set_u16.to_le_bytes());

    // Write all dependencies first. Until the zone header is redirected, the
    // new area record and its fresh set members are unreachable from the map.
    // These are exact copies of existing archive members. Preserve each
    // source member's stored packing instead of guessing from the archive's
    // last member (which may use a different LZ/raw representation).
    let ground_stored = bridge.member_stored(Member {
        arc: GROUND_TEXTURES,
        index: source_ground_set as usize,
    })?;
    let model_stored = bridge.member_stored(Member {
        arc: model_archive,
        index: source_location.model_member,
    })?;
    let building_texture_stored = bridge.member_stored(Member {
        arc: texture_archive,
        index: source_location.texture_member,
    })?;
    project
        .write_member(GROUND_TEXTURES, new_ground_set, &ground_stored)
        .map_err(|error| Error::Missing(error.to_string()))?;
    project
        .write_member(model_archive, slot, &model_stored)
        .map_err(|error| Error::Missing(error.to_string()))?;
    project
        .write_member(texture_archive, slot, &building_texture_stored)
        .map_err(|error| Error::Missing(error.to_string()))?;
    bridge.invalidate();
    bridge.write_file("a/0/1/3", &area_file)?;

    let headers_member = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(headers_member)?;
    let header_at = zone_id * ZONE_RECORD + 2;
    let header = headers
        .get_mut(header_at..header_at + 2)
        .ok_or_else(|| Error::Missing(format!("zone {zone_id}")))?;
    header.copy_from_slice(&(area_id as u16).to_le_bytes());
    crate::catalog::write_member(bridge, headers_member, &headers)?;
    Ok(area_id as u16)
}

fn ground_chunk_missing_for_area(
    bridge: &Bridge,
    area: u16,
    source_chunk: usize,
) -> Result<Vec<String>, Error> {
    let required = ground_chunk_materials(bridge, source_chunk)?;
    let mut required_names: Vec<String> = required.iter().cloned().collect();
    required_names.sort();
    let mut pairs: Vec<(String, String)> = ground_chunk_palette_pairs(bridge, source_chunk)?
        .into_iter()
        .collect();
    pairs.sort();
    let mut missing = BTreeSet::new();
    for texture_set in seasonal_texture_sets_for_area(bridge, area)? {
        let bytes = bridge.member(Member {
            arc: GROUND_TEXTURES,
            index: texture_set,
        })?;
        for name in &required_names {
            let exact: Vec<(String, String)> = pairs
                .iter()
                .filter(|(texture, _)| texture == name)
                .cloned()
                .collect();
            let result =
                crate::g3d::validate_btx0_dependencies(&bytes, std::slice::from_ref(name), &exact);
            if let Err(reason) = result {
                if exact.is_empty() {
                    missing.insert(name.clone());
                } else {
                    for (_, palette) in exact {
                        missing.insert(format!("palette {palette}"));
                    }
                    if reason.contains("does not contain required texture")
                        || reason.contains("texel data is truncated")
                    {
                        missing.insert(name.clone());
                    }
                }
            }
        }
    }
    Ok(missing.into_iter().collect())
}

/// A 32 by 32 ground mesh and tile-attribute chunk found in another map.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroundAsset {
    pub source_zone: usize,
    pub source_x: usize,
    pub source_z: usize,
    pub source_name: String,
    /// An existing environment that would support this chunk without imports, if any.
    pub environment_area: Option<u16>,
    pub compatible: bool,
    /// The source ground texture banks contain decodable resources for this chunk.
    pub importable: bool,
    /// Why the source ground chunk's texture dependencies cannot be imported.
    pub import_blocker: Option<String>,
    /// Textures missing from at least one seasonal bank of the current environment.
    pub requires_texture_import: Vec<String>,
    /// Exact material palettes missing from at least one seasonal bank.
    pub requires_palette_import: Vec<String>,
    pub missing_textures: Vec<String>,
}

/// True when this chunk's named materials can be resolved in all seasons
/// of the target environment.
pub fn ground_chunk_compatibility(
    bridge: &Bridge,
    target_zone: usize,
    source_chunk: usize,
) -> Result<Vec<String>, Error> {
    let zones = world::zones(bridge)?;
    let area = zones
        .get(target_zone)
        .ok_or_else(|| Error::Missing(format!("zone {target_zone}")))?
        .area;
    ground_chunk_missing_for_area(bridge, area, source_chunk)
}

/// Verify that every source season has the texture/palette resources used
/// by this chunk. The destination banks are checked again when stamping.
fn source_ground_texture_blocker(
    bridge: &Bridge,
    area: u16,
    required: &[String],
    palette_pairs: &[(String, String)],
) -> Option<String> {
    if required.is_empty() {
        return None;
    }
    let sets = match seasonal_texture_sets_for_area(bridge, area) {
        Ok(sets) => sets,
        Err(error) => {
            return Some(format!(
                "source seasonal texture sets are unavailable: {error}"
            ))
        }
    };
    for (season, set) in sets.into_iter().enumerate() {
        let bytes = match bridge.member(Member {
            arc: GROUND_TEXTURES,
            index: set,
        }) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Some(format!(
                    "source season {season} texture bank {set} cannot be read: {error}"
                ))
            }
        };
        if let Err(error) = crate::g3d::validate_btx0_dependencies(&bytes, required, palette_pairs)
        {
            return Some(format!("source season {season}: {error}"));
        }
    }
    None
}

/// Merge the source chunk's named materials into every seasonal ground
/// texture bank selected by the destination area's existing environment.
/// All seasons are prepared before any member is written. If a target set is
/// shared by multiple seasons, incompatible seasonal versions are rejected
/// instead of silently replacing one another.
pub fn import_ground_chunk_textures(
    bridge: &Bridge,
    target_zone: usize,
    source_zone: usize,
    source_chunk: usize,
    source_season: usize,
) -> Result<(), Error> {
    let zones = world::zones(bridge)?;
    let target_area = zones
        .get(target_zone)
        .ok_or_else(|| Error::Missing(format!("zone {target_zone}")))?
        .area;
    let source_area = zones
        .get(source_zone)
        .ok_or_else(|| Error::Missing(format!("zone {source_zone}")))?
        .area;
    let required_set = ground_chunk_materials(bridge, source_chunk)?;
    if source_season > 3 {
        return Err(Error::BadPath(
            "season must be between 0 (spring) and 3 (winter)".into(),
        ));
    }
    if required_set.is_empty() {
        return Ok(());
    }
    let mut required: Vec<String> = required_set.into_iter().collect();
    required.sort();
    let mut palette_pairs: Vec<(String, String)> =
        ground_chunk_palette_pairs(bridge, source_chunk)?
            .into_iter()
            .collect();
    palette_pairs.sort();

    let target_sets = seasonal_texture_sets_for_area(bridge, target_area)?;
    let source_sets = seasonal_texture_sets_for_area(bridge, source_area)?;
    if target_sets.is_empty() || source_sets.is_empty() {
        return Err(Error::Format(
            "ground chunk source or destination has no seasonal texture banks".into(),
        ));
    }

    let mut staged: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    for (target_season, &target_set) in target_sets.iter().enumerate() {
        // A dedicated area has one fixed texture bank. Copy the season the
        // editor is displaying; built-in seasonal areas receive all four
        // corresponding source banks, as before.
        let source_season_index = if target_sets.len() == 1 {
            source_season
        } else {
            target_season
        };
        let source_set = source_sets[source_season_index.min(source_sets.len() - 1)];
        let source_bytes = bridge.member(Member {
            arc: GROUND_TEXTURES,
            index: source_set,
        })?;
        let target_bytes = match staged.get(&target_set) {
            Some(bytes) => bytes.clone(),
            None => bridge.member(Member {
                arc: GROUND_TEXTURES,
                index: target_set,
            })?,
        };
        if let Some(merged) = crate::g3d::merge_btx0_with_palettes(
            &target_bytes,
            &source_bytes,
            &required,
            &palette_pairs,
        )
        .map_err(Error::BadPath)?
        {
            staged.insert(target_set, merged);
        }
    }

    for (set, bytes) in staged {
        crate::catalog::write_member(
            bridge,
            Member {
                arc: GROUND_TEXTURES,
                index: set,
            },
            &bytes,
        )?;
    }
    Ok(())
}

/// Every reusable full-size ground chunk in the ROM. Importable entries can
/// bring in their source texture dependencies; incomplete source banks stay
/// visible with a blocker explaining why they cannot be imported.
pub fn ground_library(bridge: &Bridge, target_zone: usize) -> Result<Vec<GroundAsset>, Error> {
    let key = format!("map-asset-ground-library/{target_zone}");
    bridge
        .cached(&key, || ground_library_uncached(bridge, target_zone))
        .map(|assets| assets.as_ref().clone())
}

fn ground_library_uncached(bridge: &Bridge, target_zone: usize) -> Result<Vec<GroundAsset>, Error> {
    let zones = world::zones(bridge)?;
    let current_area = zones
        .get(target_zone)
        .ok_or_else(|| Error::Missing(format!("zone {target_zone}")))?
        .area;
    // Keep track of the built-in environments that could render a chunk
    // without imports. This is informational; stamping now merges a chunk's
    // required textures into the currently selected environment instead.
    let candidate_themes: Vec<MapTheme> = themes(bridge, target_zone)?
        .into_iter()
        .filter(|theme| theme.compatible)
        .collect();
    // Decode each complete seasonal texture bank once, not once per ground
    // chunk. The per-chunk scan then becomes a set-subset check.
    let mut candidate_textures: Vec<(u16, HashSet<String>)> = Vec::new();
    for theme in &candidate_themes {
        // A ground texture must exist in every season, not merely somewhere
        // in the four seasonal archives. Intersect the sets to enforce that.
        let mut available: Option<HashSet<String>> = None;
        let mut complete = true;
        for set in seasonal_texture_sets_for_area(bridge, theme.area)? {
            match texture_names(bridge, set) {
                Ok(names) => match &mut available {
                    Some(intersection) => intersection.retain(|name| names.contains(name)),
                    None => available = Some(names),
                },
                Err(_) => {
                    complete = false;
                    break;
                }
            }
        }
        if complete {
            candidate_textures.push((theme.area, available.unwrap_or_default()));
        }
    }
    let preferred_area = canonical_area(current_area);
    let mut current_available: Option<HashSet<String>> = None;
    let mut current_palettes: Option<HashSet<String>> = None;
    for set in seasonal_texture_sets_for_area(bridge, current_area)? {
        let names = texture_names(bridge, set)?;
        match &mut current_available {
            Some(intersection) => intersection.retain(|name| names.contains(name)),
            None => current_available = Some(names),
        }
        let palettes = palette_names(bridge, set)?;
        match &mut current_palettes {
            Some(intersection) => intersection.retain(|name| palettes.contains(name)),
            None => current_palettes = Some(palettes),
        }
    }
    let current_available = current_available.unwrap_or_default();
    let current_palettes = current_palettes.unwrap_or_default();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut source_validation =
        HashMap::<(u16, Vec<String>, Vec<(String, String)>), Option<String>>::new();
    for source in zones.iter() {
        let Ok(chunks) = zonemap::zone_chunks(bridge, source.id) else {
            continue;
        };
        for (x, z, chunk_id) in chunks {
            if !seen.insert((source.id, x, z)) {
                continue;
            }
            let Ok(bytes) = bridge.member(Member {
                arc: CHUNKS,
                index: chunk_id,
            }) else {
                continue;
            };
            let Some((_, width, height)) = zonemap::chunk_grid(&bytes) else {
                continue;
            };
            if width != 32 || height != 32 || zonemap::chunk_object_span(&bytes).is_err() {
                continue;
            }
            let required = match ground_chunk_materials(bridge, chunk_id) {
                Ok(names) => names,
                Err(_) => continue,
            };
            let mut matching_area = None;
            for (candidate_area, available) in &candidate_textures {
                if !required.is_subset(available) {
                    continue;
                }
                if ground_chunk_missing_for_area(bridge, *candidate_area, chunk_id)?.is_empty() {
                    matching_area = Some(*candidate_area);
                    if *candidate_area == preferred_area {
                        break;
                    }
                }
            }
            let mut missing_textures: Vec<String> = required
                .iter()
                .filter(|&name| !current_available.contains(name))
                .cloned()
                .collect();
            missing_textures.sort();
            let mut required_key: Vec<String> = required.iter().cloned().collect();
            required_key.sort();
            let mut palette_key: Vec<(String, String)> =
                ground_chunk_palette_pairs(bridge, chunk_id)?
                    .into_iter()
                    .collect();
            palette_key.sort();
            let validation_key = (
                canonical_area(source.area),
                required_key.clone(),
                palette_key.clone(),
            );
            let import_blocker = source_validation
                .entry(validation_key)
                .or_insert_with(|| {
                    source_ground_texture_blocker(bridge, source.area, &required_key, &palette_key)
                })
                .clone();
            let mut requires_palette_import: Vec<String> = palette_key
                .iter()
                .map(|(_, palette)| palette)
                .filter(|name| !current_palettes.contains(*name))
                .cloned()
                .collect();
            requires_palette_import.sort();
            requires_palette_import.dedup();
            out.push(GroundAsset {
                source_zone: source.id,
                source_x: x,
                source_z: z,
                source_name: source.name.clone(),
                environment_area: matching_area,
                compatible: matching_area.is_some(),
                importable: import_blocker.is_none(),
                import_blocker,
                requires_texture_import: missing_textures.clone(),
                requires_palette_import,
                missing_textures: if matching_area.is_some() {
                    Vec::new()
                } else {
                    missing_textures
                },
            });
        }
    }
    out.sort_by(|a, b| {
        a.source_name
            .cmp(&b.source_name)
            .then_with(|| a.source_zone.cmp(&b.source_zone))
            .then_with(|| a.source_z.cmp(&b.source_z))
            .then_with(|| a.source_x.cmp(&b.source_x))
    });
    Ok(out)
}

fn area_names(zones: &[world::Zone]) -> HashMap<u16, Vec<String>> {
    let mut out: HashMap<u16, Vec<String>> = HashMap::new();
    for zone in zones {
        let names = out.entry(canonical_area(zone.area)).or_default();
        if !names.contains(&zone.name) {
            names.push(zone.name.clone());
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MapTheme {
    /// Area ID to write in the zone header.
    pub area: u16,
    pub name: String,
    pub texture_set: u16,
    pub model_set: u16,
    pub indoor: bool,
    pub compatible: bool,
    pub reason: Option<String>,
}

/// Every area environment in the ROM, annotated for this map. Incompatible
/// themes remain visible to explain why they cannot safely be applied.
pub fn themes(bridge: &Bridge, zone: usize) -> Result<Vec<MapTheme>, Error> {
    let key = format!("map-asset-themes/{zone}");
    bridge
        .cached(&key, || themes_uncached(bridge, zone))
        .map(|themes| themes.as_ref().clone())
}

fn themes_uncached(bridge: &Bridge, zone: usize) -> Result<Vec<MapTheme>, Error> {
    let headers = bridge.member(Member {
        arc: ZONE_HEADERS,
        index: 0,
    })?;
    let current = rd16(&headers, zone * ZONE_RECORD + 2)
        .ok_or_else(|| Error::Missing(format!("zone {zone}")))?;
    let area_file = bridge.read_file("a/0/1/3")?;
    let zones = world::zones(bridge)?;
    let labels = area_names(&zones);
    let required = ground_materials(bridge, zone)?;
    let required_palette_pairs = ground_palette_pairs(bridge, zone)?;
    let existing_props = props::props(bridge, zone)?;
    let mut candidates = BTreeSet::new();
    candidates.insert(0u16);
    candidates.insert(1u16);
    for area in (2..AREA_SEASON_END).step_by(4) {
        candidates.insert(area);
    }
    for area in AREA_SEASON_END as usize..(area_file.len() / AREA_RECORD) {
        candidates.insert(area as u16);
    }
    candidates.insert(canonical_area(current));

    let mut out = Vec::new();
    for area in candidates {
        let rec_at = area as usize * AREA_RECORD;
        let Some(rec) = area_file.get(rec_at..rec_at + AREA_RECORD) else {
            continue;
        };
        let model_set = rd16(rec, 0).unwrap_or(0);
        let texture_set = rd16(rec, 2).unwrap_or(0);
        let indoor = rec[6] != 0;
        let seasons: Vec<u16> = if (2..AREA_SEASON_END).contains(&area) {
            (0..4).map(|s| area + s).collect()
        } else {
            vec![area]
        };

        let mut reason = Vec::new();
        let mut seasonal_texture_sets = Vec::new();
        let required_names: Vec<String> = required.iter().cloned().collect();
        let required_pairs: Vec<(String, String)> =
            required_palette_pairs.iter().cloned().collect();
        for season_area in seasons {
            let at = season_area as usize * AREA_RECORD;
            let Some(season_rec) = area_file.get(at..at + AREA_RECORD) else {
                reason.push(format!("seasonal area record {season_area} is missing"));
                continue;
            };
            let tex_set = rd16(season_rec, 2).unwrap_or(0);
            seasonal_texture_sets.push(tex_set);
            match bridge.member(Member {
                arc: GROUND_TEXTURES,
                index: tex_set as usize,
            }) {
                Ok(bytes) => {
                    if let Err(error) = crate::g3d::validate_btx0_dependencies(
                        &bytes,
                        &required_names,
                        &required_pairs,
                    ) {
                        reason.push(format!("ground texture set {tex_set}: {error}"));
                    }
                }
                Err(error) => reason.push(format!(
                    "ground texture set {tex_set} cannot be read: {error}"
                )),
            }
        }

        // Existing object records store only a model ID. Require the target
        // set to preserve the exact model bytes and all of their texture data.
        match props::model_compatibility_issues(bridge, current, area, &existing_props) {
            Ok(missing_objects) if !missing_objects.is_empty() => {
                reason.push(format!(
                    "existing placed objects would not resolve with identical models and textures: {}",
                    missing_objects.into_iter().take(3).collect::<Vec<_>>().join(", ")
                ));
            }
            Ok(_) => {}
            Err(e) => reason.push(format!("building set or textures are unavailable: {e}")),
        }

        let used_by = labels.get(&area).cloned().unwrap_or_default();
        let name = if used_by.is_empty() {
            format!("Area {area}")
        } else {
            used_by.join(", ")
        };
        out.push(MapTheme {
            area,
            name,
            texture_set: seasonal_texture_sets
                .first()
                .copied()
                .unwrap_or(texture_set),
            model_set,
            indoor,
            compatible: reason.is_empty(),
            reason: (!reason.is_empty()).then(|| reason.join("; ")),
        });
    }
    out.sort_by(|a, b| {
        b.compatible
            .cmp(&a.compatible)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.area.cmp(&b.area))
    });
    Ok(out)
}

/// Applies an area theme only after the compatibility checks above pass.
pub fn set_theme(bridge: &Bridge, zone: usize, area: u16) -> Result<(), Error> {
    let theme = themes(bridge, zone)?
        .into_iter()
        .find(|t| t.area == area)
        .ok_or_else(|| Error::Missing(format!("area theme {area}")))?;
    if !theme.compatible {
        return Err(Error::BadPath(
            theme
                .reason
                .unwrap_or_else(|| "incompatible map theme".into()),
        ));
    }
    let member = Member {
        arc: ZONE_HEADERS,
        index: 0,
    };
    let mut headers = bridge.member(member)?;
    let at = zone * ZONE_RECORD + 2;
    if at + 2 > headers.len() {
        return Err(Error::Missing(format!("zone {zone}")));
    }
    headers[at..at + 2].copy_from_slice(&area.to_le_bytes());
    crate::catalog::write_member(bridge, member, &headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedicated_area_records_map_to_their_own_building_slots() {
        assert_eq!(building_slot_index(0), 0);
        assert_eq!(building_slot_index(1), 0);
        assert_eq!(building_slot_index(2), 0);
        assert_eq!(building_slot_index(5), 0);
        assert_eq!(building_slot_index(6), 1);
        assert_eq!(building_slot_index(209), 51);
        assert_eq!(building_slot_index(210), 0);
        assert_eq!(building_slot_index(244), 34);
        assert_eq!(building_slot_index(281), 71);
    }

    #[test]
    fn seasonal_areas_collapse_to_their_four_record_base() {
        assert_eq!(canonical_area(2), 2);
        assert_eq!(canonical_area(5), 2);
        assert_eq!(canonical_area(6), 6);
        assert_eq!(canonical_area(209), 206);
        assert_eq!(canonical_area(210), 210);
    }
}
