//! 有界解析器只提供原始字节的范围，字段池、坐标和调色板预测共用解析规则。
pub(crate) mod palette;
use anyhow::{Result, ensure};
use std::ops::Range;

#[derive(Clone)]
struct Tag {
    id: u8,
    name: Vec<u8>,
    payload: Range<usize>,
    children: Vec<Tag>,
    items: Vec<Tag>,
    list_type: u8,
    array_values: Option<Range<usize>>,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    nodes_left: usize,
}
impl<'a> Parser<'a> {
    fn take(&mut self, n: usize) -> Result<Range<usize>> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| anyhow::anyhow!("NBT length overflow"))?;
        ensure!(end <= self.bytes.len(), "truncated NBT");
        let r = self.pos..end;
        self.pos = end;
        Ok(r)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes[self.take(1)?.start])
    }
    fn u16(&mut self) -> Result<u16> {
        let r = self.take(2)?;
        Ok(u16::from_be_bytes(self.bytes[r].try_into()?))
    }
    fn i32(&mut self) -> Result<i32> {
        let r = self.take(4)?;
        Ok(i32::from_be_bytes(self.bytes[r].try_into()?))
    }
    fn name(&mut self) -> Result<Vec<u8>> {
        let n = self.u16()? as usize;
        Ok(self.bytes[self.take(n)?].to_vec())
    }
    fn named(&mut self) -> Result<Tag> {
        let id = self.byte()?;
        ensure!(id != 0, "unexpected TAG_End");
        let name = self.name()?;
        self.payload(id, name)
    }
    fn payload(&mut self, id: u8, name: Vec<u8>) -> Result<Tag> {
        ensure!(self.depth < 96, "NBT nesting too deep");
        ensure!(self.nodes_left > 0, "NBT node limit");
        self.nodes_left -= 1;
        self.depth += 1;
        let start = self.pos;
        let mut children = Vec::new();
        let mut items = Vec::new();
        let mut list_type = 0;
        let mut array_values = None;
        match id {
            1 => {
                self.take(1)?;
            }
            2 => {
                self.take(2)?;
            }
            3 | 5 => {
                self.take(4)?;
            }
            4 | 6 => {
                self.take(8)?;
            }
            7 | 11 | 12 => {
                let count = self.i32()?;
                ensure!(count >= 0, "negative NBT array length");
                let width = match id {
                    7 => 1usize,
                    11 => 4,
                    _ => 8,
                };
                let n = (count as usize)
                    .checked_mul(width)
                    .ok_or_else(|| anyhow::anyhow!("NBT array length overflow"))?;
                let values = self.take(n)?;
                if id == 12 {
                    array_values = Some(values);
                }
            }
            8 => {
                let n = self.u16()? as usize;
                self.take(n)?;
            }
            9 => {
                list_type = self.byte()?;
                let count = self.i32()?;
                ensure!(
                    count >= 0 && (list_type != 0 || count == 0),
                    "invalid NBT list header"
                );
                ensure!(list_type <= 12, "invalid NBT list type");
                ensure!(
                    count as usize <= self.bytes.len(),
                    "impossible NBT list length"
                );
                ensure!(
                    count as usize <= self.nodes_left,
                    "NBT list exceeds node budget"
                );
                items.reserve(count as usize);
                for _ in 0..count {
                    items.push(self.payload(list_type, Vec::new())?);
                }
            }
            10 => loop {
                let child_id = self.byte()?;
                if child_id == 0 {
                    break;
                }
                ensure!(child_id <= 12, "invalid NBT tag type");
                let child_name = self.name()?;
                children.push(self.payload(child_id, child_name)?);
            },
            _ => anyhow::bail!("invalid NBT tag type {id}"),
        }
        let tag = Tag {
            id,
            name,
            payload: start..self.pos,
            children,
            items,
            list_type,
            array_values,
        };
        self.depth -= 1;
        Ok(tag)
    }
}

