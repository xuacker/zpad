# Performance benchmarks

Measured on the Linux development machine:

- AMD Ryzen 7 4800H, 16 GB RAM, NVIDIA RTX 2060 + AMD Radeon iGPU
  (Hyprland renders on the iGPU).
- Hyprland/Wayland, Rust 1.99.1, release build (`fat` LTO, stripped).
- Data directory isolated with `ZPAD_DATA_DIR` for every run.
- "First frame" is the app's own log when its view builds the first element
  tree, just before GPUI lays it out; RSS is sampled there, peak is `VmHWM`
  after one second, steady at two seconds.

## Startup and RSS

```sh
cargo build --release -p zpad-app
scripts/bench-startup.sh small
scripts/bench-startup.sh medium   # 20 MB / 330k lines
scripts/bench-startup.sh large    # 31 MB / 500k lines
```

| Case | First frame | RSS at frame | Peak RSS | Steady RSS |
| --- | --- | --- | --- | --- |
| Small Go file (warm) | 182–193 ms | 104–108 MB | 165–166 MB | 145–148 MB |
| 20 MB / 330k lines | 275–276 ms | 122–125 MB | 156 MB | 137 MB |
| 500k lines / 31 MB | 307–350 ms | 130–133 MB | 187–188 MB | 146–147 MB |

The first run of a freshly built binary takes ~3.0 s while the GPU driver
compiles shaders; the table's warm runs follow it. The peak includes the
transient decode buffers (`Vec<u8>` + decoded `String` + rope) while the
document opens; the steady value is the useful number for a session. Models
at or above Monaco's 20 MiB / 300k-line thresholds now disable the
whole-document scans (links, unicode highlighting, occurrences/selection
highlighting, minimap section headers), which is what brought the 20 MB
steady RSS from 158 MB to 137 MB.

## Search: 52.6 MB / 850k lines

```sh
scripts/bench-search.sh
```

| Operation | Result |
| --- | --- |
| Full scan for a query with no hits | 4.8–5.5 ms |
| Capped scan with 2000 hits | 0.2 ms |

The panel also snapshots the text (a 52 MB clone) on the UI thread before
scanning off-thread; the engine scan itself is the number above.

## Workspace search: 3000 small files

```sh
cargo test -p zpad-app --release workspace_search_parallel_bench -- --ignored --nocapture
```

The benchmark creates 3,000 files of 20 lines each; every fifth file has two
`needle` matches (1,200 hits total):

| Mode | Result |
| --- | --- |
| Sequential decode+scan | 27.5 ms |
| rayon 64-file batches | 11.1 ms (2.5×) |

Both produce the same hits in sorted path order. Decoded files over 4 MB are
deferred out of the parallel batch and scanned one at a time, so a workspace
of large encoded files cannot multiply peak memory by the rayon thread count;
mmap-backed files above 200 MB stay parallel because they share mapped pages.

## Engine: 500k lines

```sh
cargo test -p zpad-app --test perf_bench --release -- --ignored --nocapture
```

Results with 30.9 MB / 500,000 lines and 4 KiB rope chunks. The benchmark
applies the same options as the app (minimap off; Monaco's large-file mode,
with whole-document scans disabled, at 20 MiB / 300k lines) and starts its
timer after the one-time Monaco/language-registry initialization:

| Operation | Result |
| --- | --- |
| Model + editor + first frame | 74 ms |
| 200 scroll steps | 228 ms total, 1.14 ms/step |
| 100 keystrokes + frame | 147 ms total, 1.47 ms/key |
| Full text readback | 24.0 ms |

Scrolling and typing are comfortably interactive, and the engine is ready
~74 ms after the text is available. The app's first frame for the same file,
including startup and GPU work, is 307–350 ms warm.

## Large encoded files (GBK/BIG5/UTF-16)

A large file that is not UTF-8 is streamed through `encoding_rs` into a
cached UTF-8 file (64 KiB input / 256 KiB output buffers), then opened with
the same read-only mmap view and background line index as a UTF-8 file. The
cache lives in `<data>/cache/large-utf8`, is keyed by canonical path, length,
mtime and encoding, and is pruned oldest-first to 2 GiB at startup.

| Fixture | First frame cold / warm | Converted cache |
| --- | --- | --- |
| 70 MB GBK, 1,000,001 lines | 653 ms / 250 ms | 82 MB |
| 59 MB BIG5, 1,200,001 lines | 477 ms / 315 ms | 74 MB |
| 60 MB UTF-16 LE, 800,001 lines | verified in the app | 42 MB |

