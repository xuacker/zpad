//! External formatter support ported from Winc's formatting feature.
//!
//! Formatters are external tools detected by project files or selected in
//! Settings. A formatter is an argv template: the editor sends the document on
//! stdin and reads the formatted text from stdout (or reads back `{temp-file}`
//! for tools that edit a file in place). Commands are never passed through a
//! shell, get a bounded deadline, and are killed if they do not finish.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use wait_timeout::ChildExt;

use crate::settings::Settings;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-language formatter selection values stored in `Settings::formatter_tools`.
pub const CHOICE_AUTO: &str = "auto";
pub const CHOICE_OFF: &str = "off";
pub const CHOICE_CUSTOM: &str = "custom";

/// Maps a path extension to the language id used by formatter defaults. The
/// app normally has a resolved Monaco language id; this fallback keeps
/// formatting available while the bundled language registry is still loading
/// or for documents without an explicit language.
pub fn language_id_for_path(path: &Path) -> Option<&'static str> {
    let name = path.file_name().and_then(|name| name.to_str())?;
    if matches!(name, "Makefile" | "makefile" | "GNUmakefile") {
        return Some("makefile");
    }
    if matches!(name, "Dockerfile" | "Containerfile") {
        return Some("dockerfile");
    }
    if name == "CMakeLists.txt" {
        return Some("cmake");
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let id = match ext.as_str() {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyi" | "pyw" => "python",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "dart" => "dart",
        "cs" => "csharp",
        "rb" => "ruby",
        "lua" => "lua",
        "php" => "php",
        "sh" | "bash" | "zsh" | "fish" | "ksh" => "shell",
        "sql" => "sql",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "json" => "json",
        "jsonc" | "json5" => "jsonc",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "md" | "markdown" | "mdown" | "mkd" => "markdown",
        "html" | "htm" | "xhtml" => "html",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "vue" => "vue",
        "xml" | "xsd" | "xsl" | "xslt" => "xml",
        "svg" => "svg",
        "ini" | "cfg" | "conf" | "properties" => "ini",
        "zig" => "zig",
        "nix" => "nix",
        "proto" => "protobuf",
        "graphql" | "gql" => "graphql",
        "tf" | "hcl" => "hcl",
        "dockerfile" => "dockerfile",
        "fs" | "fsi" | "fsx" => "fsharp",
        _ => return None,
    };
    Some(id)
}

/// A file extension for a language id, used for sample files and placeholder
/// paths for unsaved documents.
pub fn extension_for_language(language: &str) -> &'static str {
    match language.trim().to_ascii_lowercase().as_str() {
        "rust" => "rs",
        "go" => "go",
        "python" => "py",
        "c" => "c",
        "cpp" => "cpp",
        "java" => "java",
        "kotlin" => "kt",
        "swift" => "swift",
        "dart" => "dart",
        "csharp" => "cs",
        "ruby" => "rb",
        "lua" => "lua",
        "php" => "php",
        "shell" => "sh",
        "sql" => "sql",
        "javascript" => "js",
        "javascriptreact" => "jsx",
        "typescript" => "ts",
        "typescriptreact" => "tsx",
        "json" => "json",
        "jsonc" => "jsonc",
        "yaml" => "yaml",
        "toml" => "toml",
        "markdown" => "md",
        "html" => "html",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "vue" => "vue",
        "xml" => "xml",
        "svg" => "svg",
        "fsharp" => "fs",
        _ => "txt",
    }
}

/// One sign in the project that indicates a formatter is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sign {
    /// A file with this name exists.
    File(&'static str),
    /// `package.json` has this key, or declares this dependency.
    Package(&'static str),
    /// `pyproject.toml` has this section (for example `tool.black`).
    Pyproject(&'static str),
}

/// When the automatic selection should choose a preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auto {
    /// The language's canonical formatter; always selected.
    Always,
    /// Selected when a matching project sign is found; if no sign is found it
    /// participates in the installed-tool fallback.
    When(&'static [Sign]),
    /// Selected when installed if the project has no stronger sign.
    Installed,
    /// Never chosen automatically (safe default only; manual selection works).
    Never,
}

/// A preset external formatter, adapted from Winc's formatter catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    /// Command template. Placeholders: `{path}`, `{file}`, `{name}`,
    /// `{temp-file}`, `{rust-edition}`.
    pub command: &'static str,
    pub languages: &'static [&'static str],
    pub auto: Auto,
    pub install_hint: &'static str,
}

impl Preset {
    pub fn supports(&self, language: &str) -> bool {
        self.languages
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(language.trim()))
    }

    pub fn program(&self) -> &'static str {
        self.command.split_whitespace().next().unwrap_or("")
    }

    pub fn argv(&self) -> Vec<String> {
        parse_command_line(self.command).unwrap_or_default()
    }
}

const PRETTIER_SIGNS: &[Sign] = &[
    Sign::File(".prettierrc"),
    Sign::File(".prettierrc.json"),
    Sign::File(".prettierrc.json5"),
    Sign::File(".prettierrc.yaml"),
    Sign::File(".prettierrc.yml"),
    Sign::File(".prettierrc.toml"),
    Sign::File(".prettierrc.js"),
    Sign::File(".prettierrc.cjs"),
    Sign::File(".prettierrc.mjs"),
    Sign::File(".prettierrc.ts"),
    Sign::File("prettier.config.js"),
    Sign::File("prettier.config.cjs"),
    Sign::File("prettier.config.mjs"),
    Sign::File("prettier.config.ts"),
    Sign::Package("prettier"),
];

const BIOME_SIGNS: &[Sign] = &[
    Sign::File("biome.json"),
    Sign::File("biome.jsonc"),
    Sign::Package("@biomejs/biome"),
];

