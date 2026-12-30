# M0 engine decision record

Date: 2026-12-12
Status: accepted for M0; revisit when gpui-monaco targets a newer GPUI.

## Question

Can ZPad be rebuilt in Rust on GPUI with a reused code-editor engine, and
which versions are safe to build the rewrite on?

## Environment

- Ubuntu 24.04, Hyprland 0.56 (Wayland) with Xwayland, NVIDIA RTX 2060 +
  AMD iGPU, Vulkan 1.3.
- Rust 1.99.1 (2024 edition), cargo registry through the `rsproxy.cn`
  sparse mirror.
- GTK3, fontconfig, freetype, xkbcommon, Wayland, X11, Vulkan development
  packages installed.

## Candidates

| Candidate | Verdict |
| --- | --- |
| `gpui 0.3.0` (standalone, 2026-12-09) | New and clean, but no editor, folding, find, or diff. The GPUI ecosystem is still pinned to `gpui-pre` snapshots. |
| `gpui-monaco 0.2.0` + `gpui-pre 0.3.8` | Chosen. Monaco-like `TextModel`/`CodeEditor`/`DiffEditor`, rope, tree-sitter, multi-cursor, folding, find/replace, IME, large-file path. MIT. |
| `twrite 0.21` | Good hook/Vim story, weaker on multi-cursor/folding/large files/diff. Kept as fallback. |
| Custom editor core | Most control, but 3-5 months before the rest of ZPad can be built. Not chosen for the rewrite. |

## Pinned versions

```toml
gpui = { package = "gpui-pre", version = "=0.3.8", features = ["font-kit", "wayland", "x11"] }
gpui_platform = { package = "gpui-pre-platform", version = "=0.3.8", features = ["font-kit", "wayland", "x11"] }
gpui-monaco = "=0.2.0"
gpui-monaco-languages = "=0.2.0"
```

Every `gpui-pre*` crate is a snapshot and must stay on the same exact
version. `gpui-monaco` aliases the packages to the names `gpui`,
`gpui_platform` and `sum_tree`, so the resolved graph has one GPUI.

## M0 evidence

- `cargo build -p zpad-app` succeeds on Linux (first build ~5m15s, warm
  rebuild ~3-5s).
- A window opens and renders text on both backends:
  - Wayland: `target/debug/zpad` with `WAYLAND_DISPLAY=wayland-1`.
  - X11/Xwayland: `env -u WAYLAND_DISPLAY DISPLAY=:1 target/debug/zpad`.
  - X11 logs `XIMClientError: Can't read xim message: Invalid Data ErrorCode: 0`;
    rendering still works, but real IME testing on X11 is still open.
- `cargo test -p zpad-app --test m0_editor` passes 6/6:
  typing/undo/redo, multi-cursor, folding/unfolding, IME composition at two
  cursors, diff computation, find count and scrolling.
- Screenshots: `screenshots/m0-editor.png` (Wayland),
  `screenshots/m0-editor-x11.png` (X11), `screenshots/m0-large.png`
  (500k lines / 31 MB).
- A 500,000-line, 31 MB file opens and renders; the debug build used about
  330 MB RSS in the first seconds (transient GPU allocations included).
  Startup in the debug build was 0.69 s on Wayland and 4.97 s on X11; the
  first GPUI/wgpu initialization dominates.
- Release (`thin` LTO, stripped, 44 MB binary), measured on the same
  machine: 543 ms warm startup on Wayland and 559 ms on X11 with a small
  file; 905 ms with the 500k-line/31 MB file. RSS was ~199 MB with the
  small file and ~275 MB with the large one. Startup is above the 300 ms
  target and memory is above the 150 MB target; both need engine/feature
  tuning before the performance claim is accepted.

## M1 shell evidence

- The shell lives in `crates/zpad-app/src/main.rs`; the domain layer is
  `crates/zpad-core` (settings, atomic files, encoding, file open/save).
- `cargo test --workspace`: 22 tests pass (6 engine, 16 core).
- Manual X11 checks with `xdotool`: Ctrl+N creates `untitled-1.txt`, typing
  inserts text, Ctrl+S writes the file atomically, Ctrl+B toggles the
  sidebar. Key interception (`App::intercept_keystrokes`) runs before
  gpui-monaco's Ctrl+N binding, which is necessary because Monaco otherwise
  takes that key.
- Independent settings/data: `~/.config/zpad-rs/settings.json`, 0600, with
  `schemaVersion: 1`.

## M2/M3 slices landed

- `crates/zpad-theme`: all 20 palettes (2 defaults + 18 named) ported from
  the Go seed colours, with the same mix/alpha/contrast derivation and a
  VS Code theme JSON generator for gpui-monaco. The settings overlay lists
  them; One Dark and GitHub Light were rendered and checked.
- `zpad-core::session`: `session.json` stores the workspace root, sidebar,
  saved tabs, scroll positions and active tab; the app restores them at
  launch and saves after tab/open/close/sidebar actions.
- `zpad-core::draft` plus app wiring: unsaved text is written one second
  after the last edit, at most five seconds into continuous typing, under
  `<data>/drafts`; stale copies are removed, saved/closed documents drop
  their copy, and saved-file/untitled drafts restore on launch.
- Editor options now map tab size, spaces/tabs, indent detection, guides,
  auto-close, whitespace, line numbers, soft wrap and large-file
  degradation to gpui-monaco.
- Vim mode is explicitly excluded by the user's latest scope. No Vim
  state machine or input hook will be added.
- M3 completion slices: external-change polling (2 s, reload/keep),
  window file/folder drop, Linux single-instance Unix socket forwarding,
  workspace right-click New File/New Folder/Rename/Delete with an
  in-window name prompt, and text tools (JSON, Base64, MD5, line numbers).
- `zpad-core::files`: a lazy workspace tree with the Go ordering rules
  (directories first, natural numeric names, hidden/noise filtering); the
  sidebar renders it and opens files/expands folders.
- Release measurements with themes/session/drafts/tree: warm start 748 ms,
  RSS ~193 MB; still above the 300 ms / 150 MB targets.
- `crates/zpad-app/src/languages.rs`: 24 ZPad languages added as Monarch
  tokenizers on top of gpui-monaco-languages' nine tree-sitter grammars,
  covering the remaining file associations (Go, Python, C/C++, JVM, Swift,
  Dart, C#, Ruby, Lua, PHP, shell, SQL, R, Protobuf, GraphQL, HCL, Nix,
  Zig, Dockerfile, Makefile). Go highlighting was screenshotted.

## Performance passes (M5)

- **Language registry**: the nine bundled tree-sitter grammars compile their
  queries in ~300 ms. The window now opens on a Monarch-only startup
  registry; the full registry is built in a background thread and installed
  with `set_language_registry` (which re-resolves all models) only when a
  bundled-language file is opened. Go/plain-text sessions never pay for it.
- **GPU driver scope**: wgpu enumerated every Vulkan ICD and EGL vendor at
  startup, mapping the software rasterizer, both laptop GPUs and their
  compilers (over 100 MB). Startup now restricts `VK_ICD_FILENAMES` to the
  GPU with a connected DRM output and skips EGL vendor enumeration.
  `ZPAD_NO_GPU_RESTRICT=1` restores the stock behaviour.
- **Rope chunks**: `gpui-monaco-text` is vendored with `CHUNK_MAX` raised
  from 256 B to 4 KiB, cutting per-chunk and sum-tree overhead for a 20 MB
  document. `malloc_trim` runs after large opens and after the background
  registry lands, returning transient decode buffers to the OS.
- **Search**: scans text snapshots on the background executor, groups rows
  by document, caps at 200/file and 2000 total, and cancels via an atomic
  flag plus a generation check.
- The full measurements and remaining gaps are in
  [`benchmarks.md`](benchmarks.md).