The cold numbers include the one-time streaming conversion and atomic cache
write; warm opens map the cached UTF-8 file. Memory stays bounded during
conversion, and the resulting mmap pages are file-backed rather than a
resident decoded copy. The status bar keeps the original encoding, byte size
and path; the open is read-only like every large-file view.

## Large-file virtual view: 1 GiB in the app

```sh
cargo build --release -p zpad-app
scripts/bench-1gb-view.sh 3
```

The release app opens `/tmp/zpad-1gb.txt` in the read-only mmap tab
(`hugeFileMb` raised to 64 GiB so the Qem editor does not take it). The
first-frame RSS is sampled before the background index has touched most
pages; the post-index RSS is the file-backed mapping, not a second copy.

| Case | Result |
| --- | --- |
| Warm first frame | 165–200 ms |
| First frame RSS | 115–199 MB (the index may have touched some pages) |
| Background index + full UTF-8 validation | 398–460 ms |
| RSS after index | ~1.15 GiB (one 1 GiB mmap + app baseline) |
| Harness wall time to index-complete (includes startup) | 487–567 ms |
| First run after a rebuild | ~3.1 s while shaders compile |

The standalone P1 index is 178 ms; the app's index task additionally
validates the whole file as UTF-8 before installing the index, hence the
~220–260 ms difference. Scrolling uses the contiguous `line_ranges` API: forty
visible rows take 0.45 ms p95, so the text/index work is well below a
16 ms frame. PageDown/Home/End and search reveal were exercised on the
16.5M-line file; End and a search hit near the last line both landed on the
correct rows. Screenshots: `screenshots/1gb-virtual-view.png` and
`screenshots/1gb-search.png`.

## Responsiveness instrumentation

Two opt-in environment switches expose the complete input-to-present path
without affecting normal builds:

- `ZPAD_PERF=1` keeps the existing input probes (`input latency`,
  `input state update`, `perf phase: editor phase="prepaint|paint"`, line
  cache hit rates and `render frame time`).
- `ZPAD_FRAME_LOG=1` adds a winc-style frame pacing summary (`frame log`)
  every 300 rendered frames, plus one-shot `startup phase` records during
  launch. `ZPAD_FRAME_BUDGET_MS` sets the target frame interval (default
  16.7; use 8.3 for 120 Hz displays).

A `frame log` record reports:

| Field | Meaning |
| --- | --- |
| `shell_p50_ms`, `shell_p95_ms`, `shell_max_ms` | `ZPad::render` tree build/prepaint time |
| `cycle_p50_ms`, `cycle_p95_ms`, `cycle_max_ms` | render start to the next GPUI frame boundary (layout, paint, present wait, scheduling) |
| `interval_p50_ms`, `interval_p95_ms`, `interval_max_ms` | time between consecutive frame boundaries |
| `slow_frames` | window samples whose cycle exceeded the budget + 3 ms vsync tolerance |
| `skipped_estimate`, `inactive_skipped_estimate` | missed frame intervals estimated from boundary spacing, active vs inactive window |
| `inactive_boundaries` | boundaries observed while the window was unfocused (GPUI caps these to 30 fps) |
| `input_events`, `coalesced_inputs` | key/wheel events received and extras coalesced into one frame |
| `unrendered_input_frames`, `unrendered_no_draw`, `unrendered_inactive` | inputs that reached a frame boundary without a render, split by focus state |
| `deferred_jobs` | background preview/Git/outline/image installs held back while typing or scrolling |

Boundary callbacks are one-shot and never re-arm themselves; the probe does
not keep an idle window drawing. `startup phase` lines report `delta_ms`
between `prologue`, `settings_session`, `application_run`, `monaco_actions`,
`fonts`, `language_registry`, `theme`, `zpad_new`, `window_opened`,
`first_render`, `first_render_built` and `first_present`.

```
ZPAD_PERF=1 ZPAD_FRAME_LOG=1 ZPAD_DATA_DIR=/tmp/zpad-data target/release/zpad file.rs
```

## Targets vs current

| Target | Current | Status |
| --- | --- | --- |
| Cold start <= 300 ms | 182–350 ms warm; ~3.0 s first run | partial (warm met) |
| 20 MB open <= 1 s | 275–276 ms to first frame | met |
| 500k editable ready <= 1 s | 74 ms engine-ready; 307–350 ms app first frame | met |
| 500k scroll 60 fps | 1.14 ms/step (~880 steps/s) | met |
| Key-to-paint p95 <= 8 ms | 1.47 ms/key average | likely met; p95 not separated |
| Search 50 MB <= 200 ms | 4.8–5.5 ms | met |
| RSS <= 150 MB with 20 MB file | 137 MB steady; 122–125 MB at first frame | met |
| RSS <= 150 MB with 500k lines | 146–147 MB steady | met |
| 1 GiB first frame <= 300 ms | 165–200 ms warm | met |
| 1 GiB visible-row work <= 16 ms | 0.45 ms p95 for 40 rows | met |
| 1 GiB background index | 398–460 ms (includes UTF-8 validation) | met |

