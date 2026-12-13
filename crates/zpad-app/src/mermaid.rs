//! Native Mermaid preview rendering.
//!
//! Merman parses and lays out Mermaid without a browser, emits an SVG built
//! for resvg/usvg, and GPUI's existing `SvgRenderer` rasterizes it for the
//! preview. Keeping Merman out of the vendored Markdown crate lets other
//! editor users avoid the dependency; the host supplies a code-block hook
//! instead.
//!
//! Rendering is deliberately kept off the UI thread by the app. This module
//! only contains deterministic render functions, the bounded LRU cache, and
//! the resource limits shared by the worker and tests.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{RenderImage, SvgRenderer, SvgSize};
use merman::Renderer;
use merman::svg::{RenderResourcePolicy, SvgPipeline};
use merman::theme::{Appearance, BuiltinPreset, Color};

/// Version and raster policy encoded in cache keys. Bump this whenever the
/// SVG pipeline, size caps, or scaling changes.
const RENDER_VERSION: &str = "merman=0.12.3;svg=resvg-safe;scale=2;w=780;h=2048";

pub const MAX_SOURCE_BYTES: usize = 128 * 1024;
pub const MAX_LOGICAL_WIDTH: f32 = 780.0;
pub const MAX_LOGICAL_HEIGHT: f32 = 2048.0;
pub const MAX_DIAGRAMS_PER_PREVIEW: usize = 64;
pub const MAX_QUEUED_JOBS: usize = 64;
pub const MAX_CACHE_ENTRIES: usize = 64;
pub const MAX_CACHE_BYTES: usize = 96 * 1024 * 1024;

static NEXT_ELEMENT_ID: AtomicUsize = AtomicUsize::new(1);