const OXFMT_SIGNS: &[Sign] = &[
    Sign::File(".oxfmtrc.json"),
    Sign::File(".oxfmtrc.jsonc"),
    Sign::File("oxfmt.config.ts"),
    Sign::File("oxfmt.config.mts"),
    Sign::Package("oxfmt"),
];

const BLACK_SIGNS: &[Sign] = &[Sign::Pyproject("tool.black")];
const RUFF_SIGNS: &[Sign] = &[
    Sign::File("ruff.toml"),
    Sign::File(".ruff.toml"),
    Sign::Pyproject("tool.ruff"),
];
const CLANG_FORMAT_SIGNS: &[Sign] =
    &[Sign::File(".clang-format"), Sign::File("_clang-format")];
const SWIFT_FORMAT_SIGNS: &[Sign] = &[Sign::File(".swift-format")];
const SWIFT_FORMATTER_SIGNS: &[Sign] = &[Sign::File(".swiftformat")];
const TAPLO_SIGNS: &[Sign] = &[Sign::File(".taplo.toml"), Sign::File("taplo.toml")];

/// Preset formatters, ordered by preference within each language. This is the
/// formatting subset of Winc's catalogue, with Linux-friendly commands.
pub const PRESETS: &[Preset] = &[
    Preset {
        id: "rustfmt",
        name: "rustfmt",
        command: "rustfmt --emit stdout --edition {rust-edition}",
        languages: &["rust"],
        auto: Auto::Always,
        install_hint: "Install Rust via rustup, then run: rustup component add rustfmt",
    },
    Preset {
        id: "gofmt",
        name: "gofmt",
        command: "gofmt",
        languages: &["go"],
        auto: Auto::Always,
        install_hint: "Install Go from https://go.dev/dl/ (gofmt is included)",
    },
    Preset {
        id: "prettier",
        name: "Prettier",
        command: "prettier --stdin-filepath {file}",
        languages: &[
            "javascript",
            "javascriptreact",
            "typescript",
            "typescriptreact",
            "vue",
            "css",
            "scss",
            "less",
            "html",
            "markdown",
            "yaml",
            "json",
            "jsonc",
        ],
        auto: Auto::When(PRETTIER_SIGNS),
        install_hint: "Install with: npm install --global prettier",
    },
    Preset {
        id: "biome",
        name: "Biome",
        command: "biome format --stdin-file-path={file}",
        languages: &[
            "javascript",
            "javascriptreact",
            "typescript",
            "typescriptreact",
            "css",
            "json",
            "jsonc",
        ],
        auto: Auto::When(BIOME_SIGNS),
        install_hint: "Install with: npm install --global @biomejs/biome",
    },
    Preset {
        id: "oxfmt",
        name: "Oxfmt",
        command: "oxfmt --stdin-filepath {file}",
        languages: &[
            "javascript",
            "javascriptreact",
            "typescript",
            "typescriptreact",
            "vue",
            "css",
            "scss",
            "less",
            "html",
            "markdown",
            "yaml",
            "json",
            "jsonc",
        ],
        auto: Auto::When(OXFMT_SIGNS),
        install_hint: "Install with: npm install --global oxfmt",
    },
    Preset {
        id: "black",
        name: "Black",
        command: "black --quiet --stdin-filename {file} -",
        languages: &["python"],
        auto: Auto::When(BLACK_SIGNS),
        install_hint: "Install with: pip install black",
    },
    Preset {
        id: "ruff",
        name: "Ruff",
        command: "ruff format --stdin-filename {file} -",
        languages: &["python"],
        auto: Auto::When(RUFF_SIGNS),
        install_hint: "Install with: pip install ruff",
    },
    Preset {
        id: "clang-format",
        name: "ClangFormat",
        command: "clang-format --assume-filename={file}",
        languages: &["c", "cpp", "java", "objective-c", "objective-cpp"],
        auto: Auto::When(CLANG_FORMAT_SIGNS),
        install_hint: "Install clang-format with your system package manager (LLVM)",
    },
    Preset {
        id: "swift-format",
        name: "swift-format",
        command: "swift-format format --assume-filename {file} -",
        languages: &["swift"],
        auto: Auto::When(SWIFT_FORMAT_SIGNS),
        install_hint: "Install the Swift toolchain (swift-format is included in Swift 6+)",
    },
    Preset {
        id: "swiftformat",
        name: "SwiftFormat",
        command: "swiftformat --stdinpath {file}",
        languages: &["swift"],
        auto: Auto::When(SWIFT_FORMATTER_SIGNS),
        install_hint: "Install with: brew install swiftformat",
    },
    Preset {
        id: "taplo",
        name: "Taplo",
        command: "taplo fmt -",
        languages: &["toml"],
        auto: Auto::When(TAPLO_SIGNS),
        install_hint: "Install with: cargo install taplo-cli",
    },
    Preset {
        id: "shfmt",
        name: "shfmt",
        command: "shfmt -filename {file}",
        languages: &["shell"],
        auto: Auto::Installed,
        install_hint: "Install with: go install mvdan.cc/sh/v3/cmd/shfmt@latest",
    },
    Preset {
        id: "google-java-format",
        name: "google-java-format",
        command: "google-java-format -",
        languages: &["java"],
        auto: Auto::Installed,
        install_hint: "Install google-java-format from https://github.com/google/google-java-format",
    },
    Preset {
        id: "fantomas",
        name: "Fantomas",
        command: "fantomas {temp-file}",
        languages: &["fsharp"],
        auto: Auto::Installed,
        install_hint: "Install with: dotnet tool install --global fantomas",
    },
    Preset {
        id: "jq",
        name: "jq",
        command: "jq .",
        languages: &["json"],
        auto: Auto::Never,
        install_hint: "Install jq with your package manager (for example: apt install jq)",
    },
    Preset {
        id: "xmllint",
        name: "xmllint",
        command: "xmllint --format -",
        languages: &["xml", "svg"],
        auto: Auto::Never,
        install_hint: "Install libxml2-utils (provides xmllint)",
    },
];

