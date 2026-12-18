# ZPad Rust/GPUI parity checklist

Status: living document. `[x]` means implemented and verified in the Rust
rewrite; `[~]` means implemented but not yet verified against ZPad; `[ ]`
means not started. Build from Linux first.

## 1. Window and layout

- [x] Single window, initial 1200x800, minimum 800x520 (requested; the compositor may tile it).
- [x] Toolbar 45 DIP, status bar 26, tab bar 34, sidebar tab row 38.
- [x] Toolbar order: sidebar, new, open file, open folder, save, separator,
      undo, redo, find, soft wrap, indent guides, preview, hex, split, tools,
      diff, spacer, menu, settings. Icons are embedded Lucide line SVGs tinted
      with the active theme; Snippets/about/updates remain menu commands.
- [x] Hovering a toolbar icon shows a themed tooltip after 350 ms, with the
      action name and its shortcut.
- [ ] macOS toolbar doubles as title bar, traffic lights (20,14), drag area.
- [ ] Windows/Linux self-drawn 32 DIP menu bar, system buttons reserve space.
- [x] Sidebar: Open Files / Workspace / Funcs (Function List) / Home tabs, a
      draggable 180–360 px
      width persisted in settings/session, refresh, show-hidden,
      reveal-active and close-workspace controls, and a lazy expandable
      workspace tree with natural sort.
- [x] Sidebar menu actions are available as header buttons; reset-width is
      implemented. Open Files orders the focused pane's tabs first, then the
      other pane's, de-duplicating a document shown in both.
- [x] Open Files list shows every open document once and highlights the
      active one. The workspace tree opens files, expands folders, supports
      Ctrl/Shift multi-selection, batch move/delete and inline rename.
- [x] Tree: directories first, natural sort, hidden rules, skip
      `.DS_Store`/`.git`/`.mygo`/`node_modules`, lazy loading, a live
      inotify watcher with 180 ms debounce that refreshes the tree after
      external changes, and a workspace filename filter that keeps matching
      files plus their ancestor directories.
- [x] Tree single-click previews files and toggles folders, double-click
      pins a file open, right-click offers New File/New Folder/Rename/Delete
      plus Copy Path (all selected paths) and Reveal in File Manager.
      Ctrl/Cmd-click toggles selection, Shift-click selects a range, and
      dragging a file/folder or a multi-selection onto a directory moves it
      and rebases open documents. Delete goes to the desktop trash. External
      file drags tint the window while over the drop target.
- [x] Tabs: 32 high, dirty dot, close button and click-to-activate work.
      A workspace single-click opens a preview tab that is reused until it
      is pinned (double-click) or closed; middle-click closes, and the tab
      strip scrolls horizontally when it overflows. Restored session tabs
      are permanent. Tabs can be pinned; a pin marker is shown, Close All
      keeps pinned tabs, and the pin state is saved in the session.
- [x] Tab drag reorder works with a live insertion position, including
      dragging a tab across panes and onto an empty tab strip. Dropping
      files on the bar/editor remains open.
- [x] Split right/down with fully independent tab sets. Splitting
      duplicates the active tab into the new pane (shared document/model,
      separate editor view); each pane then opens, closes, reorders and
      restores its own tabs. Cross-pane tab drag, a close-split control,
      session restore of both tab sets and active panes, and a draggable
      20–80% divider are implemented.
- [~] Status bar shows path, language, EOL, Ln/Col, line count, size, dirty
      state and version. The encoding button opens Save/Reopen With
      Encoding, the EOL button switches LF/CRLF/CR, and the language button
      selects any registered language. The reveal/browser/outline actions
      still need the same treatment.
- [~] An application-menu overlay and `Ctrl+Shift+P` command palette expose
      File/Search/Edit/View commands, with their effective (customizable)
      accelerators. Native File/Edit/View/Encoding/Help and Window menu bars
      are still missing.