/// Unique id for the transient Copy-source buttons in a preview. GPUI ids
/// are window-global, so two split previews must not both start at zero.
pub fn next_element_id() -> usize {
    NEXT_ELEMENT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
pub enum MermaidEntry {
    Pending,
    Ready(Arc<RenderImage>),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct MermaidJob {
    pub key: u64,
    pub tab_id: u64,
    pub source: String,
    pub dark: bool,
    pub background: u32,
}

/// A bounded LRU of rendered diagrams. Pending entries are not evicted while
/// their worker is running, so a callback cannot enqueue the same job again.
#[derive(Default)]
pub struct MermaidCache {
    entries: HashMap<u64, MermaidEntry>,
    order: VecDeque<u64>,
    bytes: usize,
}

impl MermaidCache {
    pub fn contains(&self, key: u64) -> bool {
        self.entries.contains_key(&key)
    }

    /// Looks an entry up and marks a ready/error entry as recently used.
    pub fn get(&mut self, key: u64) -> Option<MermaidEntry> {
        let entry = self.entries.get(&key).cloned()?;
        if !matches!(entry, MermaidEntry::Pending) {
            self.touch(key);
        }
        Some(entry)
    }

    pub fn insert_pending(&mut self, key: u64) {
        if self.entries.contains_key(&key) {
            return;
        }
        self.entries.insert(key, MermaidEntry::Pending);
        self.order.push_back(key);
        self.evict();
    }

    pub fn insert_result(&mut self, key: u64, result: Result<Arc<RenderImage>, String>) {
        self.remove(key);
        let entry = match result {
            Ok(image) => MermaidEntry::Ready(image),
            Err(error) => MermaidEntry::Error(error),
        };
        self.bytes += entry_bytes(&entry);
        self.entries.insert(key, entry);
        self.order.push_back(key);
        self.evict();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Drops a queued diagram whose source is no longer in the preview.
    pub fn discard(&mut self, key: u64) {
        self.remove(key);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn touch(&mut self, key: u64) {
        if let Some(index) = self.order.iter().position(|item| *item == key) {
            self.order.remove(index);
            self.order.push_back(key);
        }
    }

    fn remove(&mut self, key: u64) {
        if let Some(entry) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(entry_bytes(&entry));
        }
        self.order.retain(|item| *item != key);
    }

    fn evict(&mut self) {
        while self.entries.len() > MAX_CACHE_ENTRIES || self.bytes > MAX_CACHE_BYTES {
            let Some(index) = self
                .order
                .iter()
                .position(|key| !matches!(self.entries.get(key), Some(MermaidEntry::Pending)))
            else {
                break;
            };
            let Some(key) = self.order.remove(index) else {
                break;
            };
            if let Some(entry) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(entry_bytes(&entry));
            }
        }
    }
}

fn entry_bytes(entry: &MermaidEntry) -> usize {
    match entry {
        MermaidEntry::Ready(image) => image.as_bytes(0).map_or(0, <[u8]>::len),
        MermaidEntry::Pending => 32,
        MermaidEntry::Error(error) => error.len() + 32,
    }
}

/// Stable cache key for source, theme, and the raster policy.
pub fn cache_key(source: &str, dark: bool, background: u32) -> u64 {
    let mut hasher = DefaultHasher::new();
    RENDER_VERSION.hash(&mut hasher);
    dark.hash(&mut hasher);
    background.hash(&mut hasher);
    source.hash(&mut hasher);
    hasher.finish()
}

fn theme_color(rgba: u32) -> Color {
    Color::rgba(
        ((rgba >> 24) & 0xFF) as u8,
        ((rgba >> 16) & 0xFF) as u8,
        ((rgba >> 8) & 0xFF) as u8,
        (rgba & 0xFF) as u8,
    )
}

/// Parses and renders a Mermaid source to the SVG variant that resvg/usvg
/// can consume. The explicit `resvg_safe` pipeline strips HTML labels and
/// other browser-only constructs that the GPUI renderer would otherwise
/// drop or reject.
pub fn render_svg(source: &str, dark: bool, background: u32) -> Result<String, String> {
    let source = source.trim();
    if source.is_empty() {
        return Err("empty Mermaid diagram".into());
    }
    if source.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "Mermaid source is too large ({} bytes, limit {})",
            source.len(),
            MAX_SOURCE_BYTES
        ));
    }
    let appearance = if dark {
        Appearance::Dark
    } else {
        Appearance::Light
    };
    let renderer = Renderer::builder()
        .with_svg_pipeline(SvgPipeline::resvg_safe())
        .with_theme_preset(BuiltinPreset::Studio, Some(appearance))
        .with_background(theme_color(background))
        .with_render_resource_policy(RenderResourcePolicy::interactive())
        .build()
        .map_err(|error| error.to_string())?;
    renderer
        .render_svg(source)
        .map(|output| output.svg().to_string())
        .map_err(|error| error.to_string())
}

/// Reads the SVG's intrinsic size from `viewBox`, falling back to absolute
/// width/height attributes. Merman emits `width="100%"` plus a viewBox.
pub fn intrinsic_size(svg: &str) -> Option<(f32, f32)> {
    if let Some(start) = svg.find("viewBox=\"") {
        let start = start + "viewBox=\"".len();
        if let Some(end) = svg[start..].find('"') {
            let values: Vec<f32> = svg[start..start + end]
                .split(|ch: char| ch.is_ascii_whitespace() || ch == ',')
                .filter_map(|value| value.parse().ok())
                .collect();
            if values.len() == 4 && values[2] > 0.0 && values[3] > 0.0 {
                return Some((values[2], values[3]));
            }
        }
    }
    let attribute = |name: &str| -> Option<f32> {
        let needle = format!("{name}=\"");
        let start = svg.find(&needle)? + needle.len();
        let end = svg[start..].find('"')?;
        let value = &svg[start..start + end];
        if value.ends_with('%') {
            return None;
        }
        value.trim_end_matches("px").parse().ok()
    };
    Some((attribute("width")?, attribute("height")?))
}

