//! The ZPad language registry. gpui-monaco ships nine tree-sitter
//! grammars; ZPad associates many more extensions. The languages that
//! matter most (Go, Python, C, C++, Shell, SQL and Java) get official
//! tree-sitter grammars once the full registry is built in the background;
//! the rest get compact Monarch tokenizers so they still highlight
//! keywords, strings, comments and numbers. [`startup_registry`] never
//! builds a tree-sitter grammar, so opening a window stays cheap.

use std::sync::Arc;

use gpui_monaco::syntax::tree_sitter::Language as TsLanguage;
use gpui_monaco::syntax::{
    AutoClosingPair, Comments, EnterAction, Folding, FoldingMarkers, Grammar, IndentAction,
    IndentationRules, Language, LanguageConfiguration, LanguageRegistry, OnEnterRule, Pattern,
    SurroundingPair,
};
use serde_json::json;

thread_local! {
    /// Shared compiled patterns across languages: most ZPad languages use
    /// the same brace indentation rules and `//`/`#` comment rules, and
    /// compiling fancy-regexes is the dominant cost of building configs.
    static CONFIG_PATTERNS: std::cell::RefCell<
        std::collections::HashMap<(String, String), Pattern>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn cached_pattern(source: impl Into<String>, flags: impl Into<String>) -> Pattern {
    let key = (source.into(), flags.into());
    CONFIG_PATTERNS.with(|cache| {
        cache
            .borrow_mut()
            .entry(key.clone())
            .or_insert_with(|| Pattern::new(key.0, key.1))
            .clone()
    })
}

struct LangSpec {
    id: &'static str,
    name: &'static str,
    extensions: &'static [&'static str],
    file_names: &'static [&'static str],
    line_comment: &'static str,
    block_comment: Option<(&'static str, &'static str)>,
    keywords: &'static [&'static str],
    types: &'static [&'static str],
}

