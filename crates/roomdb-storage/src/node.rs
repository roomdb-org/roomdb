//! Node layout inside a page.
//!
//! Every page starts with a 16-byte page header (type, checksum, LSN). Node pages
//! then hold a 2-byte entry count followed by the entries:
//!
//! * Leaf: `(key_len u16, key, value_len u16, value)` per entry.
//! * Internal: `child_0 u64`, then per separator `(sep_len u16, sep, child u64)`.
//!
//! Separator `i` is the smallest key in child `i + 1` when the split happened, so
//! a key belongs to child `number of separators <= key`.

use roomdb_common::{Error, Result};

use crate::pager::{PAGE_HEADER_LEN, PageId};

pub(crate) const TYPE_LEAF: u8 = 1;
pub(crate) const TYPE_INTERNAL: u8 = 2;

/// Offset where entries begin: page header plus the 2-byte count.
pub(crate) const BODY_START: usize = PAGE_HEADER_LEN + 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Node {
    Leaf {
        keys: Vec<Vec<u8>>,
        values: Vec<Vec<u8>>,
    },
    Internal {
        seps: Vec<Vec<u8>>,
        children: Vec<PageId>,
    },
}

impl Node {
    pub(crate) fn leaf_entry_len(key: &[u8], value: &[u8]) -> usize {
        4 + key.len() + value.len()
    }

    pub(crate) fn sep_entry_len(sep: &[u8]) -> usize {
        2 + sep.len() + 8
    }

    pub(crate) fn leaf_len(keys: &[Vec<u8>], values: &[Vec<u8>]) -> usize {
        BODY_START
            + keys
                .iter()
                .zip(values)
                .map(|(k, v)| Self::leaf_entry_len(k, v))
                .sum::<usize>()
    }

    pub(crate) fn internal_len(seps: &[Vec<u8>]) -> usize {
        BODY_START + 8 + seps.iter().map(|s| Self::sep_entry_len(s)).sum::<usize>()
    }

    /// Serializes into a full page image. The caller must ensure the node fits.
    pub(crate) fn encode(&self, page_size: usize) -> Vec<u8> {
        let mut image = vec![0u8; page_size];
        let mut pos = BODY_START;
        match self {
            Node::Leaf { keys, values } => {
                assert!(
                    Self::leaf_len(keys, values) <= page_size,
                    "leaf does not fit its page"
                );
                image[0] = TYPE_LEAF;
                image[PAGE_HEADER_LEN..BODY_START]
                    .copy_from_slice(&(keys.len() as u16).to_le_bytes());
                for (k, v) in keys.iter().zip(values) {
                    put_bytes(&mut image, &mut pos, &(k.len() as u16).to_le_bytes());
                    put_bytes(&mut image, &mut pos, k);
                    put_bytes(&mut image, &mut pos, &(v.len() as u16).to_le_bytes());
                    put_bytes(&mut image, &mut pos, v);
                }
            }
            Node::Internal { seps, children } => {
                assert!(
                    Self::internal_len(seps) <= page_size,
                    "internal node does not fit its page"
                );
                image[0] = TYPE_INTERNAL;
                image[PAGE_HEADER_LEN..BODY_START]
                    .copy_from_slice(&(children.len() as u16).to_le_bytes());
                put_bytes(&mut image, &mut pos, &children[0].to_le_bytes());
                for (sep, child) in seps.iter().zip(&children[1..]) {
                    put_bytes(&mut image, &mut pos, &(sep.len() as u16).to_le_bytes());
                    put_bytes(&mut image, &mut pos, sep);
                    put_bytes(&mut image, &mut pos, &child.to_le_bytes());
                }
            }
        }
        image
    }

    /// Parses a page image, rejecting anything structurally invalid.
    pub(crate) fn decode(image: &[u8]) -> Result<Node> {
        let count =
            u16::from_le_bytes([image[PAGE_HEADER_LEN], image[PAGE_HEADER_LEN + 1]]) as usize;
        let mut reader = Reader {
            image,
            pos: BODY_START,
        };
        match image[0] {
            TYPE_LEAF => {
                let mut keys = Vec::with_capacity(count);
                let mut values = Vec::with_capacity(count);
                for _ in 0..count {
                    keys.push(reader.bytes_u16()?.to_vec());
                    values.push(reader.bytes_u16()?.to_vec());
                }
                Ok(Node::Leaf { keys, values })
            }
            TYPE_INTERNAL => {
                if count == 0 {
                    return Err(Error::Corrupt("internal node with no children".into()));
                }
                let mut children = Vec::with_capacity(count);
                let mut seps = Vec::with_capacity(count - 1);
                children.push(reader.u64()?);
                for _ in 1..count {
                    seps.push(reader.bytes_u16()?.to_vec());
                    children.push(reader.u64()?);
                }
                Ok(Node::Internal { seps, children })
            }
            other => Err(Error::Corrupt(format!("unexpected node type {other}"))),
        }
    }
}

/// Chooses where to split a leaf so both halves fit in `page_size`.
/// Returns `i` such that the left half is entries `[..i]` and the right is `[i..]`.
pub(crate) fn split_leaf(sizes: &[usize], page_size: usize) -> Result<usize> {
    let total: usize = sizes.iter().sum();
    let budget = page_size - BODY_START;
    let mut best: Option<(usize, usize)> = None;
    let mut left = 0;
    for i in 1..sizes.len() {
        left += sizes[i - 1];
        let right = total - left;
        if left <= budget && right <= budget {
            let imbalance = left.abs_diff(right);
            if best.is_none_or(|(d, _)| imbalance < d) {
                best = Some((imbalance, i));
            }
        }
    }
    best.map(|(_, i)| i)
        .ok_or_else(|| Error::Corrupt("no split of this leaf fits two pages".into()))
}

/// Chooses which separator `m` to promote from an internal node. The left node keeps
/// separators `[..m]` and children `[..=m]`; the right keeps `[m+1..]` and `[m+1..]`
/// children; separator `m` moves up to the parent.
pub(crate) fn split_internal(sizes: &[usize], page_size: usize) -> Result<usize> {
    let total: usize = sizes.iter().sum();
    let budget = page_size - BODY_START - 8;
    let mut best: Option<(usize, usize)> = None;
    let mut left = 0;
    for (m, &size) in sizes.iter().enumerate() {
        let right = total - left - size;
        if left <= budget && right <= budget {
            let imbalance = left.abs_diff(right);
            if best.is_none_or(|(d, _)| imbalance < d) {
                best = Some((imbalance, m));
            }
        }
        left += size;
    }
    best.map(|(_, m)| m)
        .ok_or_else(|| Error::Corrupt("no separator choice fits two pages".into()))
}

fn put_bytes(image: &mut [u8], pos: &mut usize, bytes: &[u8]) {
    image[*pos..*pos + bytes.len()].copy_from_slice(bytes);
    *pos += bytes.len();
}

struct Reader<'a> {
    image: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.image.len())
            .ok_or_else(|| Error::Corrupt("node entry runs past the end of its page".into()))?;
        let bytes = &self.image[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn bytes_u16(&mut self) -> Result<&'a [u8]> {
        let len = self.take(2)?;
        let len = u16::from_le_bytes([len[0], len[1]]) as usize;
        self.take(len)
    }

    fn u64(&mut self) -> Result<PageId> {
        let b = self.take(8)?;
        let mut arr = [0u8; 8];
        arr.copy_from_slice(b);
        Ok(u64::from_le_bytes(arr))
    }
}
