//! ZPad's UI-independent domain layer: data directory, atomic files,
//! encoding detection, settings, and later documents, sessions, drafts,
//! snippets and search.

pub mod atomic;
pub mod data_dir;
pub mod draft;
pub mod encoding;
pub mod file;
pub mod files;
pub mod search;
pub mod session;
pub mod settings;
pub mod snippets;
pub mod texttools;