## Large-file engine: P0 audit and P1 foundation

P0 against the vendored `gpui-monaco 0.2.0` / `gpui-monaco-text 0.2.0`:

- `TextModel` holds a concrete `Buffer`, whose `Rope` copies the whole text
  into 4 KiB chunks. `TextModel::new(&str)` therefore needs the complete
  string before the model exists.
- About 400 `CodeEditor`/model call sites use `Rope` directly (chunks,
  summaries, points, anchors), so a high-level document trait cannot replace
  the buffer without changing the editor's hot paths.
- Undo records keep `old_text: String` and `new_text: String` per edit; a
  large replace would duplicate the replaced range until the undo stack is
  piece-aware.
- The actual public API has `text()` (full copy) but no `line_content`,
  `lines_content`, `find_matches` or model-level `line_count`; the rope's
  line count is `u32`.
- Tokenization is already disabled above 20M characters or 300k lines, so
  large files must rely on visible-block lexing, not a full tree-sitter tree.
- The app's open path is still `read_to_end -> decode String -> Rope`, with a
  200 MB/500k-line hard limit, so 1 GiB cannot use it as-is.

P1 is the new `crates/zpad-text` crate: a read-only, UTF-8/BOM mmap document
plus a two-level line index. It is deliberately independent of GPUI so the
1 GiB numbers can be measured before touching `TextModel`/`CodeEditor`.
See `docs/benchmarks.md`: 1 GiB opens in 0.03–0.04 ms, the first 100 lines
need no index, a background full index takes 148–157 ms with a 6 KiB
checkpoint table, random line jumps are 0.44–0.46 ms p95, and peak RSS is one
file size (~1.0 GiB of file-backed mmap, not multiple heap copies).

P2 adds `crates/zpad-search`: literal `memmem`, Aho-Corasick for multiple
literals, and `regex-automata` for regex, all over the mmap snapshot. Results
carry byte offsets and the snapshot version; `is_current` rejects stale
worker results. Literal/multi scans cancel between 8 MiB chunks (about
10.5 ms latency); regex cancels between matches. On 1 GiB: ~85 ms literal
full scan, 270–283 ms for 100 patterns, 67–90 ms regex, and 0.1 ms for a
2000-hit capped scan, with no text copies.

## Large-file virtual view decision

The proposed P3 (`Rope` storage enum + Piece Table + piece-aware undo +
`TextModel` adapter) was rejected as too invasive. About 400 editor call
sites, anchors/summaries, token snapshots and the current `String`-based undo
records would all have to change, and the normal editing path would pay for
a backend it does not need.

The accepted trade-off is a read-only virtual view for files at or above
the configured threshold (default 20 MB, range 1–200 MB):

- The existing `TextModel`/`Rope` path remains byte-for-byte the normal
  editing path. There is no storage enum, no Piece Table and no extra
  dispatch in its hot loops.
- A large tab uses `zpad-text`'s mmap + background `LineIndex` and a GPUI
  `uniform_list` that renders only the visible rows. `zpad-search` scans the
  same snapshot, so search adds no text copy.
- Tabs, status bar, session scroll, external reload and search results are
  integrated at the app layer. The document backend is an enum only at that
  boundary; the editor never sees it.
- Editing, undo, text tools, Diff and Markdown preview are explicitly
  refused for the virtual view. If large-file editing becomes mandatory, it
  should be a separate Piece Table backend with its own benchmarks, not a
  rewrite of the normal rope.
- Evidence: 1 GiB opens to a warm first frame in 165–200 ms (115–199 MB RSS
  while the index starts), the background index validates UTF-8 and finishes
  in 398–460 ms, and 40 visible rows cost 0.45 ms p95. End and a search hit
  near line 16.5M were verified in the running app. The first-frame number is
  below the 300 ms target without touching the editor path.

### Large encoded files

- The mmap path is UTF-8-only, so a large GBK/GB18030/BIG5/UTF-16 file is
  first streamed through `encoding_rs` into a UTF-8 file with fixed 64 KiB
  input and 256 KiB output buffers. Memory therefore does not grow with the
  file size, and the result feeds the same mmap view, search index and line
  index as a native UTF-8 file.
- The conversion cache is `<data>/cache/large-utf8`. Its key hashes the
  canonical path, file length, mtime and encoding; names have a length
  suffix so a hash collision cannot reuse another version. Writes go to a
  temp file and rename into place, and startup prunes the directory
  oldest-first to 2 GiB.
- Detection reads a 1 MiB head for BOM/UTF-16 clues. Files up to the 200 MB
  decoder cap are then validated as UTF-8 in full (streaming, bounded
  carry); invalid files use a non-UTF-8 window for the GB18030/BIG5 script
  tie-break. Files over 200 MB use head/middle/tail samples for speed.
  Inputs over 1 GiB are rejected before conversion.
- The document keeps the original path, encoding, byte size and mtime for
  the tab, status bar, session and external-change polling; only the
  read-only snapshot points at the converted file. Reload revalidates the
  cache key and reconverts when mtime or size changed.

## File workflows and command surface

- `rfd` now uses its GTK3 backend instead of the default xdg-desktop-portal
  backend. The portal backend can block on this Linux/X11 setup when no
  portal service is present; GTK3 dialogs work under both X11 and Wayland.
- Recent files and the 20-entry search history are stored in the independent
  `settings.json`. They are deliberately not in the session file, so they
  survive when session restore is disabled.
- Save As is a first-class command (`Ctrl+Shift+S`) that always asks for a
  path, preserves the document's encoding, updates session/recent files and
  leaves the old file untouched.
- Workspace search reuses the `zpad-search` engine and the workspace tree's
  hidden/noise rules. Files up to 200 MB use the normal decoder (so GBK and
  BIG5 work); larger UTF-8 files use `zpad-text` mmap and a per-file line
  index. Binary, oversized non-UTF-8 and unreadable files are counted as
  skipped.
- ZPad now has one command registry backing `Ctrl+Shift+P`, an application
  menu and the editor actions. Line sort/duplicate/join/trim/move/copy/delete,
  case transforms and go-to-line call gpui-monaco's existing default actions
  rather than reimplementing cursor semantics.
- BIG5 is a seventh encoding. Detection keeps GB18030 as the default for the
  overlapping byte space and only switches to BIG5 when its decoded text has
  a clear traditional-script signal; ambiguous files can be reopened manually.

Non-UTF-8 large files remain in the encoding phase; files below the old
200 MB cap can still fall back to the existing decoder.

## Auto-save, replace and large-view interaction

- Auto-save is opt-in. The edit subscription starts a 1200 ms timer and
  still writes draft recovery data; the save worker rechecks the document
  id, generation, saved model version, path, read-only/large flags and size
  limits before writing. A metadata change on disk pauses auto-save for
  that document (`autosave_conflict`) until a manual save or reload, so a
  background timer never overwrites an external edit. Writes use the same
  atomic `file::save` path, encoding and permissions as manual saves.
- Workspace replace is preview-first. The preview is built off the UI
  thread with the workspace skip rules, a 64 MiB per-file cap, and skips
  documents with unsaved edits. Applying revalidates size and mtime,
  decodes with the file's original encoding, rejects a file that changed,
  and atomically replaces it. The search panel keeps its own preview
  overlay; Enter applies and Escape cancels.
- The large-file virtual view stays read-only but is no longer passive:
  line selection (Shift extends), Ctrl+C (8 MiB cap), Shift+wheel
  horizontal translation, and a debounced find bar over the same
  `zpad-search` snapshot/index. Find caps at 5000 matching lines and
  highlights/reveals the active hit. None of this touches the editable
  `TextModel`/`Rope` path.

## Tabs, fullscreen and shortcut overrides