fn child<'a>(tag: &'a Tag, name: &[u8]) -> Option<&'a Tag> {
    tag.children.iter().find(|t| t.name == name)
}
fn bounded_root(raw: &[u8]) -> Option<Tag> {
    let mut parser = Parser {
        bytes: raw,
        pos: 0,
        depth: 0,
        nodes_left: 24_000,
    };
    let root = parser.named().ok()?;
    if parser.pos != raw.len() || root.id != 10 {
        return None;
    }
    Some(root)
}

// 新预测只使用无歧义的字段。同名、错型和不完整的结构均可回退到原始字节。
fn unique<'a>(tag: &'a Tag, name: &[u8], id: u8) -> Option<&'a Tag> {
    let mut fields = tag.children.iter().filter(|t| t.name == name);
    let field = fields.next()?;
    (field.id == id && fields.next().is_none()).then_some(field)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Coordinates {
    Terrain(i32, i32),
    Entity(i32, i32),
}
impl Coordinates {
    pub(super) fn slot(self) -> usize {
        let (x, z) = match self {
            Self::Terrain(x, z) | Self::Entity(x, z) => (x, z),
        };
        (x.rem_euclid(32) + 32 * z.rem_euclid(32)) as usize
    }
}

pub(super) fn coordinates(raw: &[u8], allow_entities: bool) -> Option<Coordinates> {
    let root = bounded_root(raw)?;
    let level = child(&root, b"Level").unwrap_or(&root);
    let int = |name: &[u8]| {
        Some(i32::from_be_bytes(
            raw[unique(level, name, 3)?.payload.clone()]
                .try_into()
                .ok()?,
        ))
    };
    if let (Some(x), Some(z)) = (int(b"xPos"), int(b"zPos")) {
        return Some(Coordinates::Terrain(x, z));
    }
    if !allow_entities {
        return None;
    }
    let entities = unique(&root, b"Entities", 9)?;
    if entities.list_type != 10 && !(entities.list_type == 0 && entities.items.is_empty()) {
        return None;
    }
    let pos = &raw[unique(&root, b"Position", 11)?.payload.clone()];
    if pos.len() != 12 || pos[..4] != 2i32.to_be_bytes() {
        return None;
    }
    Some(Coordinates::Entity(
        i32::from_be_bytes(pos[4..8].try_into().ok()?),
        i32::from_be_bytes(pos[8..].try_into().ok()?),
    ))
}

// Ranges refer to the original NBT wire bytes.
pub(super) fn terrain_fields(raw: &[u8]) -> Option<Vec<super::fields::Field>> {
    use super::fields::{BIOMES, Field, HEIGHTMAPS, LIGHT, PACKED, PALETTE};
    let root = bounded_root(raw)?;
    let sections = child(&root, b"sections")?;
    if sections.id != 9 || sections.list_type != 10 {
        return None;
    }
    let mut fields = Vec::new();
    for sec in &sections.items {
        for tag in &sec.children {
            let lane = match (tag.name.as_slice(), tag.id) {
                (b"BlockLight", 7) | (b"SkyLight", 7) => LIGHT,
                (b"biomes", 10) => BIOMES,
                (b"block_states", 10) => {
                    let Some(pal) = child(tag, b"palette").filter(|p| p.id == 9) else {
                        continue;
                    };
                    fields.push(Field {
                        range: pal.payload.clone(),
                        lane: PALETTE,
                    });
                    if let Some(range) = child(tag, b"data").and_then(|t| t.array_values.clone()) {
                        // 字段池保存原始大端数组，不重新排列索引。
                        fields.push(Field {
                            range,
                            lane: PACKED,
                        });
                    }
                    continue;
                }
                _ => continue,
            };
            fields.push(Field {
                range: tag.payload.clone(),
                lane,
            });
        }
    }
    if fields.is_empty() || fields.len() > 4095 {
        return None;
    }
    if let Some(tag) = child(&root, b"Heightmaps").filter(|t| t.id == 10) {
        fields.push(Field {
            range: tag.payload.clone(),
            lane: HEIGHTMAPS,
        });
    }
    fields.sort_unstable_by_key(|field| field.range.start);
    Some(fields)
}