const SPECS: &[LangSpec] = &[
    LangSpec {
        id: "go",
        name: "Go",
        extensions: &["go"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "break",
            "case",
            "chan",
            "const",
            "continue",
            "default",
            "defer",
            "else",
            "fallthrough",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "import",
            "interface",
            "map",
            "package",
            "range",
            "return",
            "select",
            "struct",
            "switch",
            "type",
            "var",
            "nil",
            "true",
            "false",
            "iota",
        ],
        types: &[
            "bool",
            "byte",
            "complex64",
            "complex128",
            "error",
            "float32",
            "float64",
            "int",
            "int8",
            "int16",
            "int32",
            "int64",
            "rune",
            "string",
            "uint",
            "uint8",
            "uint16",
            "uint32",
            "uint64",
            "uintptr",
            "any",
        ],
    },
    LangSpec {
        id: "python",
        name: "Python",
        extensions: &["py", "pyi", "pyw"],
        file_names: &[],
        line_comment: "#",
        block_comment: None,
        keywords: &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
            "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
            "with", "yield", "True", "False", "None",
        ],
        types: &[
            "int",
            "str",
            "float",
            "bool",
            "bytes",
            "bytearray",
            "list",
            "dict",
            "set",
            "tuple",
            "object",
            "Exception",
            "type",
        ],
    },
    LangSpec {
        id: "c",
        name: "C",
        extensions: &["c", "h"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "auto", "break", "case", "const", "continue", "default", "do", "else", "enum",
            "extern", "for", "goto", "if", "inline", "register", "restrict", "return", "sizeof",
            "static", "struct", "switch", "typedef", "union", "volatile", "while",
        ],
        types: &[
            "char", "double", "float", "int", "long", "short", "signed", "unsigned", "void",
            "_Bool", "size_t", "ssize_t",
        ],
    },
    LangSpec {
        id: "cpp",
        name: "C++",
        extensions: &["cpp", "cc", "cxx", "hpp", "hh", "hxx"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "alignas",
            "alignof",
            "auto",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "constexpr",
            "continue",
            "decltype",
            "default",
            "delete",
            "do",
            "else",
            "enum",
            "explicit",
            "export",
            "extern",
            "for",
            "friend",
            "goto",
            "if",
            "inline",
            "mutable",
            "namespace",
            "new",
            "noexcept",
            "operator",
            "private",
            "protected",
            "public",
            "return",
            "sizeof",
            "static",
            "struct",
            "switch",
            "template",
            "this",
            "throw",
            "try",
            "typedef",
            "typename",
            "union",
            "using",
            "virtual",
            "volatile",
            "while",
            "nullptr",
            "override",
            "final",
            "true",
            "false",
        ],
        types: &[
            "bool", "char", "double", "float", "int", "long", "short", "signed", "unsigned",
            "void", "wchar_t", "size_t", "string", "vector", "map", "set",
        ],
    },
    LangSpec {
        id: "java",
        name: "Java",
        extensions: &["java"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "abstract",
            "assert",
            "break",
            "case",
            "catch",
            "class",
            "continue",
            "default",
            "do",
            "else",
            "enum",
            "extends",
            "final",
            "finally",
            "for",
            "if",
            "implements",
            "import",
            "instanceof",
            "interface",
            "native",
            "new",
            "package",
            "private",
            "protected",
            "public",
            "return",
            "static",
            "strictfp",
            "super",
            "switch",
            "synchronized",
            "this",
            "throw",
            "throws",
            "transient",
            "try",
            "volatile",
            "while",
            "true",
            "false",
            "null",
            "var",
            "record",
            "sealed",
            "permits",
        ],
        types: &[
            "boolean", "byte", "char", "double", "float", "int", "long", "short", "void", "String",
            "Object", "List", "Map", "Set",
        ],
    },
    LangSpec {
        id: "kotlin",
        name: "Kotlin",
        extensions: &["kt", "kts"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "as",
            "break",
            "by",
            "catch",
            "class",
            "companion",
            "constructor",
            "continue",
            "data",
            "do",
            "else",
            "enum",
            "for",
            "fun",
            "if",
            "in",
            "interface",
            "is",
            "object",
            "open",
            "override",
            "package",
            "private",
            "protected",
            "public",
            "return",
            "sealed",
            "super",
            "this",
            "throw",
            "try",
            "typealias",
            "val",
            "var",
            "when",
            "while",
            "true",
            "false",
            "null",
            "lateinit",
            "init",
        ],
        types: &[
            "Any", "Boolean", "Byte", "Char", "Double", "Float", "Int", "Long", "Short", "String",
            "Unit", "List", "Map", "Set",
        ],
    },
    LangSpec {
        id: "swift",
        name: "Swift",
        extensions: &["swift"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "associatedtype",
            "class",
            "deinit",
            "enum",
            "extension",
            "fileprivate",
            "func",
            "import",
            "init",
            "inout",
            "internal",
            "let",
            "open",
            "operator",
            "private",
            "protocol",
            "public",
            "rethrows",
            "static",
            "struct",
            "subscript",
            "typealias",
            "var",
            "break",
            "case",
            "continue",
            "default",
            "defer",
            "do",
            "else",
            "fallthrough",
            "for",
            "guard",
            "if",
            "in",
            "repeat",
            "return",
            "switch",
            "throw",
            "where",
            "while",
            "as",
            "catch",
            "false",
            "is",
            "nil",
            "super",
            "self",
            "self",
            "throw",
            "throws",
            "true",
            "try",
            "await",
            "async",
        ],
        types: &[
            "Int",
            "Double",
            "Float",
            "String",
            "Bool",
            "Character",
            "Array",
            "Dictionary",
            "Set",
            "Any",
            "AnyObject",
            "Void",
        ],
    },
    LangSpec {
        id: "dart",
        name: "Dart",
        extensions: &["dart"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "abstract",
            "as",
            "assert",
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "deferred",
            "do",
            "dynamic",
            "else",
            "enum",
            "export",
            "extends",
            "extension",
            "external",
            "factory",
            "false",
            "final",
            "finally",
            "for",
            "Function",
            "get",
            "hide",
            "if",
            "implements",
            "import",
            "in",
            "interface",
            "is",
            "late",
            "library",
            "mixin",
            "new",
            "null",
            "on",
            "operator",
            "part",
            "required",
            "rethrow",
            "return",
            "set",
            "show",
            "static",
            "super",
            "switch",
            "sync",
            "this",
            "throw",
            "true",
            "try",
            "typedef",
            "var",
            "void",
            "while",
            "with",
            "yield",
        ],
        types: &[
            "int", "double", "num", "String", "bool", "List", "Map", "Set", "Object",
        ],
    },
    LangSpec {
        id: "csharp",
        name: "C#",
        extensions: &["cs"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "abstract",
            "as",
            "base",
            "break",
            "case",
            "catch",
            "checked",
            "class",
            "const",
            "continue",
            "default",
            "delegate",
            "do",
            "else",
            "enum",
            "event",
            "explicit",
            "extern",
            "finally",
            "fixed",
            "for",
            "foreach",
            "goto",
            "if",
            "implicit",
            "in",
            "interface",
            "internal",
            "is",
            "lock",
            "namespace",
            "new",
            "operator",
            "out",
            "override",
            "params",
            "private",
            "protected",
            "public",
            "readonly",
            "ref",
            "return",
            "sealed",
            "sizeof",
            "stackalloc",
            "static",
            "struct",
            "switch",
            "this",
            "throw",
            "try",
            "typeof",
            "unchecked",
            "unsafe",
            "using",
            "virtual",
            "volatile",
            "while",
            "var",
            "async",
            "await",
            "record",
            "init",
            "true",
            "false",
            "null",
        ],
        types: &[
            "bool", "byte", "char", "decimal", "double", "float", "int", "long", "object", "sbyte",
            "short", "string", "uint", "ulong", "ushort", "void",
        ],
    },
    LangSpec {
        id: "ruby",
        name: "Ruby",
        extensions: &["rb", "rake"],
        file_names: &["Rakefile", "Gemfile"],
        line_comment: "#",
        block_comment: None,
        keywords: &[
            "BEGIN",
            "END",
            "alias",
            "and",
            "begin",
            "break",
            "case",
            "class",
            "def",
            "defined?",
            "do",
            "else",
            "elsif",
            "end",
            "ensure",
            "false",
            "for",
            "if",
            "in",
            "module",
            "next",
            "nil",
            "not",
            "or",
            "redo",
            "rescue",
            "retry",
            "return",
            "self",
            "super",
            "then",
            "true",
            "undef",
            "unless",
            "until",
            "when",
            "while",
            "yield",
            "require",
            "require_relative",
        ],
        types: &[
            "Array",
            "Hash",
            "String",
            "Symbol",
            "Integer",
            "Float",
            "TrueClass",
            "FalseClass",
            "NilClass",
        ],
    },
    LangSpec {
        id: "lua",
        name: "Lua",
        extensions: &["lua"],
        file_names: &[],
        line_comment: "--",
        block_comment: Some(("--[[", "]]")),
        keywords: &[
            "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto",
            "if", "in", "local", "nil", "not", "or", "repeat", "return", "then", "true", "until",
            "while",
        ],
        types: &["string", "table", "math", "io", "os", "coroutine", "debug"],
    },
    LangSpec {
        id: "xml",
        name: "XML",
        extensions: &["xml", "xsd", "xsl", "xslt", "svg"],
        file_names: &[],
        line_comment: "",
        block_comment: Some(("<!--", "-->")),
        keywords: &[],
        types: &[],
    },
    LangSpec {
        id: "ini",
        name: "INI",
        extensions: &["ini", "cfg", "conf", "properties"],
        file_names: &[".editorconfig"],
        line_comment: ";",
        block_comment: None,
        keywords: &[],
        types: &[],
    },
    LangSpec {
        id: "php",
        name: "PHP",
        extensions: &["php"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "abstract",
            "and",
            "array",
            "as",
            "break",
            "callable",
            "case",
            "catch",
            "class",
            "clone",
            "const",
            "continue",
            "declare",
            "default",
            "do",
            "echo",
            "else",
            "elseif",
            "empty",
            "enddeclare",
            "endfor",
            "endforeach",
            "endif",
            "endswitch",
            "endwhile",
            "eval",
            "exit",
            "extends",
            "final",
            "finally",
            "fn",
            "for",
            "foreach",
            "function",
            "global",
            "goto",
            "if",
            "implements",
            "include",
            "include_once",
            "instanceof",
            "insteadof",
            "interface",
            "isset",
            "list",
            "match",
            "namespace",
            "new",
            "or",
            "print",
            "private",
            "protected",
            "public",
            "readonly",
            "require",
            "require_once",
            "return",
            "static",
            "switch",
            "throw",
            "trait",
            "try",
            "unset",
            "use",
            "var",
            "while",
            "yield",
            "true",
            "false",
            "null",
        ],
        types: &[
            "bool", "int", "float", "string", "array", "object", "mixed", "void", "never",
        ],
    },
    LangSpec {
        id: "shell",
        name: "Shell",
        extensions: &["sh", "bash", "zsh", "fish", "ksh"],
        file_names: &[],
        line_comment: "#",
        block_comment: None,
        keywords: &[
            "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case",
            "esac", "function", "in", "select", "time", "coproc", "return", "local", "export",
            "readonly", "declare", "typeset", "unset", "shift", "source", "alias", "unalias",
            "set", "trap", "wait", "exec", "eval", "exit",
        ],
        types: &[],
    },
    LangSpec {
        id: "sql",
        name: "SQL",
        extensions: &["sql"],
        file_names: &[],
        line_comment: "--",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "ADD",
            "ALL",
            "ALTER",
            "AND",
            "AS",
            "ASC",
            "BEGIN",
            "BETWEEN",
            "BY",
            "CASE",
            "CHECK",
            "COLUMN",
            "COMMIT",
            "CONSTRAINT",
            "CREATE",
            "DATABASE",
            "DEFAULT",
            "DELETE",
            "DESC",
            "DISTINCT",
            "DROP",
            "ELSE",
            "END",
            "EXISTS",
            "FOREIGN",
            "FROM",
            "FULL",
            "GROUP",
            "HAVING",
            "IN",
            "INDEX",
            "INNER",
            "INSERT",
            "INTO",
            "IS",
            "JOIN",
            "KEY",
            "LEFT",
            "LIKE",
            "LIMIT",
            "NOT",
            "NULL",
            "OFFSET",
            "ON",
            "OR",
            "ORDER",
            "OUTER",
            "PRIMARY",
            "REFERENCES",
            "RIGHT",
            "ROLLBACK",
            "SELECT",
            "SET",
            "TABLE",
            "THEN",
            "UNION",
            "UNIQUE",
            "UPDATE",
            "VALUES",
            "VIEW",
            "WHEN",
            "WHERE",
            "WITH",
        ],
        types: &[
            "INT",
            "INTEGER",
            "BIGINT",
            "TEXT",
            "VARCHAR",
            "CHAR",
            "BOOLEAN",
            "DATE",
            "TIMESTAMP",
            "DECIMAL",
            "FLOAT",
            "DOUBLE",
            "BLOB",
        ],
    },
    LangSpec {
        id: "r",
        name: "R",
        extensions: &["r"],
        file_names: &[],
        line_comment: "#",
        block_comment: None,
        keywords: &[
            "if", "else", "repeat", "while", "function", "for", "in", "next", "break", "TRUE",
            "FALSE", "NULL", "Inf", "NaN", "NA", "library", "require", "return",
        ],
        types: &[
            "numeric",
            "character",
            "logical",
            "integer",
            "complex",
            "list",
            "data.frame",
            "matrix",
        ],
    },
    LangSpec {
        id: "protobuf",
        name: "Protocol Buffers",
        extensions: &["proto"],
        file_names: &[],
        line_comment: "//",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "syntax",
            "package",
            "import",
            "option",
            "message",
            "enum",
            "service",
            "rpc",
            "returns",
            "repeated",
            "optional",
            "required",
            "oneof",
            "map",
            "reserved",
            "extend",
            "extensions",
            "group",
            "stream",
            "true",
            "false",
        ],
        types: &[
            "double", "float", "int32", "int64", "uint32", "uint64", "sint32", "sint64", "fixed32",
            "fixed64", "sfixed32", "sfixed64", "bool", "string", "bytes",
        ],
    },
    LangSpec {
        id: "graphql",
        name: "GraphQL",
        extensions: &["graphql", "gql", "graphqls"],
        file_names: &[],
        line_comment: "#",
        block_comment: None,
        keywords: &[
            "query",
            "mutation",
            "subscription",
            "fragment",
            "on",
            "type",
            "interface",
            "union",
            "enum",
            "input",
            "scalar",
            "schema",
            "extend",
            "directive",
            "implements",
            "true",
            "false",
            "null",
        ],
        types: &["Int", "Float", "String", "Boolean", "ID"],
    },
    LangSpec {
        id: "hcl",
        name: "HCL",
        extensions: &["tf", "tfvars", "hcl"],
        file_names: &[],
        line_comment: "#",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "resource",
            "data",
            "variable",
            "output",
            "module",
            "provider",
            "terraform",
            "locals",
            "for",
            "in",
            "if",
            "true",
            "false",
            "null",
        ],
        types: &[
            "string", "number", "bool", "list", "map", "set", "object", "tuple",
        ],
    },
    LangSpec {
        id: "nix",
        name: "Nix",
        extensions: &["nix"],
        file_names: &[],
        line_comment: "#",
        block_comment: Some(("/*", "*/")),
        keywords: &[
            "let", "in", "with", "if", "then", "else", "assert", "rec", "inherit", "or", "true",
            "false", "null",
        ],
        types: &["string", "int", "float", "bool", "path", "list", "attrs"],
    },
    LangSpec {
        id: "zig",
        name: "Zig",
        extensions: &["zig"],
        file_names: &[],
        line_comment: "//",
        block_comment: None,
        keywords: &[
            "const",
            "var",
            "fn",
            "pub",
            "return",
            "if",
            "else",
            "while",
            "for",
            "switch",
            "break",
            "continue",
            "defer",
            "errdefer",
            "try",
            "catch",
            "orelse",
            "unreachable",
            "struct",
            "enum",
            "union",
            "error",
            "test",
            "comptime",
            "inline",
            "export",
            "extern",
            "async",
            "await",
            "resume",
            "suspend",
            "usingnamespace",
            "true",
            "false",
            "null",
            "undefined",
        ],
        types: &[
            "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "f16", "f32", "f64", "bool",
            "void", "usize", "isize", "anyerror", "anytype",
        ],
    },
    LangSpec {
        id: "dockerfile",
        name: "Dockerfile",
        extensions: &[],
        file_names: &["Dockerfile", "Containerfile"],
        line_comment: "#",
        block_comment: None,
        keywords: &[
            "FROM",
            "RUN",
            "CMD",
            "LABEL",
            "MAINTAINER",
            "EXPOSE",
            "ENV",
            "ADD",
            "COPY",
            "ENTRYPOINT",
            "VOLUME",
            "USER",
            "WORKDIR",
            "ARG",
            "ONBUILD",
            "STOPSIGNAL",
            "HEALTHCHECK",
            "SHELL",
            "AS",
        ],
        types: &[],
    },
    LangSpec {
        id: "makefile",
        name: "Makefile",
        extensions: &["mk", "mak"],
        file_names: &["Makefile", "makefile", "GNUmakefile"],
        line_comment: "#",
        block_comment: None,
        keywords: &[
            "ifeq", "ifneq", "ifdef", "ifndef", "else", "endif", "include", "define", "endef",
            "export", "unexport", "override", "private", "vpath",
        ],
        types: &[],
    },
];