- The workspace tree opens a single preview slot per pane; double-clicking
  the tab (or its tree row) pins it, middle-click closes, and dragging
  reorders with a live insertion marker. The strip uses GPUI's horizontal
  overflow scrolling and tracks the active tab, so restored sessions and
  narrow windows keep the active tab visible.
- `F11` calls `Window::toggle_fullscreen`; it is a normal command, so it is
  available in the menu/palette and can be rebound.
- Shortcut overrides are stored in `settings.shortcuts` as canonical
  lowercase accelerators (`ctrl-alt-r`). Recording requires Ctrl/Alt/Cmd,
  checks every other command's effective accelerator, supports Backspace
  to disable and Reset to restore the default, and is saved atomically.
  Reserved global bindings (palette, go-to-line, find, workspace find) now
  consult the same matcher, so disabling or remapping them works. The
  palette, application menu, settings list and status bar display a
  normalized label (`Ctrl+Alt+R`) instead of the stored form.

## Rainbow indent guides

- The editor already cycles `editorIndentGuide.background1..6` by nesting
  level, but ZPad themes only defined level 1, so every guide rendered in
  one color. Theme JSON now emits six hues per dark/light palette
  (red, yellow, green, cyan, blue, magenta) with a brighter active variant.
  The inactive alpha is 0.62 and the active alpha 0.92 so lines stay subtle
  without losing adjacent-level separation.
- The toolbar `⇥` button and `Ctrl+Alt+I` flip `showGuides` and update every
  open editor's `GuideOptions::indentation`; the same setting remains in
  Settings. The choice is persisted in `settings.json`.
- Applying unrelated editor settings must preserve the model's detected
  `indent_size`. Resetting it to the settings tab size (4) collapsed a
  2-space file from six guide levels to three; `apply_model_settings` now
  keeps the detected width and only updates tab size/spaces/detection.
  A regression test creates a 2-space nested model, applies settings, and
  asserts the indent size stays 2.

## Split view, snippets and EOL

- Split right/down uses one shared tab list with two active indexes: the
  focused `active` tab and a `secondary` tab. Both panes render their own
  tab strip and editor; clicking a tab in either pane swaps it into the
  focused slot. This gives side-by-side editing and per-pane active files
  without duplicating the document/tab model. The divider ratio is
  draggable between 20% and 80% and stored in `session.json`; independent
  tab sets per pane and cross-pane drag remain future work.
- Snippets live in an independent `snippets.json` (schema 1) with repair,
  0600 atomic writes and 100 groups / 50 per group / 8 KB bodies. The app
  seeds a small starter set, offers a searchable overlay, a four-field
  create/edit form, delete actions and indentation-aligned insertion at
  every cursor as one undo step. Input is append/backspace based rather than
  caret-based, and new snippets go to the first group; group management is
  still open.
- EOL handling now includes CR. `Buffer` detects CR-only text, exports it
  with lone `\r`, and the status bar exposes LF/CRLF/CR. Changing EOL is a
  normal model version change, so the tab becomes dirty and saves with the
  selected ending. `file::line_count` counts CR, LF and CRLF correctly.

## Markdown image cache

- Local raster images are prepared by `crates/zpad-app/src/image_cache.rs`
  before the Markdown renderer sees them. Images whose longest side is at
  most 1512 px keep their original path; larger images within 24 MP are
  decoded once, resized with Lanczos3 and written to
  `<data>/images/cache` as PNG. Cache names hash the canonical path, file
  length and mtime, so replacing an image produces a new entry.
- The cache is pruned oldest-first to 64 MB after writes and again at
  startup. Files over 10 MB or images over 24 MP still keep their alt text
  instead of being loaded. SVG and unknown/corrupt formats are left to the
  renderer. Decoding is synchronous on the preview path, which is bounded
  by the 24 MP cap.
- Remote `http(s)` images are downloaded by ZPad itself instead of letting
  the renderer fetch a URL. The GPUI snapshot has no HTTP client, so a
  dedicated thread runs a blocking `ureq` request with a 10 s overall
  deadline, a five-redirect cap, an `image/*` content-type check and a
  10 MB body cap (Content-Length and streaming reads are both enforced).
  Accepted bodies are decoded off the UI thread, limited to 24 MP,
  normalized to at most 1512 px and stored as PNG under `remote-<hash>.png`
  in the same 64 MB cache. Until the download finishes, the preview shows
  the alt text; failed downloads never reach the renderer's URL loader.
  Cache keys are URL-based, so a changed remote payload at the same URL is
  reused until the entry is pruned or the cache is cleared.

## Basic hex editor

- Binary files bypass the text decoder with `file::open_binary`, which caps
  the buffer at 64 MB and rejects directories before reading. The bytes live
  in `Arc<Vec<u8>>` in a `HexDocument`; the tab renders a GPUI
  `uniform_list` of 16-byte rows with offset and ASCII columns, so only the
  visible rows are built.
- A byte is selected by clicking or arrow/Home/End navigation. Hex digits
  replace the selected byte directly (two nibbles, with the first shown as
  `A_`), and Enter/double-click opens the existing prompt for a 1–2 digit
  hex value. Edits mark the tab dirty; Save uses `file::save_bytes` and the
  same atomic 0644 path as text saves. No insert/delete or byte search is
  implemented in this basic version.
- Hex documents are deliberately excluded from text find, Diff, Markdown
  preview, text tools and drafts/auto-save; external-change reloads reread
  the raw bytes. Session restore reopens binary paths through the same
  detection path.
- The toolbar `0x` button and `Ctrl+Shift+H` convert the active tab in place.
  Text-to-hex encodes the current buffer with the document encoding (so
  unsaved text edits are visible as bytes); hex-to-text runs encoding
  detection and keeps hex mode if decoding fails. The document slot, path,
  dirty state and tab position are preserved, and the text model/editor are
  recreated on the way back. Large files above the 64 MB hex cap cannot be
  converted.

## Gaps to close

- The language registry now has official tree-sitter grammars for the
  highest-frequency languages (Go, Python, C, C++, Bash, SQL, Java, PHP) on
  top of gpui-monaco-languages' nine; the remaining ZPad associations still
  use Monarch tokenizers. Go, Python, C, C++, Java and PHP attach their
  upstream `tags.scm`; Shell has a local function-definition tags query.
  These drive both the Funcs sidebar and the code-outline popup, and are
  covered by `testdata/functions/`.
- ZPad's 20 editor themes are mapped to `gpui_monaco::theme` token rules.
- Markdown preview, cross-file search/replace, auto-save, text tools, Diff,
  image paste, large-view selection/copy/find, custom shortcuts, tabs,
  independent split panes with cross-pane tab drag, snippets with group
  management, basic hex editing, Markdown image cache, fullscreen,
  drafts/session/settings and the app shell are implemented. Full i18n
  (explicitly out of scope), the ImgURL uploader, cross-platform chrome,
  updates/stats and rpm remain. Vim mode is intentionally out of scope.
- The minimap is Monaco-default and must stay off (ZPad has none).
- Startup meets the warm target (182–350 ms); 20 MB steady RSS is 137 MB and
  500k-line steady RSS is 146–147 MB, both under the 150 MB target. The
  500k-line engine-ready benchmark is 74 ms after aligning the benchmark
  with the app's large-file options.

## Library selection review

The editor core is not replaced with Ropey or a second text stack:

- `gpui-monaco-text`'s Rope is already a sum-tree rope with 4 KiB chunks,
  versioned snapshots/patches, anchors and `TextSummary`. Syntax, folding,
  decorations, markers and undo use those features; Ropey would require
  rewriting that layer without addressing a measured bottleneck.
- GPUI's wgpu backend already uses cosmic-text for fontdb and shaping, and
  `gpui-pre`'s TextSystem owns layout/caching. Adding cosmic-text directly
  (a second version) or Parley would duplicate or replace that stack.
