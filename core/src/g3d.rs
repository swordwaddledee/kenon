//! 3D resources: the BMD0 (models) and BTX0 (textures) containers and the
//! TEX0 texture block they carry. The overworld (map ground, buildings,
//! trees, characters) is 3D, and its look is these textures.
//!
//! Layouts follow eidos `engine/g3d/nsbmd.c` and `texture.c` (which follow
//! aletheia's docs/ASSETS.md):
//!
//! ```text
//! container   magic, u16 BOM, u16 version, u32 size, u16 header size,
//!             u16 block count, then a u32 offset per block
//! dictionary  u8 revision (0), u8 count, u16 size, u16 8, u16 8+(n+1)*4,
//!             (n+1) 4-byte nodes, u16 entry size, u16 names offset,
//!             n records, n 16-byte names
//! TEX0        0x3C-byte header (texel data offset at 0x14, palette data
//!             offset at 0x24), then the texture dictionary (8-byte
//!             records: u16 offset in 8-byte units, u16 upper TEXIMAGE
//!             parameters), then the palette dictionary (4-byte records:
//!             u16 offset in 8-byte units)
//! ```
//!
//! A texture's palette is the one named `<texture>_pl` when the set has
//! it, else the palette whose colours cover every index the texture uses.

use std::collections::BTreeMap;

use crate::image::Rgba;

/// The GX texture formats (TEXIMAGE_PARAM bits 26-28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Format {
    None,
    A3i5,
    Pal4,
    Pal16,
    Pal256,
    Compressed,
    A5i3,
    Direct,
}

impl Format {
    fn from_code(c: u16) -> Self {
        match c & 7 {
            1 => Format::A3i5,
            2 => Format::Pal4,
            3 => Format::Pal16,
            4 => Format::Pal256,
            5 => Format::Compressed,
            6 => Format::A5i3,
            7 => Format::Direct,
            _ => Format::None,
        }
    }

    /// Bytes of texel data for a texture of this size.
    pub fn bytes(self, w: usize, h: usize) -> usize {
        match self {
            Format::Pal4 => w * h / 4,
            Format::Pal16 => w * h / 2,
            Format::A3i5 | Format::Pal256 | Format::A5i3 => w * h,
            Format::Direct => w * h * 2,
            Format::Compressed => w * h / 16 * 6,
            Format::None => 0,
        }
    }

    /// Colours the format's indices can reach.
    pub fn colors(self) -> usize {
        match self {
            Format::A3i5 => 32,
            Format::Pal4 => 4,
            Format::Pal16 => 16,
            Format::A5i3 => 8,
            _ => 256,
        }
    }
}

fn rd16(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|x| u16::from_le_bytes([x[0], x[1]]))
}

fn rd32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|x| u32::from_le_bytes(x.try_into().unwrap()))
}

/// The block with `magic` inside a BMD0 or BTX0 container.
pub fn container_block<'a>(data: &'a [u8], magic: &[u8; 4]) -> Option<&'a [u8]> {
    let count = rd16(data, 0x0E)? as usize;
    (0..count).find_map(|i| {
        let off = rd32(data, 0x10 + i * 4)? as usize;
        let block = data.get(off..)?;
        (block.get(..4)? == magic).then(|| {
            let size = rd32(block, 4).unwrap_or(0) as usize;
            &block[..if size == 0 {
                block.len()
            } else {
                size.min(block.len())
            }]
        })
    })
}

/// Every TEX0 block in a member: in a BTX0 or BMD0 container at its start,
/// or in containers embedded further in (map chunks wrap a BMD0).
pub fn find_tex0(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 16 <= data.len() {
        let magic = &data[at..at + 4];
        if (magic == b"BTX0" || magic == b"BMD0") && rd16(data, at + 4) == Some(0xFEFF) {
            if let Some(b) = container_block(&data[at..], b"TEX0") {
                out.push(b);
            }
            let size = rd32(data, at + 8).unwrap_or(0) as usize;
            at += size.max(16);
            continue;
        }
        at += 4;
    }
    out
}

struct Dict<'a> {
    count: usize,
    entry: usize,
    records: &'a [u8],
    names: &'a [u8],
    size: usize,
}

fn dict(b: &[u8], off: usize) -> Option<Dict<'_>> {
    let count = *b.get(off + 1)? as usize;
    let size = rd16(b, off + 2)? as usize;
    let minimum = 8usize.checked_add((count + 1).checked_mul(4)?)?;
    if size < minimum
        || b[off] != 0
        || rd16(b, off + 4)? != 8
        || rd16(b, off + 6)? as usize != minimum
    {
        return None;
    }
    let names = (off + size).checked_sub(count * 16)?;
    let sub = off + 8 + (count + 1) * 4;
    let names_end = names.checked_add(count * 16)?;
    let names_bytes = b.get(names..names_end)?;
    let (entry, records) = if count == 0 {
        (0, b.get(names..names)?)
    } else {
        let record_start = sub.checked_add(4)?;
        if record_start > names {
            return None;
        }
        let entry = rd16(b, sub)? as usize;
        let end = record_start.checked_add(count.checked_mul(entry)?)?;
        if end > names {
            return None;
        }
        (entry, b.get(record_start..end)?)
    };
    Some(Dict {
        count,
        entry,
        records,
        names: names_bytes,
        size,
    })
}

