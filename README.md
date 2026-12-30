# ZPad (Rust + GPUI rewrite)

A Linux-first rewrite of [ZPad](https://zpad.xphub.dev) in Rust on
[GPUI](https://gpui.rs), reusing [`gpui-monaco`](https://github.com/ty-ler/gpui-monaco)
as the code editor engine.

The Go/MyGo implementation in `../zpad-0.9.0` is the behavioural reference.
This rewrite has its own data directory and schema; it does not read or write
the Go version's settings, session, drafts, or snippets.

## Status

The app opens on Wayland and X11, embeds a syntax-highlighted editor, and
passes the engine tests (typing/undo, multi-cursor, folding, IME composition,
diff, find, scrolling). Vim mode is intentionally excluded by request.

The current shell has:

- An independent data directory (`~/.config/zpad-rs`) with settings,
  session restore and unsaved-text drafts.
- Quick Open (`Ctrl+P`) fuzzy-finds workspace files, open tabs and recent
  files with keyboard navigation.
- EOL switching from the status bar (LF, CRLF and CR); CR-only files now
  keep their original line endings on save.
- A resizable sidebar (180–360 px, persisted) with refresh, show-hidden,
  reveal-active and close-workspace controls. The sidebar has Files,
  Workspace, Funcs (a persistent tree-sitter Function List with click-to-jump)
  and Home tabs. Open Files lists the focused pane's tabs first, then the
  other pane's. The workspace tree is watched
  with inotify (180 ms debounce), supports Ctrl/Shift multi-selection,
  batch move/delete (Delete goes to the desktop trash), inline rename,
  double-click pinning, and the context menu adds Copy Path (all selected
  paths) and Reveal in File Manager. External file drags highlight the
  drop target.
- 20 themes ported from the Go seed colours. Monaco token themes are
  generated from the same seeds.
- Toolbar, tab bar, sidebar with Open Files/Workspace/Home, status bar,
  empty state, theme picker, soft wrap, Lucide line icons on the toolbar,
  hover tooltips on every toolbar
  icon, and new/open/save/save-as/undo/redo/find.
- Editor font settings: installed font family, size 10–28, line height
  1.2–2.0, weight, ligatures, live apply/persist, Ctrl + wheel zoom, and
  Ctrl/Cmd + `=`, `-`, `0` zoom shortcuts. Settings also expose optional
  invisible-character highlighting (off by default), line
  numbers, tab size/spaces, indent detection/guides, whitespace, auto-close,
  default line ending, hidden files, preview tabs, session restore, drafts,
  sticky scroll, word autocomplete, Tab completion, Ctrl/Cmd-click
  multi-cursor (or Alt-click), column selection mode, minimap and close
  confirmation. The settings panel has a search box
  that filters settings and shortcut rows as you type, and a Reset defaults
  action keeps recent files and the search/replacement histories.
- Indent guides have a toolbar toggle (`⇥`, `Ctrl+Alt+I`) and six distinct
  rainbow colors by nesting level, so adjacent levels are easy to tell
  apart; the cursor block's active guide is brighter.
- Atomic writes; UTF-8/BOM/UTF-16/UTF-32/ISO-8859-1/GBK/GB18030/BIG5/
  Shift-JIS/EUC-JP/EUC-KR/Windows-1251/Windows-1252 save encodings;
  automatic detection (UTF-8, UTF-16/32 with or without BOM, isolated-accent
  Latin-1/Windows-1252, GB18030 with a traditional-script BIG5 tie-break and
  a chardetng fallback for neutral GB18030/BIG5 data) and a manual Reopen
  With Encoding path; UTF-8 validation uses the optional `simdutf8` fast path
  with a standard-library fallback for chunk boundaries and diagnostics; the
  status-bar encoding button offers Save With Encoding, Reopen With Encoding
  and UTF-8 BOM add/remove; mixed line endings warn on open and normalize to
  the status-bar EOL choice; saving previews unmappable characters and can
  substitute `?` or switch to UTF-8; 200 MB / 500k-line / binary limits;
  large-file degradation; read-only handling. Read-only saves and permission
  failures offer an explicit Save As retry.
- Large GBK/GB18030/BIG5/UTF-16 files are streamed with bounded buffers
  into a cached UTF-8 copy (`<data>/cache/large-utf8`, keyed by
  path+length+mtime+encoding, pruned to 2 GiB), then use the same mmap
  virtual view and search as large UTF-8 files. Files up to 1 GiB are
  accepted; the status bar keeps the original encoding, size and path.
- Session restore for saved tabs, scroll positions and active tab, plus
  named session Save As/Load from the File menu or command palette. Draft
  recovery covers saved, untitled and binary/hex documents (1 s idle /
  5 s max); a startup dialog lists leftover drafts with Recover/Discard,
  Recover All and Later. Qem restores its unsaved huge-file edits from the
  engine edit log on open. A persistent recent-files list (20 entries), a
  recent-folders list (10 entries) and search/replacement histories are kept
  independently in `settings.json`.
- Optional auto-save after 1.2 s of idle editing. It skips read-only, large
  and untitled documents, pauses on external metadata conflicts and writes
  atomically through the same path as manual saves.
- Dragging in the editor always creates a new selection, even when the press
  starts inside an existing selection. Text drag-and-drop is disabled so it
  cannot leave the old selection highlighted under the pointer. Clicking a
  word does not highlight it or its occurrences automatically; the explicit
  Select Next/All Occurrences commands remain available.
- Block selection mode (`Ctrl+Shift+B`) turns `Ctrl+drag` into a rectangular
  block selection; typing, delete, copy/cut/paste, Insert at Left/Append at
  Right and indent/outdent work across its rows. `Esc` exits the mode and
  tab switches leave it. Short lines clamp to the line end (no virtual
  spaces).
- Column sequence insertion (`Ctrl+Alt+N`) fills every cursor row or every
  line of a range with a configurable start/step/base/padding/prefix/suffix/
  repeat sequence as one undo step. Five-color gutter bookmarks support
  next/previous, clear, copy/cut/delete marked lines and invert; search
  results can be marked in one action. Back/forward (`Alt+←/→`) restores
  tab, cursor and scroll; the CLI accepts `file:line[:column]` and
  `+line file`.
- The unified search panel adds an in-selection scope and a Mark All action.
  Text diff is available from the palette as Compare Open Tabs, Compare with
  File and Compare with Recent, and can ignore whitespace, case or blank
  lines.
- A lazy workspace tree (with a filename filter that keeps matching files and
  their ancestor folders) and 33 language associations: the bundled
  tree-sitter grammars plus official tree-sitter grammars for Go, Python,
  C, C++, Bash, SQL, Java, PHP, XML and INI, with Monarch tokenizers for the
  rest.
  C, C++, Go, Rust, Python, Java, PHP and Shell expose Function List symbols
  through tree-sitter tags, with fixtures in `testdata/functions/`.
- Files at or above the configurable large-file threshold (default
  20 MB, aligned with the read-only threshold) open in a read-only mmap
  virtual view: only the visible rows are rendered, the full line index is
  built in the background, and grouped search scans the snapshot without
  copying it. Non-UTF-8 files
  are converted once into the cached UTF-8 form first (see above). The view
  supports line/range selection and Ctrl+C, Shift+wheel horizontal
  scrolling, and a debounced find-in-file bar with match navigation.
- At or above the configurable Qem threshold (default 256 MB, 16–65536 MB),
  ZPad first tries Qem as an isolated editable huge-file engine. Qem's
  mmap/piece-table viewport supports line numbers, cursor/selection, typing,
  Backspace/Delete/Enter/Tab, arrows/Home/End/PageUp/PageDown, Ctrl+Z/Y,
  Ctrl+C/X/V, literal Ctrl+F/F3 search, Ctrl+G and save/save-as while keeping
  the source encoding. Qem snapshots are written to
  `~/.config/zpad-rs/cache/qem`; its hidden line-index/edit-log sidecars may
  remain beside the source (engine cache/recovery). If Qem cannot open the
  file, the existing read-only mmap view is used. Normal documents never
  enter the Qem path.
  Editable files continue to use the existing `TextModel`/`Rope` path
  unchanged; at Monaco's 20 MiB / 300k-line thresholds the editor disables
  whole-document scans and syntax features, keeping 500k-line files ready
  in well under a second.
- Binary files up to 64 MB open in a hex view: 16 bytes per row with offset,
  editable hex and ASCII columns, click/drag or Shift+arrow selection,
  `Ctrl+A` select-all, `Ctrl+C` copy as hex, `Ctrl+Shift+C` copy as decoded
  text, and `Ctrl+Shift+X` save the selection as a new file. Direct hex-digit
  entry, Enter/double-click byte editing, Insert/Delete and atomic saves keep
  the existing byte-preserving behavior; Ctrl+Z/Y undo/redo, Ctrl+F searches
  hex bytes or ASCII text (F3/Shift+F3 step hits) and Ctrl+G jumps to an
  offset. The toolbar `0x` button or `Ctrl+Shift+H` switches text and hex.
- The hex data inspector (`Ctrl+I`) reads the cursor as i8–i64, u8–u64,
  f32/f64, with a little/big-endian toggle (`Ctrl+E`).
- Binary analysis (`Ctrl+Shift+A`) runs in the background over the whole file
  or the current selection and shows Shannon entropy/classification, 38 magic
  signatures, printable/null/high-byte ratios and the most frequent bytes.
  The ASCII column can display ASCII, Latin-1, UTF-8, GBK, GB18030, BIG5,
  Shift-JIS, EUC-JP, UTF-16LE/BE and UTF-32LE/BE (`Ctrl+Shift+E`).
- The toolbar `◫` button toggles a split view with independent tab sets.
- **Multi-source compare, history tabs and workspace symbols.** The Compare
  modal sides can be any open document, the saved bytes on disk, a local
  history snapshot or Git HEAD; `Compare: Compare with Saved` /
  `Compare with HEAD` / `Compare with History…` open preselected pairs and
  each side's picker lists every open document plus Saved, HEAD and the active
  file's history versions for arbitrary two-history compares. Each hunk can
  be applied into an editable side (`Apply hunk` B→A, `Revert hunk` A→B) as an
  undoable edit, refusing stale versions. History sidebar defaults to all
  files and can switch to the active file; clicking an entry opens a
  read-only virtual tab (`history://`) instead of only a modal preview, while
  the Diff button keeps the old preview. `Go to Symbol in Workspace…`
  (`Ctrl+Alt+T`) scans workspace files asynchronously with the same
  tree-sitter tags queries used by the Function List, caches results by
  mtime/size in memory, filters fuzzily and jumps to the symbol's file/line;
  `Find References in Workspace` (`Shift+F12`) reuses workspace search from
  the identifier under the cursor.
- **Read-only Git integration.** Controlled `git` CLI calls (`zpad-core::git`,
  explicit argv, no shell, 8 s timeout) provide branch, HEAD and per-file
  status. The status bar shows `Git: <branch>` and `Modified`/`Untracked`/
  `Unsaved`, clicking it opens Compare with HEAD (`Ctrl+Alt+G`). Gutter
  markers show added (+ green), modified (~ blue) and removed (- red) lines
  relative to HEAD for the active buffer; clicking one opens a hunk diff
  overlay with one-click `Revert hunk` (undoable). Stage/commit are left for
  a later command on the same runner; no plugins or C ABI are involved.
- **Graphical language overrides and formatter test.** Settings adds a
  language selector/list with Tab size, Tabs and Soft wrap columns for every
  built-in language; clicking a cell cycles Inherit/2/4/8, Tabs/Spaces or
  On/Off and persists to `languageOverrides`, applied live. An effective
  settings box for the active file shows the winning source per property
  (Manual, EditorConfig, Language override or Global). The formatter section
  shows the selected language's command, Configure… and `Test command`, which
  runs the formatter asynchronously on the active document (or a language
  sample) and previews stdout or the error text.
- **Local file history and replace transactions.** Manual saves, auto-saves
  and workspace replaces store the file bytes being replaced as
  content-addressed, zstd-compressed blobs under `<data>/history/`. The
  sidebar History tab lists snapshots for the active file with source, size
  and relative time; opening one shows a line diff or full preview with
  Restore hunk and Restore Entire File (applied to the open buffer as an undoable
  edit). Settings configure local history on/off, versions per file (20),
  retention days (30), total capacity (2 GiB) and max file size (16 MiB);
  larger files are skipped with a status note. Workspace replace records a
  transaction (query, replacement, preserve-case flag, stats and per-file
  status). `Workspace: Last Replace Transaction…` shows the list and
  `Undo Replace` / `Workspace: Undo Last Replace` restores every file whose
  content still matches the post-replace hash, reporting conflicts for files
  edited afterwards. Replace supports a `Preserve` case toggle for both
  current-file and workspace replace, including regex capture expansion.
- **EditorConfig and per-language defaults.** `.editorconfig` files are read
  from the file's directory upwards to `root = true` with inheritance,
  `unset`, globs (`*`, `**`, `?`, character classes, brace alternation and
  numeric ranges) and the properties `indent_style`, `indent_size`/`tab_width`,
  `end_of_line`, `charset`, `trim_trailing_whitespace`,
  `insert_final_newline` and `max_line_length` (drawn as an editor ruler).
  Precedence is manual per-file status-bar choices, then EditorConfig, then
  per-language defaults, then global settings. Built-in language defaults
  cover Rust/Go/Python/C-family 4 spaces, Makefile tabs, JSON/YAML/TOML 2
  spaces and Markdown wrapping; `languageOverrides` in settings.json can
  override `tabSize`, `useTabs` and `softWrap` per language. Save-time
  whitespace/newline rules apply to manual and auto saves, and the status bar
  shows the active model's effective Spaces/Tabs width.
- **External formatting (Winc-inspired).** `Format: Format Document` and
  `Format: Format Selection` send text to an external formatter via stdin and
  replace the document/selection as one undoable edit, preserving encoding
  and line endings. The preset catalogue covers rustfmt, gofmt, Prettier,
  Biome, Oxfmt, Black, Ruff, ClangFormat, swift-format, SwiftFormat, Taplo,
  shfmt, google-java-format, Fantomas, jq and xmllint. Settings → Formatting
  (search `format` or use `Ctrl+,`) provides a global **Formatting** switch,
  **Format on save**, a language picker and a tool chooser with **Auto**
  (project marker detection such as `.prettierrc`, `biome.json`,
  `package.json`, `pyproject.toml`, `.clang-format`, otherwise the first
  installed tool), any installed-status preset, **Custom command…**, or
  **Disabled**; the resolved command, install hints and a **Test formatter**
  output preview are shown inline. The command palette (`Ctrl+Shift+P`) adds
  `Format: Format Document`, `Format: Format Selection`, `Format: Configure
  Formatter…`, `Format: Toggle Formatting`, `Format: Toggle Format on Save`
  and `Format: Select Formatter…`. Custom commands use quote-aware argv
  parsing with `{path}`/`{file}`/`{name}`/`{temp-file}`/`{rust-edition}`
  placeholders (no shell), run with a 10 s timeout that kills the process
  group, and surface stderr. `format_enabled`, `format_on_save`,
  `formatter_tools` and `formatters` persist in settings.json (schema 2
  migrates v1 defaults automatically). Format on save runs before manual
  saves (Save, Save As, Save All, close/quit save paths) after EditorConfig
  rules; missing or failed formatters are reported in the status bar while
  the unformatted text is saved. Remote documents use the same preset/custom
  selection on the remote host.
- **Language Server Protocol (Winc-inspired LSP).** Off by default: enable it
  for the current session with the toolbar **LSP** button or
  `Ctrl+Shift+P` → `LSP: Toggle Language Servers`, or turn on **LSP on launch**
  in Settings → Language servers to start it on every launch. A local LSP
  client (ported from Winc's `winc-lsp`) runs language servers over JSON-RPC
  stdin/stdout and exposes diagnostics (squiggles, overview ruler, problem
  list), completion with lazy item resolution, hover markdown, signature help,
  go to definition/declaration/type definition/implementation, references,
  document highlights, document symbols, rename with prepare support, code
  actions with lazy resolve and `workspace/executeCommand`, document/range
  formatting (used as the Format Document/Selection fallback when no external
  formatter applies), inlay hints, semantic tokens (full/delta/range), pull
  and push diagnostics, watched files, `workspace/applyEdit`,
  `window/showDocument`, progress and log messages. Built-in server presets
  cover rust-analyzer, rust-glancer, Python (basedpyright, pyright, ty, pylsp,
  ruff), clangd, gopls, typescript-language-server, tsc, oxlint,
  vue-language-server, texlab and lua-language-server, with project-root
  markers, install hints and PATH lookup. Settings → Language servers
  (search `lsp`) configures **LSP on launch**, **Inlay hints**, **Initialize
  timeout** (5–600 s), a per-language server chooser (Auto, built-in presets
  with installed status, Custom command…, Disabled) and per-server JSON
  options (`lspServers`: `settings` for `workspace/configuration`,
  `initializationOptions`, `env`); `lspCommands` maps a language to command
  lines (an empty list disables the language). The toolbar LSP button and
  status bar **LSP** indicator open the Language Servers panel with server
  state/progress, clickable Problems and server logs. Command palette entries
  include `LSP: Toggle Language Servers`, `LSP: Restart Language Servers`,
  `LSP: Show Language Servers`, `LSP: Show Problems`, `LSP: Show Server Log`
  and `LSP: Open Language Server Settings…`. LSP starts with the document's
  project root, tries incremental sync, and stops servers when disabled or
  when the app exits.
- **Sidebar file operations.** The workspace context menu adds Copy, Cut,
  Duplicate and Paste for single or multi-selected files/folders (Cut shows
  Paste (Move)). Duplicates use unique `name copy`/`name copy 2` names with
  permission and symlink preservation; cut/paste falls back to recursive copy
  plus removal across filesystems, rebases open documents, and refreshes the
  tree and session. Copy pastes use a unique copy name on collision and avoid
  copying a folder into itself. Context menus close on outside click or Esc.
- External-change reload/keep, window drag-and-drop, Linux single-instance
  forwarding, and workspace right-click New File/New Folder/Rename/Delete.
- **Tools workbench (`Ctrl+T`).** A standard scratch-pad modal with a
  scrollable tool list on the left and side-by-side **Input** and **Output**
  panes on the right: JSON format/minify, INI/XML/YAML/TOML/HTML formatting,
  HTML minification, YAML/TOML to JSON, recursive JSON key sorting, URL
  encode/decode, Unicode escape/unescape, Unix timestamp conversion,
  Base64, hex encode/decode, MD5 (32/16 lower and upper) and numbered lines.
  Selecting a tool runs it immediately and every input edit re-runs it live;
  errors appear in the Output pane. The input supports multi-line editing,
  selection, cut/copy/paste and word/line navigation; **From Editor**
  loads the selection (or the whole document), **Copy Output** copies the
  result, and **Apply to Editor** replaces the selection (or the whole
  document) as one undoable edit. Input/output are limited to 8 MB. Document
  Statistics reports lines/words/characters/non-whitespace/bytes and the
  current selection; the Character Panel inserts common symbols or any
  Unicode code point at every cursor.
- Markdown preview with GFM rendering, local/remote/data images, local
  links and `#heading` anchors (including GitHub-style `-1`/`-2` fragments
  for duplicate headings), plus an outline that opens on hover (250 ms
  close delay) and can be pinned by clicking Outline. Opening the preview
  starts at the editor's relative scroll position and returning restores
  the editor; each code block has a Copy button. `mermaid`/`mmd` fences
  render natively through Merman (flowchart, sequence, class, state, ER, gantt,
  pie, mindmap, journey, gitGraph, quadrant, xychart and timeline) without
  a browser: Merman emits a resvg-safe themed SVG, GPUI's own resvg/tiny-skia
  rasterizes it at 2x, and a bounded LRU plus off-thread render queue keeps
  preview scrolling responsive. Pending/error diagrams fall back to the source with
  a Copy source action. Remote images are
  fetched by ZPad with a 10 s deadline, five redirects, an `image/*`
  content-type check and a 10 MB body cap; accepted images are normalized
  to PNG with a 1512 px longest side and cached. Local images over 1512 px
  are downscaled into the same app-managed cache capped at 64 MB
  (oldest-first eviction); local files over 10 MB or images over 24 MP are
  not loaded.
- Search from one panel across the current file, open tabs or the entire
  workspace, grouped by file, with case/word/regex options and an automatic
  hex/wildcard interpreter (`48 8B ?? ?? 89`). Current text, large-file, Qem
  and hex documents all show a Find All list; multiline queries work via
  Ctrl+Enter or paste, and the same Replace action covers text, Qem and hex
  bytes. Off-thread scanning, cancellation, recent-query history and
  200/file + 2000 total caps. Workspace walking uses the
  `ignore` crate, so `.gitignore`/`.ignore` rules, hidden/symlink safety and
  cancellation apply before filtering. Workspace searches accept
  include/exclude glob filters (for example `*.rs *.toml` and an Exclude
  field such as `target/* *.bak`). Results collapse per file, can be
  filtered to one file, and have Collapse/Expand all. Workspace search and
  replace preview scan files in bounded rayon batches (64 files; decoded
  files over 4 MB are serialized to cap peak memory), then merge in sorted
  path order so caps and row order stay deterministic. The replace preview
  records a manageable replacement history and has per-file checkboxes, so
  only selected files are replaced. Workspace replace also revalidates each
  file's size/mtime, preserves its encoding and writes atomically.
- A Diff modal with A/B document pickers, 1 MB/20k-line side limits,
  changed-line and word-level highlighting, Ignore whitespace/Ignore case
  switches, hunk navigation, an identical-text shortcut, and Copy/Export
  unified patch.
- Clipboard-image paste to the local images folder.
- Tabs support a scrunched preview slot (single-click in the workspace),
  double-click pinning, middle-click close, drag reorder and horizontal
  overflow scrolling. Tabs can also be pinned; Close All keeps them and the
  pin state survives session restore. The tab context menu offers Save and
  Save As… for the right-clicked tab: Save writes its edits to the current
  path, while Save As saves under the chosen name and rebinds that tab in
  place (same order/position and active pane) so the label updates and
  later saves target the new file. `F11` toggles fullscreen.
- Split view right/down with independent tab sets. Splitting duplicates the
  active tab into the new pane (sharing its document/model but owning its
  editor view); afterwards each pane opens, closes, reorders and restores
  its own tabs. Tabs can be dragged within a pane or across panes, including
  onto an empty tab strip. Each pane keeps its own active tab in the
  session, and closing a pane closes its tabs.
- Snippets: grouped starters persisted in the independent `snippets.json`,
  a searchable insert panel (name/prefix/description/body) with group
  filtering, create/rename/delete group actions, create/edit/delete forms,
  caret-based field editing (arrows/Home/End/Delete), insertion at every
  cursor as one undo step with indentation alignment, and a bounded CRUD
  data layer (100 groups, 50 per group, 8 KB bodies).
- Command palette (`Ctrl+Shift+P`) and an application menu expose Save As,
  Save All/Close All/Reopen Closed/Duplicate, quick open, recent files,
  workspace search/replace, go-to-line, split view, snippets, line
  sorting/duplicate removal, join/trim, line move/copy/delete,
  upper/lower/title case, occurrence/cursor actions, line/block comment,
  indent/outdent/reindent, sticky scroll and code outline through the
  engine's default actions. Every
  registry command has a recorded custom accelerator (Set/Reset, conflict
  checks, disabled state), persisted in the independent settings file and
  reflected in the palette, menu, settings and status bar.
- Linux file dialogs use the GTK3 rfd backend so they work under both X11
  and Wayland without an xdg-desktop-portal service.
- Linux packaging includes an original SVG/PNG icon, a `.desktop` menu
  entry, shared-mime-info associations, and reproducible `deb` + `tar.gz`
  scripts/artifacts under `packaging/` and `dist/`.

Opening is asynchronous: the tab appears immediately and a background
worker performs metadata, encoding detection, decoding, rope construction or
the large-file UTF-8 transcode; closing the tab cancels the remaining work.
The large-file view threshold is aligned with the read-only threshold
(default 20 MB), and the virtual view can save an atomic UTF-8 copy of its
snapshot. Opens are capped at three concurrent decodes, and session/CLI opens
start after the first presented frame. Non-active session tabs are deferred
until first activated. Settings, session, draft, auto-save, manual-save and
Save All writes run on a persistence thread; auto-save re-checks size/mtime
there so a queued write cannot overwrite an external change. Search results
are virtualized, the statistics panel counts off the render path, Markdown
previews cache their parsed AST and prepare local images in the background,
current-file replace computes off the UI thread, and text search runs on a
model snapshot. Editing coalesces shell re-renders over 120 ms, external
changes are statted off the UI thread and reload through the open executor,
sidebar/command rows are cached, and confirmation dialogs are in-app modals.
Diff, History and Git I/O run off the UI thread behind generation/version
checks with mtime/OID caches; Quick Open and Workspace Symbol filter on
background workers with pre-computed lowercase keys and result limits;
Settings resolves `.editorconfig` asynchronously and caches the effective
view; Workspace tree, Function List and History sidebars are virtualized.
Markdown parsing and image localization run off-thread with virtualized
visible-block rendering; Diff hunks, History previews, Quick Open, Workspace
Symbols, Command Palette, Code Outline and Settings shortcuts are
virtualized; Git marker decorations are built off-thread with a bounded
count; interactive and blocking work use separate task lanes; toolbar,
sidebar, status bar and picker overlays are cached GPUI child views; small
initial files load before the first frame.
Each install logs `opened … document` with `elapsed_ms`
(Time-To-Fully-Ready), `first present` follows the first painted frame, and
render p50/p95/max is logged periodically. See
[`docs/decisions.md`](docs/decisions.md).

The remaining parity work is tracked in
[`docs/parity.md`](docs/parity.md): full i18n, the ImgURL uploader,
cross-platform chrome, Qem production hardening/sidecar UX and the
remaining performance targets.

See:

- [`docs/decisions.md`](docs/decisions.md) — engine and version decisions.
- [`docs/parity.md`](docs/parity.md) — the full feature checklist.
- [`docs/benchmarks.md`](docs/benchmarks.md) — startup, memory and engine benchmarks.

## Remote SSH

ZPad can connect to remote hosts over SSH and edit their files with the same
editor, encoding detection, syntax highlighting, search panel, hex view,
formatting and workspace tree as local files. The remote support ports the
remote-SSH feature set of [Winc](https://github.com/DEEIX-AI/Winc) to ZPad's
architecture.

- **Hosts and authentication**: a saved host stores a label, `[user@]host`,
  optional port, optional identity file (`ssh -i`), default folder and server
  directory. Login uses the user's `ssh` binary, so `~/.ssh/config`, agents,
  `ProxyJump`, keys and `known_hosts` keep working. Host-key confirmation,
  passwords and key passphrases are prompted in an in-app dialog through
  `SSH_ASKPASS`; no credentials are written to disk or to `settings.json`.
  Hosts without a saved entry can be reached by typing `user@host[:port]` in
  the Remote picker.
- **Remote picker and folder browser** (`Ctrl+Alt+Shift+R`, the toolbar server
  button, or `Remote: Connect to SSH Host…` in the command palette): filter
  saved hosts, pick one from `~/.ssh/config`, or quick-connect; after login a
  folder browser lists the remote directory with a path/filter input, keyboard
  navigation, and **Open Folder** to set it as the remote workspace. The
  remote badge in the sidebar and status bar shows the active host and
  connection state; clicking it opens the picker.
- **Remote workspaces**: the Workspace sidebar browses the remote tree lazily
  over the connection, with the same context menu as local folders (new
  file/folder, rename, duplicate, copy/cut/paste, recursive folder copy,
  delete). Deletes use an explicit permanent-delete confirmation. Remote
  changes are pushed by a server-side recursive watcher and refresh the tree
  and open documents; clean documents reload automatically, dirty documents
  prompt before overwriting. When the connection drops while a remote
  workspace is open, ZPad tries to reconnect up to three times and refreshes
  the tree afterwards.
- **Editing and saving**: remote text files up to 64 MB open in the normal
  editable editor with automatic encoding detection and EOL handling; binary
  files up to 64 MB open in the hex view and save back through the remote
  atomic save path. Saves are chunked, written to a temporary file on the
  host, fsynced and renamed; a stale modification time/size is reported as a
  conflict with **Overwrite / Reload from Remote / Cancel**. Read-only remote
  files open read-only and Save offers **Save As on remote host**. Remote
  files also support **Save As** to another path on the same host, save
  encoding selection, unencodable-character substitution, external-change
  reload and **Format Document / Format Selection** via formatters installed
  on the remote host (including the global `formatOnSave` option). Local
  drafts, autosave, session restore, local history and Git gutter/compare are
  local-only and are skipped for remote documents; remote tabs are excluded
  from `session.json`.
- **Search and Quick Open**: the search panel's **Workspace** scope searches
  the remote folder on the host (respecting `.gitignore`, hidden-file setting,
  include/exclude filters, case/word/regex options and cancellation) and
  opens or reveals results like local files. Quick Open (`Ctrl+P`) scans the
  remote folder for files. Replace in files and Workspace Symbols are
  deliberately refused with a clear message for remote folders; replace in
  the current remote file (then save) works normally.
- **Remote server**: on first connect ZPad checks the remote system/arch and
  uploads a static `zpad-server` helper into `~/.zpad-server/<digest>/` (or
  the host's configured server directory), then runs it over the same SSH
  stdin/stdout channel (no listening port, no daemon, no extra login). The
  server speaks a framed binary protocol with request multiplexing,
  cancellation, chunked reads/saves, streaming search/exec output and
  directory watch events. Packaged builds ship `zpad-server-Linux-<arch>` in
  `lib/zpad/`; development builds find `target/debug/zpad-server` beside the
  app. `ZPAD_REMOTE_SERVER=<path>` or `ZPAD_SERVER_DIR=<dir>` override lookup,
  and additional files named `zpad-server-<System>-<arch>` enable other host
  systems/architectures. Non-POSIX remote hosts (Windows cmd/PowerShell) are
  not supported; POSIX shells (sh/bash/zsh/fish/csh) work.

Remote host configuration lives in `settings.json`:

```json
{
  "remoteHosts": [
    {
      "id": "host-1",
      "name": "Dev server",
      "host": "user@example.com",
      "port": 22,
      "identityFile": "~/.ssh/id_ed25519",
      "defaultDir": "~/project",
      "serverDir": "~/.zpad-server"
    }
  ]
}
```

Environment knobs:

- `ZPAD_REMOTE_SERVER` — path to a specific `zpad-server` binary.
- `ZPAD_SERVER_DIR` — directory containing `zpad-server*` binaries.
- `ZPAD_SSH` — alternate `ssh` executable (used by tests).
- `ZPAD_ASKPASS_SOCKET` — internal, set only for the askpass helper process.

Backend tests (`crates/zpad-server/tests/remote.rs`) run against the real
`zpad-server` binary; optional real-SSH tests use `ZPAD_TEST_SSH_TARGET`,
`ZPAD_TEST_SSH_KEY` and `ZPAD_TEST_SSH_DIR` (a writable directory on the
target host).

## Build and run

```sh
cargo build -p zpad-app -p zpad-server
./target/debug/zpad                 # Wayland (or X11 when WAYLAND_DISPLAY is unset)
./target/debug/zpad path/to/file
```

`zpad-server` is the remote helper binary deployed over SSH; keep it next to
`zpad` (or pass `ZPAD_REMOTE_SERVER`).

For X11/Xwayland:

```sh
env -u WAYLAND_DISPLAY DISPLAY=:1 ./target/debug/zpad
```

On Linux, startup limits Vulkan to the ICD of the GPU driving a connected
display and skips EGL vendor enumeration, so wgpu does not map every GPU
driver and shader compiler in the process. Set `ZPAD_NO_GPU_RESTRICT=1` to
keep the stock driver selection if your system needs it.

## Tests

```sh
cargo test --workspace
cargo test -p zpad-app mermaid -- --nocapture
cargo clippy --workspace --all-targets -- -D warnings
```

`m0_editor` covers the engine (typing/undo, multi-cursor, folding, IME
composition, diff, find). The binary tests cover Markdown heading anchors and
image paths, open-tab and workspace/cancellable search, recent/search
history normalization, BIG5 detection, and the language registry. The large
fixtures are behind `--ignored`:

```sh
cargo test -p zpad-app --test perf_bench --release -- --ignored --nocapture
scripts/bench-startup.sh all
scripts/bench-search.sh
scripts/bench-1gb.sh
scripts/bench-1gb-search.sh
scripts/bench-1gb-view.sh
```

## Layout

```
crates/zpad-app/       binary, shell, preview, search, diff, tools
crates/zpad-core/      files, encoding, settings, session, drafts, search
crates/zpad-remote/    SSH framing, connection, deploy, server, askpass
crates/zpad-server/    remote helper binary (zpad-server)
crates/zpad-text/      P1 read-only mmap document + block line index
crates/zpad-search/    P2 literal/Aho-Corasick/regex search over snapshots
crates/zpad-theme/     20 themes and Monaco token JSON
vendor/                patched gpui-monaco + rope chunk size
docs/                  decision record, parity checklist, benchmarks
scripts/               startup/RSS, search and 1 GiB engine benchmarks
testdata/              fixtures (generated large files are git-ignored)
```

`zpad-text` is the large-file storage layer: read-only mmap, UTF-8/BOM,
two-level line checkpoints, and 1 GiB benchmarks. `zpad-search` adds literal,
Aho-Corasick and regex search over immutable snapshots with cancellation and
version checks. The app routes files at or above the configurable threshold
(default 20 MB) to a read-only virtual view in
`crates/zpad-app/src/large_file.rs`; normal files never enter that path. Piece Table editing of large files is not part of this phase; the
trade-off is recorded in `docs/decisions.md`.

## License

AGPL-3.0-only, matching ZPad. `gpui-monaco` is MIT and GPUI is Apache-2.0.
Toolbar icons are from [Lucide](https://lucide.dev) and used under the ISC
license; the license text is in `crates/zpad-app/assets/lucide/LICENSE`.