- tree-sitter is already integrated, with official Go/Python/C/C++/Bash/SQL/
  Java/PHP grammars plus Monarch for the remaining associations. Syntect is
  not added: it is a third highlighter with extra theme/grammar and startup
  cost.
- `zpad-search` already uses memchr, aho-corasick and regex-automata over
  mmap snapshots; `zpad-text` uses memmap2/memchr. No search core is added.
- unicode-segmentation is already used by gpui-monaco for grapheme-aware
  editing. unicode-width is not used for rendering because GPUI shapes real
  glyphs and uses their measured advances.
- `notify` and the independent mmap/index large-file path are already in
  place. Tokio, crossbeam-channel and parking_lot are not added: GPUI has its
  own executor, file work uses dedicated/background threads, and snapshots
  avoid shared mutable hot state.
- GTK4/egui/Slint/Iced are not adopted: switching GUI would discard the
  working GPUI + gpui-monaco editor, IME and virtualized rendering for no
  measured gain.

Additional small, focused dependencies were adopted:

- `rayon` parallelizes workspace search and replace preview in bounded
  64-file batches, merging in sorted path order. Decoded files above 4 MB
  are serialized so peak memory does not scale with the thread count.
  Release benchmark: 3,000 files / 1,200 hits, 11.1 ms parallel vs 27.5 ms
  sequential.
- `chardetng` is a tie-break only when GB18030 and BIG5 both decode and the
  script bias is neutral; its answer is restricted to the encodings ZPad can
  save. BOM/UTF-16 detection and the traditional-script preference remain
  custom, and manual Reopen is still the final override.
- `serde_yaml` and `toml` parse and re-emit YAML/TOML for the text tools;
  `trash` moves deleted workspace-tree entries to the desktop recycle bin.
- `qem` 1.1.1 is an opt-in second engine for huge files, not a replacement
  for TextModel or gpui-monaco. Normal documents keep the existing
  patch/anchor/decorations/Monaco stack. Qem owns a single-threaded
  `DocumentSession` (Send, not Sync) behind a viewport/cursor adapter; it is
  selected at 256 MB by default with a settings override and falls back to
  the read-only mmap view on open failure. Qem is young (1.0 on 2026-11-19),
  so its engine is isolated and its sidecars/snapshot behavior are treated as
  a cache, not a stable data format. Qem snapshots are redirected to the app
  cache with `QEM_TMP_DIR`; hidden `.qem.lineidx`/`.qem.editlog` files may
  remain beside the source.
- `ignore` replaces the hand-written workspace-search directory walk. It
  provides `.gitignore`/`.ignore`, hidden-file and symlink safety plus
  cancellation; the existing include/exclude glob filters and rayon pipeline
  still run afterward.
- `simdutf8` is the fast path for whole-buffer UTF-8 validation in
  `zpad-text` and the large-file sampler/chunk validator. On error or an
  incomplete chunk tail, the code falls back to `std::str::from_utf8` for the
  exact boundary/error behavior.
- Hex inspection keeps the existing byte buffer and 64 MB cap. A new
  dependency-free `zpad-binary` crate provides entropy, fixed-offset magic
  signatures and byte-distribution analysis; `hex_tools` in the app owns
  data-inspector conversion, row decoding and the analysis panel state.
  Analysis runs on GPUI's background executor and is invalidated by edits;
  the inspector follows the cursor and can switch endianness without touching
  the bytes.
- The vendored `gpui-monaco` DiffEditor gained an `ignore_case` option that
  folds only the comparison copy (UTF-16 length preserved), leaving the
  displayed text and character ranges unchanged. No diff engine was added.
- `merman` 0.12.3 renders Markdown `mermaid` fences headlessly. It lives in
  `zpad-app`, not the vendored Markdown engine: the engine exposes a generic
  code-block callback instead. Only the 13 common families and dagre/
  cytoscape layouts are enabled; ELK (and its EPL-2.0 components) is
  omitted. Merman uses `SvgPipeline::resvg_safe()` (ordinary Mermaid SVG
  still contains `<foreignObject>` in flowcharts), and GPUI's existing
  usvg/resvg 0.46 + tiny-skia stack rasterizes the SVG. A second resvg/
  tiny-skia dependency was deliberately avoided; Merman's PNG export remains
  the fallback if a future SVG feature is not supported by GPUI's usvg.

## Asynchronous open and persistence

Date: 2026-12-14. The UI thread no longer performs file I/O, decoding,
transcoding or `fsync` for ordinary opens, drafts or configuration.

- `open_path_mode` creates the document shell and tab first
  (`push_document_shell`) and records `PendingOpen { generation, cancel }`;
  `start_open` runs `open_worker` on the background executor. The worker
  canonicalizes and stats the path, decides Qem vs mmap vs decoder by the
  configured thresholds, samples the encoding, runs the streamed UTF-8
  transcode for large encoded files, decodes normal files (including line
  counting) and reads text/binary drafts. `finish_open` checks the document
  id and generation, merges a duplicate canonical path into the existing
  document, installs the backend on the same tab, applies a session scroll
  that arrived while loading, and records recent/session state. Closing a
  tab sets the cancel flag; a late result for a dropped document is ignored.
- Qem still constructs its GPUI-bound session on the UI thread because
  `QemState` owns focus/scroll handles. The worker decides the size and
  encoding first; if Qem declines the file, the same tab re-runs the worker
  with `force_large` for the read-only view.
- The mmap path now samples head/middle/tail for the source encoding at every
  size. The previous full-file UTF-8 scan for files up to 200 MB was removed:
  `build_large_index` validates the mapped bytes in full on the index thread,
  so a sampling false positive becomes a visible index error instead of a
  wrong decoder choice. Encodings the samples cannot classify still fall back
  to the whole-file decoder for files up to the 200 MB reader cap.
- `zpad-text::first_lines` takes a byte window and scans at most that much per
  row, returning owned strings. A line longer than the window ends the first
  screen with `…` instead of walking a multi-gigabyte line on the UI thread;
  `line_fragment` marks truncation the same way after the index lands.
- `persist.rs` adds one `zpad-persist` thread for settings, session, draft
  bodies/index and auto-save. The UI stages draft entries in memory
  (`draft::Store::stage`/`stage_remove`/`stage_purge`) and sends cheap
  `BufferSnapshot`s (or `Arc<Vec<u8>>` for hex drafts); the worker builds the
  `String` and performs the atomic write. Auto-save carries the expected size
  and mtime and re-checks them on the worker; a mismatch returns `Conflict`
  so a queued save cannot overwrite an external change. `main` flushes and
  joins the worker after the event loop returns.
- Each install logs `opened text|large|hex|qem document` with the path, byte
  size and `elapsed_ms`. This is the Time-To-Fully-Ready point and is
  deliberately later than the existing `first frame` log, which runs at the
  start of `Render`.
- Still on the UI thread: `TextModel::new`/rope construction (the engine
  builds it through `cx.new`), synchronous settings used by the editor,
  search snapshots for text documents, and per-frame Markdown parsing while
  the preview is open.

## Interactive-latency pass (2026-12-14)

Follow-up to the asynchronous open work. The remaining cost was not disk I/O
but full copies and O(document) work inside `render`.

- **UTF-8 zero copy.** `encoding::decode_owned` moves the read `Vec<u8>` into
  the `String` for UTF-8/UTF-8 BOM instead of `str::to_owned`. BOM removal is
  still one memmove; BOM-less files save a full copy.
- **Single decode for legacy encodings.** `detect_inner` decides the
  GB18030/BIG5 bias and the chardetng tie-break on a 1 MiB window and returns
  the already decoded GB18030 text. `detect_and_decode_owned` reuses it, so a
  GBK/BIG5 file no longer allocates two or three full copies. A BIG5 decision
  from the sample is validated by the full decode and falls back to GB18030 if
  the sample misled it. Files over the sample still get full detection
  accuracy through that validation.
