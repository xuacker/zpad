//! ZPad's 20 palettes, ported from the Go implementation's seed colours.
//!
//! The Go themes derive most slots from a handful of seeds; keeping the same
//! derivation here means the Rust UI and the Monaco editor stay in step.

use std::sync::LazyLock;

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Seed {
    id: String,
    name: String,
    dark: bool,
    seeds: SeedColors,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeedColors {
    background: Option<String>,
    surface: Option<String>,
    border: Option<String>,
    text: Option<String>,
    muted: Option<String>,
    accent: Option<String>,
    danger: Option<String>,
    warning: Option<String>,
    success: Option<String>,

    selection: Option<String>,
    active_line: Option<String>,
    sidebar: Option<String>,
    tab_bar: Option<String>,
    active_tab: Option<String>,
    cursor: Option<String>,

    keyword: Option<String>,
    #[serde(rename = "str")]
    string: Option<String>,
    comment: Option<String>,
    number: Option<String>,
    function: Option<String>,
    #[serde(rename = "typ")]
    typ: Option<String>,
    tag: Option<String>,
    operator: Option<String>,

    property: Option<String>,
    attribute: Option<String>,
    escape: Option<String>,
    regexp: Option<String>,
    punctuation: Option<String>,
    no_bold_keyword: Option<bool>,
    italic_type: Option<bool>,
}

/// A resolved palette.
#[derive(Clone, Debug)]
pub struct Theme {
    pub id: String,
    pub name: String,
    pub dark: bool,

    pub background: u32,
    pub surface: u32,
    pub surface_hover: u32,
    pub surface_pressed: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub accent_text: u32,
    pub danger: u32,
    pub warning: u32,
    pub success: u32,
    pub selection: u32,
    pub sidebar: u32,
    pub tab_bar: u32,
    pub active_tab: u32,
    pub active_line: u32,
    pub cursor: u32,

    pub keyword: u32,
    pub string: u32,
    pub comment: u32,
    pub number: u32,
    pub function: u32,
    pub typ: u32,
    pub tag: u32,
    pub operator: u32,
    pub property: u32,
    pub attribute: u32,
    pub escape: u32,
    pub regexp: u32,
    pub punctuation: u32,

    pub keyword_bold: bool,
    pub type_italic: bool,
}

const LIGHT: &str = "light";
const DARK: &str = "dark";
const SYSTEM: &str = "system";

static THEMES: LazyLock<Vec<Theme>> = LazyLock::new(|| {
    let seeds: Vec<Seed> =
        serde_json::from_str(include_str!("../themes.json")).expect("themes.json");
    let mut themes = vec![default_light(), default_dark()];
    themes.extend(seeds.iter().map(Theme::from_seed));
    themes
});

pub fn all() -> &'static [Theme] {
    &THEMES
}

pub fn lookup(id: &str) -> Option<&'static Theme> {
    THEMES.iter().find(|theme| theme.id == id)
}

/// Resolves a setting. `dark` is the system appearance, used by "system".
pub fn resolve(id: &str, dark: bool) -> &'static Theme {
    match id {
        "" | SYSTEM => default_for(dark),
        LIGHT => lookup(LIGHT).unwrap_or_else(|| default_for(false)),
        DARK => lookup(DARK).unwrap_or_else(|| default_for(true)),
        _ => lookup(id).unwrap_or_else(|| default_for(dark)),
    }
}

pub fn default_for(dark: bool) -> &'static Theme {
    lookup(if dark { DARK } else { LIGHT }).unwrap_or(&THEMES[0])
}

