//! Snippets as gpui-monaco completion items.
//!
//! The snippet store lives in ZPad and changes while the window is open, so
//! the provider holds a shared snapshot that ZPad refreshes after every edit.
//! Matching is done here for the word before the cursor: returning an empty
//! list lets the engine fall back to its own word-based suggestions.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{App, SharedString, Task};
use gpui_monaco::providers::{
    CompletionItem, CompletionItemKind, CompletionList, CompletionProvider, CompletionTrigger,
    Documentation, LanguageSelector, ProviderContext,
};
use gpui_monaco::text::{Bias, PointUtf16, Rope};
use zpad_core::snippets;

/// One snippet flattened out of its group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnippetCompletion {
    pub label: String,
    pub prefix: String,
    pub body: String,
    pub description: String,
    pub group: String,
    /// Lowercased prefix (or label) for allocation-free matching.
    pub match_text_lower: String,
}

impl SnippetCompletion {
    pub fn new(
        label: impl Into<String>,
        prefix: impl Into<String>,
        body: impl Into<String>,
        description: impl Into<String>,
        group: impl Into<String>,
    ) -> Self {
        let label = label.into();
        let prefix = prefix.into();
        let match_text_lower = if prefix.is_empty() {
            label.to_lowercase()
        } else {
            prefix.to_lowercase()
        };
        Self {
            label,
            prefix,
            body: body.into(),
            description: description.into(),
            group: group.into(),
            match_text_lower,
        }
    }
}

/// Shared snapshot read by [`SnippetsCompletionProvider`] and replaced by
/// ZPad whenever the snippet store changes.
pub type SnippetCompletionStore = Rc<RefCell<Vec<SnippetCompletion>>>;

/// Flattens `store` for the completion provider. Empty groups and snippets
/// are already filtered by the store's normalization.
pub fn store_snapshot(store: &snippets::SnippetStore) -> Vec<SnippetCompletion> {
    store
        .groups
        .iter()
        .flat_map(|group| {
            group.snippets.iter().map(move |snippet| {
                SnippetCompletion::new(
                    snippet.name.clone(),
                    snippet.prefix.clone(),
                    snippet.body.clone(),
                    snippet.description.clone(),
                    group.name.clone(),
                )
            })
        })
        .collect()
}

/// Replaces the shared provider snapshot with `store`'s current contents.
pub fn update_store(shared: &SnippetCompletionStore, store: &snippets::Store) {
    *shared.borrow_mut() = store_snapshot(store.store());
}

/// The word suffix of `before`, stopping at the first non-word character.
fn word_suffix(before: &str) -> String {
    let mut start = before.len();
    for (index, ch) in before.char_indices().rev() {
        if ch.is_alphanumeric() || ch == '_' {
            start = index;
        } else {
            break;
        }
    }
    before[start..].to_string()
}

/// The word prefix before the cursor in `line`.
#[cfg(test)]
pub fn word_prefix_before(line: &str, utf16_column: u32) -> String {
    let mut units = 0u32;
    let mut byte_end = line.len();
    for (index, ch) in line.char_indices() {
        if units >= utf16_column {
            byte_end = index;
            break;
        }
        units += ch.len_utf16() as u32;
    }
    word_suffix(&line[..byte_end])
}

/// The word prefix before the cursor, reading at most one word's worth of
/// text around the cursor so a huge single line is not copied on each
/// completion request.
pub fn word_prefix_before_rope(rope: &Rope, row: u32, column: u32) -> String {
    if column == 0 || row >= rope.line_count() {
        return String::new();
    }
    let cursor = rope.point_utf16_to_offset(PointUtf16::new(row, column));
    let line_start = rope.point_utf16_to_offset(PointUtf16::new(row, 0));
    if cursor <= line_start {
        return String::new();
    }
    let window_start = rope.clip_offset(cursor.saturating_sub(256).max(line_start), Bias::Left);
    word_suffix(&rope.text_for_range(window_start..cursor))
}

fn snippet_match_text(entry: &SnippetCompletion) -> &str {
    if entry.prefix.is_empty() {
        &entry.label
    } else {
        &entry.prefix
    }
}