- **Rope off the UI thread.** The vendored `TextModel` gained
  `from_buffer(Buffer)`. `open_worker` builds the rope alongside decoding and
  `finish_text` only wraps the buffer into a model. The synchronous
  `add_document` path (new/untitled/recovered drafts) still builds its buffer
  on the UI thread because its input is already in memory.
- **Lazy session restore.** Non-active restored tabs become deferred document
  shells: the tab, path, pin and scroll exist, but no file is read until the
  tab is activated (or has an unsaved draft). `ensure_document_loaded` starts
  the same background open on activation. Startup therefore reads one file per
  pane instead of every restored tab.
- **Virtualized search results.** `search_overlay` renders the result list
  with `uniform_list`; the previous implementation built one element per row
  (up to 2001) on every frame while the panel was open.
- **Statistics off the render path.** `document_statistics` no longer clones
  the text and runs four passes per frame. Counts are computed from rope
  chunks on a worker, debounced by 200 ms, and cached by model version; the
  selection summary stays per-call.
- **Parsed Markdown cache.** The vendored Markdown module exposes
  `parse_markdown` plus `render_markdown_ast_with_outline_and_code`.
  `markdown_preview` caches the localized source, `MarkdownString` and AST by
  `(tab, document version, theme, remote-image revision)`; scrolling reuses
  the AST instead of cloning the text and re-parsing. A finished remote image
  download bumps the revision so the alt text is replaced.
- **Model-snapshot search.** Text search takes
  `Buffer::snapshot()` on the UI thread and searches the rope on the worker.
  Literal queries walk 512 KiB windows with a query-length overlap, so a
  20 MB document is not copied; regex and whole-word queries still build one
  `String`, but on the worker. Results carry the snapshot version and stale
  rows are dropped.
- **Asynchronous manual save.** `finish_save`/`Persist::save` encode and write
  on the persistence worker. Unencodable characters cause a two-phase report
  (worker counts, UI asks, worker re-runs with UTF-8 or `?` substitution)
  instead of blocking the save path. Edits made while the write was in flight
  keep the document dirty and keep their draft. Closing a dirty text tab
  ("Save changes?" → Yes) records the tab and lets `finish_save` remove it
  after the worker lands, so the close cannot race the write; a cancelled or
  failed save clears that request.
- **Metrics.** `first present` is logged on the frame after `first frame`;
  `render` records p50/p95/max over the last 240 frames and logs every 300.
- Still on the UI thread: `render`'s workspace-row collection and command
  filtering, external reload, current-file replace preview, hex/Qem saves,
  and `save_all` (which deliberately reports synchronously).

## Render-path and startup follow-up (2026-12-14)

Second performance pass, after async open and persistence landed.

- **One UTF-8 validation.** `detect_and_decode_owned` checks BOMs and the
  no-BOM UTF-16/32 heuristics, then takes `String::from_utf8(data)` as the
  UTF-8 fast path. The old path validated the whole buffer in `detect` and
  again in `decode_owned`.
- **Bounded legacy detection window.** GB18030/BIG5 tie-breaking used to run
  chardetng over a full 1 MiB sample in both the large-file and whole-file
  paths, which cost 250–500 ms on ambiguous CJK text. The statistical pass
  now uses at most 256 KiB starting at the first high byte, so a long ASCII
  header cannot hide the legacy content. Decoding and script bias still see
  the full sample.
- **One line/EOL pass.** `file::line_stats` counts lines and LF/CRLF/CR in a
  single scan and reports the dominant mixed ending; `OpenedFile` carries it
  so the worker no longer scans the text a second time for the status-bar
  warning. Draft text recomputes the stats in the same place.
- **Aligned large-file threshold.** `large_file_view_mb` is clamped to the
  legacy read-only threshold (`large_file_mb`, default 20 MB), and the default
  view threshold is 20 MB. A file that cannot be edited through the rope path
  now goes straight to the mmap view instead of paying for a full decode and
  rope build. The large view gained **Save a copy**: a background atomic copy
  of the UTF-8 snapshot (the converted cache for encoded sources), then the
  copy opens as a new document.
- **Bounded open concurrency and startup gate.** `OpenLimiter` caps
  concurrent decode/transcode work at three. Opens requested during
  construction (active session tab, CLI file) are queued and start from the
  first `on_next_frame` callback after the window has presented, so decoding
  does not compete with GPUI/wgpu startup. Deferred restored tabs skip the
  per-tab existence stat; the worker reports a missing file on activation.
- **Debounced shell re-render.** Editing still repaints the editor
  immediately, but ZPad's own `notify` is coalesced over 120 ms. This avoids
  rebuilding the toolbar, tabs, sidebar and status bar on every keystroke
  without splitting the shell into child entities yet.
- **Sidebar and command caches.** `files::Tree` carries a revision; the
  flattened sidebar rows are cached by tree revision, filter, expansion,
  selection and inline rename. Command filtering is cached by query.
- **External changes off the UI thread.** The 2-second watcher stats all
  watched documents on the background executor and returns only changed
  entries. The activation check does the same. Dirty documents open an
  in-app Reload/Keep decision; reloads keep their scroll position, discard
  the recovery draft only after confirmation, and reuse the open executor
  with a draftless job instead of reading and decoding on the UI thread.
- **Replace preview off the UI thread.** Current-file text replacement takes
  a model snapshot, computes the count, sample and replaced text on the
  worker, and shows an in-app Replace/Cancel decision. Applying is one model
  edit guarded by the captured model version.
- **Images prepared asynchronously.** Local Markdown images are no longer
  decoded/resized on the render path. The first pass keeps the alt text,
  queues `image_cache::prepare` on the background executor, and bumps the
  preview revision when the cached PNG is ready.
- **In-app decision dialogs.** Unencodable characters, save failure,
  read-only Save As, external change and close-tab discard now render as a
  modal (`DecisionDialog`) handled by clicks, Enter and 1/2/3 instead of a
  synchronous GTK dialog on the UI thread. Closing the app still uses the
  native confirmation because the window-close hook is synchronous.
- **Save All is asynchronous.** Dirty text documents go through
  `start_save` with a batch counter; progress and the final
  saved/failed total are reported in the status bar, while Hex/Qem saves
  keep their existing synchronous paths.
- Not done: the full shell entity split (Sidebar/TabBar/StatusBar/SearchPanel
  as child `Entity` views). The debounced notify removes the per-keystroke
  rebuild; splitting would also isolate scroll/preview/tab chrome updates and
  remains the next architectural step.

## Editor workflow features (2026-12-14)

A second feature pass modeled on notepad--'s strongest text workflows, kept
inside the Rust workspace (no plugins, scripting or C ABI).

- **Column sequence fill.** A four-step prompt collects start, step, base
  (2/8/10/16), zero padding, prefix, suffix and repeat. Multiple cursors
  contribute their own row/column; one range selection fills every line at
  its left column. One `TextModel::edit` call makes the whole fill a single
  undo step. Only the editable text backend accepts it.
- **Bookmarks.** Each document keeps a list of model decoration ids, so
  ranges move through edits instead of sticking to stale line numbers. The
  decoration draws a colored gutter bar, a `●` in the line decoration area
  and a colored line number (five cycling colors). Toggle/next/previous/
  clear/cycle, copy/cut/delete marked lines and invert are commands; search
  results can be turned into marks with Mark All. Text documents only.
- **Navigation history.** Every tab switch, search reveal, Go to Line and
  bookmark jump records the previous editor selections and scroll (or the
  large-view line, Qem cursor/hex offset) before moving. Alt+Left/Right
  restores it; applying an entry suppresses recording.