The residual RSS is split between the GPU driver stack (`libLLVM` alone is
~41 MB, plus RADV), the app's own text pages (~35 MB), the 20 MB rope, the
executable's resident code and the rest of the GPUI renderer. Before
restricting the drivers the same case used ~225 MB at first frame and
~308 MB peak.

## P1 text engine: 1 GiB mmap document

```sh
scripts/bench-1gb.sh
```

This measures the standalone read-only storage/index layer
(`crates/zpad-text`), not the GPUI editor. Fixture: 1,073,741,825 bytes of
UTF-8, 16,519,105 newline-terminated lines (16,519,106 line starts including
the final empty line), on the same Ryzen 7 4800H / NVMe machine.

| Operation | Result |
| --- | --- |
| mmap open | 0.03–0.04 ms |
| first 100 lines, before any index | < 0.01 ms, RSS 3.6 MiB |
| full line index, background thread | 148–157 ms |
| line count | 16,519,106 |
| checkpoint table | 257 blocks, 6.0 KiB heap |
| random line jump (range + text) p95 | 0.44–0.46 ms |
| 40 visible rows (one frame) p95 | 0.45 ms |
| offset → line p95 | 1.99–2.9 ms |
| RSS / PSS after index | 1026.7 / 1024.9 MiB |
| peak RSS (`VmHWM`) | 1026.8 MiB |

The 1 GiB RSS is the file-backed mmap being resident, not a second heap copy:
the heap checkpoint table is 6 KiB, and peak RSS stayed at about one file
size rather than two or three. UTF-8 validation is deliberately lazy; the
first screen and index only touch the bytes they need. CR/LF/CRLF and
block-boundary cases are covered by the crate's unit tests.

The engine currently supports read-only UTF-8/UTF-8 BOM. The GPUI virtual
view consumes it directly; editing, Piece Table, lazy encoding conversion
and worker cancellation remain later phases.

## P2 search: 1 GiB mmap snapshot

```sh
scripts/bench-1gb-search.sh
```

Same 1 GiB fixture, searched in place without copying or building a line
index first.

| Query | Result |
| --- | --- |
| Literal, no hit, full scan | ~85 ms per scan (255 ms / 3 runs) |
| 100 literal patterns (Aho-Corasick), no hit | 270–283 ms |
| Regex, no hit, full scan | 67–90 ms |
| Literal with 2000-hit cap | 0.1 ms |
| Cancellation of a full literal scan | 10.4–10.5 ms latency |
| RSS after scanning | ~1028 MiB (file-backed mmap, no text copy) |

Each result carries the snapshot version; `SearchOutcome::is_current` is the
install gate for a later editable model. Literal and multi-literal scans
check the cancel flag between 8 MiB chunks; regex checks between matches, so
a regex with no matches can only be cancelled after its current scan. No-hit
regex scans above are therefore a cancellation-granularity caveat, not a
latency target.

## Markdown Mermaid preview

```sh
cargo test -p zpad-app mermaid -- --nocapture
```

Merman 0.12.3 SVG layout/render in the debug test profile on the same
machine; times are per diagram and exclude the GPUI raster pass:

| Diagram | Result |
| --- | --- |
| Flowchart | 2–8 ms |
| Sequence | ~2.2 ms |
| Class / state / ER | 4–5 ms |
| Mindmap | ~3.1 ms |
| Gantt / pie / journey / gitGraph / quadrant / xychart / timeline | 0.4–1.5 ms |

The 13-family smoke render completes in about 35–40 ms of CPU across all
diagrams. GPUI's resvg pass is about 37–39 ms per 2x flowchart once the
system font database is warm; the first raster in a fresh test process is
several seconds because GPUI loads system fonts, so it always runs on the
background queue with a pending placeholder. Mermaid results are cached by
source + theme + raster policy, so scrolling and later preview frames do not
render again.

## What changed

- The full tree-sitter language registry (~300 ms of query compilation) is
  built only when a bundled-language file opens, in the background; Go and
  plain-text sessions start on the Monarch registry.
- Vulkan is restricted to the ICD of the GPU with a connected display and
  EGL vendor enumeration is skipped, so wgpu does not map the software
  rasterizer, both GPU drivers and their shader compilers.