impl Dict<'_> {
    fn name(&self, i: usize) -> String {
        let raw = &self.names[i * 16..i * 16 + 16];
        let end = raw.iter().position(|&c| c == 0).unwrap_or(16);
        String::from_utf8_lossy(&raw[..end]).into_owned()
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextureInfo {
    pub name: String,
    pub width: usize,
    pub height: usize,
    pub format: Format,
    /// Colour 0 is transparent.
    pub color0: bool,
    #[serde(skip)]
    offset: usize,
    #[serde(skip)]
    record: [u8; 8],
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaletteInfo {
    pub name: String,
    #[serde(skip)]
    offset: usize,
    #[serde(skip)]
    record: [u8; 4],
}

/// A parsed TEX0 block.
pub struct Tex0<'a> {
    pub textures: Vec<TextureInfo>,
    pub palettes: Vec<PaletteInfo>,
    texel: &'a [u8],
    pal: &'a [u8],
}

impl<'a> Tex0<'a> {
    pub fn parse(block: &'a [u8]) -> Option<Self> {
        if block.get(..4)? != b"TEX0" {
            return None;
        }
        let tex_off = rd32(block, 0x14)? as usize;
        let pal_off = rd32(block, 0x24)? as usize;
        if tex_off > pal_off || pal_off > block.len() {
            return None;
        }
        let td = dict(block, 0x3C)?;
        let pd = dict(block, 0x3C + td.size)?;
        if (td.count > 0 && td.entry != 8) || (pd.count > 0 && pd.entry != 4) {
            return None;
        }
        let data_start = 0x3Cusize.checked_add(td.size)?.checked_add(pd.size)?;
        if tex_off < data_start {
            return None;
        }
        let textures = (0..td.count)
            .map(|i| {
                let r: [u8; 8] = td.records[i * 8..i * 8 + 8].try_into().ok()?;
                let params = u16::from_le_bytes([r[2], r[3]]);
                Some(TextureInfo {
                    name: td.name(i),
                    offset: u16::from_le_bytes([r[0], r[1]]) as usize * 8,
                    width: 8 << ((params >> 4) & 7),
                    height: 8 << ((params >> 7) & 7),
                    format: Format::from_code(params >> 10),
                    color0: (params >> 13) & 1 != 0,
                    record: r,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let palettes = (0..pd.count)
            .map(|i| {
                let r: [u8; 4] = pd.records[i * 4..i * 4 + 4].try_into().ok()?;
                Some(PaletteInfo {
                    name: pd.name(i),
                    offset: u16::from_le_bytes([r[0], r[1]]) as usize * 8,
                    record: r,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Tex0 {
            textures,
            palettes,
            texel: &block[tex_off..pal_off],
            pal: &block[pal_off..],
        })
    }

    /// Texture `i` as RGBA, with its palette resolved (see the module
    /// note). `None` when it does not decode.
    pub fn decode(&self, i: usize) -> Option<Rgba> {
        self.decode_with_palette(i, None)
    }

    /// Decode a texture using an explicit material palette pair when supplied.
    pub fn decode_with_palette(&self, i: usize, palette_name: Option<&str>) -> Option<Rgba> {
        let t = self.textures.get(i)?;
        let bytes = t.format.bytes(t.width, t.height);
        let texel = self.texel.get(t.offset..t.offset + bytes)?;
        if t.format == Format::Direct {
            return decode(t, texel, &[]);
        }
        let need = t.format.colors() * 2;
        if let Some(name) = palette_name {
            let palette = self.palettes.iter().find(|p| p.name == name)?;
            let palette_bytes = palette_extent(self, palette, need)?;
            let image = decode(t, texel, palette_bytes)?;
            return (invalid_palette_pixels(&image) == 0).then_some(image);
        }
        let wanted = format!("{}_pl", t.name);
        if let Some(palette) = self.palettes.iter().find(|p| p.name == wanted) {
            return decode(t, texel, palette_extent(self, palette, need)?);
        }
        // The game tries each unnamed palette candidate, preferring the
        // one with the fewest out-of-range pixels and then the closest fit.
        let mut best: Option<(usize, usize, Rgba)> = None;
        for palette in &self.palettes {
            let Some(bytes) = palette_extent(self, palette, need) else {
                continue;
            };
            let Some(image) = decode(t, texel, bytes) else {
                continue;
            };
            let invalid = invalid_palette_pixels(&image);
            let fit = t.format.colors().abs_diff(bytes.len() / 2);
            if best.as_ref().is_none_or(|(old_invalid, old_fit, _)| {
                invalid < *old_invalid || (invalid == *old_invalid && fit < *old_fit)
            }) {
                best = Some((invalid, fit, image));
            }
        }
        best.map(|(_, _, image)| image)
    }
}

/// Strictly locate the one TEX0 block in a Black/White BTX0 texture bank.
fn btx0_tex0(data: &[u8]) -> Result<&[u8], String> {
    if data.get(..4) != Some(b"BTX0") {
        return Err("texture member is not a BTX0 container".into());
    }
    if rd16(data, 4) != Some(0xFEFF) {
        return Err("unsupported BTX0 byte order".into());
    }
    let file_size = rd32(data, 8).ok_or("BTX0 header is truncated")? as usize;
    if file_size > data.len()
        || file_size < 20
        || rd16(data, 0x0C) != Some(0x10)
        || rd16(data, 0x0E) != Some(1)
    {
        return Err("BTX0 must contain one complete TEX0 block".into());
    }
    let offset = rd32(data, 0x10).ok_or("BTX0 block table is truncated")? as usize;
    if offset < 20 || offset >= file_size {
        return Err("BTX0 TEX0 offset is outside the block area".into());
    }
    let block = data
        .get(offset..file_size)
        .ok_or("BTX0 TEX0 offset is invalid")?;
    if block.get(..4) != Some(b"TEX0") {
        return Err("BTX0 does not point to a TEX0 block".into());
    }
    let declared_size = rd32(block, 4).ok_or("TEX0 size is missing")? as usize;
    let size = if declared_size == 0 {
        block.len()
    } else {
        declared_size
    };
    if size < 0x3C || size > block.len() {
        return Err("TEX0 block is truncated".into());
    }
    Ok(&block[..size])
}

fn align_eight(data: &mut Vec<u8>) {
    while data.len() & 7 != 0 {
        data.push(0);
    }
}

fn texture_bytes<'a>(tex: &'a Tex0<'a>, info: &TextureInfo) -> Option<&'a [u8]> {
    let size = info.format.bytes(info.width, info.height);
    if size == 0 {
        return None;
    }
    tex.texel.get(info.offset..info.offset.checked_add(size)?)
}

fn palette_extent<'a>(
    tex: &'a Tex0<'a>,
    palette: &'a PaletteInfo,
    need: usize,
) -> Option<&'a [u8]> {
    let start = palette.offset;
    let end = start.checked_add(need)?.min(tex.pal.len());
    (start < tex.pal.len()).then(|| &tex.pal[start..end])
}

fn invalid_palette_pixels(image: &Rgba) -> usize {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] == 255 && pixel[1] == 0 && pixel[2] == 255 && pixel[3] == 255)
        .count()
}

/// Resolve a usable palette exactly as the game's asset decoder does.
/// Partial palette data is zero-padded after confirming all texel indices
/// used by this texture resolve; the missing entries are never referenced.
fn palette_for_texture<'a>(
    tex: &'a Tex0<'a>,
    info: &TextureInfo,
    texel: &[u8],
) -> Option<(&'a PaletteInfo, Vec<u8>)> {
    let wanted = format!("{}_pl", info.name);
    let need = info.format.colors().checked_mul(2)?;
    let pad = |bytes: &[u8]| {
        let mut copy = bytes.to_vec();
        copy.resize(need, 0);
        copy
    };
    if let Some(palette) = tex.palettes.iter().find(|p| p.name == wanted) {
        let available = palette_extent(tex, palette, need)?;
        let image = decode(info, texel, available)?;
        if invalid_palette_pixels(&image) != 0 {
            return None;
        }
        return Some((palette, pad(available)));
    }

    // Eidos tests all candidates: most valid pixels wins, then palette
    // length closest to the format's full index range. First ROM entry wins ties.
    let mut best: Option<(&PaletteInfo, Vec<u8>, usize, usize)> = None;
    for palette in &tex.palettes {
        let Some(available) = palette_extent(tex, palette, need) else {
            continue;
        };
        let Some(image) = decode(info, texel, available) else {
            continue;
        };
        let invalid = invalid_palette_pixels(&image);
        let fit = info.format.colors().abs_diff(available.len() / 2);
        if best.as_ref().is_none_or(|(_, _, old_invalid, old_fit)| {
            invalid < *old_invalid || (invalid == *old_invalid && fit < *old_fit)
        }) {
            best = Some((palette, pad(available), invalid, fit));
        }
    }
    best.filter(|(_, _, invalid, _)| *invalid == 0)
        .map(|(palette, bytes, _, _)| (palette, bytes))
}

fn palette_for_named_texture<'a>(
    tex: &'a Tex0<'a>,
    info: &TextureInfo,
    texel: &[u8],
    palette_name: &str,
) -> Option<(&'a PaletteInfo, Vec<u8>)> {
    let palette = tex.palettes.iter().find(|p| p.name == palette_name)?;
    let need = info.format.colors().checked_mul(2)?;
    let available = palette_extent(tex, palette, need)?;
    let image = decode(info, texel, available)?;
    if invalid_palette_pixels(&image) != 0 {
        return None;
    }
    let mut bytes = available.to_vec();
    bytes.resize(need, 0);
    Some((palette, bytes))
}

/// Validate material palette-pair names against their exact source textures.
pub fn validate_btx0_dependencies(
    source: &[u8],
    required_textures: &[String],
    palette_pairs: &[(String, String)],
) -> Result<(), String> {
    if required_textures.is_empty() {
        return Ok(());
    }
    let block = btx0_tex0(source)?;
    let tex = Tex0::parse(block).ok_or("source TEX0 dictionaries or offsets are invalid")?;
    let mut pairs_by_texture = std::collections::HashMap::<&str, Vec<&str>>::new();
    for (texture, palette) in palette_pairs {
        pairs_by_texture.entry(texture).or_default().push(palette);
    }
    for name in required_textures {
        let index = tex
            .textures
            .iter()
            .position(|info| info.name == *name)
            .ok_or_else(|| {
                format!("source texture bank does not contain required texture {name}")
            })?;
        let info = &tex.textures[index];
        if info.format == Format::Compressed {
            return Err(format!(
                "{name}: 4x4-compressed textures cannot yet be imported safely"
            ));
        }
        if info.format == Format::None {
            return Err(format!("{name}: unsupported texture format"));
        }
        let texel = texture_bytes(&tex, info)
            .ok_or_else(|| format!("{name}: source texel data is truncated"))?;
        if info.format == Format::Direct {
            continue;
        }
        if let Some(palettes) = pairs_by_texture.get(name.as_str()) {
            for palette in palettes {
                palette_for_named_texture(&tex, info, texel, palette)
                    .ok_or_else(|| format!("{name}: required material palette {palette} is missing, truncated, or has invalid colour indices"))?;
            }
        } else {
            palette_for_texture(&tex, info, texel).ok_or_else(|| {
                format!(
                    "{name}: source palette is missing, truncated, or has invalid colour indices"
                )
            })?;
        }
    }
    Ok(())
}

/// Check the source-side dependencies before advertising a model as importable.
pub fn validate_btx0_textures(source: &[u8], required: &[String]) -> Result<(), String> {
    validate_btx0_dependencies(source, required, &[])
}

fn palette_data_matches(data: &[u8], offset: usize, expected: &[u8]) -> bool {
    if offset > data.len() {
        return false;
    }
    let end = offset.saturating_add(expected.len()).min(data.len());
    let available = &data[offset..end];
    let mut padded = vec![0u8; expected.len()];
    padded[..available.len()].copy_from_slice(available);
    padded == expected
}

fn texture_images_equal(a: &Rgba, b: &Rgba, width: usize, height: usize) -> bool {
    (0..height).all(|y| (0..width).all(|x| a.get(x, y) == b.get(x, y)))
}

struct TextureRecord {
    name: String,
    bytes: [u8; 8],
}

struct PaletteRecord {
    name: String,
    bytes: [u8; 4],
}

struct PatriciaNode {
    name: [u8; 16],
    ref_bit: i16,
    left: usize,
    right: usize,
    entry: usize,
}

fn name_bit(name: &[u8; 16], bit: usize) -> bool {
    (name[bit / 8] >> (bit & 7)) & 1 != 0
}

fn patricia_find_parent(nodes: &[PatriciaNode], name: &[u8; 16], min_bit: i16) -> (usize, usize) {
    let mut parent = 0usize;
    let mut child = nodes[0].left;
    while nodes[parent].ref_bit > nodes[child].ref_bit && nodes[child].ref_bit > min_bit {
        parent = child;
        child = if name_bit(name, nodes[parent].ref_bit as usize) {
            nodes[parent].right
        } else {
            nodes[parent].left
        };
    }
    (child, parent)
}

fn patricia_nodes(names: &[String]) -> Result<Vec<u8>, String> {
    if names.len() > 255 {
        return Err("a G3D resource dictionary cannot exceed 255 entries".into());
    }
    let mut nodes = vec![PatriciaNode {
        // Match Nitro's Patricia generator: root is a self-linked sentinel
        // with entry index 0; traversal never treats it as a named resource.
        name: [0; 16],
        ref_bit: 127,
        left: 0,
        right: 0,
        entry: 0,
    }];
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(names[i].len()));
    for entry in order {
        let raw = names[entry].as_bytes();
        if raw.is_empty() || raw.len() > 16 || !raw.is_ascii() {
            return Err(format!(
                "resource name {:?} is not valid G3D ASCII",
                names[entry]
            ));
        }
        if names[..entry].iter().any(|name| name == &names[entry]) {
            return Err(format!("duplicate G3D resource name {:?}", names[entry]));
        }
        let mut name = [0u8; 16];
        name[..raw.len()].copy_from_slice(raw);
        let (leaf, _) = patricia_find_parent(&nodes, &name, -1);
        let mut bit = 127i16;
        while bit >= 0 && name_bit(&nodes[leaf].name, bit as usize) == name_bit(&name, bit as usize)
        {
            bit -= 1;
        }
        if bit < 0 {
            return Err(format!("duplicate G3D resource name {:?}", names[entry]));
        }
        let (leaf, parent) = patricia_find_parent(&nodes, &name, bit);
        let index = nodes.len();
        let set = name_bit(&name, bit as usize);
        nodes.push(PatriciaNode {
            name,
            ref_bit: bit,
            left: if set { leaf } else { index },
            right: if set { index } else { leaf },
            entry,
        });
        if name_bit(&name, nodes[parent].ref_bit as usize) {
            nodes[parent].right = index;
        } else {
            nodes[parent].left = index;
        }
    }
    let mut out = Vec::with_capacity(nodes.len() * 4);
    for node in nodes {
        out.extend_from_slice(&[
            node.ref_bit as u8,
            u8::try_from(node.left).map_err(|_| "G3D Patricia child index exceeds 255")?,
            u8::try_from(node.right).map_err(|_| "G3D Patricia child index exceeds 255")?,
            u8::try_from(node.entry).map_err(|_| "G3D Patricia entry index exceeds 255")?,
        ]);
    }
    Ok(out)
}

fn build_dict(records: &[Vec<u8>], names: &[String], entry_size: usize) -> Result<Vec<u8>, String> {
    if records.len() != names.len()
        || records.len() > 255
        || records.iter().any(|record| record.len() != entry_size)
    {
        return Err("G3D resource dictionary has inconsistent records".into());
    }
    let nodes = patricia_nodes(names)?;
    let names_offset = 4usize
        .checked_add(
            records
                .len()
                .checked_mul(entry_size)
                .ok_or("G3D dictionary size overflow")?,
        )
        .ok_or("G3D dictionary size overflow")?;
    let size = 8usize
        .checked_add(nodes.len())
        .and_then(|v| v.checked_add(names_offset))
        .and_then(|v| v.checked_add(records.len() * 16))
        .ok_or("G3D dictionary size overflow")?;
    if size > u16::MAX as usize || names_offset > u16::MAX as usize {
        return Err("G3D resource dictionary exceeds its 16-bit size fields".into());
    }
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&[0, records.len() as u8]);
    out.extend_from_slice(&(size as u16).to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&(8u16 + (records.len() as u16 + 1) * 4).to_le_bytes());
    out.extend_from_slice(&nodes);
    out.extend_from_slice(&(entry_size as u16).to_le_bytes());
    out.extend_from_slice(&(names_offset as u16).to_le_bytes());
    for record in records {
        out.extend_from_slice(record);
    }
    for name in names {
        let mut raw = [0u8; 16];
        raw[..name.len()].copy_from_slice(name.as_bytes());
        out.extend_from_slice(&raw);
    }
    Ok(out)
}