impl Theme {
    fn from_seed(seed: &Seed) -> Self {
        let s = &seed.seeds;
        let dark = seed.dark;
        let background = parse_or(&s.background, 0x161A22FF);
        let surface = parse_or(&s.surface, background);
        let text = parse_or(&s.text, 0xDAE0EBFF);
        let muted = parse_or(&s.muted, mix(text, background, 0.45));
        let accent = parse_or(&s.accent, 0x6E82EBFF);
        let border = parse_or(&s.border, mix(background, text, 0.15));
        let danger = parse_or(&s.danger, 0xEE7272FF);
        let warning = parse_or(&s.warning, 0xECB939FF);
        let success = parse_or(&s.success, 0x52CF82FF);
        let keyword = parse_or(&s.keyword, accent);
        let string = parse_or(&s.string, success);
        let comment = parse_or(&s.comment, muted);
        let number = parse_or(&s.number, warning);
        let function = parse_or(&s.function, accent);
        let typ = parse_or(&s.typ, accent);
        let tag = parse_or(&s.tag, keyword);
        let operator = parse_or(&s.operator, text);
        let property = parse_or(&s.property, function);
        let attribute = parse_or(&s.attribute, property);
        let escape = parse_or(&s.escape, number);
        let regexp = parse_or(&s.regexp, string);
        let punctuation = parse_or(&s.punctuation, mix(text, muted, 0.35));
        let selection = parse_or(
            &s.selection,
            with_alpha(accent, if dark { 0.26 } else { 0.20 }),
        );
        let active_line = parse_or(
            &s.active_line,
            mix(background, text, if dark { 0.045 } else { 0.03 }),
        );

        Self {
            id: seed.id.clone(),
            name: seed.name.clone(),
            dark,
            background,
            surface,
            surface_hover: mix(surface, text, 0.07),
            surface_pressed: mix(surface, text, 0.14),
            border,
            text,
            muted,
            accent,
            accent_text: ink_on(accent, background, text),
            danger,
            warning,
            success,
            selection,
            sidebar: parse_or(&s.sidebar, surface),
            tab_bar: parse_or(&s.tab_bar, surface),
            active_tab: parse_or(&s.active_tab, background),
            active_line,
            cursor: parse_or(&s.cursor, accent),
            keyword,
            string,
            comment,
            number,
            function,
            typ,
            tag,
            operator,
            property,
            attribute,
            escape,
            regexp,
            punctuation,
            keyword_bold: !s.no_bold_keyword.unwrap_or(false),
            type_italic: s.italic_type.unwrap_or(false),
        }
    }

    /// Returns a copy of the palette with the acrylic background tint applied
    /// at `opacity_percent` (0 = clearest glass, 100 = fully opaque).
    ///
    /// The slider maps into the same 35%..100% tint range Notepads' acrylic
    /// brush uses: even at 0% a minimum tint keeps frosted surfaces legible
    /// over bright wallpapers. Only background surfaces and state overlays
    /// change alpha; foreground, accent and syntax colours stay opaque. The
    /// hover/pressed/current-line overlays and border use fixed translucent
    /// alphas that composite to the original opaque colours at 100%.
    pub fn with_background_tint_opacity(&self, opacity_percent: f32) -> Theme {
        const MIN_TINT: f32 = 0.35;
        let slider = if opacity_percent.is_finite() {
            (opacity_percent / 100.0).clamp(0.0, 1.0)
        } else {
            0.75
        };
        // At 100% keep the classic opaque theme byte-for-byte.
        if slider >= 1.0 {
            return self.clone();
        }
        let opacity = MIN_TINT + (1.0 - MIN_TINT) * slider;
        let mut theme = self.clone();
        let background_alpha = |color: u32| with_alpha(color, opacity);
        theme.background = background_alpha(self.background);
        theme.surface = background_alpha(self.surface);
        theme.sidebar = background_alpha(self.sidebar);
        theme.tab_bar = background_alpha(self.tab_bar);
        theme.active_tab = background_alpha(self.active_tab);

        // A hairline glass edge stays visible even on the clearest setting,
        // and reaches the solid theme border at 100%.
        theme.border = with_alpha(self.border, 0.35 + 0.65 * opacity);

        // State fills are overlays: at 100% they blend over the panel surface
        // to the exact colours the opaque themes used.
        let hover_rgb = mix(self.surface, self.text, 0.07 / 0.35);
        theme.surface_hover = with_alpha(hover_rgb, 0.35);
        let pressed_rgb = mix(self.surface, self.text, 0.14 / 0.45);
        theme.surface_pressed = with_alpha(pressed_rgb, 0.45);
        let active_line_t = if self.dark { 0.045 } else { 0.03 };
        let active_line_rgb = mix(self.background, self.text, active_line_t / 0.30);
        theme.active_line = with_alpha(active_line_rgb, 0.30);
        theme
    }

