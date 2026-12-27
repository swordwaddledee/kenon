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
    let bytes = bridge.member(Member { arc: GROUND_TEXTURES, index: set })?;
    let mut names = HashSet::new();
    for block in crate::g3d::find_tex0(&bytes) {
        if let Some(tex) = crate::g3d::Tex0::parse(block) {
            // A name alone is not enough: make sure the texture payload and
            // a usable palette are present, just as the renderer will decode it.
            for (index, info) in tex.textures.iter().enumerate() {
                if tex.decode(index).is_some() {
                    names.insert(info.name.clone());
                }
            }
        }
    }
    Ok(names)
}

/// Texture names referenced by the current zone's ground chunk models.
fn ground_materials(bridge: &Bridge, zone: usize) -> Result<HashSet<String>, Error> {
    let mut names = HashSet::new();
    for (_, _, chunk_id) in zonemap::zone_chunks(bridge, zone)? {
        let bytes = bridge.member(Member { arc: CHUNKS, index: chunk_id })?;
        let model_at = rd32(&bytes, 4)
            .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has no model offset")))?
            as usize;
        let model_bytes = bytes
            .get(model_at..)
            .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has an invalid model offset")))?;
        let model = nsbmd::parse(model_bytes)
            .ok_or_else(|| Error::Format(format!("map chunk {chunk_id} has an invalid 3D model")))?;
        names.extend(model.materials.into_iter().filter_map(|m| m.texture));
    }
    Ok(names)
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
    let headers = bridge.member(Member { arc: ZONE_HEADERS, index: 0 })?;
    let current = rd16(&headers, zone * ZONE_RECORD + 2)
        .ok_or_else(|| Error::Missing(format!("zone {zone}")))?;
    let area_file = bridge.source().read("a/0/1/3")
        .map_err(|e| Error::Missing(format!("a/0/1/3: {e}")))?;
    let zones = world::zones(bridge)?;
    let labels = area_names(&zones);
    let required = ground_materials(bridge, zone)?;
    let existing_props = props::props(bridge, zone)?;
    let current_models: HashMap<u16, String> =
        props::prop_model_names_for_area(bridge, current)?.into_iter().collect();

    let mut candidates = BTreeSet::new();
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
        // set to expose the same ID with the same model name before swapping.
        match props::prop_model_names_for_area(bridge, area) {
            Ok(models) => {
                let target: HashMap<u16, String> = models.into_iter().collect();
                let mut missing_objects = Vec::new();
                for placed in &existing_props {
                    let old_name = current_models.get(&placed.model);
                    if old_name.is_none() || target.get(&placed.model) != old_name {
                        missing_objects.push(old_name.cloned().unwrap_or_else(|| format!("model {}", placed.model)));
                    }
                }
                missing_objects.sort();
                missing_objects.dedup();
                if !missing_objects.is_empty() {
                    reason.push(format!(
                        "existing placed objects would not resolve: {}",
                        missing_objects.into_iter().take(3).collect::<Vec<_>>().join(", ")
                    ));
                }
            }
            Err(e) => reason.push(format!("building set is unavailable: {e}")),
        }

        let current_canonical = canonical_area(current);
        if area == current_canonical && reason.is_empty() {
            // Keep the current choice selectable even if a ROM has a
            // malformed optional seasonal record that the renderer skips.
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