/// Copy missing named resources into the destination BW texture bank.
/// Existing resources are never overwritten; collisions are reported.
pub fn merge_btx0(
    destination: &[u8],
    source: &[u8],
    required: &[String],
) -> Result<Option<Vec<u8>>, String> {
    merge_btx0_with_palettes(destination, source, required, &[])
}

/// Merge named textures and the model materials' exact named palette pairs.
/// Exact palette resources are copied under their original names because the
/// game's BMD0 material records bind palette names independently of textures.
pub fn merge_btx0_with_palettes(
    destination: &[u8],
    source: &[u8],
    required: &[String],
    palette_pairs: &[(String, String)],
) -> Result<Option<Vec<u8>>, String> {
    validate_btx0_dependencies(source, required, palette_pairs)?;
    let mut required_names = required.to_vec();
    required_names.sort();
    required_names.dedup();
    if required_names.is_empty() {
        return Ok(None);
    }
    let destination_block = btx0_tex0(destination)?;
    let source_block = btx0_tex0(source)?;
    let destination_tex = Tex0::parse(destination_block)
        .ok_or("destination TEX0 dictionaries or offsets are invalid")?;
    let source_tex =
        Tex0::parse(source_block).ok_or("source TEX0 dictionaries or offsets are invalid")?;

    let mut texture_records: Vec<TextureRecord> = destination_tex
        .textures
        .iter()
        .map(|info| TextureRecord {
            name: info.name.clone(),
            bytes: info.record,
        })
        .collect();
    let mut palette_records: Vec<PaletteRecord> = destination_tex
        .palettes
        .iter()
        .map(|info| PaletteRecord {
            name: info.name.clone(),
            bytes: info.record,
        })
        .collect();
    let mut texel_data = destination_tex.texel.to_vec();
    let mut palette_data = destination_tex.pal.to_vec();
    let mut changed = false;

    for name in required_names {
        let source_index = source_tex
            .textures
            .iter()
            .position(|info| info.name == name)
            .ok_or_else(|| {
                format!("source texture bank does not contain required texture {name}")
            })?;
        let source_info = &source_tex.textures[source_index];
        if source_info.format == Format::Compressed {
            return Err(format!(
                "{name}: 4x4-compressed textures cannot yet be imported safely"
            ));
        }
        if source_info.format == Format::None {
            return Err(format!("{name}: unsupported texture format"));
        }
        let source_pixels = texture_bytes(&source_tex, source_info)
            .ok_or_else(|| format!("{name}: source texel data is truncated"))?;

        if let Some(destination_index) = destination_tex
            .textures
            .iter()
            .position(|info| info.name == name)
        {
            let existing_info = &destination_tex.textures[destination_index];
            let existing_pixels = texture_bytes(&destination_tex, existing_info)
                .ok_or_else(|| format!("{name}: destination texel data is truncated"))?;
            let same_record = source_info.width == existing_info.width
                && source_info.height == existing_info.height
                && source_info.format == existing_info.format
                && source_info.color0 == existing_info.color0
                && source_info.record[2..] == existing_info.record[2..]
                && source_pixels == existing_pixels;
            let has_explicit_palette = palette_pairs.iter().any(|(texture, _)| texture == &name);
            let pixels_match = if has_explicit_palette {
                true // The paired palette is checked and merged independently below.
            } else {
                let source_image = source_tex
                    .decode(source_index)
                    .ok_or_else(|| format!("{name}: source texture cannot be decoded"))?;
                let target_image = destination_tex
                    .decode(destination_index)
                    .ok_or_else(|| format!("{name}: destination texture cannot be decoded"))?;
                texture_images_equal(
                    &source_image,
                    &target_image,
                    source_info.width,
                    source_info.height,
                )
            };
            if !same_record || !pixels_match {
                return Err(format!(
                    "texture name conflict for {name}: destination data differs"
                ));
            }
            continue;
        }

        if source_info.format != Format::Direct
            && !palette_pairs.iter().any(|(texture, _)| texture == &name)
        {
            let (source_palette, mut palette_bytes) =
                palette_for_texture(&source_tex, source_info, source_pixels).ok_or_else(|| {
                    format!(
                        "{name}: source palette is missing or cannot resolve the texture's indices"
                    )
                })?;
            let alias_name = format!("{}_pl", name);
            // Another material may explicitly name this same canonical
            // fallback palette while using a larger indexed texture format.
            // Reserve enough bytes for every such material before copying it.
            let mut required_palette_bytes = palette_bytes.len();
            for (other_texture, other_palette) in palette_pairs {
                if other_palette != &alias_name {
                    continue;
                }
                if let Some(other_info) = source_tex
                    .textures
                    .iter()
                    .find(|info| info.name == *other_texture)
                {
                    if other_info.format != Format::Direct {
                        let bytes = other_info
                            .format
                            .colors()
                            .checked_mul(2)
                            .ok_or("material palette size overflows")?;
                        required_palette_bytes = required_palette_bytes.max(bytes);
                    }
                }
            }
            if required_palette_bytes > palette_bytes.len() {
                let available =
                    palette_extent(&source_tex, source_palette, required_palette_bytes)
                        .ok_or_else(|| {
                            format!("{name}: shared material palette is truncated")
                        })?;
                palette_bytes = available.to_vec();
                palette_bytes.resize(required_palette_bytes, 0);
            }
            if let Some(existing) = destination_tex
                .palettes
                .iter()
                .find(|p| p.name == alias_name)
            {
                let offset = existing.offset;
                if existing.record[2..] != source_palette.record[2..]
                    || !palette_data_matches(&palette_data, offset, &palette_bytes)
                {
                    return Err(format!("palette name conflict for {alias_name}: destination colours or flags differ"));
                }
            } else {
                align_eight(&mut palette_data);
                let offset = u16::try_from(palette_data.len() / 8)
                    .map_err(|_| "destination palette data exceeds the G3D offset range")?;
                let mut record = source_palette.record;
                record[..2].copy_from_slice(&offset.to_le_bytes());
                palette_data.extend_from_slice(&palette_bytes);
                align_eight(&mut palette_data);
                palette_records.push(PaletteRecord {
                    name: alias_name,
                    bytes: record,
                });
            }
        }

        align_eight(&mut texel_data);
        let offset = u16::try_from(texel_data.len() / 8)
            .map_err(|_| "destination texture data exceeds the G3D offset range")?;
        let mut record = source_info.record;
        record[..2].copy_from_slice(&offset.to_le_bytes());
        texel_data.extend_from_slice(source_pixels);
        align_eight(&mut texel_data);
        texture_records.push(TextureRecord {
            name,
            bytes: record,
        });
        changed = true;
    }

    // One TEX0 palette can be shared by materials with different indexed
    // formats. Stage the largest required extent per palette name so a
    // smaller-format material encountered first cannot create a truncated
    // palette that makes a later larger-format material fail.
    let mut exact_pairs = palette_pairs.to_vec();
    exact_pairs.sort();
    exact_pairs.dedup();
    let mut palette_requirements = BTreeMap::<String, usize>::new();
    for (texture_name, palette_name) in exact_pairs {
        let source_index = source_tex
            .textures
            .iter()
            .position(|info| info.name == texture_name)
            .ok_or_else(|| {
                format!("source texture bank does not contain required texture {texture_name}")
            })?;
        let source_info = &source_tex.textures[source_index];
        if source_info.format == Format::Direct {
            continue;
        }
        let required_bytes = source_info
            .format
            .colors()
            .checked_mul(2)
            .ok_or("material palette size overflows")?;
        palette_requirements
            .entry(palette_name)
            .and_modify(|size| *size = (*size).max(required_bytes))
            .or_insert(required_bytes);
    }

    for (palette_name, required_bytes) in palette_requirements {
        let source_palette = source_tex
            .palettes
            .iter()
            .find(|palette| palette.name == palette_name)
            .ok_or_else(|| format!("material palette {palette_name} is missing"))?;
        let available = palette_extent(&source_tex, source_palette, required_bytes)
            .ok_or_else(|| format!("material palette {palette_name} is truncated"))?;
        let mut palette_bytes = available.to_vec();
        palette_bytes.resize(required_bytes, 0);

        if let Some(existing) = palette_records
            .iter()
            .find(|record| record.name == palette_name)
        {
            let offset = u16::from_le_bytes([existing.bytes[0], existing.bytes[1]]) as usize * 8;
            if existing.bytes[2..] != source_palette.record[2..]
                || !palette_data_matches(&palette_data, offset, &palette_bytes)
            {
                return Err(format!(
                    "palette name conflict for {palette_name}: destination colours or flags differ"
                ));
            }
        } else {
            align_eight(&mut palette_data);
            let offset = u16::try_from(palette_data.len() / 8)
                .map_err(|_| "destination palette data exceeds the G3D offset range")?;
            let mut record = source_palette.record;
            record[..2].copy_from_slice(&offset.to_le_bytes());
            palette_data.extend_from_slice(&palette_bytes);
            align_eight(&mut palette_data);
            palette_records.push(PaletteRecord {
                name: palette_name,
                bytes: record,
            });
            changed = true;
        }
    }

    if !changed {
        return Ok(None);
    }
    let texture_names: Vec<String> = texture_records.iter().map(|r| r.name.clone()).collect();
    let texture_data: Vec<Vec<u8>> = texture_records.iter().map(|r| r.bytes.to_vec()).collect();
    let palette_names: Vec<String> = palette_records.iter().map(|r| r.name.clone()).collect();
    let palette_data_records: Vec<Vec<u8>> =
        palette_records.iter().map(|r| r.bytes.to_vec()).collect();
    let texture_dict = build_dict(&texture_data, &texture_names, 8)?;
    let palette_dict = build_dict(&palette_data_records, &palette_names, 4)?;
    let texel_offset = 0x3Cusize
        .checked_add(texture_dict.len())
        .and_then(|v| v.checked_add(palette_dict.len()))
        .ok_or("TEX0 offset overflow")?;
    let palette_offset = texel_offset
        .checked_add(texel_data.len())
        .ok_or("TEX0 size overflow")?;
    let block_size = palette_offset
        .checked_add(palette_data.len())
        .ok_or("TEX0 size overflow")?;
    if block_size > u32::MAX as usize {
        return Err("merged TEX0 exceeds its 32-bit size field".into());
    }
    let mut block = Vec::with_capacity(block_size);
    block.extend_from_slice(b"TEX0");
    block.extend_from_slice(&(block_size as u32).to_le_bytes());
    block.extend_from_slice(&destination_block[8..0x3C]);
    block[0x14..0x18].copy_from_slice(&(texel_offset as u32).to_le_bytes());
    block[0x24..0x28].copy_from_slice(&(palette_offset as u32).to_le_bytes());
    block.extend_from_slice(&texture_dict);
    block.extend_from_slice(&palette_dict);
    block.extend_from_slice(&texel_data);
    block.extend_from_slice(&palette_data);

    let file_size = 20usize
        .checked_add(block.len())
        .ok_or("BTX0 size overflow")?;
    if file_size > u32::MAX as usize {
        return Err("merged BTX0 exceeds its 32-bit size field".into());
    }
    let mut output = Vec::with_capacity(file_size);
    output.extend_from_slice(b"BTX0");
    output.extend_from_slice(&0xFEFFu16.to_le_bytes());
    let version = rd16(destination, 6).unwrap_or(1);
    output.extend_from_slice(&version.to_le_bytes());
    output.extend_from_slice(&(file_size as u32).to_le_bytes());
    output.extend_from_slice(&0x10u16.to_le_bytes());
    output.extend_from_slice(&1u16.to_le_bytes());
    output.extend_from_slice(&20u32.to_le_bytes());
    output.extend_from_slice(&block);
    Ok(Some(output))
}