    /// Builds the VS Code theme JSON gpui-monaco consumes.
    ///
    /// The rules are TextMate scopes in Monaco style: a selector matches itself
    /// and every dotted scope below it, so broad rules (`comment`, `string`)
    /// set the default for a family and deeper rules refine it. Every scope is
    /// mapped to one of the seed-derived fields above; adding coverage never
    /// introduces a color outside the theme.
    pub fn vscode_json(&self) -> String {
        let hex = |c: u32| hex(c);
        let token = |scope: &[&str], color: u32, style: Option<&str>| {
            let mut settings = serde_json::json!({ "foreground": format!("#{}", hex(color)) });
            if let Some(style) = style {
                settings["fontStyle"] = serde_json::Value::String(style.to_string());
            }
            serde_json::json!({ "scope": scope, "settings": settings })
        };
        let keyword_style = if self.keyword_bold {
            Some("bold")
        } else {
            None
        };
        let type_style = if self.type_italic {
            Some("italic")
        } else {
            None
        };
        // `""` clears the font style inherited from `meta` (which is italic):
        // meta-scoped rules such as `meta.tag` must not inherit it.
        let no_style = Some("");
        let rules = vec![
            // Default text.
            token(&[""], self.text, None),
            // Comments, including doc comments and the markers that open them.
            token(
                &[
                    "comment",
                    "comment.line",
                    "comment.line.double-slash",
                    "comment.line.number-sign",
                    "comment.block",
                    "comment.block.documentation",
                    "punctuation.definition.comment",
                ],
                self.comment,
                Some("italic"),
            ),
            // String literals and the fragments a grammar splits them into.
            token(
                &[
                    "string",
                    "string.quoted",
                    "string.quoted.single",
                    "string.quoted.double",
                    "string.quoted.triple",
                    "string.quoted.other",
                    "string.template",
                    "string.interpolated",
                    "string.unquoted",
                ],
                self.string,
                None,
            ),
            // Escape sequences inside strings and character literals.
            token(
                &[
                    "constant.character.escape",
                    "constant.other.escape",
                    "string.escape",
                    "escape",
                ],
                self.escape,
                None,
            ),
            // Numbers, booleans, nulls and other literal constants.
            token(
                &[
                    "constant",
                    "constant.numeric",
                    "constant.numeric.integer",
                    "constant.numeric.float",
                    "constant.numeric.hex",
                    "constant.numeric.octal",
                    "constant.numeric.binary",
                    "constant.numeric.decimal",
                    "constant.language",
                    "constant.language.boolean",
                    "constant.language.null",
                    "support.constant",
                    "variable.other.constant",
                    "variable.other.enummember",
                    "number",
                    "number.hex",
                    "number.binary",
                    "number.octal",
                    "number.float",
                ],
                self.number,
                None,
            ),
            // Keywords, storage classes, modifiers, control flow and imports.
            token(
                &[
                    "keyword",
                    "keyword.control",
                    "keyword.control.flow",
                    "keyword.control.conditional",
                    "keyword.control.loop",
                    "keyword.control.exception",
                    "keyword.control.import",
                    "keyword.control.directive",
                    "keyword.control.module",
                    "keyword.control.at-rule",
                    "keyword.declaration",
                    "keyword.declaration.function",
                    "keyword.declaration.type",
                    "keyword.declaration.variable",
                    "keyword.function",
                    "keyword.type",
                    "keyword.other",
                    "keyword.other.import",
                    "keyword.other.package",
                    "keyword.other.directive",
                    "storage",
                    "storage.modifier",
                    "storage.type",
                ],
                self.keyword,
                keyword_style,
            ),
            // Functions, methods, constructors, macros and callables.
            token(
                &[
                    "entity.name.function",
                    "entity.name.function.member",
                    "entity.name.function.constructor",
                    "entity.name.function.macro",
                    "entity.name.function.preprocessor",
                    "entity.name.function.decorator",
                    "support.function",
                    "support.function.builtin",
                    "support.function.magic",
                    "variable.function",
                ],
                self.function,
                None,
            ),
            // Parameters read like properties: local values that belong to a
            // callable rather than to the buffer as a whole.
            token(
                &["variable.parameter", "variable.parameter.function"],
                self.property,
                None,
            ),
            // Types, classes, interfaces, enums, namespaces and built-ins.
            token(
                &[
                    "entity.name.type",
                    "entity.name.type.class",
                    "entity.name.type.struct",
                    "entity.name.type.enum",
                    "entity.name.type.interface",
                    "entity.name.type.trait",
                    "entity.name.type.alias",
                    "entity.name.type.parameter",
                    "entity.name.type.primitive",
                    "entity.name.type.builtin",
                    "entity.name.namespace",
                    "entity.name.type.namespace",
                    "entity.name.type.module",
                    "support.type",
                    "support.type.primitive",
                    "support.type.builtin",
                    "support.type.exception",
                    "support.class",
                    "support.class.component",
                    "storage.type",
                ],
                self.typ,
                type_style,
            ),
            // Local variables and fields that are not properties.
            token(
                &[
                    "variable",
                    "variable.other",
                    "variable.other.readwrite",
                    "variable.other.object",
                ],
                self.text,
                None,
            ),
            // Properties, fields and object/map keys.
            token(
                &[
                    "variable.other.property",
                    "variable.other.property.readonly",
                    "variable.other.object.property",
                    "support.variable.property",
                    "support.variable.property.dom",
                    "support.type.property-name",
                    "support.type.property-name.json",
                    "support.type.property-name.css",
                    "support.type.property-name.media",
                    "variable.other.member",
                    "variable.other.field",
                    "meta.object-literal.key",
                    "meta.object-literal.key.js",
                    "meta.object-literal.key.ts",
                    "meta.objectliteral.key",
                ],
                self.property,
                no_style,
            ),
            // Attributes: HTML/XML/JSX attributes and CSS selectors.
            token(
                &[
                    "entity.other.attribute-name",
                    "entity.other.attribute-name.html",
                    "entity.other.attribute-name.xml",
                    "entity.other.attribute-name.jsx",
                    "entity.other.attribute-name.tsx",
                    "entity.other.attribute-name.class",
                    "entity.other.attribute-name.class.css",
                    "entity.other.attribute-name.id",
                    "entity.other.attribute-name.id.css",
                    "entity.other.attribute-name.pseudo-class.css",
                    "entity.other.attribute-name.pseudo-element.css",
                ],
                self.attribute,
                None,
            ),
            // Tag names and the tag structure that wraps them, including
            // JSX/TSX elements and their component names.
            token(
                &[
                    "entity.name.tag",
                    "entity.name.tag.html",
                    "entity.name.tag.xml",
                    "entity.name.tag.jsx",
                    "entity.name.tag.tsx",
                    "entity.name.tag.component",
                    "meta.tag",
                    "meta.tag.html",
                    "meta.tag.xml",
                    "meta.tag.block",
                    "meta.tag.inline",
                    "meta.tag.jsx",
                    "meta.tag.tsx",
                ],
                self.tag,
                no_style,
            ),
            // Operators.
            token(
                &[
                    "keyword.operator",
                    "keyword.operator.arithmetic",
                    "keyword.operator.assignment",
                    "keyword.operator.comparison",
                    "keyword.operator.logical",
                    "keyword.operator.bitwise",
                    "keyword.operator.ternary",
                    "keyword.operator.spread",
                    "keyword.operator.new",
                    "keyword.operator.delete",
                    "keyword.operator.typeof",
                    "keyword.operator.instanceof",
                    "keyword.operator.in",
                    "keyword.operator.of",
                    "keyword.operator.type",
                    "keyword.operator.optional",
                    "keyword.operator.null-coalescing",
                    "keyword.operator.word",
                ],
                self.operator,
                None,
            ),
            // Punctuation, accessors and delimiters. Comment markers are
            // handled by the comment rule above, which is deeper here.
            token(
                &[
                    "punctuation",
                    "punctuation.accessor",
                    "punctuation.accessor.optional",
                    "punctuation.bracket",
                    "punctuation.delimiter",
                    "punctuation.special",
                    "punctuation.separator",
                    "punctuation.separator.comma",
                    "punctuation.separator.colon",
                    "punctuation.separator.semicolon",
                    "punctuation.separator.key-value",
                    "punctuation.terminator",
                    "punctuation.section",
                    "punctuation.section.embedded",
                    "punctuation.definition",
                    "punctuation.definition.tag",
                    "punctuation.definition.tag.begin",
                    "punctuation.definition.tag.end",
                    "punctuation.definition.block",
                    "punctuation.definition.group",
                    "punctuation.definition.array",
                    "punctuation.definition.parameters",
                    "punctuation.definition.arguments",
                    "delimiter",
                    "delimiter.parenthesis",
                    "delimiter.bracket",
                    "delimiter.curly",
                    "delimiter.angle",
                    "delimiter.comma",
                    "delimiter.period",
                    "delimiter.html",
                    "delimiter.xml",
                    "meta.brace",
                    "meta.brace.round",
                    "meta.brace.square",
                    "meta.brace.curly",
                    "meta.brace.angle",
                ],
                self.punctuation,
                no_style,
            ),
            // Regular expression literals in every spelling grammars use.
            token(
                &[
                    "string.regexp",
                    "string.regex",
                    "constant.regexp",
                    "regexp",
                    "regex",
                ],
                self.regexp,
                None,
            ),
            // Markup: headings keep the bold text style.
            token(
                &[
                    "markup.heading",
                    "markup.heading.1",
                    "markup.heading.2",
                    "markup.heading.3",
                    "markup.heading.4",
                    "markup.heading.5",
                    "markup.heading.6",
                    "markup.heading.markdown",
                    "entity.name.section",
                    "text.title",
                ],
                self.text,
                Some("bold"),
            ),
            token(&["markup.bold", "text.strong"], self.text, Some("bold")),
            token(
                &["markup.italic", "text.emphasis"],
                self.text,
                Some("italic"),
            ),
            // Links, link labels and bare URIs.
            token(
                &[
                    "markup.underline.link",
                    "markup.underline.link.markdown",
                    "markup.link",
                    "markup.link.url",
                    "markup.link.label",
                    "string.other.link",
                    "text.reference",
                    "text.uri",
                ],
                self.accent,
                None,
            ),
            // Inline and fenced code.
            token(
                &[
                    "markup.inline.raw",
                    "markup.raw",
                    "markup.raw.block",
                    "markup.raw.inline",
                    "markup.fenced_code",
                    "markup.fenced_code.block",
                    "text.literal",
                ],
                self.string,
                None,
            ),
            // Block quotes and list markers.
            token(
                &["markup.quote", "markup.quote.markdown"],
                self.comment,
                Some("italic"),
            ),
            token(
                &[
                    "markup.list",
                    "markup.list.numbered",
                    "markup.list.unnumbered",
                    "markup.list.checked",
                    "markup.list.unchecked",
                ],
                self.punctuation,
                None,
            ),
            // Diff-like markup and invalid scopes.
            token(
                &["markup.inserted", "markup.inserted.diff"],
                self.success,
                None,
            ),
            token(
                &[
                    "markup.deleted",
                    "markup.deleted.diff",
                    "invalid",
                    "invalid.illegal",
                    "invalid.deprecated",
                    "invalid.broken",
                    "invalid.unimplemented",
                    "illegal",
                ],
                self.danger,
                None,
            ),
            // Existing catch-all: embedded/meta text is quiet like a comment.
            token(&["meta"], self.comment, Some("italic")),
        ];

        let mut colors = serde_json::Map::new();
        let mut put = |key: &str, value: String| {
            colors.insert(key.to_string(), serde_json::Value::String(value));
        };
        put("editor.background", format!("#{}", hex(self.background)));
        put("editor.foreground", format!("#{}", hex(self.text)));
        // Chrome surfaces painted on top of the editor background inherit the
        // same tint when opaque; making the gutter and minimap transparent
        // avoids compositing a second translucent layer over the editor.
        put("editorGutter.background", "#00000000".into());
        put("minimap.background", "#00000000".into());
        // Sticky-scroll headers must occlude lines scrolled underneath them,
        // so they keep a (stacked) translucent surface tint instead of being
        // fully transparent.
        put(
            "editorStickyScroll.background",
            format!("#{}", hex(self.background)),
        );
        put(
            "editorStickyScrollGutter.background",
            format!("#{}", hex(self.background)),
        );
        put(
            "editor.lineHighlightBackground",
            format!("#{}", hex(self.active_line)),
        );
        put(
            "editor.selectionBackground",
            format!("#{}", hex(self.selection)),
        );
        put(
            "editor.inactiveSelectionBackground",
            format!("#{}", hex(with_alpha(self.selection, 0.55))),
        );
        put(
            "editorLineNumber.foreground",
            format!("#{}", hex(with_alpha(self.muted, 0.78))),
        );
        put(
            "editorLineNumber.activeForeground",
            format!("#{}", hex(self.text)),
        );
        put("editorCursor.foreground", format!("#{}", hex(self.cursor)));
        for (index, (inactive, active)) in indent_guide_palette(self.dark).iter().enumerate() {
            put(
                &format!("editorIndentGuide.background{}", index + 1),
                format!("#{}", hex(with_alpha(*inactive, 0.62))),
            );
            put(
                &format!("editorIndentGuide.activeBackground{}", index + 1),
                format!("#{}", hex(with_alpha(*active, 0.92))),
            );
        }
        put(
            "editorWhitespace.foreground",
            format!("#{}", hex(with_alpha(self.muted, 0.42))),
        );
        put("editorWidget.background", format!("#{}", hex(self.surface)));
        put("editorWidget.border", format!("#{}", hex(self.border)));
        put(
            "editor.findMatchBackground",
            format!("#{}", hex(with_alpha(self.warning, 0.35))),
        );
        put(
            "editor.findMatchHighlightBackground",
            format!("#{}", hex(with_alpha(self.warning, 0.22))),
        );
        put("editorError.foreground", format!("#{}", hex(self.danger)));
        put(
            "editorWarning.foreground",
            format!("#{}", hex(self.warning)),
        );

        serde_json::json!({
            "name": self.id,
            "type": if self.dark { "dark" } else { "light" },
            "colors": colors,
            "tokenColors": rules,
        })
        .to_string()
    }
}