- [x] `F11` (View: Toggle Fullscreen) calls the window's fullscreen toggle;
      it is also available from the menu and command palette.
- [x] Settings cover theme, soft wrap, auto-save, the large-file view
      threshold (default 20 MB, aligned with the read-only threshold, 1–200
      MB), font settings, line numbers, tab
      size/spaces, indent detection/guides, whitespace, auto-close, default
      EOL/encoding, hidden files, preview tabs, session restore, drafts,
      close confirmation, sticky scroll, word/Tab autocomplete, multi-cursor
      modifier, column-selection mode, invisible-character highlighting
      (off by default), minimap and recorded shortcuts. A “Reset
      defaults” action restores all settings while keeping recent files and
      both search/replacement histories, and a search box filters settings
      and shortcut rows as you type.

## 2. Editing

- [x] Syntax highlighting: bundled tree-sitter grammars plus official
      tree-sitter grammars for Go, Python, C, C++, Bash, SQL, Java, PHP, XML
      and INI, with Monarch tokenizers for the remaining ZPad associations.
- [x] Multi-cursor, undo/redo, folding and current line work (M0 tests).
- [x] Word autocomplete with Quick Suggestions and Tab completion, a
      Ctrl/Cmd-click multi-cursor modifier (Alt-click is selectable), a
      column-selection mode, and an optional Monaco minimap are exposed in
      Settings. Large/degraded documents disable them.
- [x] A persistent Function List is available from the sidebar's Funcs tab
      (and View: Toggle Function List), using the same tree-sitter document
      symbols as the code-outline popup with click-to-jump. C, C++, Go, Rust,
      Python, Java and PHP use their official `tags.scm`; Shell has a local
      function-definition tags query. Fixtures under `testdata/functions/`
      exercise all eight languages.
- [x] Engine edit actions are exposed in the palette/menu and custom
      shortcuts: select next/all occurrences (`Ctrl+D`, `Ctrl+Shift+L`), add
      cursors above/below (`Ctrl+Alt+↑/↓`), cursors at line ends, toggle
      line/block comment (`Ctrl+/`, `Shift+Alt+A`), indent/outdent
      (`Ctrl+]`/`Ctrl+[`) and reindent. Sticky scroll has a palette toggle and
      a settings switch.
- [x] IME composition works at multiple cursors in the engine tests;
      end-to-end composition with a system input method is still manual.
- [x] Soft wrap maps to the setting and is forced off for read-only, large
      and 500k-line documents.
- [x] Line numbers absolute/relative/off, indent guides and auto-close map
      to editor/model options. Indent guides have a dedicated toolbar
      toggle (`⇥`, `Ctrl+Alt+I`) and six distinct per-level rainbow colors;
      adjacent levels use clearly separated hues, with a brighter active
      guide for the cursor block.
- [x] Whitespace selection/none/all/trailing, tab size 2/4/8 and
      spaces/tabs map to model/editor options.
- [x] Indent follows the file through the editor's `detect_indentation`,
      with the settings as the fallback.
- [~] Markdown Enter continuation is supplied by the editor's Markdown
      language rules; the manual editing-parity pass is still open.
- [~] The engine find widget works (case/word/regex/replace); ZPad
      styling and the exact key bindings are next.
- [x] Go to line (Ctrl+G); in-file next/previous match comes from the
      editor find widget for normal documents and from the large-file find
      bar for the read-only virtual view.
- [~] Read-only, highlight-off, folding-off, soft-wrap-off and draft-skip
      are wired for large/read-only documents; the confirmation prompt and
      exact status text are next.
- [x] Read-only files open read-only with an explicit “read-only, save a
      copy with Save As?” prompt on Ctrl+S. Any save permission/I/O failure
      offers a Save As retry instead of only showing an error.
- [x] Editor font family (system monospace or any installed family), size
      10–28, line height 1.2–2.0, weight Normal/Medium/Semibold/Bold and
      ligatures On/Off. Changes apply live and persist.
