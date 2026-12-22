//! ZPad's UI-independent domain layer: data directory, atomic files,
//! encoding detection, settings, and later documents, sessions, drafts,
//! snippets and search.

pub mod atomic;
pub mod case;
pub mod data_dir;
pub mod draft;
pub mod editorconfig;
pub mod encoding;
pub mod file;
pub mod files;
pub mod formatter;
pub mod git;
pub mod history;
pub mod qem_diff;
pub mod search;
pub mod session;
pub mod settings;
pub mod snippets;
pub mod texttools;
pub mod transaction;