/// Six clearly separated hues for nested indent guides. The active guide
/// uses the brighter variant so the current indentation block stands out.
fn indent_guide_palette(dark: bool) -> [(u32, u32); 6] {
    if dark {
        [
            (0xFF6B6BFF, 0xFF8F8FFF),
            (0xFFD43BFF, 0xFFE066FF),
            (0x51CF66FF, 0x69DB7CFF),
            (0x22D3EEFF, 0x66E3F2FF),
            (0x4DABF7FF, 0x74C0FCFF),
            (0xDA77F2FF, 0xE599F7FF),
        ]
    } else {
        [
            (0xC92A2AFF, 0xE03131FF),
            (0xA67C00FF, 0xC99A00FF),
            (0x2B8A3EFF, 0x2F9E44FF),
            (0x0B7285FF, 0x1098ADFF),
            (0x1864ABFF, 0x1971C2FF),
            (0x862E9CFF, 0x9C36B5FF),
        ]
    }
}

fn default_light() -> Theme {
    let mut theme = base_theme(
        LIGHT,
        "ZPad Acrylic Light",
        false,
        0xFCFCFDFF,
        0xF5F7FAFF,
        0xE2E6EEFF,
        0x1D232FFF,
        0x646E7EFF,
        0x3D5BC7FF,
        0xD62C2CFF,
        0xC8710AFF,
        0x189446FF,
    );
    theme.keyword = 0x6A44B5FF;
    theme.string = 0x197250FF;
    theme.escape = 0x9C4E18FF;
    theme.regexp = 0x196B62FF;
    theme.comment = 0x8791A2FF;
    theme.number = 0xA45916FF;
    theme.function = 0x2958C4FF;
    theme.typ = 0x11707AFF;
    theme.property = 0x236192FF;
    theme.attribute = 0x236192FF;
    theme.punctuation = 0x727C8EFF;
    theme.tag = 0x6A44B5FF;
    theme.operator = 0x5A6577FF;
    theme
}