- [x] Ctrl/Cmd + `=`, `-` and `0` step the font size by one and reset it to
      13; the toolbar labels the shortcuts where applicable.
- [x] Ctrl + mouse wheel zooms the editor font: one point per physical wheel
      notch, with trackpad pixel deltas accumulated so a gesture does not
      jump through the range. The wheel does not scroll while zooming.
- [~] Shift+wheel scrolls the large-file virtual view horizontally; the
      editable editor's horizontal scroll and pinch zoom remain open.

## 3. Files, encoding, lifecycle

- [x] Multi-file open, folder selection and monotonic untitled tabs work;
      the workspace tree is shown in the sidebar.
- [x] Atomic save (temp, fsync, chmod, rename), existing mode preserved,
      0644 for new files.
- [x] Save As works for any editable document, including an existing path;
      it updates the document path, session, recent files and window title
      while leaving the old file untouched.
- [x] Recent overlay lists up to 20 files and 10 recently opened folders,
      prunes missing paths, opens either kind, and clears both lists; the data
      is independent of session restore.
- [x] Encoding detection order: BOM, UTF-32 without BOM, UTF-16 without BOM,
      valid UTF-8, isolated-accent Latin-1/Windows-1252, then GB18030.
      GBK/GB2312 files are GB18030 subsets and open without mojibake;
      detection names them GB18030. BIG5 is preferred when its decode has a
      clear traditional-script signal; for neutral text chardetng breaks the
      GB18030/BIG5 tie, restricted to encodings ZPad can save. Manual Reopen
      remains available for ambiguous files.
- [x] All fifteen save encodings round-trip in unit tests, including BOM
      handling: UTF-8, UTF-8 BOM, UTF-16 LE/BE, UTF-32 LE/BE, ISO-8859-1,
      GBK, GB18030, BIG5, Shift-JIS, EUC-JP, EUC-KR, Windows-1251 and
      Windows-1252. Japanese and Korean legacy text is auto-detected only
      when chardetng and a script marker agree; otherwise Reopen With
      Encoding is the explicit override.
- [x] The encoding menu adds/removes a UTF-8 BOM for text and hex documents.
      Save previews characters that the target encoding cannot represent
      (code point plus sample) and offers saving as UTF-8, replacing them
      with `?`, or cancelling.
- [x] Reopen With Encoding (asks before discarding edits, then skips
      detection) and Save With Encoding are in the status-bar menu. New
      files default to UTF-8; settings can change the default. Opening a
      non-UTF-8 file records its on-disk byte size, so the external-change
      watcher does not spuriously reload it after two seconds.
- [x] LF/CRLF/CR are detected, shown and selectable from the status bar;
      CR-only and lone-CR text round-trips on save. Mixed-ending files show a
      warning naming the dominant ending; selecting an EOL in the status bar
      normalizes the buffer, and saving uses that choice.
- [x] The 200 MB text cap, directory/binary rejection on the text path,
      configured large-file threshold and 500k-line read-only flag are
      implemented; the prompt currently reports the readonly state rather
      than asking first.
- [x] Binary files up to 64 MB open in a hex editor: virtualized 16-byte rows
      with offset/hex/ASCII columns, cursor navigation and hex-digit entry,
      Enter/double-click byte editing, dirty tracking and atomic
      byte-preserving saves. Click-drag, Shift+arrows and Ctrl+A select byte
      ranges; Ctrl+C copies hex, Ctrl+Shift+C copies decoded text and
      Ctrl+Shift+X saves the selection as a file. The toolbar
      `0x`/`Ctrl+Shift+H` toggle converts the active text document to hex and
      back (text uses the document encoding; undecodable bytes keep hex mode).
      Ctrl+Z/Ctrl+Y undo and redo edits, Insert/Delete add or remove a byte,
      Ctrl+F searches hex bytes or ASCII text (F3/Shift+F3 step hits), and
      Ctrl+G jumps to an offset. Hex docs are excluded from text
      find/diff/preview/text tools.