/// The registry available while the window opens: ZPad's Monarch languages,
/// which cost a few milliseconds to build. The bundled tree-sitter languages
/// take several hundred milliseconds, so they are registered from
/// [`registry`] on a background thread and swapped in when ready.
pub fn startup_registry() -> Arc<LanguageRegistry> {
    let registry = Arc::new(LanguageRegistry::new());
    register_zpad(&registry, false);
    registry
}

/// The bundled tree-sitter registry plus ZPad's languages: the full
/// registry, once its construction has finished in the background. Languages
/// with an official grammar (see [`tree_sitter_grammar`]) are registered as
/// tree-sitter languages instead of their Monarch tokenizer; the rest keep
/// the tokenizer from [`startup_registry`].
pub fn registry() -> Arc<LanguageRegistry> {
    let started = std::time::Instant::now();
    let registry = gpui_monaco_languages::registry();
    tracing::info!(
        ms = started.elapsed().as_secs_f64() * 1000.0,
        "bundled languages registered"
    );
    register_zpad(&registry, true);
    register_bundled_folding_configs(&registry);
    tracing::info!(
        ms = started.elapsed().as_secs_f64() * 1000.0,
        "zpad languages registered"
    );
    registry
}

/// Add ZPad's region-marker configuration and word patterns to bundled
/// tree-sitter languages without replacing their grammar, folds query or
/// other settings.
fn register_bundled_folding_configs(registry: &LanguageRegistry) {
    for id in [
        "rust",
        "javascript",
        "typescript",
        "typescriptreact",
        "json",
        "yaml",
        "toml",
    ] {
        if registry.language_for_id(id).is_none() {
            continue;
        }
        let mut config = LanguageConfiguration::default();
        let mut has_config = false;
        if matches!(id, "rust" | "javascript" | "typescript" | "typescriptreact") {
            config.folding = Some(folding_config(id));
            has_config = true;
        }
        if let Some(word) = bundled_word_pattern(id) {
            config.word_pattern = Some(cached_pattern(word, ""));
            has_config = true;
        }
        if matches!(id, "yaml" | "toml") {
            config.on_enter_rules = Some(vec![line_comment_on_enter_rule("#")]);
            has_config = true;
        }
        if has_config {
            let _ = registry.register_configuration(id, config);
        }
    }
}

fn bundled_word_pattern(id: &str) -> Option<&'static str> {
    match id {
        "rust" | "json" => Some(r"[A-Za-z_][A-Za-z0-9_]*"),
        "yaml" => Some(r"[A-Za-z_][A-Za-z0-9_-]*"),
        "toml" => Some(r"[A-Za-z0-9_.-]+"),
        _ => None,
    }
}