- `gpui-monaco-text` is vendored with 4 KiB rope chunks instead of 256 B and
  `malloc_trim` releases the decode buffers after a large open.
- Cross-file search scans snapshots off the UI thread and cancels through an
  atomic flag.
- Files at or above the configured threshold (default 20 MB) use `zpad-text`
  mmap in a GPUI `uniform_list`
  instead of building a `TextModel` rope. `LineIndex::line_ranges` resolves a
  visible screen with one block lookup; the old per-row `line_text` path
  would have rescanned up to 4 MB for every row.
- The background index task validates UTF-8 before installing the index, so
  an invalid large file shows an error rather than malformed rows.

## Open latency (async executor)

Opening no longer blocks the UI thread. `RUST_LOG=zpad=info` prints
`first frame` at the start of the first `Render` and, once the background
open installs its backend, `opened text|large|hex|qem document` with the
path, byte size and `elapsed_ms` since process start. The large view also
logs `large line index ready`; the gap between the two is the background
index, which does not block interaction.

```sh
ZPAD_DATA_DIR=/tmp/zpad-bench RUST_LOG=zpad=info \
  target/release/zpad testdata/large-500k.txt 2>&1 | grep -E "first frame|opened|index ready"
```

Debug-build figures on the fixtures used above (absolute from process start,
so they include GPUI/wgpu startup; the first run after a rebuild also pays
the driver shader compile): 60 MB UTF-8 large view ready at 477 ms with its
index at 543 ms; 55 MB GBK transcoded through the UTF-8 cache and ready at
1.56 s (index 1.63 s); a 9-byte binary hex view ready at 405 ms.

Release figures, same fixtures and isolated data directories. Each case was
run two or three times after the shader-compile run; ranges are min–max.
`Opened` is Time-To-Fully-Ready; `Index` is the background line index. The
1 GiB case raises `hugeFileMb` to 64 GiB in `settings.json` so the file takes
the read-only mmap view instead of the Qem editor.

| Case | First present | Opened | Index ready | RSS at open |
| --- | --- | --- | --- | --- |
| Small Go file | 281–305 ms | 318–344 ms | — | 115–118 MB |
| 25 MB / 330k lines | 243–277 ms | 358–360 ms | 371–395 ms | 112 MB |
| 60 MB / 1M lines | 272–273 ms | 354–377 ms | 378–454 ms | 148 MB |
| 55 MB GBK, cold transcode | 222–240 ms | 675–678 ms | 737–749 ms | 167 MB |
| 55 MB GBK, warm UTF-8 cache | 271–281 ms | 607–818 ms | 683–886 ms | 167 MB |
| 9-byte binary (hex view) | 270–275 ms | 287–317 ms | — | 82 MB |
| 1 GiB / 17.3M lines (mmap) | 219–249 ms | 319–342 ms | 621–641 ms | 1.14 GB |

The GBK cold open dropped from 1.34 s to 0.68 s after the legacy-detection
window change (see `decisions.md`): chardetng now sees 256 KiB instead of a
full megabyte. The 1 GiB index is 621–641 ms warm and 1.73 s on the first,
page-cache-cold run.


## Presentation and frame time

`first present` is logged from the first `on_next_frame` callback after the
initial render, so it includes layout and painting that `first frame`
excludes. `render` also records its own duration; every 300 frames it logs
`render frame time` with `frames`, `p50_ms`, `p95_ms` and `max_ms` for the
last 240 frames.

```sh
ZPAD_DATA_DIR=/tmp/zpad-bench RUST_LOG=zpad=info target/release/zpad file 2>&1 \
  | grep -E "first (frame|present)|render frame time|opened"
```

Use those three lines for the interaction targets: first present for startup,
`opened … document` for Time-To-Fully-Ready, and the render percentile line
while typing, scrolling, searching and previewing. Deferred session tabs do
not log `opened` until they are first activated.

## Small-file interaction instrumentation

Set `ZPAD_PERF=1` to enable the opt-in end-to-end input probes:

```sh
ZPAD_PERF=1 ZPAD_DATA_DIR=/tmp/zpad-perf RUST_LOG=zpad=info \
  target/release/zpad small.txt 2>&1 | grep -E "input latency|perf phase"
```

Each input sample is measured from key/action receipt to the next GPUI frame
boundary and logged every 100 samples by category:

- `kind="typing"` — character, Backspace, Enter, Tab, space
- `kind="cursor"` — arrows, Home/End, PageUp/PageDown (including Shift)
- `kind="tab"` — tab activation
- `kind="open"` — time from tab shell creation to document ready; also logged
  once per open as `perf phase: open`
