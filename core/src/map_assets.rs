//! Compatible environment and model assets for the map builder.
//!
//! Black/White ground is a 3D chunk mesh plus an area-selected BTX0 texture
//! archive. A candidate environment is offered only when every material used
//! by the current map exists in all of that area's seasonal texture sets.
//! The same check is made for placed models so an environment swap cannot
//! silently make existing buildings disappear.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::bridge::{Bridge, Error, Member};
use crate::{nsbmd, props, world, zonemap};

const ZONE_HEADERS: u16 = 12;
const CHUNKS: u16 = 8;
const GROUND_TEXTURES: u16 = 14;
const AREA_RECORD: usize = 10;
const ZONE_RECORD: usize = 48;
const AREA_SEASON_END: u16 = 0xD2;

fn rd16(bytes: &[u8], at: usize) -> Option<u16> {
    bytes.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn rd32(bytes: &[u8], at: usize) -> Option<u32> {
    bytes.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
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
    bridge.cached(&key, || {
        let bytes = bridge.member(Member { arc: GROUND_TEXTURES, index: set })?;
        let mut names = HashSet::new();
        for block in crate::g3d::find_tex0(&bytes) {
            if let Some(tex) = crate::g3d::Tex0::parse(block) {
                for (index, info) in tex.textures.iter().enumerate() {
                    if tex.decode(index).is_some() {
                        names.insert(info.name.clone());
                    }
                }
            }
        }
        Ok(names)
    }).map(|names| names.as_ref().clone())
}

/// Texture names referenced by the current zone's ground chunk models.
fn ground_chunk_materials(bridge: &Bridge, chunk_id: usize) -> Result<HashSet<String>, Error> {
    let key = format!("map-asset-ground-materials/{chunk_id}");
    bridge.cached(&key, || {
        let bytes = bridge.member(Member { arc: CHUNKS, index: chunk_id })?;
        let model_at = rd32(&bytes, 4)
            .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has no model offset")))?
            as usize;
        let model_bytes = bytes
            .get(model_at..)
            .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has an invalid model offset")))?;
        let model = nsbmd::parse(model_bytes)
            .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has an invalid 3D model")))?;
        Ok(model.materials.into_iter().filter_map(|m| m.texture).collect())
    }).map(|names| names.as_ref().clone())
}

/// Texture names required by every chunk in the selected map.
fn ground_materials(bridge: &Bridge, zone: usize) -> Result<HashSet<String>, Error> {
    let mut names = HashSet::new();
    for (_, _, chunk_id) in zonemap::zone_chunks(bridge, zone)? {
        names.extend(ground_chunk_materials(bridge, chunk_id)?);
    }
    Ok(names)
}

fn seasonal_texture_sets_for_area(bridge: &Bridge, area: u16) -> Result<Vec<usize>, Error> {
    let area = canonical_area(area);
    let area_file = bridge.source().read("a/0/1/3")
        .map_err(|e| Error::Missing(format!("a/0/1/3: {e}")))?;
    let areas: Vec<u16> = if (2..AREA_SEASON_END).contains(&area) {
        (0..4).map(|season| area + season).collect()
    } else {
        vec![area]
    };
    let mut sets = Vec::new();
    for id in areas {
        let at = id as usize * AREA_RECORD;
        let rec = area_file.get(at..at + AREA_RECORD)
            .ok_or_else(|| Error::Missing(format!("area record {id}")))?;
        sets.push(rd16(rec, 2).unwrap_or(0) as usize);
    }
    Ok(sets)
}

fn seasonal_texture_sets(bridge: &Bridge, zone: usize) -> Result<Vec<usize>, Error> {
    let zones = world::zones(bridge)?;
    let area = zones.get(zone)
        .ok_or_else(|| Error::Missing(format!("zone {zone}")))?
        .area;
    seasonal_texture_sets_for_area(bridge, area)
}

fn ground_chunk_missing_for_area(
    bridge: &Bridge,
    area: u16,
    source_chunk: usize,
) -> Result<Vec<String>, Error> {
    let required = ground_chunk_materials(bridge, source_chunk)?;
    let mut missing = BTreeSet::new();
    for texture_set in seasonal_texture_sets_for_area(bridge, area)? {
        let available = texture_names(bridge, texture_set)?;
        for name in &required {
            if !available.contains(name) {
                missing.insert(name.clone());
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
    /// An existing environment which supports the current map and this chunk.
    pub environment_area: Option<u16>,
    pub compatible: bool,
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
    let area = zones.get(target_zone)
        .ok_or_else(|| Error::Missing(format!("zone {target_zone}")))?
        .area;
    ground_chunk_missing_for_area(bridge, area, source_chunk)
}

/// Every reusable full-size ground chunk in the ROM. Incompatible entries
/// are retained with their missing material names so the user can see what
/// must be solved by changing the environment.
pub fn ground_library(bridge: &Bridge, target_zone: usize) -> Result<Vec<GroundAsset>, Error> {
    let key = format!("map-asset-ground-library/{target_zone}");
    bridge.cached(&key, || ground_library_uncached(bridge, target_zone))
        .map(|assets| assets.as_ref().clone())
}

fn ground_library_uncached(bridge: &Bridge, target_zone: usize) -> Result<Vec<GroundAsset>, Error> {
    let zones = world::zones(bridge)?;
    let current_area = zones.get(target_zone)
        .ok_or_else(|| Error::Missing(format!("zone {target_zone}")))?
        .area;
    // Theme candidates have already passed the current map's own ground and
    // placed-model checks. A chunk may therefore become available by
    // selecting another complete built-in environment.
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
    let current_available = candidate_textures.iter()
        .find(|(area, _)| *area == preferred_area)
        .map(|(_, names)| names.clone())
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for source in zones.iter() {
        let Ok(chunks) = zonemap::zone_chunks(bridge, source.id) else { continue };
        for (x, z, chunk_id) in chunks {
            if !seen.insert((source.id, x, z)) {
                continue;
            }
            let Ok(bytes) = bridge.member(Member { arc: CHUNKS, index: chunk_id }) else { continue };
            let Some((_, width, height)) = zonemap::chunk_grid(&bytes) else { continue };
            if width != 32 || height != 32 || zonemap::chunk_object_span(&bytes).is_err() {
                continue;
            }
            let required = match ground_chunk_materials(bridge, chunk_id) {
                Ok(names) => names,
                Err(_) => continue,
            };
            let current_match = candidate_textures.iter()
                .find(|(area, available)| *area == preferred_area && required.is_subset(available))
                .map(|(area, _)| *area);
            let matching_area = current_match.or_else(|| {
                candidate_textures.iter()
                    .find(|(_, available)| required.is_subset(available))
                    .map(|(area, _)| *area)
            });
            let mut missing_textures: Vec<String> = required
                .difference(&current_available)
                .cloned()
                .collect();
            missing_textures.sort();
            let missing_textures = if matching_area.is_some() {
                Vec::new()
            } else {
                missing_textures
            };
            out.push(GroundAsset {
                source_zone: source.id,
                source_x: x,
                source_z: z,
                source_name: source.name.clone(),
                environment_area: matching_area,
                compatible: matching_area.is_some(),
                missing_textures,
            });
        }
    }
    out.sort_by(|a, b| a.source_name.cmp(&b.source_name)
        .then_with(|| a.source_zone.cmp(&b.source_zone))
        .then_with(|| a.source_z.cmp(&b.source_z))
        .then_with(|| a.source_x.cmp(&b.source_x)));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seasonal_areas_collapse_to_their_four_record_base() {
        assert_eq!(canonical_area(2), 2);
        assert_eq!(canonical_area(5), 2);
        assert_eq!(canonical_area(6), 6);
        assert_eq!(canonical_area(209), 206);
        assert_eq!(canonical_area(210), 210);
    }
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
    bridge.cached(&key, || themes_uncached(bridge, zone))
        .map(|themes| themes.as_ref().clone())
}

fn themes_uncached(bridge: &Bridge, zone: usize) -> Result<Vec<MapTheme>, Error> {
    let headers = bridge.member(Member { arc: ZONE_HEADERS, index: 0 })?;
    let current = rd16(&headers, zone * ZONE_RECORD + 2)
        .ok_or_else(|| Error::Missing(format!("zone {zone}")))?;
    let area_file = bridge.source().read("a/0/1/3")
        .map_err(|e| Error::Missing(format!("a/0/1/3: {e}")))?;
    let zones = world::zones(bridge)?;
    let labels = area_names(&zones);
    let required = ground_materials(bridge, zone)?;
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
        let Some(rec) = area_file.get(rec_at..rec_at + AREA_RECORD) else { continue };
        let model_set = rd16(rec, 0).unwrap_or(0);
        let texture_set = rd16(rec, 2).unwrap_or(0);
        let indoor = rec[6] != 0;
        let seasons: Vec<u16> = if area >= 2 && area < AREA_SEASON_END {
            (0..4).map(|s| area + s).collect()
        } else {
            vec![area]
        };

        let mut missing = BTreeSet::new();
        let mut reason = Vec::new();
        let mut seasonal_texture_sets = Vec::new();
        for season_area in seasons {
            let at = season_area as usize * AREA_RECORD;
            let Some(season_rec) = area_file.get(at..at + AREA_RECORD) else {
                reason.push(format!("seasonal area record {season_area} is missing"));
                continue;
            };
            let tex_set = rd16(season_rec, 2).unwrap_or(0);
            seasonal_texture_sets.push(tex_set);
            match texture_names(bridge, tex_set as usize) {
                Ok(found) => {
                    for name in &required {
                        if !found.contains(name) {
                            missing.insert(name.clone());
                        }
                    }
                }
                Err(e) => reason.push(format!("ground texture set {tex_set} cannot be read: {e}")),
            }
        }
        if !missing.is_empty() {
            let names: Vec<_> = missing.iter().take(4).cloned().collect();
            let more = missing.len().saturating_sub(names.len());
            reason.push(format!(
                "missing ground textures: {}{}",
                names.join(", "),
                if more > 0 { format!(" and {more} more") } else { String::new() }
            ));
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
            texture_set: seasonal_texture_sets.first().copied().unwrap_or(texture_set),
            model_set,
            indoor,
            compatible: reason.is_empty(),
            reason: (!reason.is_empty()).then(|| reason.join("; ")),
        });
    }
    out.sort_by(|a, b| {
        b.compatible.cmp(&a.compatible)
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
        return Err(Error::BadPath(theme.reason.unwrap_or_else(|| "incompatible map theme".into())));
    }
    let member = Member { arc: ZONE_HEADERS, index: 0 };
    let mut headers = bridge.member(member)?;
    let at = zone * ZONE_RECORD + 2;
    if at + 2 > headers.len() {
        return Err(Error::Missing(format!("zone {zone}")));
    }
    headers[at..at + 2].copy_from_slice(&area.to_le_bytes());
    crate::catalog::write_member(bridge, member, &headers)
}