/// Whether `path` is handled by one of the bundled tree-sitter languages
/// rather than a language without a grammar or plain text. Those grammars
/// are built on demand, so opening a plain-text file never pays for them.
pub fn needs_bundled_language(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name == "Cargo.lock" || name == "jakefile" {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "rs" | "js"
            | "mjs"
            | "cjs"
            | "jsx"
            | "ts"
            | "mts"
            | "cts"
            | "tsx"
            | "json"
            | "jsonc"
            | "json5"
            | "yaml"
            | "yml"
            | "toml"
            | "md"
            | "markdown"
            | "mdown"
            | "mkd"
            | "html"
            | "htm"
            | "xhtml"
            | "css"
            | "xml"
            | "xsd"
            | "xsl"
            | "xslt"
            | "svg"
            | "ini"
            | "cfg"
            | "conf"
            | "properties"
            // Languages with a tree-sitter grammar in `tree_sitter_grammar`.
            | "go"
            | "py"
            | "pyi"
            | "pyw"
            | "c"
            | "h"
            | "cpp"
            | "cc"
            | "cxx"
            | "hpp"
            | "hh"
            | "hxx"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ksh"
            | "sql"
            | "java"
            | "php"
    )
}

/// Registers every ZPad language. With `tree_sitter` set, languages that have
/// an official grammar are registered as tree-sitter languages (no Monarch
/// highlighter, which would take precedence over the grammar); otherwise they
/// all get their Monarch tokenizer. A grammar that can't be built falls back
/// to the tokenizer, so a broken query never removes a language.
fn register_zpad(registry: &LanguageRegistry, tree_sitter: bool) {
    let mut grammars: Vec<&'static str> = Vec::new();
    for spec in SPECS {
        if let Some(language) = build(spec, tree_sitter) {
            if language.grammar.is_some() {
                grammars.push(spec.id);
            }
            registry.register(language);
        }
    }
    if tree_sitter {
        tracing::info!(
            languages = %grammars.join(", "),
            "zpad tree-sitter languages registered"
        );
    }
}

/// Bash has no upstream `tags.scm`; function definitions are its useful
/// outline entries.
const SHELL_TAGS_QUERY: &str = r#"
(function_definition
  name: (word) @name) @definition.function
"#;

/// A symbol discovered by a lightweight workspace scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSymbolRecord {
    pub name: String,
    /// tags.scm kind suffix, e.g. `function`, `class`, `method`.
    pub kind: String,
    /// Zero-based line.
    pub line: u32,
    /// Zero-based UTF-16 column.
    pub column: u32,
}

/// Language id for files whose grammar has a document-symbols tags query.
#[allow(dead_code)]
pub fn workspace_language_for_path(path: &std::path::Path) -> Option<&'static str> {
    let id = zpad_core::formatter::language_id_for_path(path)?;
    matches!(id, "go" | "python" | "c" | "cpp" | "shell" | "java" | "php").then_some(id)
}

#[allow(dead_code)]
fn definition_grammar(id: &str) -> Option<(TsLanguage, &'static str)> {
    match id {
        "go" => Some((tree_sitter_go::LANGUAGE.into(), tree_sitter_go::TAGS_QUERY)),
        "python" => Some((
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_python::TAGS_QUERY,
        )),
        "c" => Some((tree_sitter_c::LANGUAGE.into(), tree_sitter_c::TAGS_QUERY)),
        "cpp" => Some((
            tree_sitter_cpp::LANGUAGE.into(),
            tree_sitter_cpp::TAGS_QUERY,
        )),
        "shell" => Some((tree_sitter_bash::LANGUAGE.into(), SHELL_TAGS_QUERY)),
        "java" => Some((
            tree_sitter_java::LANGUAGE.into(),
            tree_sitter_java::TAGS_QUERY,
        )),
        "php" => Some((
            tree_sitter_php::LANGUAGE_PHP.into(),
            tree_sitter_php::TAGS_QUERY,
        )),
        _ => None,
    }
}

thread_local! {
    /// Compiled tags queries reused across every file in one scan thread.
    static SYMBOL_QUERIES: std::cell::RefCell<
        std::collections::HashMap<&'static str, Option<gpui_monaco::syntax::tree_sitter::Query>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn symbols_from_query(
    language: &TsLanguage,
    query: &gpui_monaco::syntax::tree_sitter::Query,
    text: &str,
) -> Vec<WorkspaceSymbolRecord> {
    use gpui_monaco::syntax::tree_sitter::{Parser, QueryCursor, StreamingIterator};

    if text.len() > 2 << 20 {
        return Vec::new();
    }
    let mut parser = Parser::new();
    if parser.set_language(language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(text, None) else {
        return Vec::new();
    };
    let capture_names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Byte offsets where each line starts. A big file has thousands of
    // symbols; counting newlines from the start of the text for every symbol
    // is quadratic, so look the line up with a binary search instead.
    let mut line_starts = Vec::with_capacity(64);
    line_starts.push(0usize);
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            line_starts.push(index + 1);
        }
    }
    let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());
    while let Some(matched) = matches.next() {
        let mut kind: Option<String> = None;
        let mut name: Option<(String, usize)> = None;
        for capture in matched.captures() {
            let capture_name = capture_names[capture.index as usize];
            if let Some(definition) = capture_name.strip_prefix("definition.") {
                kind = Some(definition.to_string());
            } else if capture_name == "name"
                && let Ok(value) = capture.node.utf8_text(text.as_bytes())
            {
                let value = value.lines().next().unwrap_or("").trim().to_string();
                if !value.is_empty() {
                    name = Some((value, capture.node.start_byte()));
                }
            }
        }
        let (Some(kind), Some((name, start_byte))) = (kind, name) else {
            continue;
        };
        let start_byte = start_byte.min(text.len());
        let line = line_starts
            .partition_point(|&line_start| line_start <= start_byte)
            .saturating_sub(1);
        let line_start = line_starts[line];
        let column = text[line_start..start_byte].encode_utf16().count() as u32;
        let line = line as u32;
        if !seen.insert((name.clone(), line, column)) {
            continue;
        }
        out.push(WorkspaceSymbolRecord {
            name,
            kind,
            line,
            column,
        });
    }
    out
}

/// Parses one file with the same tree-sitter tags query the Function List
/// uses and returns flat definition symbols. Files in other languages give an
/// empty list; syntax errors still yield whatever definitions tree-sitter
/// recovered.
#[allow(dead_code)]
pub fn workspace_symbols_for_text(
    path: &std::path::Path,
    text: &str,
) -> Vec<WorkspaceSymbolRecord> {
    use gpui_monaco::syntax::tree_sitter::Query;

    let Some(id) = workspace_language_for_path(path) else {
        return Vec::new();
    };
    let Some((language, tags)) = definition_grammar(id) else {
        return Vec::new();
    };
    if text.len() > 1 << 20 {
        return Vec::new();
    }
    SYMBOL_QUERIES.with(|queries| {
        let mut queries = queries.borrow_mut();
        let query = queries
            .entry(id)
            .or_insert_with(|| Query::new(&language, tags).ok());
        let Some(query) = query.as_ref() else {
            return Vec::new();
        };
        symbols_from_query(&language, query, text)
    })
}

/// Parses a file with any language in the full registry whose grammar has a
/// `tags.scm` query (Rust, JS/TS, JSON, Markdown, CSS and the ZPad grammars
/// included). Used off the UI thread for quick navigation and definitions.
pub fn workspace_symbols_for_text_with_registry(
    path: &std::path::Path,
    text: &str,
    registry: &LanguageRegistry,
) -> Vec<WorkspaceSymbolRecord> {
    let Some(language) = registry.language_for_path(path) else {
        return Vec::new();
    };
    workspace_symbols_for_language(&language, text)
}