- [x] Hex data inspector (`Ctrl+I`): i8/i16/i32/i64, u8/u16/u32/u64 and
      f32/f64 at the cursor, with a little/big-endian toggle (`Ctrl+E`).
- [x] Background binary analysis (`Ctrl+Shift+A`) over the file or selection:
      Shannon entropy/classification, fixed-offset magic signatures
      (PNG/JPEG/ELF/PE/Mach-O/ZIP/gzip/PDF/SQLite/fonts/WASM and more),
      printable/null/high-byte ratios and the most frequent bytes.
- [x] The hex ASCII column decodes through ASCII, Latin-1, UTF-8, GBK,
      GB18030, BIG5, Shift-JIS, EUC-JP, UTF-16LE/BE and UTF-32LE/BE
      (`Ctrl+Shift+E`); editing remains byte-based. Multi-byte characters
      use `·` for continuation bytes and `.` for invalid/control bytes.
- [x] Files at or above the configured large-file view threshold (default
      20 MB, 1–200 MB) route to the mmap virtual view before the 200 MB
      reader. UTF-8/BOM maps directly. GBK/GB18030/BIG5/UTF-16 files up to
      1 GiB are streamed with bounded buffers into a cached UTF-8 file
      (`<data>/cache/large-utf8`, keyed by path+length+mtime+encoding,
      pruned to 2 GiB), then use the same read-only mmap view, search and
      background line index. Detection samples the head/middle/tail for
      huge files and fully validates UTF-8 up to the 200 MB cap. The status
      bar keeps the original encoding, byte size and path.
- [x] The virtual view supports wheel/PageUp/PageDown/Home/End scrolling,
      Shift+wheel horizontal scrolling, cross-file search reveal, line/range
      selection with Ctrl+C, and a debounced find-in-file bar (125 ms,
      5000-hit cap) with Enter/↑/↓ navigation. Syntax colouring is
      intentionally absent; the view is read-only.
- [x] Qem 1.1.1 is an isolated editable huge-file engine above a configurable
      threshold (default 256 MB, 16–65536 MB). It owns mmap/piece-table
      documents, background indexing and native legacy encodings; the GPUI
      side renders viewport rows, cursor/selection, typing, Backspace/Delete/
      Enter/Tab, arrows/Home/End/PageUp/PageDown, Ctrl+Z/Y, Ctrl+C/X/V,
      literal Ctrl+F/F3, Ctrl+G and save/save-as. Qem snapshots go to the
      app cache; hidden `.qem.lineidx`/`.qem.editlog` engine sidecars can
      remain beside the source. Normal documents remain on TextModel. If Qem
      cannot open a file, the read-only mmap view is the fallback.
- [x] External changes use inotify watchers on open-document directories,
      a two-second metadata poll as fallback and a check whenever the window
      regains focus. Unmodified documents reload; modified ones ask
      Reload/Keep.
- [x] CLI paths, window file/folder drop and Linux second-instance
      forwarding work; external drags highlight the window while over the
      drop target.
- [x] Linux desktop integration ships a `.desktop` entry and MIME package;
      `install.sh` refreshes both databases and, for non-root installs,
      registers ZPad as the default handler for text and source types
      (`ZPAD_NO_DEFAULT_ASSOC=1` opts out). The deb `postinst` refreshes the
      same caches.
- [~] Linux single instance uses a 0600 Unix socket and forwards paths to
      the running window; Windows/macOS are next.

## 4. Persistence (independent Rust schema)

- [~] Settings schema with schemaVersion, defaults and normalization is
      implemented; several UI controls are not exposed yet.
- [x] Defaults and normalization are unit-tested.
- [x] Recent files and search history persist in `settings.json` (20 entries
      each, deduplicated, empty/missing entries pruned by the UI). Search
      history entries can be removed individually or cleared; recent files
      can be cleared.