fn default_dark() -> Theme {
    let mut theme = base_theme(
        DARK,
        "ZPad Acrylic Dark",
        true,
        0x161A22FF,
        0x1C212BFF,
        0x29303DFF,
        0xDAE0EBFF,
        0x8B95A7FF,
        0x6E82EBFF,
        0xEE7272FF,
        0xECB939FF,
        0x52CF82FF,
    );
    theme.keyword = 0xB499EDFF;
    theme.string = 0x7ACBA4FF;
    theme.escape = 0xDF9D67FF;
    theme.regexp = 0x72C5B6FF;
    theme.comment = 0x6D778AFF;
    theme.number = 0xE3B76EFF;
    theme.function = 0x7CA4F5FF;
    theme.typ = 0x65C2C6FF;
    theme.property = 0x8BBBE0FF;
    theme.attribute = 0x8BBBE0FF;
    theme.punctuation = 0x828D9FFF;
    theme.tag = 0xB499EDFF;
    theme.operator = 0x949FB2FF;
    theme
}

#[allow(clippy::too_many_arguments)]
fn base_theme(
    id: &str,
    name: &str,
    dark: bool,
    background: u32,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    danger: u32,
    warning: u32,
    success: u32,
) -> Theme {
    Theme {
        id: id.into(),
        name: name.into(),
        dark,
        background,
        surface,
        surface_hover: mix(surface, text, 0.07),
        surface_pressed: mix(surface, text, 0.14),
        border,
        text,
        muted,
        accent,
        accent_text: ink_on(accent, background, text),
        danger,
        warning,
        success,
        selection: with_alpha(accent, if dark { 0.26 } else { 0.20 }),
        sidebar: if dark { 0x12161DFF } else { 0xEEF1F6FF },
        tab_bar: if dark { 0x141820FF } else { 0xF4F6F9FF },
        active_tab: if dark { 0x161A22FF } else { 0xFCFCFDFF },
        active_line: if dark {
            mix(background, text, 0.045)
        } else {
            mix(background, text, 0.03)
        },
        cursor: accent,
        keyword: text,
        string: text,
        comment: muted,
        number: text,
        function: text,
        typ: text,
        tag: text,
        operator: text,
        property: text,
        attribute: text,
        escape: text,
        regexp: text,
        punctuation: mix(text, muted, 0.35),
        keyword_bold: true,
        type_italic: false,
    }
}