/// The language-id variant for untitled documents that have no path.
pub fn workspace_symbols_for_language_id(
    language_id: &str,
    text: &str,
    registry: &LanguageRegistry,
) -> Vec<WorkspaceSymbolRecord> {
    let Some(language) = registry.language_for_id(language_id) else {
        return Vec::new();
    };
    workspace_symbols_for_language(&language, text)
}

/// Parses `text` with one resolved registry language's tags query.
pub fn workspace_symbols_for_language(
    language: &Language,
    text: &str,
) -> Vec<WorkspaceSymbolRecord> {
    let Some(grammar) = language.grammar.as_ref() else {
        return Vec::new();
    };
    let Some(query) = grammar.tags_query() else {
        return Vec::new();
    };
    symbols_from_query(grammar.ts_language(), query, text)
}

/// Whether a path resolves to a language with a tags query in `registry`.
pub fn path_has_workspace_symbols(path: &std::path::Path, registry: &LanguageRegistry) -> bool {
    registry
        .language_for_path(path)
        .and_then(|language| {
            language
                .grammar
                .as_ref()
                .and_then(|grammar| grammar.tags_query().map(|_| ()))
        })
        .is_some()
}

/// The official tree-sitter grammar for a ZPad language id, with its
/// highlights and document-symbol tags. The grammar crates export the queries
/// as constants, so they are compiled here against the tree-sitter version
/// gpui-monaco links. A query the linked tree-sitter rejects logs a warning
/// and returns `None`; the caller then keeps the Monarch tokenizer instead of
/// panicking while the registry is built on the background thread.
fn tree_sitter_grammar(id: &str) -> Option<Grammar> {
    let (language, highlights, folds, tags): (TsLanguage, &str, Option<&str>, Option<&str>) =
        match id {
            "go" => (
                tree_sitter_go::LANGUAGE.into(),
                tree_sitter_go::HIGHLIGHTS_QUERY,
                Some(include_str!("../queries/folds/go.scm")),
                Some(tree_sitter_go::TAGS_QUERY),
            ),
            "python" => (
                tree_sitter_python::LANGUAGE.into(),
                tree_sitter_python::HIGHLIGHTS_QUERY,
                Some(include_str!("../queries/folds/python.scm")),
                Some(tree_sitter_python::TAGS_QUERY),
            ),
            "c" => (
                tree_sitter_c::LANGUAGE.into(),
                tree_sitter_c::HIGHLIGHT_QUERY,
                Some(include_str!("../queries/folds/c.scm")),
                Some(tree_sitter_c::TAGS_QUERY),
            ),
            "cpp" => (
                tree_sitter_cpp::LANGUAGE.into(),
                tree_sitter_cpp::HIGHLIGHT_QUERY,
                Some(include_str!("../queries/folds/cpp.scm")),
                Some(tree_sitter_cpp::TAGS_QUERY),
            ),
            "shell" => (
                tree_sitter_bash::LANGUAGE.into(),
                tree_sitter_bash::HIGHLIGHT_QUERY,
                Some(include_str!("../queries/folds/shell.scm")),
                Some(SHELL_TAGS_QUERY),
            ),
            "sql" => (
                tree_sitter_sequel::LANGUAGE.into(),
                tree_sitter_sequel::HIGHLIGHTS_QUERY,
                Some(include_str!("../queries/folds/sql.scm")),
                None,
            ),
            "java" => (
                tree_sitter_java::LANGUAGE.into(),
                tree_sitter_java::HIGHLIGHTS_QUERY,
                Some(include_str!("../queries/folds/java.scm")),
                Some(tree_sitter_java::TAGS_QUERY),
            ),
            "php" => (
                tree_sitter_php::LANGUAGE_PHP.into(),
                tree_sitter_php::HIGHLIGHTS_QUERY,
                Some(include_str!("../queries/folds/php.scm")),
                Some(tree_sitter_php::TAGS_QUERY),
            ),
            "xml" => (
                tree_sitter_xml::LANGUAGE_XML.into(),
                tree_sitter_xml::XML_HIGHLIGHT_QUERY,
                Some(include_str!("../queries/folds/xml.scm")),
                None,
            ),
            "ini" => (
                tree_sitter_ini::LANGUAGE.into(),
                tree_sitter_ini::HIGHLIGHTS_QUERY,
                Some(include_str!("../queries/folds/ini.scm")),
                None,
            ),
            _ => return None,
        };
    let mut grammar = match Grammar::new(language.clone()).with_highlights_query(highlights) {
        Ok(grammar) => grammar,
        Err(error) => {
            tracing::warn!(
                language = id,
                %error,
                "tree-sitter highlights query failed; keeping Monarch tokenizer"
            );
            return None;
        }
    };
    if let Some(folds) = folds {
        match grammar.with_folds_query(folds) {
            Ok(with_folds) => grammar = with_folds,
            Err(error) => {
                tracing::warn!(
                    language = id,
                    %error,
                    "tree-sitter folds query failed; using indentation folding"
                );
                grammar = match Grammar::new(language.clone()).with_highlights_query(highlights) {
                    Ok(base) => base,
                    Err(_) => return None,
                };
            }
        }
    }
    let Some(tags) = tags else {
        return Some(grammar);
    };
    match grammar.with_tags_query(tags) {
        Ok(grammar) => Some(grammar),
        Err(error) => {
            tracing::warn!(
                language = id,
                %error,
                "tree-sitter tags query failed; keeping Monarch tokenizer"
            );
            None
        }
    }
}

/// Language configuration for syntax-aware region markers and off-side
/// folding.
fn folding_config(id: &str) -> Folding {
    let markers: Option<(&str, &str)> = match id {
        "python" | "shell" | "ruby" => Some((
            r"(?i)^\s*#\s*region\b",
            r"(?i)^\s*#\s*(?:endregion|end\s+region)\b",
        )),
        "sql" | "lua" => Some((
            r"(?i)^\s*--\s*region\b",
            r"(?i)^\s*--\s*(?:endregion|end\s+region)\b",
        )),
        "xml" => Some((
            r"(?i)^\s*<!--\s*region\b",
            r"(?i)^\s*<!--\s*(?:endregion|end\s+region)\b",
        )),
        "go" | "c" | "cpp" | "java" | "kotlin" | "swift" | "dart" | "csharp" | "php" | "rust"
        | "javascript" | "typescript" | "typescriptreact" | "zig" => Some((
            r"(?i)^\s*(?://|#)\s*region\b",
            r"(?i)^\s*(?://|#)\s*(?:endregion|end\s+region)\b",
        )),
        _ => None,
    };
    Folding {
        off_side: id == "python",
        markers: markers.map(|(start, end)| FoldingMarkers {
            start: cached_pattern(start, ""),
            end: cached_pattern(end, ""),
        }),
    }
}

fn word_pattern_for(id: &str) -> &'static str {
    match id {
        "php" => r"[A-Za-z_$][A-Za-z0-9_$]*",
        "shell" | "dockerfile" | "makefile" => r"[A-Za-z_][A-Za-z0-9_-]*",
        "sql" => r"[A-Za-z_][A-Za-z0-9_$#]*",
        "xml" => r"[A-Za-z_][A-Za-z0-9_.:-]*",
        "ini" => r"[A-Za-z0-9_.-]+",
        _ => r"[A-Za-z_][A-Za-z0-9_]*",
    }
}