/// Items for the snippets whose prefix (or name, when there is no prefix)
/// starts with `prefix`. A blank prefix lists every snippet, which is what
/// an explicit Ctrl+Space request expects.
pub fn snippet_completion_items(
    entries: &[SnippetCompletion],
    prefix: &str,
) -> Vec<CompletionItem> {
    let needle = prefix.to_lowercase();
    entries
        .iter()
        .filter(|entry| needle.is_empty() || entry.match_text_lower.starts_with(&needle))
        .take(100)
        .enumerate()
        .map(|(index, entry)| CompletionItem {
            label: SharedString::from(entry.label.clone()),
            kind: CompletionItemKind::Snippet,
            detail: (!entry.description.is_empty())
                .then(|| SharedString::from(entry.description.clone()))
                .or_else(|| {
                    (!entry.group.is_empty()).then(|| SharedString::from(entry.group.clone()))
                }),
            documentation: Some(Documentation::PlainText(SharedString::from(format!(
                "{} · {}\n{}",
                if entry.prefix.is_empty() {
                    "(no prefix)"
                } else {
                    entry.prefix.as_str()
                },
                entry.group,
                entry.body
            )))),
            sort_text: Some(SharedString::from(format!("{index:04}"))),
            filter_text: Some(SharedString::from(snippet_match_text(entry).to_string())),
            insert_text: Some(SharedString::from(entry.body.clone())),
            insert_text_is_snippet: true,
            label_description: (!entry.group.is_empty())
                .then(|| SharedString::from(entry.group.clone())),
            ..Default::default()
        })
        .collect()
}

/// Supplies ZPad's snippets as `CompletionItemKind::Snippet` entries for any
/// document that has a snippet prefix at the cursor.
pub struct SnippetsCompletionProvider {
    entries: SnippetCompletionStore,
}

impl SnippetsCompletionProvider {
    pub fn new(entries: SnippetCompletionStore) -> Self {
        Self { entries }
    }
}

impl CompletionProvider for SnippetsCompletionProvider {
    fn provide_completions(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        _trigger: CompletionTrigger,
        _cx: &mut App,
    ) -> Task<anyhow::Result<CompletionList>> {
        let prefix =
            word_prefix_before_rope(context.snapshot.rope(), position.row, position.column);
        let entries = self.entries.borrow();
        let items = snippet_completion_items(&entries, &prefix);
        Task::ready(Ok(CompletionList {
            items,
            incomplete: false,
        }))
    }

    fn debug_display_name(&self) -> SharedString {
        "zpadSnippets".into()
    }
}

/// Registers the shared snippet provider for every model.
pub fn register_snippet_completion_provider(cx: &mut App, entries: SnippetCompletionStore) {
    gpui_monaco::providers::register_completion_provider(
        cx,
        LanguageSelector::All,
        SnippetsCompletionProvider::new(entries),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(label: &str, prefix: &str, body: &str) -> SnippetCompletion {
        SnippetCompletion::new(label, prefix, body, format!("{label} description"), "Code")
    }

    #[test]
    fn word_prefix_stops_at_punctuation() {
        assert_eq!(word_prefix_before("let fn_abc = 1;", 10), "fn_abc");
        assert_eq!(word_prefix_before("foo(bar", 7), "bar");
        assert_eq!(word_prefix_before("foo.bar", 7), "bar");
        assert_eq!(word_prefix_before("   ", 3), "");
        assert_eq!(word_prefix_before("éclair", 6), "éclair");

        let rope = Rope::from("let long_name = 1;\nlet ab");
        assert_eq!(word_prefix_before_rope(&rope, 0, 13), "long_name");
        assert_eq!(word_prefix_before_rope(&rope, 1, 6), "ab");
        assert_eq!(word_prefix_before_rope(&rope, 1, 0), "");
        assert_eq!(word_prefix_before_rope(&rope, 9, 0), "");
    }

    #[test]
    fn snippets_are_offered_as_snippet_items_by_prefix() {
        let entries = vec![
            entry("Function", "fn", "function ${1:name}() {\n\t$0\n}"),
            entry("For Loop", "for", "for () {}"),
            entry("Log", "log", "console.log($1)"),
        ];
        let all = snippet_completion_items(&entries, "f");
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|item| item.insert_text_is_snippet));
        assert_eq!(all[0].filter_text(), "fn");
        assert_eq!(all[0].kind, CompletionItemKind::Snippet);
        assert_eq!(all[0].insert_text(), "function ${1:name}() {\n\t$0\n}");
        assert_eq!(snippet_completion_items(&entries, "fn").len(), 1);
        assert!(snippet_completion_items(&entries, "zzz").is_empty());
        assert_eq!(snippet_completion_items(&entries, "").len(), 3);
    }

    #[test]
    fn store_snapshot_flattens_groups() {
        let store = snippets::default_store();
        let snapshot = store_snapshot(&store);
        assert_eq!(snapshot.len(), 5);
        assert_eq!(snapshot[0].label, "Function");
        assert_eq!(snapshot[0].group, "Code");
        assert!(snapshot.iter().any(|entry| entry.group == "Markdown"));
    }
}
