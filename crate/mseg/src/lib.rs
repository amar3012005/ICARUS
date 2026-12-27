//! mneme `.mseg` storage engine.
//!
//! Built on the pure-layout `mseg-format` crate. Provides the mmap-backed [`Segment`]
//! (P2-3), CRUD (P2-4), and the multi-tenant `Shard` (P2-5). This is the I/O + lifecycle
//! layer; the byte format itself lives in `mseg-format` and is spec-locked there.

mod append;
mod crud;
mod graph;
mod image;
mod index;
mod pq;
mod segment;
mod shard;
mod types;

pub use image::{SlotImage, MAX_LAYER};
pub use mseg_format::{flags, MsegError, Result, MAX_TEXT_BYTES};
pub use segment::{
    read_live_texts_read_only, read_live_texts_sealed, ReadOnlyRecord, Segment, SlotId,
};
pub use shard::{DirLock, Form, Shard};
pub use types::{Filter, Hit, MemoryInput};
