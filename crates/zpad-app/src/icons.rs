//! Lucide toolbar icons, embedded from `assets/lucide`.
//!
//! Lucide is ISC-licensed; the license text is next to the SVG files. GPUI
//! renders the SVG as an alpha mask and tints it with the element's text
//! color, so the same asset follows every theme without regenerating SVGs.

pub const SIDEBAR: &[u8] = include_bytes!("../assets/lucide/panel-left.svg");
pub const NEW: &[u8] = include_bytes!("../assets/lucide/plus.svg");
pub const OPEN: &[u8] = include_bytes!("../assets/lucide/folder-open.svg");
pub const FOLDER: &[u8] = include_bytes!("../assets/lucide/folder.svg");
pub const SAVE: &[u8] = include_bytes!("../assets/lucide/save.svg");
pub const SAVE_AS: &[u8] = include_bytes!("../assets/lucide/file-down.svg");
pub const UNDO: &[u8] = include_bytes!("../assets/lucide/undo-2.svg");
pub const REDO: &[u8] = include_bytes!("../assets/lucide/redo-2.svg");
pub const FIND: &[u8] = include_bytes!("../assets/lucide/search.svg");
pub const WRAP: &[u8] = include_bytes!("../assets/lucide/text-wrap.svg");
pub const INDENT: &[u8] = include_bytes!("../assets/lucide/indent-increase.svg");
pub const PREVIEW: &[u8] = include_bytes!("../assets/lucide/book-open.svg");
pub const HEX: &[u8] = include_bytes!("../assets/lucide/binary.svg");
pub const OUTLINE: &[u8] = include_bytes!("../assets/lucide/list-tree.svg");
pub const SPLIT: &[u8] = include_bytes!("../assets/lucide/columns-2.svg");
pub const TOOLS: &[u8] = include_bytes!("../assets/lucide/wrench.svg");
pub const DIFF: &[u8] = include_bytes!("../assets/lucide/git-compare.svg");
pub const MENU: &[u8] = include_bytes!("../assets/lucide/ellipsis-vertical.svg");
pub const SETTINGS: &[u8] = include_bytes!("../assets/lucide/settings.svg");
pub const REMOTE: &[u8] = include_bytes!("../assets/lucide/server.svg");
pub const LSP: &[u8] = include_bytes!("../assets/lucide/braces.svg");