- [x] Atomic 0600 writes and corrupt-file backup/fallback are implemented.
- [x] Named sessions can be saved to and loaded from a `.zpad-session` JSON
      file (File menu, command palette); loading closes the current tabs
      after confirmation, restores the root, both panes, scroll positions and
      active pane, and reports missing files. Automatic `session.json`
      restore remains separate.
- [x] `session.json` restores saved tabs, scroll, active tab, sidebar,
      workspace root and both independent split panes (tab lists, active
      tabs, focused pane, axis and ratio). Legacy shared-list sessions are
      migrated by duplicating the remembered secondary tab.
- [~] Missing files are skipped silently and saved tabs restore; a toast
      and empty-pane collapse are next.
- [~] Draft index and one copy per draft at 0700/0600, 1 s idle / 5 s max,
      skip read-only/large/empty untitled. Text drafts store UTF-8; hex
      drafts store raw bytes up to 64 MB, so unsaved binary edits survive a
      crash. Writes are atomic.
- [x] A startup recovery dialog lists text and binary drafts that are not
      already open, with per-entry Recover/Discard plus Recover All, Discard
      All and Later. Path drafts restore into their file; an untitled or
      missing-file text draft reopens as a tab. Qem keeps its own
      `.qem.editlog` sidecar and restores unsaved huge-file edits on open,
      with the status bar reporting the recovery.
- [x] Optional auto-save waits 1.2 s after the last edit, skips read-only,
      large, untitled and over-limit documents, rechecks the document
      generation and disk metadata, pauses on an external conflict and
      writes atomically. Manual save clears the paused state.
- [x] Snippets: independent version 1 `snippets.json`, groups/snippets,
      100 groups / 50 per group / 8 KB bodies / 40-char names, atomic 0600
      writes, repair and malformed-file backup.
- [ ] Stats: install id, schedule, opt-out, no file names/content.
- [ ] Images under data/images/YYYY/MM.

## 5. Feature subsystems

- [~] Markdown preview: source/preview toggle, 1 MB/10k-line cap, 820
      reading width, editor+2 font, 1.6 line height, GFM and code
      highlighting via gpui-monaco's renderer. Local images resolve against
      the document directory (10 MB cap, GPUI cache), and MDX/raw HTML stay
      disabled.
- [x] Preview images: local absolute paths and local SVG work. Remote
      images are downloaded by ZPad (10 s deadline, five redirects,
      `image/*` content-type check, 10 MB body cap) and stored locally, so
      the renderer never fetches a URL itself. Local files over 10 MB,
      remote/local bodies over the byte caps and images over 24 MP are
      rejected. Accepted images are normalized to a 1512 px longest side as
      PNG in an app-managed cache pruned to 64 MB oldest-first; data URIs
      over 10 MB show their alt text.
- [x] Preview links: `#fragment` headings scroll the preview, web/mail open
      externally, and local paths open in ZPad; `javascript:` is never run.
- [x] Outline: headings are parser-derived (ATX, setext, blockquotes; code
      fences excluded) with a real scroll anchor per heading, a 280 x 420
      panel, click-to-jump, hover open with a 250 ms close delay and
      click-to-pin. Duplicate headings get GitHub-style unique `-1`/`-2`
      fragments, so every outline entry and `#fragment` link resolves to its
      own heading. Opening the preview starts at the editor's relative
      scroll position, returning restores the editor, and every code block
      has a Copy button.
- [x] Mermaid fences render natively through Merman 0.12.3 with an explicit
      resvg-safe SVG pipeline. GPUI's built-in resvg/tiny-skia rasterizes at
      2x through a bounded LRU cache and a two-worker background queue;
      flowchart, sequence, class, state, ER, gantt, pie, mindmap, journey,
      gitGraph, quadrant, xychart and timeline are enabled. Host themes
      (Studio light/dark plus the editor background) are part of the cache
      key, pending diagrams show a placeholder, syntax/render errors keep
      the source visible, and Copy source is always available. Limits are
      128 KB per diagram, 64 diagrams per preview, a 64-job queue, a
      96 MB/64-entry cache and a 780x2048 logical raster cap. No Node.js,
      Chromium, ELK layout or standalone resvg dependency is used.