- **Selection search.** `SearchScope::Selection` snapshots the selected text,
  searches it synchronously (2 MB cap), and maps hit byte offsets and
  line/column back to the document before the normal result list handles
  them. Mark All consumes those rows.
- **Diff commands and blank lines.** Compare Open Tabs, Compare with File and
  Compare with Recent are palette/menu commands; the file and recent flows
  open the target normally and hand it to the existing DiffEditor. A new
  `ignore_blank_lines` option filters whitespace-only lines before the diff
  and maps every changed range and inner change back to the original line
  numbers, so the displayed rows remain correct.
- **CLI location.** `zpad file:line[:column]`, `zpad +line file` and the
  single-instance forwarder set a pending location that is applied when the
  matching document finishes opening.

## Selection drag fix (2026-12-14)

Monaco's text drag-and-drop starts when a press lands inside an existing
selection. ZPad has no drop-target affordance for that gesture, so dragging
from inside a selection kept the old selection highlighted and the pointer
appeared to be selecting ahead of the cursor. `editor_options_for` now sets
`drag_and_drop: false`; every press-and-drag rebuilds the selection from the
press point. Zero-width/invisible Unicode highlighting is opt-in through
`Settings.highlight_invisible` (default off); ambiguous lookalike characters
are not highlighted. External file drops and tab/folder drags are unaffected.
Automatic word and occurrence highlighting is also disabled
(`occurrences_highlight: Off`, `selection_highlight: false`); clicking text
only places the caret. `Ctrl+D` and select-all-occurrences still work because
they are explicit commands.

## Block selection mode (2026-12-14)

The editor already had Monaco's column selection (one cursor per row, block
copy/paste metadata, middle/Ctrl+Shift drag). ZPad now promotes it to an
explicit mode instead of relying on the global `column_selection` setting.

- `Ctrl+Shift+B` toggles `block_mode`; the status bar shows `▦ BLOCK` and
  the rectangle's row × column size. Escape collapses to the primary cursor
  and exits; switching tabs or opening a new tab also exits.
- `Ctrl+click` still adds a cursor. In block mode a `Ctrl+drag` records the
  press position (model position + visible column) and calls
  `column_select_between`, so the rectangle starts at the press rather than
  the current primary cursor. Plain or Alt drag remains a normal selection;
  middle drag and Ctrl+Shift drag keep their existing behavior.
- The editor's drag-and-drop gesture is disabled for the Ctrl block drag, so
  dragging over an existing selection does not move text.
- Typing/backspace/delete and the existing block clipboard paths work on the
  per-row cursors. New commands collapse each row to its left or right edge
  (Insert at Left / Append at Right), delete the selected block as one
  `TextModel::edit`, and indent/outdent through the existing multi-cursor
  line actions.
- Only editable `TextModel` documents accept block edits. Short or empty
  lines clamp to their line end; virtual spaces, a rectangle outline and
  wrapped-view block semantics remain future work.

## Command palette wheel isolation (2026-12-14)

GPUI resolves `ScrollWheelEvent` against every hitbox under the pointer, not
just the frontmost one, so that a wheel over a popup can still find the outer
scroll container. That also let a wheel over the command palette scroll the
editor behind it. The palette backdrop now calls `occlude()`, which removes the
editor (and every other element behind the backdrop) from the scroll hit test;
the wheel reaches the palette list only. While the palette is open the global
Ctrl+wheel font zoom and Shift+wheel large-file horizontal scroll are skipped
as well, because those capture-phase handlers are position-independent.

## Editor font resolution and rectangular block selection (2026-12-15)

An empty `font_family` means "System Monospace", but ZPad unconditionally
passed the hard-coded `JetBrains Mono` family to GPUI. On hosts without that
exact family, GPUI silently falls back to the proportional system UI font
(Noto Sans here). Every glyph then has a different advance, so the same
character columns render at different x positions on each line and a block
selection, and the block copy pasted into the editor, looked jagged.
Startup now records the installed families once and resolves an empty or
missing configured family to the first installed monospace candidate
(JetBrains Mono, its Nerd Font Mono variants, Lilex, Cascadia Mono, DejaVu
Sans Mono, Liberation Mono, ...). Block selections on monospace text now
render as a strict rectangle with identical x extents on every row.

## Settings toggle clicks (2026-12-15)

Every settings On/Off pill used its visible text as its GPUI element id, so
all "On" pills shared one global element id and all "Off" pills shared
another. GPUI keeps click state (`pending_mouse_down`) per global element id;
on mouse-up the capture pass of the first painted button sharing the id clears
the shared pending click before the clicked button's turn, so only the first
"On" and first "Off" pills responded. `settings_choice` now takes a unique
static id key for every row, restoring all On/Off and cycle settings pills
(including rows clicked after scrolling).

## Bundled fonts, window state and status bar (2026-12-15)

- `assets/fonts` ships Atkinson Hyperlegible Mono (editor, weights 400-700)
  and Atkinson Hyperlegible Next (UI), both SIL OFL 1.1 with licence texts.
  They are registered through `TextSystem::add_fonts` at startup before font
  resolution; `System Monospace` now resolves to the bundled mono face so
  block-selection columns cannot fall back to a proportional system font.
  The settings font section shows a `0O 1lI 5S 8B` preview in the selected
  editor face/weight.
- `Settings.window` persists logical window bounds and maximized state.
  Startup validates saved geometry against the current displays: an off-screen
  center recenters on the primary display, partially visible windows are
  clamped into the visible work area, oversized windows shrink to fit, and
  the 800x520 minimum size is enforced. Bounds are synced during rendering
  with throttled persistence and a final forced save on close/deactivation.
- The status bar adds clickable `Ln, Col` (opens Go To Line), A-/size/A+
  font zoom, indent-width cycling, Wrap/Numbers/Preview/Autosave toggles and
  a transient `Saved` badge. Secondary items (font group, language, version)
  step aside below 900/960/1180 logical pixels so narrow windows stay legible.

## Navigation, file workflow and four-pane editing (2026-12-15)

- **Tab/window shortcuts.** `Ctrl+Tab` / `Ctrl+Shift+Tab` cycle tabs in the
  focused pane, `Ctrl+PageUp/PageDown` step to the adjacent tab, `Alt+1..9`
  and `Ctrl+1..9` select by index, `Ctrl+Q` quits with an unsaved-changes
  prompt (Yes saves asynchronously, then exits), `Ctrl+Shift+W` closes the
  focused split pane and `F11` toggles distraction-free mode, hiding toolbar,
  tab bars, status bar and sidebar while global shortcuts keep working.
- **File workflow.** CLI parsing accepts several files, directories (opened
  as the workspace), `file://` URLs with percent decoding and `+line` /
  `file:line[:column]` locations; the single-instance forwarder preserves
  `file://` URLs. `File: Reload from Disk (Revert)` confirms before replacing
  unsaved changes. Tab context menus offer close/others/right, copy path,
  reveal in file manager, split right/down, move to the next pane and
  pin/unpin. Recent files/folders show relative times (`3 min ago`,
  `Yesterday`), timestamp/delete metadata is persisted, missing entries are
  pruned with their names reported, and session restore reports the missing
  session file basenames.
- **Four panes.** The old fixed two-pane fields became a nested split tree
  (`PaneLayout::Split` with stable split ids and per-split ratios) supporting
  up to four leaves with independent tab collections, active tabs and scroll
  handles. `Split Right/Down` splits the focused leaf, `Ctrl+Alt+arrows`
  moves focus to the geometrically adjacent leaf, tabs drag into any pane
  (tab strip or pane body), and `Close Pane` / the tab-bar close button
  collapses its leaf and its parent split. The session schema adds `panes`
  and a nested `layout` tree while leaving the old left/right fields for
  backward compatibility and migration of the legacy shared-tab session.