fn color(pal: &[u8], i: usize) -> [u8; 3] {
    match pal.get(i * 2..i * 2 + 2) {
        Some(c) => {
            let [r, g, b, _] = crate::nclr::bgr555_to_rgba(u16::from_le_bytes([c[0], c[1]]));
            [r, g, b]
        }
        None => [255, 0, 255],
    }
}

/// Decodes texel data with a palette (eidos `g3d_texture_decode`).
fn decode(t: &TextureInfo, texel: &[u8], pal: &[u8]) -> Option<Rgba> {
    let (w, h) = (t.width, t.height);
    let mut img = Rgba::new(w, h);
    let put = |img: &mut Rgba, i: usize, c: [u8; 3], a: u8| {
        img.pixels[i * 4..i * 4 + 4].copy_from_slice(&[c[0], c[1], c[2], a]);
    };
    match t.format {
        Format::Direct => {
            for i in 0..w * h {
                let v = u16::from_le_bytes([texel[i * 2], texel[i * 2 + 1]]);
                let [r, g, b, _] = crate::nclr::bgr555_to_rgba(v & 0x7FFF);
                put(
                    &mut img,
                    i,
                    [r, g, b],
                    if v & 0x8000 != 0 { 255 } else { 0 },
                );
            }
        }
        Format::A3i5 | Format::A5i3 => {
            for (i, &b) in texel.iter().enumerate().take(w * h) {
                let (idx, a) = if t.format == Format::A3i5 {
                    ((b & 0x1F) as usize, (b >> 5) as u32 * 255 / 7)
                } else {
                    ((b & 7) as usize, (b >> 3) as u32 * 255 / 31)
                };
                put(&mut img, i, color(pal, idx), a as u8);
            }
        }
        Format::Pal4 | Format::Pal16 | Format::Pal256 => {
            let bits = match t.format {
                Format::Pal4 => 2,
                Format::Pal16 => 4,
                _ => 8,
            };
            let per = 8 / bits;
            for i in 0..w * h {
                let idx = ((texel[i / per] >> ((i % per) * bits)) as usize) & ((1 << bits) - 1);
                let a = if t.color0 && idx == 0 { 0 } else { 255 };
                put(&mut img, i, color(pal, idx), a);
            }
        }
        Format::Compressed => {
            // 4x4 blocks: a u32 of 2-bit selectors, then per block a u16
            // palette address and mode (eidos decode_comp; unused in this
            // game's data, kept from the hardware documentation).
            let blocks = w / 4 * (h / 4);
            let idx = texel.get(blocks * 4..blocks * 6)?;
            for b in 0..blocks {
                let word = u32::from_le_bytes(texel[b * 4..b * 4 + 4].try_into().ok()?);
                let iw = u16::from_le_bytes([idx[b * 2], idx[b * 2 + 1]]);
                let addr = (iw & 0x3FFF) as usize * 2;
                let mode = iw >> 14;
                let c0 = color(pal, addr);
                let c1 = color(pal, addr + 1);
                let mix = |wa: u32, wb: u32| {
                    [0, 1, 2].map(|k| ((c0[k] as u32 * wa + c1[k] as u32 * wb) / (wa + wb)) as u8)
                };
                let (c, alpha3) = match mode {
                    0 => ([c0, c1, mix(5, 3), mix(3, 5)], 255),
                    1 => ([c0, c1, mix(1, 1), [0; 3]], 0),
                    2 => ([c0, c1, color(pal, addr + 2), color(pal, addr + 3)], 255),
                    _ => ([c0, c1, mix(5, 3), [0; 3]], 0),
                };
                let (bx, by) = (b % (w / 4) * 4, b / (w / 4) * 4);
                for p in 0..16 {
                    let sel = ((word >> (p * 2)) & 3) as usize;
                    let i = (by + p / 4) * w + bx + p % 4;
                    put(&mut img, i, c[sel], if sel == 3 { alpha3 } else { 255 });
                }
            }
        }
        Format::None => return None,
    }
    Some(img)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A BTX0 with one 8x8 PAL4 texture "t" and its palette "t_pl".
    fn sample() -> Vec<u8> {
        let mk_dict = |entry: usize, records: &[u8], names: &[&str]| {
            let n = names.len();
            let size = 8 + (n + 1) * 4 + 4 + records.len() + n * 16;
            let mut d = vec![0u8, n as u8];
            d.extend_from_slice(&(size as u16).to_le_bytes());
            d.extend_from_slice(&8u16.to_le_bytes());
            d.extend_from_slice(&((8 + (n + 1) * 4) as u16).to_le_bytes());
            d.extend(vec![0u8; (n + 1) * 4]);
            d.extend_from_slice(&(entry as u16).to_le_bytes());
            d.extend_from_slice(&((4 + records.len()) as u16).to_le_bytes());
            d.extend_from_slice(records);
            for name in names {
                let mut raw = [0u8; 16];
                raw[..name.len()].copy_from_slice(name.as_bytes());
                d.extend_from_slice(&raw);
            }
            d
        };
        // PAL4 = 2, 8x8: size codes 0, colour 0 transparent.
        let params: u16 = (2 << 10) | (1 << 13);
        let mut trec = vec![0u8, 0];
        trec.extend_from_slice(&params.to_le_bytes());
        trec.extend_from_slice(&[0; 4]);
        let td = mk_dict(8, &trec, &["t"]);
        let pd = mk_dict(4, &[0, 0, 0, 0], &["t_pl"]);
        let tex_off = 0x3C + td.len() + pd.len();
        let texel: Vec<u8> = (0..16)
            .map(|i| if i == 0 { 0b1110_0100 } else { 0x55 })
            .collect();
        let pal_off = tex_off + texel.len();
        let pal: [u16; 4] = [0, 0x001F, 0x03E0, 0x7C00];
        let mut block = b"TEX0".to_vec();
        block.extend(vec![0u8; 0x3C - 4]);
        block[0x14..0x18].copy_from_slice(&(tex_off as u32).to_le_bytes());
        block[0x24..0x28].copy_from_slice(&(pal_off as u32).to_le_bytes());
        block.extend(td);
        block.extend(pd);
        block.extend(texel);
        for c in pal {
            block.extend_from_slice(&c.to_le_bytes());
        }
        let total = (block.len() + 8) as u32;
        let block_len = block.len() as u32;
        block[4..8].copy_from_slice(&block_len.to_le_bytes());
        let mut file = b"BTX0".to_vec();
        file.extend_from_slice(&0xFEFFu16.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&(total + 12).to_le_bytes());
        file.extend_from_slice(&16u16.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&20u32.to_le_bytes());
        file.extend(block);
        file
    }

    fn sample_named_with_palette(name: &str, palette_name: &str, colors: [u16; 4]) -> Vec<u8> {
        let mut file = sample();
        let block = 20usize;
        let texture_dict_size = rd16(&file, block + 0x3E).unwrap() as usize;
        let texture_name_at = block + 0x3C + texture_dict_size - 16;
        let palette_dict_at = block + 0x3C + texture_dict_size;
        let palette_dict_size = rd16(&file, palette_dict_at + 2).unwrap() as usize;
        let palette_name_at = block + palette_dict_at + palette_dict_size - 16;
        file[texture_name_at..texture_name_at + 16].fill(0);
        file[texture_name_at..texture_name_at + name.len()].copy_from_slice(name.as_bytes());
        file[palette_name_at..palette_name_at + 16].fill(0);
        file[palette_name_at..palette_name_at + palette_name.len()]
            .copy_from_slice(palette_name.as_bytes());
        let palette_offset = rd32(&file, block + 0x24).unwrap() as usize;
        for (i, color) in colors.iter().enumerate() {
            let at = block + palette_offset + i * 2;
            file[at..at + 2].copy_from_slice(&color.to_le_bytes());
        }
        file
    }

    fn sample_named(name: &str, colors: [u16; 4]) -> Vec<u8> {
        sample_named_with_palette(name, &format!("{name}_pl"), colors)
    }

    /// Two textures with different indexed formats sharing one 16-colour
    /// palette. The smaller PAL4 texture sorts first and must not truncate the
    /// palette needed later by the PAL16 texture.
    fn sample_shared_palette(palette_name: &str) -> Vec<u8> {
        let mk_dict = |entry: usize, records: &[u8], names: &[&str]| {
            let n = names.len();
            let size = 8 + (n + 1) * 4 + 4 + records.len() + n * 16;
            let mut d = vec![0u8, n as u8];
            d.extend_from_slice(&(size as u16).to_le_bytes());
            d.extend_from_slice(&8u16.to_le_bytes());
            d.extend_from_slice(&((8 + (n + 1) * 4) as u16).to_le_bytes());
            d.extend(vec![0u8; (n + 1) * 4]);
            d.extend_from_slice(&(entry as u16).to_le_bytes());
            d.extend_from_slice(&((4 + records.len()) as u16).to_le_bytes());
            d.extend_from_slice(records);
            for name in names {
                let mut raw = [0u8; 16];
                raw[..name.len()].copy_from_slice(name.as_bytes());
                d.extend_from_slice(&raw);
            }
            d
        };

        let pal4: u16 = (2 << 10) | (1 << 13);
        let pal16: u16 = (3 << 10) | (1 << 13);
        let mut texture_records = Vec::new();
        texture_records.extend_from_slice(&0u16.to_le_bytes());
        texture_records.extend_from_slice(&pal4.to_le_bytes());
        texture_records.extend_from_slice(&[0; 4]);
        texture_records.extend_from_slice(&2u16.to_le_bytes()); // 16-byte texel offset
        texture_records.extend_from_slice(&pal16.to_le_bytes());
        texture_records.extend_from_slice(&[0; 4]);
        let td = mk_dict(8, &texture_records, &["a", "b"]);
        let pd = mk_dict(4, &[0; 4], &[palette_name]);
        let texel_offset = 0x3C + td.len() + pd.len();
        let mut texels = vec![0x55; 16]; // PAL4: all pixels use colour 1.
        texels.extend(vec![0xFF; 32]); // PAL16: all pixels use colour 15.
        let palette_offset = texel_offset + texels.len();
        let mut block = b"TEX0".to_vec();
        block.extend(vec![0u8; 0x3C - 4]);
        block[0x14..0x18].copy_from_slice(&(texel_offset as u32).to_le_bytes());
        block[0x24..0x28].copy_from_slice(&(palette_offset as u32).to_le_bytes());
        block.extend(td);
        block.extend(pd);
        block.extend(texels);
        for i in 0..16u16 {
            let colour = if i == 0 { 0 } else { i * 0x421 };
            block.extend_from_slice(&colour.to_le_bytes());
        }
        let block_size = block.len() as u32;
        block[4..8].copy_from_slice(&block_size.to_le_bytes());
        let file_size = block.len() as u32 + 20;
        let mut file = b"BTX0".to_vec();
        file.extend_from_slice(&0xFEFFu16.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&file_size.to_le_bytes());
        file.extend_from_slice(&0x10u16.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&20u32.to_le_bytes());
        file.extend(block);
        file
    }

    fn patricia_entry(names: &[String], raw: &[u8], query: &str) -> Option<usize> {
        if raw.len() != (names.len() + 1) * 4 || query.len() > 16 {
            return None;
        }
        let mut name = [0u8; 16];
        name[..query.len()].copy_from_slice(query.as_bytes());
        let mut parent = 0usize;
        let mut child = raw[1] as usize;
        loop {
            if parent > names.len() || child > names.len() {
                return None;
            }
            let parent_bit = raw[parent * 4] as i16;
            let child_bit = raw[child * 4] as i16;
            if parent_bit <= child_bit {
                break;
            }
            parent = child;
            // Follow the branch bit of the node we just reached, not the
            // previous node. The production insertion traversal does this.
            let branch_bit = raw[parent * 4] as usize;
            child = raw[parent * 4
                + if name_bit(&name, branch_bit) {
                    2
                } else {
                    1
                }] as usize;
        }
        let entry = raw[child * 4 + 3] as usize;
        (entry < names.len() && names[entry] == query).then_some(entry)
    }

    #[test]
    fn merges_missing_texture_and_palette_without_changing_existing_pixels() {
        let original = sample_named("t", [0, 0x001F, 0x03E0, 0x7C00]);
        let source = sample_named("u", [0, 0x7C00, 0x03E0, 0x001F]);
        let before = Tex0::parse(find_tex0(&original)[0]).unwrap();
        let before_image = before.decode(0).unwrap();

        let merged = merge_btx0(&original, &source, &["u".to_string()])
            .unwrap()
            .unwrap();
        let after = Tex0::parse(find_tex0(&merged)[0]).unwrap();
        assert_eq!(
            after
                .textures
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["t", "u"]
        );
        assert_eq!(
            after
                .palettes
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["t_pl", "u_pl"]
        );
        assert_eq!(after.decode(0).unwrap().get(1, 0), before_image.get(1, 0));
        let expected = Tex0::parse(find_tex0(&source)[0])
            .unwrap()
            .decode(0)
            .unwrap();
        let actual = after.decode(1).unwrap();
        assert_eq!(actual.get(1, 0), expected.get(1, 0));
        assert_eq!(actual.get(2, 0), expected.get(2, 0));
        assert!(merge_btx0(&merged, &source, &["u".to_string()])
            .unwrap()
            .is_none());
    }

    #[test]
    fn merges_exact_material_palette_pair_without_renaming_it() {
        let destination = sample_named("t", [0, 0x001F, 0x03E0, 0x7C00]);
        let source = sample_named_with_palette("u", "shared_pal", [0, 0x7C00, 0x03E0, 0x001F]);
        let pairs = vec![("u".to_string(), "shared_pal".to_string())];
        validate_btx0_dependencies(&source, &["u".to_string()], &pairs).unwrap();
        let merged = merge_btx0_with_palettes(&destination, &source, &["u".to_string()], &pairs)
            .unwrap()
            .unwrap();
        let source_tex = Tex0::parse(find_tex0(&source)[0]).unwrap();
        let merged_tex = Tex0::parse(find_tex0(&merged)[0]).unwrap();
        assert!(merged_tex
            .palettes
            .iter()
            .any(|palette| palette.name == "shared_pal"));
        let expected = source_tex
            .decode_with_palette(0, Some("shared_pal"))
            .unwrap();
        let actual = merged_tex
            .decode_with_palette(1, Some("shared_pal"))
            .unwrap();
        assert_eq!(actual.get(1, 0), expected.get(1, 0));
        assert_eq!(actual.get(2, 0), expected.get(2, 0));
        assert!(merged_tex
            .decode_with_palette(1, Some("missing_palette"))
            .is_none());
    }

    #[test]
    fn imports_a_fallback_palette_as_a_canonical_texture_palette() {
        let destination = sample_named("t", [0, 0x001F, 0x03E0, 0x7C00]);
        let source = sample_named_with_palette("u", "shared_pal", [0, 0x7C00, 0x03E0, 0x001F]);
        let merged = merge_btx0(&destination, &source, &["u".to_string()])
            .unwrap()
            .unwrap();
        let parsed = Tex0::parse(find_tex0(&merged)[0]).unwrap();
        assert!(parsed.palettes.iter().any(|p| p.name == "u_pl"));
        let source_image = Tex0::parse(find_tex0(&source)[0])
            .unwrap()
            .decode(0)
            .unwrap();
        let merged_image = parsed.decode(1).unwrap();
        assert_eq!(merged_image.get(1, 0), source_image.get(1, 0));
        assert_eq!(merged_image.get(2, 0), source_image.get(2, 0));
    }

    #[test]
    fn shared_palette_is_sized_for_the_largest_material_format() {
        let destination = sample_named("t", [0, 0x001F, 0x03E0, 0x7C00]);
        let source = sample_shared_palette("shared_pal");
        let required = vec!["a".to_string(), "b".to_string()];
        let pairs = vec![
            ("a".to_string(), "shared_pal".to_string()),
            ("b".to_string(), "shared_pal".to_string()),
        ];
        let merged =
            merge_btx0_with_palettes(&destination, &source, &required, &pairs)
                .unwrap()
                .unwrap();
        let tex = Tex0::parse(find_tex0(&merged)[0]).unwrap();
        let source_tex = Tex0::parse(find_tex0(&source)[0]).unwrap();
        assert_eq!(
            tex.palettes.iter().filter(|p| p.name == "shared_pal").count(),
            1
        );
        let a_index = tex.textures.iter().position(|t| t.name == "a").unwrap();
        let b_index = tex.textures.iter().position(|t| t.name == "b").unwrap();
        let expected_a = source_tex
            .decode_with_palette(0, Some("shared_pal"))
            .unwrap();
        let expected_b = source_tex
            .decode_with_palette(1, Some("shared_pal"))
            .unwrap();
        let actual_a = tex
            .decode_with_palette(a_index, Some("shared_pal"))
            .unwrap();
        let actual_b = tex
            .decode_with_palette(b_index, Some("shared_pal"))
            .unwrap();
        assert_eq!(actual_a.get(1, 0), expected_a.get(1, 0));
        assert_eq!(actual_b.get(1, 0), expected_b.get(1, 0));
    }

    #[test]
    fn fallback_palette_reserves_space_for_another_material_format() {
        let destination = sample_named("t", [0, 0x001F, 0x03E0, 0x7C00]);
        let source = sample_shared_palette("a_pl");
        let required = vec!["a".to_string(), "b".to_string()];
        // Material a uses the implicit "a_pl" fallback (PAL4); material b
        // explicitly names that same palette (PAL16).
        let pairs = vec![("b".to_string(), "a_pl".to_string())];
        let merged =
            merge_btx0_with_palettes(&destination, &source, &required, &pairs)
                .unwrap()
                .unwrap();
        let tex = Tex0::parse(find_tex0(&merged)[0]).unwrap();
        let source_tex = Tex0::parse(find_tex0(&source)[0]).unwrap();
        let b_index = tex.textures.iter().position(|t| t.name == "b").unwrap();
        let expected = source_tex
            .decode_with_palette(1, Some("a_pl"))
            .unwrap();
        let actual = tex
            .decode_with_palette(b_index, Some("a_pl"))
            .unwrap();
        assert_eq!(actual.get(1, 0), expected.get(1, 0));
    }

    #[test]
    fn refuses_a_same_name_explicit_palette_with_different_colours() {
        let destination = sample_named_with_palette("u", "shared_pal", [0, 0x001F, 0x03E0, 0x7C00]);
        let source = sample_named_with_palette("u", "shared_pal", [0, 0x7C00, 0x03E0, 0x001F]);
        let pairs = vec![("u".to_string(), "shared_pal".to_string())];
        assert!(
            merge_btx0_with_palettes(&destination, &source, &["u".to_string()], &pairs).is_err()
        );
    }

    #[test]
    fn refuses_a_same_name_texture_with_different_pixels() {
        let destination = sample_named("u", [0, 0x001F, 0x03E0, 0x7C00]);
        let source = sample_named("u", [0, 0x7C00, 0x03E0, 0x001F]);
        assert!(merge_btx0(&destination, &source, &["u".to_string()]).is_err());
    }

    #[test]
    fn rejects_dictionary_truncated_before_its_root_node() {
        let bytes = [0u8, 0, 11, 0, 8, 0, 12, 0, 127, 0, 0];
        assert!(dict(&bytes, 0).is_none());
    }

    #[test]
    fn rejects_dictionary_records_that_overlap_the_name_table() {
        let mut bytes = vec![0u8; 40];
        bytes[0] = 0;
        bytes[1] = 1;
        bytes[2..4].copy_from_slice(&40u16.to_le_bytes());
        bytes[4..6].copy_from_slice(&8u16.to_le_bytes());
        bytes[6..8].copy_from_slice(&16u16.to_le_bytes());
        // Root node, then a sub-header claiming one 8-byte record.
        bytes[16..18].copy_from_slice(&8u16.to_le_bytes());
        assert!(dict(&bytes, 0).is_none());
    }

    #[test]
    fn accepts_a_valid_empty_resource_dictionary() {
        // Empty G3D dictionaries end after the root node and may omit the
        // entry-size/name-offset sub-header entirely.
        let bytes = [0u8, 0, 12, 0, 8, 0, 12, 0, 127, 0, 0, 255];
        let parsed = dict(&bytes, 0).unwrap();
        assert_eq!(parsed.count, 0);
        assert_eq!(parsed.entry, 0);
        assert!(parsed.records.is_empty());
        assert!(parsed.names.is_empty());
    }

    #[test]
    fn patricia_root_uses_the_nitro_sentinel_entry() {
        let raw = patricia_nodes(&["tree".to_string()]).unwrap();
        assert_eq!(raw[3], 0); // root sentinel entry index
        assert_eq!(raw[1], 1); // first named node is linked from the root
        assert_eq!(raw[2], 0); // opposite branch remains self-linked
    }

    #[test]
    fn patricia_dictionary_links_resolve_all_names() {
        let names = vec![
            "pl_00_00".to_string(),
            "north_wind".to_string(),
            "house".to_string(),
            "tree_01".to_string(),
            "waterfall".to_string(),
            "short".to_string(),
        ];
        let raw = patricia_nodes(&names).unwrap();
        for (index, name) in names.iter().enumerate() {
            assert_eq!(
                patricia_entry(&names, &raw, name),
                Some(index),
                "lookup {name}"
            );
        }
        assert_eq!(patricia_entry(&names, &raw, "missing"), None);
    }

    #[test]
    fn decodes_a_pal4_texture() {
        let file = sample();
        let blocks = find_tex0(&file);
        assert_eq!(blocks.len(), 1);
        let tex = Tex0::parse(blocks[0]).unwrap();
        assert_eq!(tex.textures[0].name, "t");
        assert_eq!((tex.textures[0].width, tex.textures[0].height), (8, 8));
        assert_eq!(tex.textures[0].format, Format::Pal4);
        let img = tex.decode(0).unwrap();
        // First byte 0b11_10_01_00: pixels 0..3 are colours 0, 1, 2, 3.
        assert_eq!(img.get(0, 0), [0, 0, 0, 0]);
        assert_eq!(img.get(1, 0), [255, 0, 0, 255]);
        assert_eq!(img.get(2, 0), [0, 255, 0, 255]);
        assert_eq!(img.get(3, 0), [0, 0, 255, 255]);
    }
}