pub fn presets() -> &'static [Preset] {
    PRESETS
}

pub fn preset_by_id(id: &str) -> Option<&'static Preset> {
    let id = id.trim();
    PRESETS
        .iter()
        .find(|preset| preset.id.eq_ignore_ascii_case(id))
}

pub fn presets_for(language: &str) -> impl Iterator<Item = &'static Preset> + '_ {
    let language = language.trim().to_ascii_lowercase();
    PRESETS
        .iter()
        .filter(move |preset| preset.supports(&language))
}

/// Language ids that have at least one preset formatter, in catalogue order.
pub fn supported_languages() -> Vec<&'static str> {
    let mut languages = Vec::new();
    for preset in PRESETS {
        for language in preset.languages {
            if !languages.contains(language) {
                languages.push(*language);
            }
        }
    }
    languages
}

/// The formatter choice configured for `language`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatterChoice {
    Auto,
    Off,
    Custom,
    Preset(&'static Preset),
}

pub fn choice_for(settings: &Settings, language: &str) -> FormatterChoice {
    let language = language.trim().to_ascii_lowercase();
    if let Some(raw) = settings.formatter_tools.get(&language) {
        let raw = raw.trim().to_ascii_lowercase();
        match raw.as_str() {
            CHOICE_OFF | "disabled" => return FormatterChoice::Off,
            CHOICE_CUSTOM => return FormatterChoice::Custom,
            CHOICE_AUTO | "" => return FormatterChoice::Auto,
            _ => {
                if let Some(preset) = preset_by_id(&raw)
                    && preset.supports(&language)
                {
                    return FormatterChoice::Preset(preset);
                }
            }
        }
    }
    if settings
        .formatters
        .get(&language)
        .is_some_and(|argv| argv.first().is_some_and(|program| !program.trim().is_empty()))
    {
        FormatterChoice::Custom
    } else {
        FormatterChoice::Auto
    }
}

/// A formatter resolved to an executable command template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFormatter {
    pub language: String,
    pub tool_name: String,
    pub preset_id: Option<String>,
    /// Command template; placeholders are expanded right before running.
    pub argv: Vec<String>,
    /// Why this tool was selected, for example `.prettierrc` or `installed`.
    pub reason: Option<String>,
    pub custom: bool,
}

impl ResolvedFormatter {
    pub fn command_line(&self) -> String {
        format_command_line(&self.argv)
    }
}

/// Result of resolving the formatter for a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Formatting is disabled globally or for this language.
    Disabled { language: Option<String> },
    /// The document has no recognized language.
    NoLanguage,
    /// A formatter command is ready to run.
    Resolved(ResolvedFormatter),
    /// A selected/detected formatter tool is not installed.
    Missing {
        language: String,
        tool_name: String,
        program: String,
        message: String,
        hint: Option<String>,
    },
    /// No formatter is available (no presets or none installed).
    NoTool {
        language: String,
        message: String,
        candidates: Vec<String>,
    },
}

impl Resolution {
    pub fn message(&self) -> String {
        match self {
            Resolution::Disabled { language } => match language {
                Some(language) => format!("Formatting is disabled for {language}"),
                None => "Formatting is disabled in Settings".into(),
            },
            Resolution::NoLanguage => "This file has no recognized language".into(),
            Resolution::Resolved(_) => String::new(),
            Resolution::Missing { message, .. } => message.clone(),
            Resolution::NoTool { message, .. } => message.clone(),
        }
    }

    pub fn resolved(&self) -> Option<&ResolvedFormatter> {
        match self {
            Resolution::Resolved(resolved) => Some(resolved),
            _ => None,
        }
    }

    pub fn disabled(&self) -> bool {
        matches!(self, Resolution::Disabled { .. })
    }
}

fn normalized_language(language: Option<&str>, path: Option<&Path>) -> Option<String> {
    if let Some(language) = language {
        let language = language.trim().to_ascii_lowercase();
        if !language.is_empty() {
            return Some(language);
        }
    }
    path.and_then(language_id_for_path).map(str::to_string)
}