- [x] Search: one panel serves the current file, the current selection, all
      open tabs or the entire workspace, with case/word/regex and an
      automatic hex/wildcard interpreter (`48 8B ?? ?? 89`, `0x48 0x8B`,
      optional `0x` toggle).
      Current text, large-file, Qem and hex documents all produce a Find All
      result list; queries can span lines (Ctrl+Enter or paste). Caps are
      200/file and 2000 total, results grouped by file header, scans off the
      UI thread, cancellation, ↑↓ navigation, Enter to reveal, and a
      persistent 20-query history. Workspace replacement is previewed,
      checked per file and applied atomically; the current file uses the same
      Replace action for text, Qem and hex bytes with a count/sample
      confirmation. The workspace walker uses the `ignore` crate
      (`.gitignore`/`.ignore`, hidden/symlink safety, cancellation), then
      include/exclude glob filters are applied before the rayon scan. Results
      collapse per file, can be filtered to one file ("Only"), and have
      Collapse/Expand all. A 52.6 MB scan takes 4–6 ms. Workspace search and
      replace preview scan 64-file batches with rayon, merge in sorted path
      order for deterministic caps, and serialize decoded files over 4 MB so
      large files do not multiply peak memory by the thread count. Applying
      revalidates size/mtime, preserves each file's encoding, skips dirty
      open documents and writes atomically. The panel's Mark All button (and
      the Search: Mark All Results command) turns the hits in the active file
      into bookmark lines.
- [x] Tools workbench: a scrollable tool sidebar plus side-by-side Input
      and Output panes (Ctrl+T/toolbar). JSON format/minify, INI/XML/YAML/
      TOML/HTML formatting, HTML minify, YAML/TOML to JSON, recursive JSON
      key sorting, URL encode/decode, Unicode escape/unescape, Unix timestamp
      conversion, Base64, hex encode/decode, MD5 32/16 lower/upper and
      numbered lines run live as input changes, with errors in the Output
      pane. Input editing supports multi-line text, selections, copy/cut/
      paste and word/line navigation; From Editor loads the selection or
      document, Copy Output copies the result, and Apply to Editor replaces
      the selection or whole document as one undoable edit. Input/output are
      capped at 8 MB and the modal adapts to small window sizes.
- [x] Document Statistics (lines, words, characters, non-whitespace, bytes,
      encoding and selection) and a Character Panel with common symbol
      groups plus arbitrary Unicode code-point insertion are available from
      the Tools menu, command palette and tools panel.
- [x] Case conversion and line editing are exposed through the command
      palette and application menu: sort asc/desc, delete duplicate lines,
      join, trim trailing whitespace, delete/move/copy lines, and
      upper/lower/title case. The engine action supplies one undo entry.
- [x] Text drag-and-drop is disabled in the editor: a press-and-drag inside
      an existing selection starts a new selection instead of leaving the old
      selection highlighted while the pointer moves. This fixes the
      "highlight ahead of the cursor" selection artifact. Automatic word and
      occurrence highlights are off; only explicit Select Next/All
      Occurrences commands highlight matches.
- [x] Block selection mode (`Ctrl+Shift+B`): `Ctrl+click` still adds a
      cursor, while `Ctrl+drag` selects a rectangle from the press point;
      `Ctrl+Shift+drag` and middle-drag keep their existing column-selection
      behavior. The status bar shows `▦ BLOCK rows×columns`; Esc collapses to
      the primary cursor and exits, and tab switches exit the mode. Typing,
      Backspace/Delete, copy/cut/paste (with block clipboard metadata),
      Insert at Left/Append at Right, Delete, Indent and Outdent operate on
      every row. Large/Qem/hex and read-only text cannot be edited; short
      lines clamp to their line end rather than receiving virtual spaces.
