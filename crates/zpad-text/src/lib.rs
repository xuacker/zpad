//! Read-only large-file text storage for ZPad's next text engine.
//!
//! P1 keeps the file mapped and addresses it by byte offsets; it does not
//! copy the document into a `String` or a rope. [`LineIndex`] keeps block
//! checkpoints (line and line-start at every 4 MiB by default), so a random
//! line jump scans only the block around the target instead of storing an
//! offset per line. Editing remains out of scope; `zpad-app` uses this crate
//! for the read-only GPUI virtual view.

mod document;
mod index;

pub use document::{DocumentSnapshot, MmapDocument, TextEncoding};
pub use index::{DEFAULT_BLOCK_SIZE, LineIndex};