- `perf phase: stats`, `perf phase: git` and `perf phase: markdown` — worker
  durations for the debounced counts, Git gutter diff and Markdown preview
  parse jobs
- `shell_renders` — cumulative ZPad shell render calls, useful for comparing
  before/after a chrome caching or notification change

The debounced edit pipeline runs shell/dirty updates at 120 ms idle, Git
markers after another 350 ms idle, and Markdown preview parsing after 90 ms
idle with cancellation of superseded parses. Drafts and auto-save remain on
their 1 s / 1.2 s timers, spawned only from the idle pipeline rather than on
every keystroke.



## Small-file interaction optimization pass

The next pass targets the open, typing and cursor-move paths without adding
background processes or LSP:

- Local files up to 256 KiB now take a synchronous open fast path after
  startup too: decoding and installing the model happen in the same UI turn,
  with no placeholder frame and no worker round trip. Larger files, encoding
  transcodes and huge/binary paths keep the asynchronous lanes.
- Session snapshots from opens/tab switches use one coalesced trailing-edge
  timer (150 ms) instead of spawning one task per event; `finish_text` uses
  the same debounced path.
- Plain cursor/selection changes update only `StatusBarView::active_cursor`.
  The full active-status string is rebuilt only when the non-empty selection
  count or block mode changes, removing status-key hashing and string
  allocation from ordinary arrow-key moves.
- `gpui-monaco` reuses shaped `LineLayout`s per visible row across frames.
  The cache key covers the row text/segment, final highlight and decoration
  styles, injected text, IME composition, font metrics, theme and editor
  options; only rows whose inputs changed are shaped again. Gutter line
  numbers use the same per-row cache. Entries are retained only for the rows
  drawn in the current frame, so memory stays bounded to the viewport.
- Automatic word suggestions wait for a 120 ms typing pause (`Ctrl+Space`
  still requests immediately), and sticky-scroll symbol scans are skipped
  when the document fits the viewport and cannot scroll.
- `ZPAD_PERF=1` now also reports:
  - `input state update` — key receipt to editor/document state update
  - `perf phase: editor` — `EditorElement` prepaint and paint duration
  - `perf phase: editor line cache` — shaped-line and line-number cache hits
    and misses

Run the repeatable Xvfb benchmark with:

```sh
scripts/bench-small-file.sh
# compare another binary, e.g. the previous installed build:
ZPAD_BIN=/usr/bin/zpad scripts/bench-small-file.sh
```

Representative release results on the 80-line Rust fixture (Xvfb 1600×1000,
software Vulkan; two runs of the old 0.6.10 binary and the optimized binary):

| Metric | Previous 0.6.10 | Optimized |
| --- | --- | --- |
| `perf phase: open` | 0.60–8.62 ms (cold open spike) | **0.33–0.78 ms** |
| Editor prepaint p50 / p95 | not instrumented | **0.32–0.51 / 0.59–1.12 ms** |
| Editor paint p50 / p95 | not instrumented | **0.16–0.20 / 0.37–0.47 ms** |
| Line-layout cache | none | **~99% hits** (2865 hits / 35 misses per 100 frames) |
| Line-number cache | none | **~99.9% hits** (2898 hits / 2 misses) |
| Input state update (typing p50) | not segmented | **0.19–0.20 ms** |
| Input state update (cursor p50) | not segmented | **0.21–0.25 ms** |
| Typing latency p50 / p95 | 12.6–14.0 / 20.3–20.5 ms | 12.2–13.8 / 19.3–20.4 ms |
| Cursor latency p50 / p95 | 3.4–5.9 / 18.3–18.5 ms | 3.6–4.7 / 17.5–18.0 ms |
| `ZPad::render` frame time p50 / p95 | 0.048–0.050 / 0.073–0.074 ms | 0.049–0.051 / 0.073–0.074 ms |

The Xvfb input-latency figures are dominated by frame pacing and llvmpipe
software rasterization, not Rust-side work: the state update is ~0.2 ms and
editor prepaint + paint together are under 1 ms, while the full key →
next-frame probe is ~12 ms (typing) and ~4 ms (cursor). On hardware GPU the
Rust-side savings reduce CPU and battery cost and remove the cold open
spike; the same frame-pacing floor applies to the old binary. Note that
`shell_renders` still increments per input frame because GPUI marks ancestor
views dirty when a child view notifies; the shell render callback itself is
only ~0.05 ms and cached chrome/editor rows avoid child rebuild costs.