- [x] Column sequence insertion (Ctrl+Alt+N): for each cursor row or every
      line of one range selection, inserts a number sequence with a
      start value, step, base 2/8/10/16, zero padding, prefix, suffix and
      per-line repeat count. The whole insertion is one undo step; large,
      Qem and hex documents are refused.
- [x] Bookmarks: gutter marks in five colors per document, toggle at the
      cursor, next/previous (F2/Shift+F2), clear, cycle color, copy/cut/delete
      marked lines and invert marks. Decorations are model-backed, so their
      rows move with edits; clicking a marked gutter row jumps to it. Search
      results can be marked in one click.
- [x] Navigation history: back/forward (Alt+←/→) across tab switches,
      search hits, Go to Line and bookmark jumps, restoring the editor
      selections and scroll, the large-view line, the Qem cursor or the hex
      offset.
- [x] Go to Line (Ctrl+G) works in editable and read-only large-file tabs.
      The command line accepts `zpad file:line[:column]` and
      `zpad +line file`, including through the single-instance forwarder.
- [x] Snippets panel: search over name/prefix/description/body, group
      filtering, create/rename/delete groups, create/edit/delete snippets
      with a four-field form, caret navigation (arrows/Home/End/Delete) and
      insertion at every cursor as one undo step with indentation
      alignment and read-only/large document refusal.
- [x] Text diff: opens gpui-monaco's DiffEditor between two chosen open
      documents, or from the command palette between the active tab and a
      picked/recent file. It has A/B dropdown pickers, a 1 MB/20k-line limit
      per side, changed-line and word-level highlighting, Ignore whitespace,
      Ignore case and Ignore blank lines switches, ↑/↓ hunk navigation,
      change count, the identical-text shortcut, and Copy/Export unified
      patch (three context lines).
- [x] Vim mode is explicitly out of scope: the user requested no Vim mode.
- [x] A command registry/palette and application menu expose quick open,
      Save All/Close All/Reopen Closed/Duplicate, split view, snippets,
      file, search, line-edit, case, view and go-to-line actions. Every
      command can record a custom accelerator (Ctrl/Alt/Cmd + key) with
      conflict detection, Backspace disable, Reset, Esc cancel and atomic
      persistence; the effective shortcut is shown in the palette, app menu,
      settings and status bar.
- [x] All 20 themes are available in the settings picker; Monaco token
      rules now cover comments/doc comments, string/escape variants,
      constants, keywords/imports, functions/parameters, types, variables/
      properties, tags/attributes, operators/punctuation, regexp, markup and
      invalid scopes, all from the same seed colours. System appearance
      detection and native chrome following are still open.
- [ ] i18n: en/zh-Hans, system detection, live switch; all app strings.
- [ ] About: icon, version, license, localized links.
- [ ] Updater: signed manifests, GitHub releases, manual and background check.
- [ ] Usage stats: anonymous, opt-out, schedule and retry rules.

## 6. Image paste

- [~] Markdown-only, text clipboard wins; clipboard PNG is saved under
      <data>/images/YYYY/MM and inserted as a Markdown link.
- [~] 10 MB cap and multi-cursor insertion; JPEG/GIF/WebP/BMP clipboard
      files, SVG/HEIC rejection and the placeholder flow are next.
- [ ] Local app/document/custom dirs; link escaping; ImgURL upload, albums,
      token validation, compression and settings dialog.

## 7. Platform and release

- [~] Linux: original SVG/PNG icon, `.desktop` menu entry, MIME XML/file
      associations, user-level default-handler registration in `install.sh`,
      deb `postinst` cache refresh, and deb + tar.gz packaging with an
      install script are implemented; rpm, a native self-drawn menu and
      signed artifacts remain.