fn parse_or(value: &Option<String>, fallback: u32) -> u32 {
    value.as_deref().map(parse).unwrap_or(fallback)
}

/// Parses `RRGGBB` or `RRGGBBAA` into `0xRRGGBBAA`.
fn parse(value: &str) -> u32 {
    let value = value.trim_start_matches('#');
    let mut rgb = u32::from_str_radix(value.get(0..6).unwrap_or("000000"), 16).unwrap_or(0);
    rgb = (rgb << 8) | 0xFF;
    if value.len() >= 8 {
        let alpha = u32::from_str_radix(&value[6..8], 16).unwrap_or(255);
        rgb = (rgb & 0xFFFF_FF00) | alpha;
    }
    rgb
}

fn hex(color: u32) -> String {
    format!("{:08X}", color)
}

fn mix(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |shift: u32| {
        let av = ((a >> shift) & 0xFF) as f32;
        let bv = ((b >> shift) & 0xFF) as f32;
        (av + (bv - av) * t).round() as u32
    };
    (channel(24) << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn with_alpha(color: u32, alpha: f32) -> u32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    (color & 0xFFFF_FF00) | a
}

fn luminance(color: u32) -> f32 {
    let channel = |v: u32| {
        let s = v as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    let r = channel((color >> 24) & 0xFF);
    let g = channel((color >> 16) & 0xFF);
    let b = channel((color >> 8) & 0xFF);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: u32, b: u32) -> f32 {
    let (mut la, mut lb) = (luminance(a), luminance(b));
    if la < lb {
        std::mem::swap(&mut la, &mut lb);
    }
    (la + 0.05) / (lb + 0.05)
}

fn ink_on(fill: u32, background: u32, text: u32) -> u32 {
    if contrast(fill, background) >= 4.5 {
        return background;
    }
    let white = 0xFFFFFFFF;
    if contrast(fill, white) >= 4.5 {
        return white;
    }
    if contrast(fill, text) >= 4.5 {
        return text;
    }
    let black = 0x000000FF;
    if contrast(fill, black) >= contrast(fill, white) {
        black
    } else {
        white
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_twenty_themes_load() {
        assert_eq!(all().len(), 20);
        for id in ["light", "dark", "one-dark", "ink-wash", "monokai"] {
            assert!(lookup(id).is_some(), "{id}");
        }
    }

    #[test]
    fn indent_guide_palette_has_six_distinct_levels() {
        for dark in [true, false] {
            let palette = indent_guide_palette(dark);
            let unique: std::collections::HashSet<u32> =
                palette.iter().map(|(inactive, _)| *inactive).collect();
            assert_eq!(unique.len(), 6);
            for pair in palette.windows(2) {
                assert_ne!(pair[0].0, pair[1].0);
                assert_ne!(pair[0].1, pair[1].1);
            }
        }
        let theme = lookup("dark").unwrap();
        let json: serde_json::Value = serde_json::from_str(&theme.vscode_json()).unwrap();
        let colors = json["colors"].as_object().unwrap();
        let generated: std::collections::HashSet<String> = (1..=6)
            .map(|level| {
                colors[&format!("editorIndentGuide.background{level}")]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(generated.len(), 6);
        assert_eq!(
            colors["editorIndentGuide.background1"].as_str(),
            Some("#FF6B6B9E")
        );
    }

    #[test]
    fn named_theme_keeps_seed_colors() {
        let theme = lookup("one-dark").unwrap();
        assert_eq!(theme.background, 0x282C34FF);
        assert_eq!(theme.keyword, 0xC678DDFF);
        assert_eq!(theme.comment, 0x69707EFF);
        assert!(!theme.keyword_bold);
    }

    #[test]
    fn every_theme_builds_valid_vscode_json() {
        for theme in all() {
            let json = theme.vscode_json();
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(value["name"], theme.id);
            assert!(value["tokenColors"].as_array().unwrap().len() >= 20);
        }
    }

    fn is_hex_color(value: &str) -> bool {
        let Some(hex) = value.strip_prefix('#') else {
            return false;
        };
        matches!(hex.len(), 6 | 8) && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    #[test]
    fn every_theme_covers_semantic_scopes_with_valid_colors() {
        const KEY_SCOPES: &[&str] = &[
            "comment",
            "string",
            "keyword",
            "constant.numeric",
            "entity.name.function",
            "entity.name.type",
            "entity.name.tag",
            "variable.other.property",
            "keyword.operator",
            "markup.heading",
            "invalid",
        ];

        for theme in all() {
            let json = theme.vscode_json();
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            let rules = value["tokenColors"]
                .as_array()
                .unwrap_or_else(|| panic!("{} has no tokenColors array", theme.id));
            assert!(!rules.is_empty(), "{} has no token rules", theme.id);

            let mut scopes = std::collections::HashSet::new();
            for (index, rule) in rules.iter().enumerate() {
                let settings = rule["settings"].as_object().unwrap_or_else(|| {
                    panic!("{} token rule {index} has no settings object", theme.id)
                });
                assert!(
                    !settings.is_empty(),
                    "{} token rule {index} has empty settings",
                    theme.id
                );
                let foreground = settings
                    .get("foreground")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_else(|| panic!("{} token rule {index} has no foreground", theme.id));
                assert!(
                    is_hex_color(foreground),
                    "{} token rule {index} has invalid foreground {foreground:?}",
                    theme.id
                );
                let rule_scopes = rule["scope"].as_array().unwrap_or_else(|| {
                    panic!("{} token rule {index} has no scope array", theme.id)
                });
                assert!(
                    !rule_scopes.is_empty(),
                    "{} token rule {index} has no scopes",
                    theme.id
                );
                for scope in rule_scopes {
                    let scope = scope.as_str().unwrap_or_else(|| {
                        panic!("{} token rule {index} has a non-string scope", theme.id)
                    });
                    scopes.insert(scope.to_string());
                }
            }

            for scope in KEY_SCOPES {
                assert!(
                    scopes.contains(*scope),
                    "{} is missing the {scope} scope",
                    theme.id
                );
            }
        }
    }

    #[test]
    fn acrylic_tint_scales_background_alpha_only() {
        let base = lookup("dark").unwrap();
        let clear = base.with_background_tint_opacity(0.0);
        assert_eq!(
            clear.background & 0xFF,
            with_alpha(base.background, 0.35) & 0xFF
        );
        assert_eq!(clear.surface & 0xFF, with_alpha(base.surface, 0.35) & 0xFF);
        assert_eq!(
            clear.border & 0xFF,
            with_alpha(base.border, 0.35 + 0.65 * 0.35) & 0xFF
        );
        assert_eq!(clear.text, base.text);
        assert_eq!(clear.accent, base.accent);
        assert_eq!(clear.keyword, base.keyword);

        let frosted = base.with_background_tint_opacity(75.0);
        let frosted_alpha = 0.35 + 0.65 * 0.75;
        assert_eq!(
            frosted.background & 0xFF,
            with_alpha(base.background, frosted_alpha) & 0xFF
        );
        assert_eq!(
            frosted.surface & 0xFF,
            with_alpha(base.surface, frosted_alpha) & 0xFF
        );
        assert_eq!(frosted.keyword, base.keyword);

        let opaque = base.with_background_tint_opacity(100.0);
        assert_eq!(opaque.background, base.background);
        assert_eq!(opaque.surface, base.surface);
        assert_eq!(opaque.border, base.border);
        assert_eq!(opaque.surface_hover, base.surface_hover);
        assert_eq!(opaque.active_line, base.active_line);

        // Just below opaque, state fills are translucent overlays rather than
        // solid slabs.
        let near = base.with_background_tint_opacity(99.0);
        assert_eq!(near.surface_hover & 0xFF, 0x59); // 35%
        assert_eq!(near.active_line & 0xFF, 0x4D); // 30%
        assert_eq!(
            near.surface_hover,
            with_alpha(mix(base.surface, base.text, 0.07 / 0.35), 0.35)
        );
        assert_eq!(
            near.active_line,
            with_alpha(mix(base.background, base.text, 0.045 / 0.30), 0.30)
        );
    }

    #[test]
    fn system_resolves_to_default_pair() {
        assert_eq!(resolve("system", false).id, "light");
        assert_eq!(resolve("system", true).id, "dark");
        assert_eq!(resolve("nope", true).id, "dark");
    }
}
