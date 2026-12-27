//! Whole-slot images: the state of a slot as a value, and an idempotent way to make a slot
//! hold it. The signing layer (`icarus-ledger`) signs an image, logs it and applies it; crash
//! recovery applies the same images again, so both go through this one path.

use mseg_format::{
    flags, MsegError, Result, SlotHeader, TextRef, ADJACENCY_LEN, EDGE_NONE, EDGE_SLOTS,
    EDGE_WIRE_BYTES, MAX_TEXT_BYTES, SENTINEL_U32, VECTOR_PQ_LEN,
};

use crate::segment::{Segment, SlotId};

/// The highest layer the two flag bits can hold.
pub const MAX_LAYER: u8 = 3;

/// Everything about a slot that a reader can observe. A deleted slot has no text, vector or
/// edges: what it held is not part of its state any more.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotImage {
    pub deleted: bool,
    pub superseded: bool,
    pub layer: u8,
    pub created_at: i64,
    pub valid_from: i64,
    pub entity_bitmap: u64,
    pub text: Vec<u8>,
    pub vector: Vec<f32>,
    pub edges: Vec<(u32, u8, u8)>,
}

fn same_bits(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

fn text_ref(slot: &SlotHeader) -> TextRef {
    TextRef {
        text_ptr: slot.text_ptr(),
        text_len_lz4: slot.text_len_lz4(),
        text_len_raw: slot.text_len_raw(),
    }
}

impl Segment {
    /// The deleted-slot state of `id`: what the header alone says.
    pub fn tombstone_image(&self, id: SlotId) -> Result<SlotImage> {
        if id >= self.slot_count() {
            return Err(MsegError::NoSuchSlot(id));
        }
        let slot = self.slot(id as usize)?;
        if slot.id() != id {
            return Err(MsegError::Corrupt(format!(
                "slot {id} carries the id {}",
                slot.id()
            )));
        }
        Ok(SlotImage {
            deleted: true,
            superseded: slot.is_superseded(),
            layer: slot.layer(),
            created_at: slot.created_at(),
            valid_from: slot.valid_from(),
            entity_bitmap: slot.entity_bitmap(),
            text: Vec::new(),
            vector: Vec::new(),
            edges: Vec::new(),
        })
    }

    /// The state slot `id` is in now. Every length read from the files is bounded before it is
    /// used, so a damaged slot is an error and never an outsized allocation.
    pub fn image(&mut self, id: SlotId) -> Result<SlotImage> {
        let mut image = self.tombstone_image(id)?;
        let slot = self.slot(id as usize)?;
        if slot.is_tombstoned() {
            return Ok(image);
        }
        image.deleted = false;
        let tref = text_ref(&slot);
        if tref.text_len_raw as usize > MAX_TEXT_BYTES
            || tref.text_len_lz4 as usize > 2 * MAX_TEXT_BYTES
        {
            return Err(MsegError::Corrupt(format!("slot {id}: impossible length")));
        }
        image.text = self.read_text_block(tref)?;
        image.vector = self.read_vector(id as usize)?;
        image.edges = self.checked_edges(id)?;
        Ok(image)
    }

    fn checked_edges(&self, id: SlotId) -> Result<Vec<(u32, u8, u8)>> {
        let slot = self.slot(id as usize)?;
        if slot.has_flag(flags::EDGE_OVERFLOW) {
            let (ptr, count) = slot.edge_overflow();
            let end = ptr as u64 + count as u64 * EDGE_WIRE_BYTES as u64;
            if end > self.edge_len() {
                return Err(MsegError::Corrupt(format!(
                    "slot {id}: edges outside the edge file"
                )));
            }
        }
        self.slot_edges(id)
    }

    /// The slot the next insert takes: the head of the free list if it really is free, else the
    /// end of the slot array.
    pub fn next_slot_id(&self) -> Result<SlotId> {
        let head = self.free_list_head();
        if head != SENTINEL_U32
            && head < self.slot_count()
            && self.slot(head as usize)?.is_tombstoned()
        {
            return Ok(head);
        }
        Ok(self.slot_count())
    }

    /// Recompute the free list and the live count from the slots themselves.
    pub fn rebuild_free_list(&mut self) -> Result<()> {
        let mut head = SENTINEL_U32;
        let mut live = 0u32;
        for i in (0..self.slot_count() as usize).rev() {
            let mut slot = self.slot(i)?;
            if slot.is_tombstoned() {
                slot.set_adjacency(0, head);
                self.write_slot(i, &slot)?;
                head = i as u32;
            } else {
                live += 1;
            }
        }
        self.with_header_mut(|h| {
            h.set_free_list_head(head);
            h.set_live_count(live);
        });
        Ok(())
    }

    /// Make slot `id` hold `image`. Applying the same image twice is the same as applying it
    /// once. `id` is at most the current slot count. The header is published last, so a slot
    /// that is new is not reachable before its bytes exist.
    pub fn apply(&mut self, id: SlotId, image: &SlotImage) -> Result<()> {
        let count = self.slot_count();
        if id > count {
            return Err(MsegError::NoSuchSlot(id));
        }
        if image.layer > MAX_LAYER {
            return Err(MsegError::Corrupt(format!(
                "layer {} is out of range",
                image.layer
            )));
        }
        let i = id as usize;
        let existing = if id < count {
            Some(self.slot(i)?)
        } else {
            None
        };
        if image.deleted {
            let Some(mut slot) = existing else {
                return Err(MsegError::NoSuchSlot(id));
            };
            let was_live = !slot.is_tombstoned();
            if was_live {
                slot.set_adjacency(0, self.free_list_head());
                slot.set_flag(flags::TOMBSTONE);
            }
            set_common(&mut slot, id, image);
            self.write_slot(i, &slot)?;
            if was_live {
                self.with_header_mut(|h| {
                    h.set_free_list_head(id);
                    h.set_live_count(h.live_count().saturating_sub(1));
                });
            }
            return Ok(());
        }

        if image.vector.len() != self.dim() {
            return Err(MsegError::DimMismatch {
                segment: self.dim(),
                got: image.vector.len(),
            });
        }
        if existing.is_none() {
            self.ensure_capacity(i + 1)?;
        }
        let old = existing.filter(|s| !s.is_tombstoned());
        let next_free = existing
            .filter(|s| s.is_tombstoned())
            .map(|s| s.adjacency(0));
        let mut slot = old.unwrap_or_else(SlotHeader::empty);

        let same_vector = old.is_some() && same_bits(&self.read_vector(i)?, &image.vector);
        if !same_vector {
            self.write_vector(i, &image.vector)?;
            slot.clear_flag(flags::PQ_TRAINED);
            slot.set_vector_pq(&[0; VECTOR_PQ_LEN]);
        }

        // A damaged block counts as different: the new one is written and the slot repointed.
        let same_text = old.is_some_and(|s| {
            s.text_len_raw() as usize == image.text.len()
                && s.text_len_lz4() as usize <= 2 * MAX_TEXT_BYTES
                && self
                    .read_text_block(text_ref(&s))
                    .is_ok_and(|t| t == image.text)
        });
        if !same_text {
            let tref = self.append_text_block(&image.text)?;
            slot.set_text_ptr(tref.text_ptr);
            slot.set_text_len_lz4(tref.text_len_lz4);
            slot.set_text_len_raw(tref.text_len_raw);
        }

        let same_edges = old.is_some() && self.checked_edges(id).is_ok_and(|e| e == image.edges);
        if !same_edges {
            for a in 0..ADJACENCY_LEN {
                slot.set_adjacency(a, SENTINEL_U32);
            }
            slot.clear_flag(flags::EDGE_OVERFLOW);
            if image.edges.len() <= EDGE_SLOTS {
                for (n, &(target, kind, weight)) in image.edges.iter().enumerate() {
                    slot.set_edge(n, target, kind, weight);
                }
            } else {
                let ptr = self.append_edge_bytes(&crate::graph::edges_to_bytes(&image.edges))?;
                for n in 0..EDGE_SLOTS {
                    slot.set_edge(n, SENTINEL_U32, EDGE_NONE, 0);
                }
                slot.set_edge_overflow(ptr, image.edges.len() as u32);
                slot.set_flag(flags::EDGE_OVERFLOW);
            }
        }

        slot.clear_flag(flags::TOMBSTONE);
        set_common(&mut slot, id, image);
        self.write_slot(i, &slot)?;

        let was_live = old.is_some();
        self.with_header_mut(|h| {
            if id == h.slot_count() {
                h.set_slot_count(id + 1);
            } else if let Some(next) = next_free {
                if h.free_list_head() == id {
                    h.set_free_list_head(next);
                }
            }
            if !was_live {
                h.set_live_count(h.live_count().saturating_add(1));
            }
        });
        if !was_live || !same_vector {
            self.enqueue_index_add(id, &image.vector);
        }
        Ok(())
    }
}

fn set_common(slot: &mut SlotHeader, id: SlotId, image: &SlotImage) {
    slot.set_id(id);
    slot.set_layer(image.layer);
    if image.superseded {
        slot.set_flag(flags::SUPERSEDED);
    } else {
        slot.clear_flag(flags::SUPERSEDED);
    }
    slot.set_created_at(image.created_at);
    slot.set_valid_from(image.valid_from);
    slot.set_entity_bitmap(image.entity_bitmap);
}