/// Rasterizes a Mermaid SVG through GPUI's own resvg/tiny-skia stack. The
/// scale factor is capped by the logical preview width and height; GPUI
/// renders at twice that size for high-DPI output.
pub fn rasterize(svg: &str, svg_renderer: &SvgRenderer) -> Result<Arc<RenderImage>, String> {
    let (width, height) = intrinsic_size(svg).unwrap_or((800.0, 600.0));
    let scale = (MAX_LOGICAL_WIDTH / width)
        .min(MAX_LOGICAL_HEIGHT / height)
        .clamp(0.01, 1.0);
    let parsed = svg_renderer
        .parse_svg(svg.as_bytes())
        .map_err(|error| error.to_string())?;
    svg_renderer
        .render_parsed(&parsed, SvgSize::ScaleFactor(scale))
        .map_err(|error| error.to_string())
}

/// Full background job: Mermaid -> resvg-safe SVG -> GPUI `RenderImage`.
pub fn render(job: &MermaidJob, svg_renderer: SvgRenderer) -> Result<Arc<RenderImage>, String> {
    let svg = render_svg(&job.source, job.dark, job.background)?;
    rasterize(&svg, &svg_renderer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const CASES: &[(&str, &str)] = &[
        (
            "flowchart",
            "flowchart LR\n  A[开始 Start] --> B{OK?}\n  B -->|Yes| C[Done]\n  B -->|No| D[Retry]",
        ),
        (
            "sequence",
            "sequenceDiagram\n  participant A as 客户端\n  participant B as 服务端\n  A->>B: 请求\n  B-->>A: 响应",
        ),
        (
            "class",
            "classDiagram\n  Animal <|-- Duck\n  Animal : +int age\n  Animal : +String gender\n  Animal: +isMammal()\n  class Duck{\n    +String beakColor\n    +swim()\n    +quack()\n  }",
        ),
        (
            "state",
            "stateDiagram-v2\n  [*] --> Still\n  Still --> Moving\n  Moving --> Still\n  Moving --> Crash\n  Crash --> [*]",
        ),
        (
            "er",
            "erDiagram\n  CUSTOMER ||--o{ ORDER : places\n  CUSTOMER {\n    string name\n    string custNumber\n  }\n  ORDER ||--|{ LINE-ITEM : contains\n  ORDER {\n    int orderNumber\n  }",
        ),
        (
            "gantt",
            "gantt\n  title A Gantt Diagram\n  dateFormat YYYY-MM-DD\n  section Section\n  A task :a1, 2014-01-01, 30d\n  Another :after a1, 20d",
        ),
        (
            "pie",
            "pie title Pets adopted by volunteers\n  \"Dogs\" : 386\n  \"Cats\" : 85\n  \"Rats\" : 15",
        ),
        (
            "mindmap",
            "mindmap\n  root((mindmap))\n    Origins\n      Long history\n    Research\n      On effectiveness\n    Tools",
        ),
        (
            "journey",
            "journey\n  title My working day\n  section Go to work\n    Make tea: 5: Me\n    Go upstairs: 3: Me\n  section Go home\n    Go downstairs: 5: Me",
        ),
        (
            "gitgraph",
            "gitGraph\n  commit\n  branch develop\n  checkout develop\n  commit id:\"abc\"\n  checkout main\n  merge develop",
        ),
        (
            "quadrant",
            "quadrantChart\n  title Reach and engagement\n  x-axis Low Reach --> High Reach\n  y-axis Low Engagement --> High Engagement\n  quadrant-1 We should expand\n  Campaign A: [0.3, 0.6]\n  Campaign B: [0.45, 0.23]",
        ),
        (
            "xychart",
            "xychart-beta\n  title Sales\n  x-axis [jan, feb, mar]\n  y-axis 0 --> 100\n  bar [20, 50, 80]\n  line [10, 40, 70]",
        ),
        (
            "timeline",
            "timeline\n  title History\n  2002 : LinkedIn\n  2004 : Facebook\n  2006 : Twitter",
        ),
    ];

    fn light() -> u32 {
        0xF7F8FAFF
    }

    #[test]
    fn common_families_render_resvg_safe() {
        for (name, source) in CASES {
            let svg = render_svg(source, false, light())
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(!svg.is_empty(), "{name} produced an empty SVG");
            assert!(
                !svg.contains("foreignObject"),
                "{name} kept a browser-only foreignObject"
            );
            let (width, height) =
                intrinsic_size(&svg).unwrap_or_else(|| panic!("{name} has no intrinsic size"));
            assert!(width > 20.0 && height > 20.0, "{name}: {width}x{height}");
        }
    }

    #[test]
    fn cjk_labels_are_preserved() {
        let svg = render_svg(CASES[0].1, false, light()).unwrap();
        assert!(svg.contains("开始"), "CJK label missing from SVG");
        let svg = render_svg(CASES[1].1, false, light()).unwrap();
        assert!(svg.contains("客户端"), "CJK participant missing from SVG");
    }

    #[test]
    fn dark_and_light_theme_render_distinct_svgs() {
        let light = render_svg(CASES[0].1, false, 0xF7F8FAFF).unwrap();
        let dark = render_svg(CASES[0].1, true, 0x161A22FF).unwrap();
        assert_ne!(light, dark);
        assert!(!light.contains("foreignObject"));
        assert!(!dark.contains("foreignObject"));
    }

    #[test]
    fn themes_and_sources_have_distinct_cache_keys() {
        let source = CASES[0].1;
        assert_ne!(
            cache_key(source, false, light()),
            cache_key(source, true, light())
        );
        assert_ne!(
            cache_key(source, false, light()),
            cache_key("flowchart LR\nA-->B", false, light())
        );
        assert_eq!(
            cache_key(source, false, light()),
            cache_key(source, false, light())
        );
    }

    #[test]
    fn cache_is_bounded_and_rejects_oversize_sources() {
        let mut cache = MermaidCache::default();
        for index in 0..(MAX_CACHE_ENTRIES + 10) {
            cache.insert_result(index as u64, Err(format!("error {index}")));
        }
        assert!(cache.len() <= MAX_CACHE_ENTRIES);
        assert!(render_svg(&"x".repeat(MAX_SOURCE_BYTES + 1), false, light()).is_err());
        assert!(render_svg("   \n", false, light()).is_err());
        assert!(render_svg("flowchart LR\n  A[broken", false, light()).is_err());
    }

    #[test]
    fn intrinsic_size_handles_viewbox_and_pixels() {
        assert_eq!(
            intrinsic_size("<svg viewBox=\"0 0 640 480\"></svg>"),
            Some((640.0, 480.0))
        );
        assert_eq!(
            intrinsic_size("<svg width=\"320px\" height=\"240px\"></svg>"),
            Some((320.0, 240.0))
        );
        assert_eq!(
            intrinsic_size("<svg width=\"100%\" height=\"100%\"></svg>"),
            None
        );
    }

    #[test]
    fn common_families_render_within_time_budget() {
        let start = Instant::now();
        for (name, source) in CASES {
            let started = Instant::now();
            render_svg(source, true, 0x161A22FF).unwrap_or_else(|error| panic!("{name}: {error}"));
            eprintln!("mermaid {name}: {:?}", started.elapsed());
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "Mermaid smoke render took {:?}",
            start.elapsed()
        );
    }

    #[gpui::test]
    fn gpui_rasterizes_mermaid(cx: &mut gpui::TestAppContext) {
        let svg = render_svg(CASES[0].1, false, light()).unwrap();
        let renderer = cx.read(|cx| cx.svg_renderer());
        let mut image = None;
        for run in 0..3 {
            let started = Instant::now();
            let next = rasterize(&svg, &renderer).unwrap();
            eprintln!("mermaid GPUI raster {run}: {:?}", started.elapsed());
            image = Some(next);
        }
        let image = image.unwrap();
        assert!(image.size(0).width.0 > 0);
        assert!(image.size(0).height.0 > 0);
        assert!(
            image
                .as_bytes(0)
                .is_some_and(|bytes| bytes.iter().any(|byte| *byte != 0)),
            "GPUI produced an empty Mermaid raster"
        );
    }
}