fn project_base<'a>(path: Option<&'a Path>, root: Option<&'a Path>) -> Option<&'a Path> {
    if let Some(path) = path
        && let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        return Some(parent);
    }
    root
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_on_path(program: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        return is_executable(path).then(|| path.to_path_buf());
    }
    #[cfg(windows)]
    let extensions: Vec<String> = {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into());
        let mut names = vec![program.to_string()];
        for ext in pathext.split(';').filter(|ext| !ext.trim().is_empty()) {
            names.push(format!("{program}{ext}"));
        }
        names
    };
    #[cfg(not(windows))]
    let extensions: Vec<String> = vec![program.to_string()];

    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in &extensions {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Whether `program` can be found in `PATH` (or is an executable path).
pub fn program_available(program: &str) -> bool {
    if program.trim().is_empty() {
        return false;
    }
    let path_var = std::env::var_os("PATH");
    find_on_path(program, path_var.as_deref()).is_some()
}

fn sign_matches(dir: &Path, sign: Sign) -> Option<String> {
    match sign {
        Sign::File(name) => dir.join(name).is_file().then(|| name.to_string()),
        Sign::Package(key) => {
            let text = fs::read_to_string(dir.join("package.json")).ok()?;
            let value: Value = serde_json::from_str(&text).ok()?;
            let object = value.as_object()?;
            let declared = object.contains_key(key)
                || ["dependencies", "devDependencies", "peerDependencies"]
                    .iter()
                    .any(|section| {
                        object
                            .get(*section)
                            .and_then(Value::as_object)
                            .is_some_and(|deps| deps.contains_key(key))
                    });
            declared.then(|| "package.json".to_string())
        }
        Sign::Pyproject(section) => {
            let text = fs::read_to_string(dir.join("pyproject.toml")).ok()?;
            let header = format!("[{section}]");
            let nested = format!("[{section}.");
            text.lines()
                .map(str::trim)
                .any(|line| line == header || line.starts_with(&nested))
                .then(|| "pyproject.toml".to_string())
        }
    }
}

fn detect_preset(
    presets: &[&'static Preset],
    base: &Path,
) -> Option<(&'static Preset, Option<String>)> {
    for level in base.ancestors() {
        for preset in presets {
            if let Auto::When(signs) = preset.auto {
                if let Some(reason) = signs.iter().find_map(|sign| sign_matches(level, *sign)) {
                    return Some((*preset, Some(reason)));
                }
            }
        }
    }
    None
}

fn resolve_preset<F>(
    language: &str,
    preset: &'static Preset,
    reason: Option<String>,
    explicit: bool,
    available: &F,
) -> Resolution
where
    F: Fn(&str) -> bool + ?Sized,
{
    if available(preset.program()) {
        return Resolution::Resolved(ResolvedFormatter {
            language: language.to_string(),
            tool_name: preset.name.to_string(),
            preset_id: Some(preset.id.to_string()),
            argv: preset.argv(),
            reason,
            custom: false,
        });
    }
    let base = if explicit {
        format!("{} is not installed", preset.name)
    } else if let Some(reason) = &reason {
        format!(
            "Project uses {} ({reason}), but '{}' was not found",
            preset.name,
            preset.program()
        )
    } else {
        format!("{} ('{}') is not installed", preset.name, preset.program())
    };
    let hint = (!preset.install_hint.is_empty()).then(|| preset.install_hint.to_string());
    let message = match &hint {
        Some(hint) => format!("{base}. {hint}"),
        None => base,
    };
    Resolution::Missing {
        language: language.to_string(),
        tool_name: preset.name.to_string(),
        program: preset.program().to_string(),
        message,
        hint,
    }
}

fn resolve_auto_with<F>(
    language: &str,
    path: Option<&Path>,
    root: Option<&Path>,
    available: &F,
) -> Resolution
where
    F: Fn(&str) -> bool + ?Sized,
{
    let presets: Vec<&'static Preset> = presets_for(language).collect();
    if presets.is_empty() {
        return Resolution::NoTool {
            language: language.to_string(),
            message: format!("No formatter is available for {language}"),
            candidates: Vec::new(),
        };
    }
    if let Some(preset) = presets
        .iter()
        .copied()
        .find(|preset| preset.auto == Auto::Always)
    {
        return resolve_preset(language, preset, None, false, available);
    }
    if let Some(base) = project_base(path, root)
        && let Some((preset, reason)) = detect_preset(&presets, base)
    {
        return resolve_preset(language, preset, reason, false, available);
    }
    let candidates: Vec<&'static Preset> = presets
        .into_iter()
        .filter(|preset| preset.auto != Auto::Never)
        .collect();
    if candidates.is_empty() {
        return Resolution::NoTool {
            language: language.to_string(),
            message: format!(
                "No {language} formatter is selected automatically; choose one in Settings"
            ),
            candidates: Vec::new(),
        };
    }
    if let Some(preset) = candidates
        .iter()
        .copied()
        .find(|preset| available(preset.program()))
    {
        return Resolution::Resolved(ResolvedFormatter {
            language: language.to_string(),
            tool_name: preset.name.to_string(),
            preset_id: Some(preset.id.to_string()),
            argv: preset.argv(),
            reason: Some("installed".into()),
            custom: false,
        });
    }
    let names: Vec<String> = candidates
        .iter()
        .map(|preset| preset.name.to_string())
        .collect();
    let programs: Vec<&str> = candidates.iter().map(|preset| preset.program()).collect();
    Resolution::NoTool {
        language: language.to_string(),
        message: format!(
            "No {language} formatter installed (tried: {})",
            programs.join(", ")
        ),
        candidates: names,
    }
}

/// Resolves the formatter using the real PATH check.
pub fn resolve(
    settings: &Settings,
    language: Option<&str>,
    path: Option<&Path>,
    root: Option<&Path>,
) -> Resolution {
    resolve_with(settings, language, path, root, program_available)
}

/// Resolves the formatter with an injected `available` predicate (used by
/// tests and UI previews).
pub fn resolve_with<F>(
    settings: &Settings,
    language: Option<&str>,
    path: Option<&Path>,
    root: Option<&Path>,
    available: F,
) -> Resolution
where
    F: Fn(&str) -> bool,
{
    if !settings.format_enabled {
        return Resolution::Disabled { language: None };
    }
    let Some(language) = normalized_language(language, path) else {
        return Resolution::NoLanguage;
    };
    match choice_for(settings, &language) {
        FormatterChoice::Off => Resolution::Disabled {
            language: Some(language),
        },
        FormatterChoice::Custom => {
            let argv = settings.formatters.get(&language).cloned().unwrap_or_default();
            if argv.is_empty() || argv[0].trim().is_empty() {
                return Resolution::NoTool {
                    language: language.clone(),
                    message: format!("No custom formatter command configured for {language}"),
                    candidates: Vec::new(),
                };
            }
            Resolution::Resolved(ResolvedFormatter {
                language,
                tool_name: "Custom".into(),
                preset_id: None,
                argv,
                reason: None,
                custom: true,
            })
        }
        FormatterChoice::Preset(preset) => {
            resolve_preset(&language, preset, None, true, &available)
        }
        FormatterChoice::Auto => resolve_auto_with(&language, path, root, &available),
    }
}

/// Resolves what the automatic mode would pick, ignoring the per-language
/// choice (used to describe the Auto row in Settings).
pub fn auto_resolution(
    _settings: &Settings,
    language: &str,
    path: Option<&Path>,
    root: Option<&Path>,
) -> Resolution {
    let Some(language) = normalized_language(Some(language), path) else {
        return Resolution::NoLanguage;
    };
    resolve_auto_with(&language, path, root, &program_available)
}

/// Resolves a formatter for a remote document without checking the local PATH
/// or local project files. The remote server reports missing executables when
/// it runs the command.
pub fn resolve_remote(
    settings: &Settings,
    language: Option<&str>,
    path: &Path,
) -> Resolution {
    if !settings.format_enabled {
        return Resolution::Disabled { language: None };
    }
    let Some(language) = normalized_language(language, Some(path)) else {
        return Resolution::NoLanguage;
    };
    let (tool_name, argv) = match choice_for(settings, &language) {
        FormatterChoice::Off => {
            return Resolution::Disabled {
                language: Some(language),
            };
        }
        FormatterChoice::Custom => {
            let argv = settings.formatters.get(&language).cloned().unwrap_or_default();
            if argv.is_empty() || argv[0].trim().is_empty() {
                return Resolution::NoTool {
                    language: language.clone(),
                    message: format!("No custom formatter command configured for {language}"),
                    candidates: Vec::new(),
                };
            }
            ("Custom".to_string(), argv)
        }
        FormatterChoice::Preset(preset) => (preset.name.to_string(), preset.argv()),
        FormatterChoice::Auto => {
            let Some(preset) = presets_for(&language).find(|preset| preset.auto != Auto::Never)
            else {
                return Resolution::NoTool {
                    language: language.clone(),
                    message: format!("No formatter is available for {language}"),
                    candidates: Vec::new(),
                };
            };
            (preset.name.to_string(), preset.argv())
        }
    };
    if argv.iter().any(|arg| arg.contains("{temp-file}")) {
        return Resolution::NoTool {
            language,
            message: "This formatter uses {temp-file}, which only works for local files".into(),
            candidates: Vec::new(),
        };
    }
    Resolution::Resolved(ResolvedFormatter {
        language,
        tool_name,
        preset_id: None,
        argv,
        reason: None,
        custom: false,
    })
}

/// Returns the argv for `language` using the configured command or automatic
/// selection (kept for callers that only need the command).
pub fn command_for_language(settings: &Settings, language: Option<&str>) -> Option<Vec<String>> {
    resolve(settings, language, None, None)
        .resolved()
        .map(|resolved| resolved.argv.clone())
}

/// Returns `(language, argv)` using the configured command or automatic
/// selection for `path`.
pub fn command_for_path(
    settings: &Settings,
    language: Option<&str>,
    path: Option<&Path>,
) -> Option<(String, Vec<String>)> {
    resolve(settings, language, path, None)
        .resolved()
        .map(|resolved| (resolved.language.clone(), resolved.argv.clone()))
}

#[derive(Debug, PartialEq, Eq)]
enum Edition {
    Value(String),
    Workspace,
    Missing,
}

fn edition_in(text: &str, section: &str) -> Option<Edition> {
    let mut current = String::new();
    let mut found = section.is_empty();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = header.trim().to_owned();
            found |= current == section;
            continue;
        }
        if current != section {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        let workspace = value.trim_matches(['{', '}', ' ']).replace(' ', "") == "workspace=true";
        match key {
            "edition.workspace" if value == "true" => return Some(Edition::Workspace),
            "edition" if workspace => return Some(Edition::Workspace),
            "edition" => {
                return Some(Edition::Value(
                    value.trim_matches(['"', '\'']).to_owned(),
                ));
            }
            _ => {}
        }
    }
    found.then_some(Edition::Missing)
}

/// Returns the Rust edition for a file from the nearest `Cargo.toml` (or
/// `rustfmt.toml` fallback), matching Winc's `{rust-edition}` placeholder.
pub fn rust_edition_for(path: Option<&Path>) -> Option<String> {
    let dir = match path.and_then(Path::parent) {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => std::env::current_dir().ok()?,
    };
    for level in dir.ancestors() {
        let Ok(text) = fs::read_to_string(level.join("Cargo.toml")) else {
            continue;
        };
        match edition_in(&text, "package") {
            Some(Edition::Value(edition)) => return Some(edition),
            Some(Edition::Missing) => return Some("2015".to_owned()),
            Some(Edition::Workspace) => {
                let from_workspace = level.ancestors().find_map(|up| {
                    let text = fs::read_to_string(up.join("Cargo.toml")).ok()?;
                    match edition_in(&text, "workspace.package")? {
                        Edition::Value(edition) => Some(edition),
                        _ => None,
                    }
                });
                return from_workspace.or_else(|| Some("2015".to_owned()));
            }
            None => {}
        }
    }
    dir.ancestors().find_map(|level| {
        ["rustfmt.toml", ".rustfmt.toml"]
            .iter()
            .find_map(|name| {
                let text = fs::read_to_string(level.join(name)).ok()?;
                match edition_in(&text, "")? {
                    Edition::Value(edition) => Some(edition),
                    _ => None,
                }
            })
    })
}

/// Expands command placeholders without invoking a shell.
pub fn expand_args(
    args: &[String],
    path: Option<&Path>,
    temp: Option<&Path>,
    edition: Option<&str>,
) -> Vec<String> {
    let path_text = path
        .map(|path| {
            std::path::absolute(path)
                .ok()
                .or_else(|| Some(path.to_path_buf()))
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let name_text = path
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp_text = temp.map(|path| path.to_string_lossy().into_owned());
    let edition = edition.unwrap_or("2021");
    args.iter()
        .map(|arg| {
            let mut out = arg
                .replace("{path}", &path_text)
                .replace("{file}", &path_text)
                .replace("{name}", &name_text)
                .replace("{rust-edition}", edition);
            if let Some(temp) = &temp_text {
                out = out.replace("{temp-file}", temp);
            }
            out
        })
        .collect()
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_temp_file(text: &str, path: Option<&Path>) -> Result<TempFile, String> {
    let extension = path
        .and_then(Path::extension)
        .and_then(OsStr::to_str)
        .filter(|extension| !extension.is_empty())
        .unwrap_or("txt");
    let dir = std::env::temp_dir();
    for _ in 0..100 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_path = dir.join(format!(
            "zpad-format-{}-{}.{}",
            std::process::id(),
            counter,
            extension
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(text.as_bytes()) {
                    let _ = fs::remove_file(&file_path);
                    return Err(format!("cannot write temporary file: {err}"));
                }
                return Ok(TempFile(file_path));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("cannot create temporary file: {err}")),
        }
    }
    Err("cannot create a unique temporary file".into())
}

/// Runs `args[0]` with stdin `text` and returns stdout as UTF-8. Commands using
/// `{temp-file}` have the document written to a temporary file and read back
/// after the tool exits.
pub fn run_with_timeout(
    args: &[String],
    text: &str,
    path: Option<&Path>,
    timeout: Duration,
) -> Result<String, String> {
    let Some((program, rest)) = args.split_first() else {
        return Err("No formatter command configured".into());
    };
    let uses_temp = args.iter().any(|arg| arg.contains("{temp-file}"));
    let temp = if uses_temp {
        Some(create_temp_file(text, path)?)
    } else {
        None
    };
    let edition = if args.iter().any(|arg| arg.contains("{rust-edition}")) {
        rust_edition_for(path)
    } else {
        None
    };
    let resolved = expand_args(rest, path, temp.as_ref().map(|temp| temp.0.as_path()), edition.as_deref());
    let mut command = Command::new(program);
    command
        .args(&resolved)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(parent) = path
        .and_then(Path::parent)
        .filter(|parent| parent.is_dir())
    {
        command.current_dir(parent);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("cannot start {program}: {err}"))?;
    let mut stdin = child.stdin.take();
    let input = text.to_string();
    let writer = thread::spawn(move || {
        if let Some(stdin) = stdin.as_mut() {
            let _ = stdin.write_all(input.as_bytes());
        }
    });
    let mut stdout = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        if let Some(stdout) = stdout.as_mut() {
            let _ = stdout.read_to_end(&mut output);
        }
        output
    });
    let mut stderr = child.stderr.take();
    let err_reader = thread::spawn(move || {
        let mut output = Vec::new();
        if let Some(stderr) = stderr.as_mut() {
            let _ = stderr.read_to_end(&mut output);
        }
        output
    });
    let status = match child.wait_timeout(timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            kill_formatter(&mut child);
            let _ = writer.join();
            let _ = reader.join();
            let _ = err_reader.join();
            return Err(format!(
                "{program} timed out after {}s",
                timeout.as_secs().max(1)
            ));
        }
        Err(err) => {
            kill_formatter(&mut child);
            let _ = writer.join();
            let _ = reader.join();
            let _ = err_reader.join();
            return Err(format!("waiting for {program} failed: {err}"));
        }
    };
    let _ = writer.join();
    let output = reader.join().unwrap_or_default();
    let errors = err_reader.join().unwrap_or_default();
    if !status.success() {
        let message = String::from_utf8_lossy(&errors);
        let message = message.trim();
        let message = if message.len() > 400 {
            let mut end = 400;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", &message[..end])
        } else {
            message.to_string()
        };
        return Err(if message.is_empty() {
            format!("{program} exited with {status}")
        } else {
            format!("{program} failed ({status}): {message}")
        });
    }
    if let Some(temp) = &temp {
        return fs::read_to_string(&temp.0)
            .map_err(|err| format!("{program} did not leave readable temporary output: {err}"));
    }
    String::from_utf8(output).map_err(|_| format!("{program} produced non-UTF-8 output"))
}