- **Block selection.** Block-mode copy now builds a strict rectangle over
  view lines: `block_copy_rows` normalizes row order and visible columns,
  slices with tab/CJK-aware visible-column mapping, and pads short/empty rows
  to the common width. Selection painting uses one uniform rectangle (virtual
  cells past line ends) and cut skips empty row selections instead of
  deleting whole lines. With soft wrap enabled, selection rows are visual
  view lines (each wrapped segment participates) rather than model rows;
  this is the documented semantic choice. Tests cover short rows, reversed
  drags, wrap segments, CJK boundaries and tabs.
- **Markdown preview sync.** Preview toggling now shows the editor and
  preview side by side. Editor `ScrollChanged` events push the normalized
  scroll ratio into the preview scroll handle continuously, and the preview
  wheel handler mirrors its offset ratio back into the editor while
  suppressing echo updates via the last-synced ratio.
- **Status bar and saving.** Word/char counts are computed off the UI thread
  by the shared stats worker/cache and invalidated by model version. The
  active path is middle-truncated and click-to-copies; tab strips expose
  left/right scroll controls and consume horizontal wheel scrolling. Text
  menu adds Undo/Redo/Select Line/Select All and ZPad host actions for
  bookmark, hex and Markdown preview. Atomic writes follow symlinks to their
  target (keeping the link in place), preserve all 12 permission bits
  including setuid/setgid/sticky, treat permission-readonly files as
  read-only on open and save (prompting Save As), and report read-only edit
  attempts in the status bar.

## Local history, EditorConfig, formatting and file clipboard (2026-12-16)

- **Local history.** `zpad-core::history` stores raw old file bytes as SHA-256
  content-addressed zstd blobs under `<data>/history/objects`, with a
  newest-first `index.json` pruned by per-file versions, age and total
  compressed capacity. The persistence worker captures old bytes before
  manual and auto saves; the workspace replace worker captures them before
  writing. Blobs and the index are mode 0600 and written atomically; identical
  old bytes are deduplicated, files over the configured size limit are skipped
  with a status note, and blobs referenced by active transactions are
  protected from pruning. The History sidebar tab lists entries for the active
  file; a preview worker decodes the blob, normalizes LF and computes line
  hunks with `similar`; Restore hunk/Entire File applies an undoable model edit
  only if the model version still matches the preview.
- **Workspace replace transactions.** `apply_replace_preview` stores before
  and after blobs, writes each file atomically, and records a transaction with
  per-file applied/error state even on partial failure. `transactions.json`
  keeps the last 20; undo checks each current file hash against the recorded
  after hash, restores exact before bytes through the atomic helper, records
  the replaced content as normal history, and leaves conflicts untouched for
  a later retry. The transaction modal shows the query, stats, file list and
  per-file status and can trigger undo. Preserve case maps all-upper,
  all-lower and Title match casing onto the replacement (including expanded
  regex captures) in both current-file and workspace replace.
- **EditorConfig and language defaults.** `zpad-core::editorconfig` parses
  root/inheritance and globs into a regex matcher, resolves properties and
  applies save-time trailing-whitespace/final-newline transforms. Model
  options use manual choice > EditorConfig > language override > global;
  EditorConfig EOL and charset are applied when a document is installed,
  `max_line_length` becomes an editor ruler, and the status bar reads the
  active model's effective tab width/insert-spaces. Built-in language
  overrides are serialized in settings.json and can be edited there.
- **Formatting.** `zpad-core::formatter` ported Winc's external formatter
  model: a preset catalogue (rustfmt, gofmt, Prettier, Biome, Oxfmt, Black,
  Ruff, ClangFormat, swift-format, SwiftFormat, Taplo, shfmt,
  google-java-format, Fantomas, jq, xmllint), project-marker auto detection
  (`.prettierrc`, `biome.json`, `package.json`, `pyproject.toml`,
  `.clang-format`, etc.), per-language selection (`auto`, preset id, `custom`,
  `off`), a global `format_enabled` switch and a `format_on_save` switch.
  Resolution reports installed/missing tools with install hints; commands may
  use `{path}`/`{file}`/`{name}`/`{temp-file}`/`{rust-edition}` (Rust edition
  comes from the nearest `Cargo.toml`/`rustfmt.toml`). argv runs without a
  shell in its own Unix process group with a 10-second timeout, stdin/stdout
  or in-place temp-file IO, and quote-aware parsing. Settings exposes tool
  rows with selection, installed status, resolved preview and Test output;
  command palette actions toggle formatting/format-on-save and jump to the
  formatter selector. Format Document/Selection apply one model edit and keep
  EOL/encoding. Format on save runs in the pre-save path before
  `start_save_raw`; missing or failed formatters set a per-document warning
  surfaced when the save completes, and saves proceed unformatted. Remote
  formatting uses the same selection on the remote host. Settings schema v2
  removes the old materialized default formatter table on migration so auto
  detection takes over while preserving custom commands.