fn indentation_rules(id: &str) -> Option<IndentationRules> {
    let pair = |increase: &str, decrease: &str, flags: &str| IndentationRules {
        increase_indent_pattern: cached_pattern(increase, flags),
        decrease_indent_pattern: cached_pattern(decrease, flags),
        indent_next_line_pattern: None,
        un_indented_line_pattern: None,
    };
    match id {
        "python" => Some(pair(
            r"^\s*(?:async\s+def|def|class|if|elif|else|for|async\s+for|while|try|except|finally|with|async\s+with|match|case)\b.*:\s*(?:#.*)?$",
            r"^\s*(?:elif|else|except|finally)\b.*:\s*(?:#.*)?$",
            "",
        )),
        "shell" => Some(pair(
            r"^\s*(?:if|for|while|until|case|select|function|elif|else)\b.*$|\b(?:then|do)\s*$|\{\s*$",
            r"^\s*(?:fi|done|esac)\b|^\s*\}",
            "",
        )),
        "sql" => Some(pair(
            r"^\s*(?:begin|then|else|loop|case|when)\b.*$",
            r"^\s*(?:end|else|elsif|when|exception)\b",
            "i",
        )),
        "lua" => Some(pair(
            r"^\s*(?:function|if|for|while|repeat|do)\b.*$|\b(?:then|do)\s*$",
            r"^\s*(?:end|until|else|elseif)\b",
            "",
        )),
        "ruby" => Some(pair(
            r"^\s*(?:def|class|module|if|unless|case|while|until|for|begin)\b.*$|\bdo\s*$",
            r"^\s*(?:end|else|elsif|when|rescue|ensure)\b",
            "",
        )),
        "xml" => Some(pair(r"^\s*<[^/!?][^>]*[^/]>\s*$", r"^\s*</", "")),
        "go" | "c" | "cpp" | "java" | "kotlin" | "swift" | "dart" | "csharp" | "php" | "zig"
        | "r" | "protobuf" | "graphql" | "hcl" | "nix" => {
            Some(pair(r"^.*\{[^}]*$|^.*\([^)]*$", r"^\s*[})\]]", ""))
        }
        _ => None,
    }
}

fn on_enter_rule(before: Pattern, append_text: &str) -> OnEnterRule {
    OnEnterRule {
        before_text: before,
        after_text: None,
        previous_line_text: None,
        action: EnterAction {
            indent: IndentAction::None,
            append_text: Some(append_text.to_string()),
            remove_text: None,
        },
    }
}

fn line_comment_on_enter_rule(comment: &str) -> OnEnterRule {
    let escaped = regex_escape(comment);
    on_enter_rule(
        cached_pattern(format!(r"^\s*{}\s*\S", escaped), ""),
        &format!("{} ", comment),
    )
}

fn on_enter_rules(spec: &LangSpec) -> Option<Vec<OnEnterRule>> {
    let mut rules = Vec::new();
    if !spec.line_comment.is_empty() {
        rules.push(line_comment_on_enter_rule(spec.line_comment));
    }
    if matches!(spec.block_comment, Some(("/*", _))) {
        rules.push(on_enter_rule(cached_pattern(r"^\s*/\*\*", ""), " * "));
        rules.push(on_enter_rule(cached_pattern(r"^\s*\*(?:\s|$)", ""), "* "));
    }
    (!rules.is_empty()).then_some(rules)
}