- [ ] Windows: portable `zpad-data`, registry detection, NSIS, portable zip.
- [ ] macOS: hidden title bar, traffic lights, native app menu, dmg.
- [ ] Signed update files, delta support, relaunch close flow.
- [ ] CI: test/vet/build on tag, draft release, artifact names.

## 8. Performance and quality

- [x] Release warm start to first frame: 182–193 ms (small file), 275–276 ms
      (20 MB/330k lines), 307–350 ms (31 MB/500k lines). The 300 ms target
      is met for the 20 MB case. The first run after a rebuild takes ~3 s
      while shaders compile.
- [x] A 31 MB / 500k-line file reaches editor-ready in 74 ms in the engine
      benchmark (was 3.97 s). The benchmark now applies the app's large-file
      options, which disable whole-document link/unicode/occurrence scans and
      the minimap's section-header pass; app first frame is 307–350 ms.
- [x] 500k-line scroll measured at 1.14 ms/step (~880 steps/s).
- [x] 100 keystrokes measured at 1.47 ms/key average (p95 not separated).
- [x] 52.6 MB (850k-line) full search scan measured at 4.8–5.5 ms; the
      50 MB/200 ms target is met.
- [x] RSS: 137 MB steady with the 20 MB document and 146–147 MB steady with
      500k lines, both under the 150 MB target (122–125 MB and 130–133 MB at
      first frame). The GPU driver stack, rope and executable pages account
      for most of the residual.
- [x] GBK/GB18030/BIG5/UTF-16 large files (up to 1 GiB) stream into a
      cached UTF-8 file with bounded buffers, then use the mmap view/search.
      70 MB GBK: 653 ms cold (includes UTF-8 validation and conversion) /
      250 ms warm; 59 MB BIG5: 477 ms cold / 315 ms warm. Cache is pruned to
      2 GiB. Duplicate Markdown headings get unique GitHub-style fragments.
- [x] Released documents are removed from the app when their last tab
      closes, together with their edit subscription.
- [x] UTF-8 validation (large-file prefix/sample passes, `zpad-text` full
      validation and streaming app chunks) uses `simdutf8` as a fast path and
      the standard library as the partial-boundary/error-detail fallback.
- [x] P1 large-file engine (`zpad-text`): 1 GiB read-only UTF-8 mmap, first
      100 lines without an index, 157 ms background index over 16.5M lines
      (6 KiB table), random line jump 0.46 ms p95, offset→line 2.9 ms p95,
      peak RSS one file size rather than multiple heap copies.
- [x] P2 search (`zpad-search`): literal memmem, Aho-Corasick, regex over
      mmap snapshots; byte-offset hits carry the snapshot version; chunked
      cancellation (~10.5 ms on a full 1 GiB literal scan). 1 GiB: ~85 ms
      literal, 270–283 ms for 100 patterns, 67–90 ms regex, 0.1 ms for a
      2000-hit cap.
- [x] Large-file read-only virtual view: files at or above the configured
      threshold (default 20 MB) use `zpad-text` mmap + background block line index + GPUI `uniform_list`;
      only visible rows are rendered, the tab/status/session integrate it,
      save/undo/tools/diff/preview are refused, and grouped search scans the
      snapshot through `zpad-search`. Selection/copy, Shift+wheel horizontal
      scrolling and the in-file find bar reuse the same snapshot/index. The
      normal `TextModel`/`Rope` path is unchanged. On 1 GiB: 165–200 ms warm
      first frame, 398–460 ms background index including UTF-8 validation,
      0.45 ms p95 for 40 visible rows, and End/search reveal verified at
      16.5M lines.
- [x] P3 alternative delivered as the isolated Qem 1.1.1 second engine above
      the configurable Qem threshold. Qem owns its mmap/piece table and is
      selected only for huge files, so no storage enum or piece-table branch
      was added to the normal `TextModel`/`Rope` hot path; open failure falls
      back to the read-only mmap view described above.
- [x] `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`
      and `cargo test --workspace` pass (150 tests, 5 ignored benchmarks).