- **Language Server Protocol.** Added the `zpad-lsp` crate (adapted from
  Winc's `winc-lsp`): JSON-RPC framing with bounded frames, child process
  lifecycle with process-group termination, initialize/shutdown handshakes,
  incremental/full document sync, watched-file registration, capabilities and
  protocol decoders for diagnostics, navigation, completion, hover, signature
  help, symbols, code actions, rename, formatting, inlay hints and semantic
  tokens. `crates/zpad-app/src/lsp/` owns the runtime: it only activates when
  requested (toolbar button, `Ctrl+Shift+P` command, or `LSP on launch`
  setting, default off), resolves per-language commands or built-in server
  presets (`lspCommands`), project roots with Cargo/Go/Python/TypeScript/LaTeX
  markers, executable lookup/hints, shares server processes by
  root/program/argv/env/init-options key, syncs open local documents
  incrementally, pushes/pulls diagnostics into gpui-monaco markers and stores
  problems/logs for the Language Servers panel. gpui-monaco providers bridge
  the runtime into completion (+resolve), hover, definitions and references,
  highlights, signature help, document symbols, code actions (+resolve and
  command execution), rename, formatting, inlay hints and semantic tokens
  (legend remapping). The settings schema gains `lsp_enabled`,
  `lsp_inlay_hints`, `lsp_initialize_timeout` (5–600 s, default 15),
  `lsp_commands` and `lsp_servers` (`settings`, `initializationOptions`,
  `env`); Settings exposes them with language/server rows, installed badges,
  and JSON/env prompt editors. Formatting falls back to the language server
  when no external formatter resolves. Remote documents stay on local
  external formatters; LSP servers run on the local host for local files.
- **Save line endings and file operations.** `BufferSnapshot::to_string()`
  derefs to the LF rope, so the persist worker now serializes with
  `snapshot.line_ending()`; this keeps CRLF/CR intact for EditorConfig and
  normal saves. `zpad-core::files::copy_path` recursively preserves
  permissions and symlinks; sidebar Copy/Cut/Duplicate/Paste use it with
  collision-safe names, cross-filesystem cut fallback and open-document
  rebasing. Context menus use an occluding backdrop with `on_click` close (and
  Esc) so menu rows receive clicks reliably.
- **Not included now.** Multi-root workspaces remain optional and are
  deferred; a future multi-window implementation can carry independent
  workspaces.

## Compare sources, workspace symbols, read-only Git and language settings (2026-12-16)

- **Generalized compare.** `DiffSource` (open document, saved disk bytes,
  local history entry, Git HEAD) feeds `build_diff`; `CompareState` keeps the
  normalized snapshots, editable target doc ids/versions and
  `history::diff_hunks` hunks. `DiffHunk` now carries new-side byte ranges so
  hunks can transform in both directions; stale targets are refused. The
  history sidebar is cross-file (`All files`/`This file`) and opens read-only
  `history://` virtual tabs with `path: None`, so they never save over or
  restore as the live file; tab language comes from `language_path`.
- **Workspace symbols and references.** `languages::workspace_symbols_for_text`
  bypasses the editor by running the same tree-sitter `tags.scm` queries
  (`go`, `python`, `c`, `cpp`, `shell`, `java`, `php`) with a thread-local
  compiled-query cache. The UI scans supported workspace files off-thread
  using the existing ignore-aware file walker, reuses unmodified files from an
  in-memory mtime/size cache, filters with prefix/subsequence scoring, and
  jumps via the existing pending goto path (also works for already-open
  files). Find References reads the identifier under the cursor and opens
  workspace search with whole-word/case options.
- **Git read-only.** `zpad-core::git` never parses `.git` and never invokes a
  shell: `repo_for_path`, `file_status`, `head_text` run `git -C ...` inside a
  timeout with `GIT_TERMINAL_PROMPT=0` and `GIT_OPTIONAL_LOCKS=0`. Status
  refreshes are debounced/generation-guarded; markers are decorations per
  document, clicking resolves the covering hunk and applies the same undoable
  replacement as history restore. HEAD freshness is approximate to the last
  refresh; an external commit is picked up on the next tab switch/save.
- **Settings UI.** `effective_settings_view` mirrors `document_prefs`
  precedence (manual tab override > EditorConfig > language override >
  global) for display. Override cells cycle optional fields and call the
  normal `editor_preferences_changed` path. Formatter test runs the configured
  argv through `formatter::run` off-thread and keeps only a bounded preview of
  stdout/error in `FormatterTestState`.

## UI responsiveness pass (2026-12-16)

- **Off-thread Diff/History/Git.** Compare-side loading (saved bytes,
  history decompression, Git HEAD, snapshot extraction) and hunk computation
  run on background workers with generation tokens; hunk application still
  validates the captured document version. Diff picker sources and history
  sidebar rows are built/cached off-thread, with the history index cached by
  file mtime/length. History snapshots build their rope off-thread before the
  read-only tab is installed. Git caches repository info for five seconds and
  HEAD text by commit OID; edit-driven gutter marker refreshes skip
  `git status` and reuse the cached baseline.
- **Async filtering and limits.** Quick Open pre-computes lowercase
  path/name keys on scan, filters on a cancellable background worker and
  returns at most 80 results from a 50,000-file scan cap. Workspace symbols
  cap scan input (20,000 files / 20,000 symbols) and results (120), reusing
  the existing mtime/size parse cache.
- **Settings cache.** `.editorconfig` resolution runs in the background and
  the effective view is keyed by path, language, manual tab override,
  relevant global settings and language-override fields; render performs no
  filesystem I/O and reopening/saving invalidates the cache.
- **Virtualized sidebars.** Workspace tree, Function List and History rows
  use `uniform_list`; Function List reuses a flattened outline cached per
  tab, and History renders cached row strings. Virtualized row clicks pass
  the event window to `update` (avoiding `WeakEntity::update_in` failures
  inside an active window), and the History Diff button stops propagation so
  it does not also open a read-only snapshot tab.
- **Render fixed costs.** Window titles are only updated on change, command
  palette filtering is lazy, Open Files reuses tab-row names/dirty state,
  visible workspace paths are rebuilt only when the cached row `Rc` changes,
  and hidden Settings rows/sections are skipped.

## Responsiveness phases 1-3 (2026-12-17)

- **Render-time work removed.** Status-bar size/line counts come from rope
  summaries instead of materializing the document text. Markdown preview
  text extraction, local/remote image localization, pulldown-cmark parsing
  and remote URL discovery run on a background worker keyed by document
  version and image revision; stale previews stay visible until the new AST
  arrives. Large previews (>48 top-level blocks without Mermaid) use a
  variable-height GPUI `list` and render only visible blocks; Outline jumps
  via block indices, and scroll ratios mirror into the split editor.
- **Virtualized lists and shared row caches.** Diff hunk sidebars and
  History hunk lists use GPUI `list`; History preview lines, Quick Open,
  Workspace Symbol, Command Palette, Code Outline and Settings shortcuts use
  `uniform_list` with explicit selection scroll handles. Workspace,
  History and outline rows hold `Rc`/`SharedString` data and command
  metadata/shortcut labels are cached against the settings shortcut map.
- **Graded background tasks and Git decorations.** `tasks.rs` adds a
  bounded four-thread interactive pool and dedicated blocking threads for
  Git/formatter/open/network/Mermaid work. Quick Open, Workspace Symbols,
  History, Diff, Settings `EditorConfig`, Markdown, search, replace, stats,
  outline and external-change checks use the interactive lane. Git marker
  ranges/options are computed from the rope snapshot on the blocking worker
  (version-checked, capped at 4000 markers); the UI only applies
  `delta_decorations`.
- **GPUI child views and startup.** Toolbar, Sidebar, Status Bar and the
  picker Overlay Host are independent `Entity` views with prop comparison,
  so unrelated root notifications reuse cached subtrees. Quick Open now
  occludes its backdrop so row clicks cannot pass through. Tiny initial
  files (≤256 KiB, at most two) decode before the window's first frame;
  larger files remain on the open worker.
- **Vendored Markdown API.** `gpui-monaco::markdown` exposes detached
  parsing (`parse_markdown_detached`), heading-to-block mapping and
  per-block rendering with selection roots, allowing ZPad to parse off the
  UI thread and build only visible Markdown blocks.

## Decision

Proceed with `gpui-monaco 0.2.0` on `gpui-pre 0.3.8`, vendoring the crate only
when a patch is needed. Do not use Go ZPad data formats; the rewrite owns its
schema and data directory. Linux first; macOS and Windows follow behind a
platform abstraction.

## Remote SSH file editing

- **Same architecture as Winc, independent implementation.** ZPad spawns the
  user's `ssh` binary and speaks a framed binary protocol over stdin/stdout
  to a `zpad-server` helper uploaded on first connect (content-addressed by
  SHA-256 prefix, `exec`ed on the same channel). No SSH library, no remote
  daemon, no listening port; `~/.ssh/config`, agent, ProxyJump and
  `known_hosts` keep working. Host-key questions and password/passphrase
  prompts go through `SSH_ASKPASS` to an in-app modal; credentials are never
  persisted.
- **Remote paths as synthetic URIs.** Remote documents keep
  `ssh://<target>/<abs-path>` in `DocumentState.path` (and `DocumentState.remote`)
  so tabs, language detection, search targets, reveal positions and tree
  rows reuse the existing local code paths. Filesystem, save, watcher,
  editorconfig, git and history operations branch on `is_remote_path`;
  local-only features (local drafts, autosave, history, git markings,
  session restore, replace-in-files, workspace symbols) are skipped or
  refused with explicit messages.
- **Editor keeps the local engine.** Remote opens download bytes on a
  blocking task, run the same encoding detection/decoding and build the same
  rope/editor; large files are capped (64 MB text, 64 MB hex). Saves snapshot
  the rope, encode off the UI thread, chunk-upload to a temp file on the
  host, fsync and rename atomically; conflict detection compares
  mtime+size and offers Overwrite / Reload / Cancel. Binary files open in the
  existing hex view and save through the same remote atomic save path.
- **Blocking work stays off the UI thread.** Connections, deploy, listing,
  search, exec/format and save run on the blocking task lane; results arrive
  via an async event channel. The server multiplexes requests by id, uses
  read-only worker threads, streams chunks for search/exec, supports cancel,
  and debounces recursive notify events (with a rescan fallback).
- **Watcher and reconnects.** Each remote workspace establishes a server-side
  watch; events refresh opened tree directories and trigger off-thread stat
  checks of open remote documents (clean → reload, dirty → prompt). On
  unexpected connection loss, ZPad removes the connection, marks the UI
  offline and retries the connection up to three times while preserving open
  tabs and the workspace root.