fn kill_formatter(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        // The formatter is started as its own process group, so shell
        // wrappers cannot leave grandchildren holding stdout open.
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Splits a command line into argv, supporting single/double quotes and
/// backslash escapes. No shell expansion is performed.
pub fn parse_command_line(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut started = false;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    started = true;
                }
            }
            c if c.is_whitespace() => {
                if started || !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in formatter command".into());
    }
    if started || !current.is_empty() {
        args.push(current);
    }
    if args.is_empty() {
        return Err("formatter command is empty".into());
    }
    Ok(args)
}

pub fn format_command_line(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.is_empty()
                || arg
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\'')
            {
                format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn run(args: &[String], text: &str, path: Option<&Path>) -> Result<String, String> {
    run_with_timeout(args, text, path, DEFAULT_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn transforms_stdin_through_stdout() {
        let args = sh("tr a-z A-Z");
        let out = run_with_timeout(&args, "hello\n", None, Duration::from_secs(2)).unwrap();
        assert_eq!(out, "HELLO\n");
    }

    #[test]
    fn substitutes_path_placeholders() {
        let mut args = sh("printf '%s' \"$0\"");
        args.push("{name}".into());
        let out = run_with_timeout(
            &args,
            "",
            Some(Path::new("/tmp/demo/example.json")),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(out, "example.json");
    }

    #[test]
    fn reports_failure_status_and_stderr() {
        let args = sh("echo bad input >&2; exit 3");
        let err = run_with_timeout(&args, "x", None, Duration::from_secs(2)).unwrap_err();
        assert!(err.contains("bad input"), "{err}");
        assert!(err.contains("3"), "{err}");
    }

    #[test]
    fn kills_a_hanging_formatter() {
        let args = sh("sleep 5");
        let started = std::time::Instant::now();
        let err = run_with_timeout(&args, "x", None, Duration::from_millis(100)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn parses_quoted_command_lines() {
        assert_eq!(
            parse_command_line("prettier --stdin-filepath \"{path}\" --x='a b'").unwrap(),
            vec![
                "prettier".to_string(),
                "--stdin-filepath".to_string(),
                "{path}".to_string(),
                "--x=a b".to_string()
            ]
        );
        assert!(parse_command_line("   ").is_err());
        assert!(parse_command_line("echo 'unterminated").is_err());
        let argv = vec!["my cmd".to_string(), "a b".to_string(), "plain".to_string()];
        let line = format_command_line(&argv);
        assert_eq!(parse_command_line(&line).unwrap(), argv);
    }

    #[test]
    fn expands_placeholders_aliases_temp_and_edition() {
        let args = vec![
            "--path={path}".to_string(),
            "--file={file}".to_string(),
            "--name={name}".to_string(),
            "--temp={temp-file}".to_string(),
            "--edition={rust-edition}".to_string(),
        ];
        let expanded = expand_args(
            &args,
            Some(Path::new("/tmp/project/src/main.rs")),
            Some(Path::new("/tmp/zpad-format-1.rs")),
            Some("2024"),
        );
        assert_eq!(expanded[0], "--path=/tmp/project/src/main.rs");
        assert_eq!(expanded[1], "--file=/tmp/project/src/main.rs");
        assert_eq!(expanded[2], "--name=main.rs");
        assert_eq!(expanded[3], "--temp=/tmp/zpad-format-1.rs");
        assert_eq!(expanded[4], "--edition=2024");
    }

    #[test]
    fn temp_file_tool_can_edit_in_place() {
        let args = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'formatted:%s' \"$(cat \"$1\")\" > \"$1\"".to_string(),
            "sh".to_string(),
            "{temp-file}".to_string(),
        ];
        let out = run_with_timeout(&args, "raw", None, Duration::from_secs(2)).unwrap();
        assert_eq!(out, "formatted:raw");
    }

    #[test]
    fn rust_edition_reads_manifest_and_workspace_inheritance() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("crate/src");
        std::fs::create_dir_all(&package).unwrap();
        let file = package.join("lib.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crate\"]\n\n[workspace.package]\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("crate/Cargo.toml"),
            "[package]\nname = \"demo\"\nedition.workspace = true\n",
        )
        .unwrap();
        assert_eq!(rust_edition_for(Some(&file)).as_deref(), Some("2024"));
        std::fs::write(
            root.path().join("crate/Cargo.toml"),
            "[package]\nname = \"demo\"\nedition = \"2021\"\n",
        )
        .unwrap();
        assert_eq!(rust_edition_for(Some(&file)).as_deref(), Some("2021"));
        std::fs::remove_file(root.path().join("crate/Cargo.toml")).unwrap();
        std::fs::write(root.path().join("rustfmt.toml"), "edition = \"2024\"\n").unwrap();
        // Remove the workspace manifest too so rustfmt.toml is consulted.
        std::fs::remove_file(root.path().join("Cargo.toml")).unwrap();
        assert_eq!(rust_edition_for(Some(&file)).as_deref(), Some("2024"));
    }

    #[test]
    fn resolves_auto_presets_by_language_or_extension() {
        let settings = Settings::default();
        let resolved = resolve_with(&settings, Some("rust"), None, None, |_| true);
        let formatter = resolved.resolved().expect("rustfmt resolves");
        assert_eq!(formatter.tool_name, "rustfmt");
        assert_eq!(formatter.argv[0], "rustfmt");
        assert!(formatter.argv.iter().any(|arg| arg == "{rust-edition}"));
        let resolved = resolve_with(
            &settings,
            None,
            Some(Path::new("/tmp/main.rs")),
            None,
            |_| true,
        );
        assert_eq!(resolved.resolved().unwrap().language, "rust");
        let no_language = resolve_with(&settings, Some("plaintext"), None, None, |_| true);
        assert!(matches!(no_language, Resolution::NoTool { .. }));
    }

    #[test]
    fn detects_prettier_from_project_config_and_reports_missing() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("app");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join(".prettierrc"), "{}\n").unwrap();
        let file = project.join("src/index.js");
        std::fs::write(&file, "const a=1\n").unwrap();
        let settings = Settings::default();
        let resolved = resolve_with(&settings, Some("javascript"), Some(&file), None, |_| true);
        let formatter = resolved.resolved().unwrap();
        assert_eq!(formatter.preset_id.as_deref(), Some("prettier"));
        assert_eq!(formatter.reason.as_deref(), Some(".prettierrc"));
        let missing = resolve_with(&settings, Some("javascript"), Some(&file), None, |_| false);
        match missing {
            Resolution::Missing {
                program,
                hint,
                message,
                ..
            } => {
                assert_eq!(program, "prettier");
                assert!(hint.as_deref().is_some_and(|hint| hint.contains("prettier")));
                assert!(message.contains(".prettierrc"), "{message}");
            }
            other => panic!("expected missing Prettier, got {other:?}"),
        }
    }

    #[test]
    fn python_project_signs_choose_black_or_ruff() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("tool.py");
        std::fs::write(&file, "x=1\n").unwrap();
        std::fs::write(
            root.path().join("pyproject.toml"),
            "[tool.ruff]\nline-length = 100\n",
        )
        .unwrap();
        let settings = Settings::default();
        let ruff = resolve_with(&settings, Some("python"), Some(&file), None, |_| true);
        assert_eq!(ruff.resolved().unwrap().preset_id.as_deref(), Some("ruff"));
        assert_eq!(ruff.resolved().unwrap().reason.as_deref(), Some("pyproject.toml"));
        // Black is listed before Ruff and wins when both are configured.
        std::fs::write(
            root.path().join("pyproject.toml"),
            "[tool.black]\nline-length = 88\n\n[tool.ruff]\n",
        )
        .unwrap();
        let black = resolve_with(&settings, Some("python"), Some(&file), None, |_| true);
        assert_eq!(black.resolved().unwrap().preset_id.as_deref(), Some("black"));
    }

    #[test]
    fn package_json_and_installed_fallback_choose_available_tool() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("index.ts");
        std::fs::write(&file, "const x=1\n").unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{"devDependencies":{"@biomejs/biome":"1.0.0"}}"#,
        )
        .unwrap();
        let settings = Settings::default();
        let biome = resolve_with(&settings, Some("typescript"), Some(&file), None, |_| true);
        assert_eq!(biome.resolved().unwrap().preset_id.as_deref(), Some("biome"));
        assert_eq!(biome.resolved().unwrap().reason.as_deref(), Some("package.json"));

        std::fs::remove_file(root.path().join("package.json")).unwrap();
        // No project signs: the first installed eligible preset is selected.
        let installed = resolve_with(&settings, Some("typescript"), Some(&file), None, |name| {
            name == "oxfmt"
        });
        assert_eq!(
            installed.resolved().unwrap().preset_id.as_deref(),
            Some("oxfmt")
        );
        assert_eq!(installed.resolved().unwrap().reason.as_deref(), Some("installed"));
        let none = resolve_with(&settings, Some("typescript"), Some(&file), None, |_| false);
        match none {
            Resolution::NoTool { candidates, .. } => {
                assert!(candidates.iter().any(|name| name == "Prettier"));
                assert!(!candidates.iter().any(|name| name == "jq"));
            }
            other => panic!("expected no tool, got {other:?}"),
        }
    }

    #[test]
    fn explicit_choice_handles_off_custom_preset_and_global_disable() {
        let mut settings = Settings::default();
        settings
            .formatter_tools
            .insert("rust".into(), CHOICE_OFF.into());
        assert!(resolve_with(&settings, Some("rust"), None, None, |_| true).disabled());

        settings.formatter_tools.insert("rust".into(), CHOICE_CUSTOM.into());
        settings.formatters.insert(
            "rust".into(),
            vec!["myfmt".into(), "--stdin".into()],
        );
        let custom = resolve_with(&settings, Some("rust"), None, None, |_| true);
        let formatter = custom.resolved().unwrap();
        assert!(formatter.custom);
        assert_eq!(formatter.tool_name, "Custom");
        assert_eq!(formatter.argv, vec!["myfmt", "--stdin"]);

        settings.formatter_tools.insert("rust".into(), "rustfmt".into());
        let explicit = resolve_with(&settings, Some("rust"), None, None, |_| true);
        assert_eq!(explicit.resolved().unwrap().argv[0], "rustfmt");
        let missing = resolve_with(&settings, Some("rust"), None, None, |_| false);
        assert!(matches!(missing, Resolution::Missing { .. }));

        settings.format_enabled = false;
        let disabled = resolve_with(&settings, Some("rust"), None, None, |_| true);
        assert!(matches!(
            disabled,
            Resolution::Disabled { language: None }
        ));
    }

    #[test]
    fn never_presets_are_only_explicit_choices() {
        let settings = Settings::default();
        let none = resolve_with(&settings, Some("json"), None, None, |name| name == "jq");
        assert!(matches!(none, Resolution::NoTool { .. }));
        let mut settings = settings;
        settings.formatter_tools.insert("json".into(), "jq".into());
        let explicit = resolve_with(&settings, Some("json"), None, None, |name| name == "jq");
        assert_eq!(explicit.resolved().unwrap().tool_name, "jq");
    }

    #[test]
    fn remote_resolution_uses_choice_and_rejects_temp_file() {
        let mut settings = Settings::default();
        let path = Path::new("/srv/app/main.rs");
        let resolved = resolve_remote(&settings, Some("rust"), path);
        assert_eq!(resolved.resolved().unwrap().tool_name, "rustfmt");

        settings
            .formatter_tools
            .insert("rust".into(), CHOICE_OFF.into());
        assert!(resolve_remote(&settings, Some("rust"), path).disabled());

        settings
            .formatter_tools
            .insert("rust".into(), CHOICE_CUSTOM.into());
        settings.formatters.insert(
            "rust".into(),
            vec!["fantomas".into(), "{temp-file}".into()],
        );
        assert!(matches!(
            resolve_remote(&settings, Some("rust"), path),
            Resolution::NoTool { .. }
        ));
        settings
            .formatters
            .insert("rust".into(), vec!["myfmt".into(), "{file}".into()]);
        let custom = resolve_remote(&settings, Some("rust"), path);
        assert_eq!(custom.resolved().unwrap().tool_name, "Custom");

        settings.format_enabled = false;
        assert!(matches!(
            resolve_remote(&settings, Some("rust"), path),
            Resolution::Disabled { language: None }
        ));
    }

    #[test]
    fn program_lookup_honors_path_and_executable_bit() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("zpad-fake-fmt");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        assert!(find_on_path("zpad-fake-fmt", Some(dir.path().as_os_str())).is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                find_on_path("zpad-fake-fmt", Some(dir.path().as_os_str())),
                Some(program)
            );
        }
    }
}