fn build(spec: &LangSpec, tree_sitter: bool) -> Option<Language> {
    let pair = |open: &str, close: &str| AutoClosingPair {
        open: open.to_string(),
        close: close.to_string(),
        not_in: Vec::new(),
        before_text: None,
    };
    let surrounding = |open: &str, close: &str| SurroundingPair {
        open: open.to_string(),
        close: close.to_string(),
    };
    let config = LanguageConfiguration {
        comments: Some(Comments {
            line_comment: Some(spec.line_comment.to_string()),
            line_comment_no_indent: false,
            block_comment: spec
                .block_comment
                .map(|(open, close)| (open.to_string(), close.to_string())),
        }),
        brackets: Some(vec![
            ("{".into(), "}".into()),
            ("[".into(), "]".into()),
            ("(".into(), ")".into()),
        ]),
        auto_closing_pairs: Some(vec![
            pair("{", "}"),
            pair("[", "]"),
            pair("(", ")"),
            pair("\"", "\""),
            pair("'", "'"),
        ]),
        surrounding_pairs: Some(vec![
            surrounding("{", "}"),
            surrounding("[", "]"),
            surrounding("(", ")"),
            surrounding("\"", "\""),
            surrounding("'", "'"),
        ]),
        word_pattern: Some(cached_pattern(word_pattern_for(spec.id), "")),
        indentation_rules: indentation_rules(spec.id),
        on_enter_rules: on_enter_rules(spec),
        folding: Some(folding_config(spec.id)),
        ..Default::default()
    };
    let language = Language::new(spec.id, spec.name)
        .with_extensions(spec.extensions)
        .with_file_names(spec.file_names)
        .with_config(config);
    if tree_sitter && let Some(grammar) = tree_sitter_grammar(spec.id) {
        return Some(language.with_grammar(grammar));
    }

    let mut root: Vec<serde_json::Value> = Vec::new();

    if !spec.line_comment.is_empty() {
        let line_re = format!(r"{}.*$", regex_escape(spec.line_comment));
        root.push(json!([line_re, "comment"]));
    }
    if let Some((open, _close)) = spec.block_comment {
        root.push(json!([regex_escape(open), "comment", "@block"]));
    }
    root.push(json!([r#""(?:\\.|[^"\\])*""#, "string"]));
    root.push(json!([r"'(?:\\.|[^'\\])*'", "string"]));
    root.push(json!([r"\b\d+(?:\.\d+)?\b", "number"]));
    root.push(json!([
        "[A-Za-z_][A-Za-z0-9_]*",
        { "cases": { "@keywords": "keyword", "@types": "type", "@default": "identifier" } }
    ]));
    root.push(json!([r"[=+\-*/%<>!&|^~?:]+", "operator"]));
    root.push(json!([r"[{}()\[\];,.]", "@brackets"]));

    let mut tokenizer = json!({ "root": root });
    if let Some((_, close)) = spec.block_comment {
        tokenizer["block"] = json!([[regex_escape(close), "comment", "@pop"], [".*$", "comment"]]);
    }

    let keywords: Vec<&str> = spec.keywords.to_vec();
    let types: Vec<&str> = spec.types.to_vec();
    let grammar = json!({
        "tokenizer": tokenizer,
        "keywords": keywords,
        "types": types,
    });

    language.with_monarch_grammar(&grammar).ok()
}

fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if matches!(
            ch,
            '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn registry_covers_zpad_extensions() {
        let registry = super::registry();
        for (name, id) in [
            ("main.go", "go"),
            ("script.py", "python"),
            ("lib.rs", "rust"),
            ("index.ts", "typescript"),
            ("style.css", "css"),
            ("Dockerfile", "dockerfile"),
            ("query.sql", "sql"),
            ("script.php", "php"),
            ("layout.xml", "xml"),
            ("settings.ini", "ini"),
        ] {
            let language = registry.language_for_path(std::path::Path::new(name));
            assert_eq!(
                language.map(|l| l.id.to_string()).as_deref(),
                Some(id),
                "{name}"
            );
        }
    }

    #[test]
    fn common_function_list_languages_request_the_bundled_registry() {
        for name in [
            "main.c",
            "sample.cpp",
            "main.go",
            "lib.rs",
            "script.py",
            "Main.java",
            "script.php",
            "script.sh",
            "layout.xml",
            "settings.ini",
        ] {
            assert!(
                super::needs_bundled_language(std::path::Path::new(name)),
                "{name} would open before the tree-sitter registry is built"
            );
        }
    }

    #[test]
    fn registry_uses_tree_sitter_for_common_languages() {
        let registry = super::registry();
        for id in [
            "go", "python", "c", "cpp", "shell", "sql", "java", "php", "xml", "ini",
        ] {
            let language = registry
                .language_for_id(id)
                .unwrap_or_else(|| panic!("{id} is not registered"));
            assert!(
                language.grammar.is_some(),
                "{id} did not get a tree-sitter grammar"
            );
            // A Monarch highlighter would win over the grammar.
            assert!(
                language.highlighter.is_none(),
                "{id} still has a Monarch highlighter"
            );
        }
    }

    fn fold_query_ranges(id: &str, text: &str) -> Vec<(u32, u32)> {
        use gpui_monaco::syntax::tree_sitter::{Parser, QueryCursor, StreamingIterator};
        let grammar = super::tree_sitter_grammar(id)
            .unwrap_or_else(|| panic!("{id} did not build a tree-sitter grammar"));
        let query = grammar
            .folds_query()
            .unwrap_or_else(|| panic!("{id} has no folds query"));
        let mut parser = Parser::new();
        parser
            .set_language(grammar.ts_language())
            .unwrap_or_else(|err| panic!("{id}: {err}"));
        let tree = parser.parse(text, None).expect("parse fixture");
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());
        let mut ranges = Vec::new();
        while let Some(matched) = matches.next() {
            for capture in matched.captures() {
                let node = capture.node;
                let range = (
                    node.start_position().row as u32,
                    node.end_position().row as u32,
                );
                // The editor's fold_rows drops single-line captures too.
                if range.1 > range.0 {
                    ranges.push(range);
                }
            }
        }
        ranges
    }

    #[test]
    fn tree_sitter_languages_expose_fold_queries() {
        for id in [
            "go", "python", "c", "cpp", "shell", "sql", "java", "php", "xml", "ini",
        ] {
            let grammar =
                super::tree_sitter_grammar(id).unwrap_or_else(|| panic!("{id} grammar missing"));
            assert!(grammar.folds_query().is_some(), "{id} has no folds query");
        }
    }

    #[test]
    fn fold_queries_match_multiline_regions() {
        let fixtures: &[(&str, &str, (u32, u32))] = &[
            (
                "go",
                "package main\nfunc main() {\n\tif true {\n\t\tprintln(1)\n\t}\n}\n",
                (1, 5),
            ),
            (
                "python",
                "def f(x):\n    if x:\n        return 1\n    return 0\n",
                (0, 3),
            ),
            (
                "c",
                "int main(void) {\n    if (1) {\n        return 0;\n    }\n    return 1;\n}\n",
                (0, 5),
            ),
            (
                "cpp",
                "namespace demo {\nclass Box {\npublic:\n    int get() {\n        return 1;\n    }\n};\n}\n",
                (0, 7),
            ),
            (
                "shell",
                "main() {\n  if true; then\n    echo hi\n  fi\n}\n",
                (0, 4),
            ),
            (
                "sql",
                "CREATE TABLE t (\n    id INT,\n    name TEXT\n);\nSELECT *\nFROM t\nWHERE id IN (\n    SELECT id FROM t\n);\n",
                (0, 3),
            ),
            (
                "java",
                "class Demo {\n    void hi() {\n        if (true) {\n            System.out.println(\"hi\");\n        }\n    }\n}\n",
                (0, 6),
            ),
            (
                "php",
                "<?php\nfunction hello($name) {\n    if ($name) {\n        echo \"hi\";\n    }\n}\n",
                (1, 5),
            ),
            (
                "xml",
                "<root>\n  <item>\n    <child>value</child>\n  </item>\n</root>\n",
                (0, 4),
            ),
            ("ini", "[section]\na=1\nb=2\n[other]\nc=3\n", (0, 3)),
        ];
        for (id, text, expected) in fixtures {
            let ranges = fold_query_ranges(id, text);
            assert!(
                ranges.contains(expected),
                "{id}: expected {expected:?} in {ranges:?}"
            );
            assert!(
                ranges.iter().all(|(start, end)| end > start),
                "{id}: single-line fold range in {ranges:?}"
            );
            assert!(!ranges.is_empty(), "{id}: no multi-line fold ranges");
        }
    }

    #[test]
    fn folding_configs_cover_offside_and_region_markers() {
        let registry = super::registry();
        let python = registry.language_for_id("python").unwrap();
        let folding = python
            .config
            .folding
            .as_ref()
            .expect("python folding config");
        assert!(folding.off_side);
        assert!(folding.markers.is_some());
        let rust = registry.language_for_id("rust").unwrap();
        assert!(
            rust.grammar
                .as_ref()
                .and_then(|g| g.folds_query())
                .is_some()
        );
        assert!(
            rust.config
                .folding
                .as_ref()
                .and_then(|f| f.markers.as_ref())
                .is_some()
        );
        let go = registry.language_for_id("go").unwrap();
        let go_markers = go
            .config
            .folding
            .as_ref()
            .and_then(|f| f.markers.as_ref())
            .expect("go markers");
        assert!(go_markers.start.is_match("// region demo"));
        assert!(go_markers.start.is_match("#region demo"));
        assert!(go_markers.end.is_match("// endregion"));
        assert!(!go_markers.end.is_match("// region demo"));

        let py_markers = python
            .config
            .folding
            .as_ref()
            .and_then(|f| f.markers.as_ref())
            .expect("python markers");
        assert!(py_markers.start.is_match("  # region"));
        assert!(py_markers.end.is_match("#endregion"));

        let xml = registry.language_for_id("xml").unwrap();
        let xml_markers = xml
            .config
            .folding
            .as_ref()
            .and_then(|f| f.markers.as_ref())
            .expect("xml markers");
        assert!(xml_markers.start.is_match("  <!-- region -->"));
        assert!(xml_markers.end.is_match("<!-- endregion -->"));
    }

    #[test]
    fn language_configs_provide_indent_enter_and_word_rules() {
        let registry = super::registry();
        for id in [
            "go",
            "python",
            "c",
            "cpp",
            "java",
            "kotlin",
            "swift",
            "dart",
            "csharp",
            "ruby",
            "lua",
            "xml",
            "ini",
            "php",
            "shell",
            "sql",
            "r",
            "protobuf",
            "graphql",
            "hcl",
            "nix",
            "zig",
            "dockerfile",
            "makefile",
            "rust",
            "json",
            "yaml",
            "toml",
        ] {
            let language = registry
                .language_for_id(id)
                .unwrap_or_else(|| panic!("{id} is not registered"));
            let word = language
                .config
                .word_pattern
                .as_ref()
                .unwrap_or_else(|| panic!("{id} has no wordPattern"));
            assert!(word.is_match("identifier_1"), "{id} wordPattern");
            assert!(
                language.config.indentation_rules.is_some()
                    || matches!(id, "ini" | "dockerfile" | "makefile" | "yaml" | "toml"),
                "{id} has no indentationRules"
            );
            if id != "xml" {
                assert!(
                    !language.config.on_enter_rules().is_empty(),
                    "{id} has no onEnterRules"
                );
            }
            for (name, pattern) in language.config.patterns() {
                assert!(
                    pattern.error().is_none(),
                    "{id} {name}: {:?}",
                    pattern.error()
                );
            }
        }

        let python = registry.language_for_id("python").unwrap();
        let indentation = python.config.indentation_rules.as_ref().unwrap();
        assert!(indentation.increase_indent_pattern.is_match("def demo():"));
        assert!(indentation.decrease_indent_pattern.is_match("    else:"));
        assert!(
            python
                .config
                .on_enter_rules()
                .iter()
                .any(|rule| rule.before_text.is_match("# note")
                    && rule.action.append_text.as_deref() == Some("# "))
        );

        let go = registry.language_for_id("go").unwrap();
        let indentation = go.config.indentation_rules.as_ref().unwrap();
        assert!(
            indentation
                .increase_indent_pattern
                .is_match("func main() {")
        );
        assert!(indentation.decrease_indent_pattern.is_match("}"));
        assert!(
            go.config
                .on_enter_rules()
                .iter()
                .any(|rule| rule.before_text.is_match("// note")
                    && rule.action.append_text.as_deref() == Some("// "))
        );
        let xml = registry.language_for_id("xml").unwrap();
        let indentation = xml.config.indentation_rules.as_ref().unwrap();
        assert!(indentation.increase_indent_pattern.is_match("<root>"));
        assert!(indentation.decrease_indent_pattern.is_match("  </root>"));
        let sql = registry.language_for_id("sql").unwrap();
        let indentation = sql.config.indentation_rules.as_ref().unwrap();
        assert!(indentation.increase_indent_pattern.is_match("BEGIN"));
    }

    #[test]
    fn workspace_symbol_scan_uses_tags_queries() {
        use std::path::Path;
        let go = super::workspace_symbols_for_text(
            Path::new("demo.go"),
            "package demo\nfunc Greeter(name string) string {\n\treturn name\n}\ntype User struct {}\n",
        );
        assert!(
            go.iter()
                .any(|s| s.name == "Greeter" && s.line == 1 && s.kind == "function"),
            "{go:?}"
        );
        assert!(
            go.iter()
                .any(|s| s.name == "User" && s.kind == "type" || s.kind == "struct"),
            "{go:?}"
        );
        let py = super::workspace_symbols_for_text(
            Path::new("demo.py"),
            "class Box:\n    def put(self, value):\n        return value\n",
        );
        assert!(py.iter().any(|s| s.name == "Box"), "{py:?}");
        assert!(py.iter().any(|s| s.name == "put" && s.line == 1), "{py:?}");
        assert!(super::workspace_symbols_for_text(Path::new("notes.txt"), "hello").is_empty());
    }

    #[test]
    fn startup_registry_keeps_monarch_tokenizers() {
        let registry = super::startup_registry();
        for id in [
            "go", "python", "c", "cpp", "shell", "sql", "java", "php", "xml", "ini",
        ] {
            let language = registry
                .language_for_id(id)
                .unwrap_or_else(|| panic!("{id} is not registered"));
            assert!(
                language.grammar.is_none(),
                "{id} built a tree-sitter grammar at startup"
            );
            assert!(
                language.highlighter.is_some(),
                "{id} lost its Monarch tokenizer"
            );
        }
    }

    /// Runs the language's `tags.scm` directly against a fixture. This is the
    /// same query `CodeEditor::document_symbols` uses for the Function List;
    /// checking names here catches a grammar that highlights but has no tags.
    fn tag_names(language: &gpui_monaco::syntax::Language, text: &str) -> Vec<String> {
        use gpui_monaco::syntax::tree_sitter::{Parser, QueryCursor, StreamingIterator};

        let grammar = language
            .grammar
            .as_ref()
            .unwrap_or_else(|| panic!("{} has no grammar", language.id));
        let query = grammar
            .tags_query()
            .unwrap_or_else(|| panic!("{} has no tags query", language.id));
        let mut parser = Parser::new();
        parser
            .set_language(grammar.ts_language())
            .unwrap_or_else(|error| panic!("{} failed to load grammar: {error}", language.id));
        let tree = parser
            .parse(text, None)
            .unwrap_or_else(|| panic!("{} failed to parse fixture", language.id));
        let capture_names = query.capture_names();
        let mut cursor = QueryCursor::new();
        let mut names = Vec::new();
        let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());
        while let Some(matched) = matches.next() {
            let mut is_definition = false;
            let mut name = None;
            for capture in matched.captures() {
                let capture_name = capture_names[capture.index as usize];
                if capture_name.starts_with("definition.") {
                    is_definition = true;
                } else if capture_name == "name"
                    && let Ok(value) = capture.node.utf8_text(text.as_bytes())
                {
                    name = Some(value.to_string());
                }
            }
            if is_definition && let Some(name) = name {
                names.push(name);
            }
        }
        names.sort();
        names.dedup();
        names
    }

    #[test]
    fn registry_symbols_cover_bundled_rust_grammar_and_shell() {
        let registry = super::registry();
        let records = super::workspace_symbols_for_text_with_registry(
            std::path::Path::new("sample.rs"),
            "struct Widget { field: u8 }\nimpl Widget {\n    fn render(&self) {}\n}\nfn main() {}\n",
            &registry,
        );
        let names: Vec<&str> = records.iter().map(|record| record.name.as_str()).collect();
        assert!(names.contains(&"Widget"), "{names:?}");
        assert!(names.contains(&"render"), "{names:?}");
        assert!(names.contains(&"main"), "{names:?}");
        let by_id = super::workspace_symbols_for_language_id(
            "shell",
            "alpha() {\n  echo hi\n}\n",
            &registry,
        );
        assert!(by_id.iter().any(|record| record.name == "alpha"));
    }

    #[test]
    fn function_list_extracts_common_language_symbols() {
        let registry = super::registry();
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/functions");
        let cases: &[(&str, &str, &[&str])] = &[
            ("sample.c", "c", &["Point", "Color", "add", "reset", "main"]),
            ("sample.cpp", "cpp", &["Point", "Greeter", "greet", "add"]),
            ("sample.go", "go", &["Area", "add", "main"]),
            (
                "sample.rs",
                "rust",
                &["Point", "Shape", "area", "add", "main"],
            ),
            (
                "sample.py",
                "python",
                &[
                    "Shape",
                    "Rectangle",
                    "__init__",
                    "area",
                    "VERSION",
                    "add",
                    "main",
                ],
            ),
            (
                "Sample.java",
                "java",
                &["Shape", "Point", "area", "main", "Greeter", "greet"],
            ),
            (
                "sample.php",
                "php",
                &[
                    "Demo",
                    "Shape",
                    "Point",
                    "__construct",
                    "area",
                    "make",
                    "add",
                ],
            ),
            ("sample.sh", "shell", &["greet", "add", "main"]),
        ];
        for (file, id, expected) in cases {
            let language = registry
                .language_for_path(std::path::Path::new(file))
                .unwrap_or_else(|| panic!("{file} has no language"));
            assert_eq!(language.id.as_ref(), *id, "{file}");
            let text = std::fs::read_to_string(fixtures.join(file))
                .unwrap_or_else(|error| panic!("read {file}: {error}"));
            let names = tag_names(&language, &text);
            for symbol in *expected {
                assert!(
                    names.iter().any(|name| name == symbol),
                    "{file} ({id}) missing {symbol:?}; got {names:?}"
                );
            }
        }
    }
}
