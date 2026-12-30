//! gpui-monaco providers backed by the shared LSP runtime.

use std::ops::Range as StdRange;

use gpui::{App, SharedString, Task};
use gpui_monaco::providers::{
    CodeAction, CodeActionContext, CodeActionKind, CodeActionProvider, Command as GpuiCommand,
    CompletionItem as GpuiCompletionItem, CompletionItemKind, CompletionList, CompletionProvider,
    CompletionTrigger as GpuiCompletionTrigger, DeclarationProvider, DefinitionProvider,
    DocumentFormattingProvider, DocumentHighlight, DocumentHighlightKind as HighlightKind,
    DocumentHighlightProvider, DocumentRangeFormattingProvider,
    DocumentRangeSemanticTokensProvider, DocumentSemanticTokensProvider, DocumentSymbol,
    DocumentSymbolProvider, Documentation, FormattingEdits, FormattingOptions, Hover as GpuiHover,
    HoverProvider, ImplementationProvider, InlayHint as GpuiInlayHint, InlayHintKind,
    InlayHintLabel, InlayHintLabelPart, InlayHintsProvider, LanguageSelector, Location,
    ParameterInformation, ParameterLabel, ProviderContext, ReferenceContext, ReferenceProvider,
    RenameLocation, RenameProvider, SemanticTokens as GpuiSemanticTokens, SemanticTokensEdit,
    SemanticTokensEdits, SemanticTokensLegend, SemanticTokensResult, SignatureHelp,
    SignatureHelpProvider, SignatureHelpTrigger, SignatureInformation, SymbolKind,
    TypeDefinitionProvider, WorkspaceEdit as GpuiWorkspaceEdit,
};
use gpui_monaco::text::PointUtf16;
use zpad_lsp::{
    CompletionEdit, CompletionItem as WincCompletionItem, Diagnostic as WincDiagnostic,
    DiagnosticTags, InteractiveRequest, InteractiveResponse, Position, Range as LspRange, Request,
    Response, SemanticTokens as WincSemanticTokens, Signature,
};

use super::{
    LspHandle, LspResponse, REQUEST_TIMEOUT, WORKSPACE_REQUEST_TIMEOUT, markup, point, range,
};

fn resource_of(context: &ProviderContext) -> &str {
    context.resource.as_ref()
}

fn lsp_position(position: PointUtf16) -> Position {
    Position {
        line: position.row as usize,
        character: position.column as usize,
    }
}

fn lsp_range(range: StdRange<PointUtf16>) -> LspRange {
    LspRange {
        start: lsp_position(range.start),
        end: lsp_position(range.end),
    }
}

fn spawn_lsp<T: 'static>(
    cx: &mut App,
    rx: async_channel::Receiver<LspResponse>,
    handle: LspHandle,
    convert: impl FnOnce(LspHandle, LspResponse) -> anyhow::Result<T> + 'static,
) -> Task<anyhow::Result<T>> {
    cx.spawn(async move |_| match rx.recv().await {
        Ok(response) => convert(handle, response),
        Err(_) => Err(anyhow::anyhow!("Language server connection closed")),
    })
}

fn ready<T: 'static>(value: T) -> Task<anyhow::Result<T>> {
    Task::ready(Ok(value))
}

fn error<T: 'static>(message: impl Into<String>) -> Task<anyhow::Result<T>> {
    Task::ready(Err(anyhow::anyhow!(message.into())))
}

fn convert_location(location: zpad_lsp::Location) -> Location {
    Location {
        uri: Some(SharedString::from(location.uri)),
        range: range(location.range),
        origin_selection_range: location.origin.map(range),
        target_selection_range: Some(range(location.selection)),
    }
}

fn convert_text_edits(
    context: &ProviderContext,
    edits: Vec<zpad_lsp::TextEdit>,
) -> Vec<(StdRange<PointUtf16>, String)> {
    let rope = context.snapshot.rope();
    edits
        .into_iter()
        .map(|edit| {
            let span = range(edit.range);
            let span = rope.clip_range_utf16(span);
            (span, edit.new_text)
        })
        .collect()
}

fn convert_workspace_edit(
    handle: &LspHandle,
    edit: zpad_lsp::WorkspaceEdit,
) -> anyhow::Result<GpuiWorkspaceEdit> {
    if edit.resource_operations {
        anyhow::bail!("Resource operations from language servers are not supported yet");
    }
    let mut result = GpuiWorkspaceEdit::default();
    for document in edit.documents {
        let path = zpad_lsp::file_path(&document.uri)
            .or_else(|| crate::navigation::path_from_uri(&document.uri))
            .ok_or_else(|| anyhow::anyhow!("Unsupported document URI: {}", document.uri))?;
        if handle.is_open_doc_path(&path) {
            let uri = crate::navigation::file_uri(&path);
            let edits: Vec<(StdRange<PointUtf16>, String)> = document
                .edits
                .into_iter()
                .map(|edit| (range(edit.range), edit.new_text))
                .collect();
            result.edits.push((Some(uri), edits));
        } else {
            super::apply_edits_to_file(&path, &document.edits)
                .map_err(|err| anyhow::anyhow!(err))?;
        }
    }
    Ok(result)
}

fn completion_kind(kind: Option<u32>) -> CompletionItemKind {
    match kind {
        Some(2) => CompletionItemKind::Method,
        Some(3) => CompletionItemKind::Function,
        Some(4) => CompletionItemKind::Constructor,
        Some(5) => CompletionItemKind::Field,
        Some(6) => CompletionItemKind::Variable,
        Some(7) => CompletionItemKind::Class,
        Some(8) => CompletionItemKind::Interface,
        Some(9) => CompletionItemKind::Module,
        Some(10) => CompletionItemKind::Property,
        Some(11) => CompletionItemKind::Unit,
        Some(12) => CompletionItemKind::Value,
        Some(13) => CompletionItemKind::Enum,
        Some(14) => CompletionItemKind::Keyword,
        Some(15) => CompletionItemKind::Snippet,
        Some(16) => CompletionItemKind::Color,
        Some(17) => CompletionItemKind::File,
        Some(18) => CompletionItemKind::Reference,
        Some(19) => CompletionItemKind::Folder,
        Some(20) => CompletionItemKind::EnumMember,
        Some(21) => CompletionItemKind::Constant,
        Some(22) => CompletionItemKind::Struct,
        Some(23) => CompletionItemKind::Event,
        Some(24) => CompletionItemKind::Operator,
        Some(25) => CompletionItemKind::TypeParameter,
        _ => CompletionItemKind::Text,
    }
}

fn convert_completion_item(
    handle: &LspHandle,
    server_id: u64,
    item: WincCompletionItem,
    existing_key: Option<u64>,
) -> GpuiCompletionItem {
    let key = existing_key.unwrap_or_else(|| handle.store_completion_item(server_id, item.clone()));
    let mut out = GpuiCompletionItem::new(
        SharedString::from(item.label.clone()),
        completion_kind(item.kind),
    );
    out.detail = item.detail.clone().map(SharedString::from);
    out.documentation = item.documentation.as_ref().map(|markup| match markup.kind {
        zpad_lsp::MarkupKind::PlainText => {
            Documentation::PlainText(SharedString::from(markup.value.clone()))
        }
        _ => Documentation::Markdown(super::markup(markup.clone())),
    });
    out.sort_text = item.sort_text.clone().map(SharedString::from);
    out.filter_text = item.filter_text.clone().map(SharedString::from);
    if let Some(details) = &item.label_details {
        out.label_detail = details.detail.clone().map(SharedString::from);
        out.label_description = details.description.clone().map(SharedString::from);
    }
    match &item.text_edit {
        Some(CompletionEdit::Replace(edit)) => {
            out.insert_text = Some(SharedString::from(edit.new_text.clone()));
            out.range = Some(range(edit.range));
        }
        Some(CompletionEdit::InsertReplace {
            insert,
            replace,
            new_text,
        }) => {
            out.insert_text = Some(SharedString::from(new_text.clone()));
            out.range = Some(range(*insert));
            out.replace_range = Some(range(*replace));
        }
        None => {
            if let Some(text) = &item.insert_text {
                out.insert_text = Some(SharedString::from(text.clone()));
            }
        }
    }
    out.insert_text_is_snippet = item.insert_text_format == Some(2);
    out.additional_text_edits = item
        .additional_text_edits
        .iter()
        .map(|edit| (range(edit.range), edit.new_text.clone()))
        .collect();
    out.data = Some(serde_json::json!({ "zpad_lsp_completion": key }));
    out
}

struct LspCompletionProvider {
    handle: LspHandle,
}

impl CompletionProvider for LspCompletionProvider {
    fn trigger_characters(&self) -> Vec<char> {
        self.handle.completion_triggers()
    }

    fn provide_completions(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        trigger: GpuiCompletionTrigger,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionList>> {
        let request = Request::Completion {
            position: lsp_position(position),
            trigger: match trigger {
                GpuiCompletionTrigger::Invoke => zpad_lsp::CompletionTrigger::Invoked,
                GpuiCompletionTrigger::TriggerCharacter(ch) => {
                    zpad_lsp::CompletionTrigger::Character(ch.to_string())
                }
                GpuiCompletionTrigger::Incomplete => zpad_lsp::CompletionTrigger::Incomplete,
            },
        };
        let Some(rx) = self
            .handle
            .request(resource_of(context), request, REQUEST_TIMEOUT)
        else {
            return ready(CompletionList::default());
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |handle, response| match response.result {
            Ok(Response::Completion(Some(list))) => Ok(CompletionList {
                items: list
                    .items
                    .into_iter()
                    .map(|item| convert_completion_item(&handle, response.server_id, item, None))
                    .collect(),
                incomplete: list.incomplete,
            }),
            Ok(Response::Completion(None)) => Ok(CompletionList::default()),
            Ok(_) => Ok(CompletionList::default()),
            Err(err) => Err(anyhow::anyhow!(
                "Language server completion failed: {err:?}"
            )),
        })
    }

    fn resolve_completion_item(
        &self,
        item: &GpuiCompletionItem,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<GpuiCompletionItem>>> {
        let key = item
            .data
            .as_ref()
            .and_then(|data| data.get("zpad_lsp_completion"))
            .and_then(|value| value.as_u64())?;
        let (server_id, winc) = self.handle.completion_item(key)?;
        if !winc.resolvable() {
            return None;
        }
        let request = Request::Resolve(Box::new(winc));
        let rx = self
            .handle
            .request_on_server(server_id, request, REQUEST_TIMEOUT)?;
        let handle = self.handle.clone();
        let original = item.clone();
        Some(spawn_lsp(
            cx,
            rx,
            handle,
            move |handle, response| match response.result {
                Ok(Response::Resolved(item)) => {
                    let mut resolved =
                        convert_completion_item(&handle, server_id, *item, Some(key));
                    resolved.data = original.data.clone();
                    Ok(resolved)
                }
                Ok(_) => Ok(original.clone()),
                Err(err) => Err(anyhow::anyhow!("Resolving completion failed: {err:?}")),
            },
        ))
    }

    fn debug_display_name(&self) -> SharedString {
        "zpadLsp".into()
    }
}

struct LspHoverProvider {
    handle: LspHandle,
}

impl HoverProvider for LspHoverProvider {
    fn provide_hover(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<GpuiHover>>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Hover(lsp_position(position)),
            REQUEST_TIMEOUT,
        ) else {
            return ready(None);
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |_, response| match response.result {
            Ok(Response::Hover(Some(hover))) => Ok(Some(GpuiHover {
                contents: hover.contents.into_iter().map(markup).collect(),
                range: hover.range.map(range),
                ..Default::default()
            })),
            Ok(Response::Hover(None)) => Ok(None),
            Ok(_) => Ok(None),
            Err(err) => Err(anyhow::anyhow!("Language server hover failed: {err:?}")),
        })
    }
}

fn provide_locations_task(
    handle: &LspHandle,
    context: &ProviderContext,
    request: Request,
    cx: &mut App,
) -> Task<anyhow::Result<Vec<Location>>> {
    let Some(rx) = handle.request(resource_of(context), request, REQUEST_TIMEOUT) else {
        return ready(Vec::new());
    };
    let handle = handle.clone();
    spawn_lsp(cx, rx, handle, |_, response| match response.result {
        Ok(Response::Definition(locations))
        | Ok(Response::Navigation(locations))
        | Ok(Response::References(locations))
        | Ok(Response::Interactive(InteractiveResponse::Locations(locations))) => {
            Ok(locations.into_iter().map(convert_location).collect())
        }
        Ok(_) => Ok(Vec::new()),
        Err(err) => Err(anyhow::anyhow!(
            "Language server navigation failed: {err:?}"
        )),
    })
}

struct LspDefinitionProvider {
    handle: LspHandle,
}

impl DefinitionProvider for LspDefinitionProvider {
    fn provide_definition(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Location>>> {
        provide_locations_task(
            &self.handle,
            context,
            Request::Definition(lsp_position(position)),
            cx,
        )
    }
}

struct LspDeclarationProvider {
    handle: LspHandle,
}

impl DeclarationProvider for LspDeclarationProvider {
    fn provide_declaration(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Location>>> {
        provide_locations_task(
            &self.handle,
            context,
            Request::Navigate(
                zpad_lsp::NavigationKind::Declaration,
                lsp_position(position),
            ),
            cx,
        )
    }
}

struct LspTypeDefinitionProvider {
    handle: LspHandle,
}

impl TypeDefinitionProvider for LspTypeDefinitionProvider {
    fn provide_type_definition(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Location>>> {
        provide_locations_task(
            &self.handle,
            context,
            Request::Navigate(
                zpad_lsp::NavigationKind::TypeDefinition,
                lsp_position(position),
            ),
            cx,
        )
    }
}

struct LspImplementationProvider {
    handle: LspHandle,
}

impl ImplementationProvider for LspImplementationProvider {
    fn provide_implementation(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Location>>> {
        provide_locations_task(
            &self.handle,
            context,
            Request::Navigate(
                zpad_lsp::NavigationKind::Implementation,
                lsp_position(position),
            ),
            cx,
        )
    }
}

struct LspReferenceProvider {
    handle: LspHandle,
}

impl ReferenceProvider for LspReferenceProvider {
    fn provide_references(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        reference_context: ReferenceContext,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Location>>> {
        provide_locations_task(
            &self.handle,
            context,
            Request::References {
                position: lsp_position(position),
                include_declaration: reference_context.include_declaration,
            },
            cx,
        )
    }
}

struct LspDocumentHighlightProvider {
    handle: LspHandle,
}

impl DocumentHighlightProvider for LspDocumentHighlightProvider {
    fn provide_document_highlights(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<Vec<DocumentHighlight>>>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::Highlights(lsp_position(position))),
            REQUEST_TIMEOUT,
        ) else {
            return ready(None);
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |_, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::Highlights(ranges))) => Ok(Some(
                ranges
                    .into_iter()
                    .map(|span| DocumentHighlight {
                        range: range(span),
                        kind: HighlightKind::Text,
                    })
                    .collect(),
            )),
            Ok(_) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "Language server highlights failed: {err:?}"
            )),
        })
    }
}

struct LspSignatureHelpProvider {
    handle: LspHandle,
}

impl SignatureHelpProvider for LspSignatureHelpProvider {
    fn trigger_characters(&self) -> Vec<char> {
        self.handle.signature_triggers().0
    }

    fn retrigger_characters(&self) -> Vec<char> {
        self.handle.signature_triggers().1
    }

    fn provide_signature_help(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        trigger: SignatureHelpTrigger,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<SignatureHelp>>> {
        let (trigger_char, retrigger) = match trigger {
            SignatureHelpTrigger::Invoke => (None, false),
            SignatureHelpTrigger::TriggerCharacter(ch) => (Some(ch), false),
            SignatureHelpTrigger::ContentChange => (None, true),
        };
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::Signature(zpad_lsp::SignatureQuery {
                position: lsp_position(position),
                trigger: trigger_char,
                retrigger,
            })),
            REQUEST_TIMEOUT,
        ) else {
            return ready(None);
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |_, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::Signature(Some(signature)))) => {
                Ok(Some(convert_signature(signature)))
            }
            Ok(_) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "Language server signature help failed: {err:?}"
            )),
        })
    }
}

fn convert_signature(signature: Signature) -> SignatureHelp {
    let documentation = signature.documentation.map(|markup| match markup.kind {
        zpad_lsp::MarkupKind::PlainText => {
            Documentation::PlainText(SharedString::from(markup.value))
        }
        _ => Documentation::Markdown(super::markup(markup)),
    });
    let label = SharedString::from(signature.label.clone());
    let parameters = signature
        .parameter
        .map(|span| {
            let start = utf16_offset(&signature.label, span.start);
            let end = utf16_offset(&signature.label, span.end);
            vec![ParameterInformation {
                label: ParameterLabel::Range(start..end.max(start)),
                documentation: None,
            }]
        })
        .unwrap_or_default();
    SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation,
            parameters,
            active_parameter: Some(0),
        }],
        active_signature: 0,
        active_parameter: 0,
    }
}

fn utf16_offset(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    let byte = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .take_while(|index| *index <= byte)
        .last()
        .unwrap_or(0);
    text[..byte].encode_utf16().count()
}

fn symbol_kind(kind: u32) -> SymbolKind {
    match kind {
        1 => SymbolKind::File,
        2 => SymbolKind::Module,
        3 => SymbolKind::Namespace,
        4 => SymbolKind::Package,
        5 => SymbolKind::Class,
        6 => SymbolKind::Method,
        7 => SymbolKind::Property,
        8 => SymbolKind::Field,
        9 => SymbolKind::Constructor,
        10 => SymbolKind::Enum,
        11 => SymbolKind::Interface,
        12 => SymbolKind::Function,
        13 => SymbolKind::Variable,
        14 => SymbolKind::Constant,
        15 => SymbolKind::String,
        16 => SymbolKind::Number,
        17 => SymbolKind::Boolean,
        18 => SymbolKind::Array,
        19 => SymbolKind::Object,
        20 => SymbolKind::Key,
        21 => SymbolKind::Null,
        22 => SymbolKind::EnumMember,
        23 => SymbolKind::Struct,
        24 => SymbolKind::Event,
        25 => SymbolKind::Operator,
        26 => SymbolKind::TypeParameter,
        _ => SymbolKind::Function,
    }
}

fn convert_symbol(symbol: zpad_lsp::DocumentSymbol) -> DocumentSymbol {
    DocumentSymbol {
        name: SharedString::from(symbol.name),
        detail: None,
        kind: symbol_kind(symbol.kind),
        deprecated: false,
        range: range(symbol.range),
        selection_range: range(symbol.selection),
        children: symbol.children.into_iter().map(convert_symbol).collect(),
        container_name: None,
    }
}

struct LspDocumentSymbolProvider {
    handle: LspHandle,
}

impl DocumentSymbolProvider for LspDocumentSymbolProvider {
    fn provide_document_symbols(
        &self,
        context: &ProviderContext,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<DocumentSymbol>>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::Symbols),
            REQUEST_TIMEOUT,
        ) else {
            return ready(Vec::new());
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |_, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::Symbols(symbols))) => {
                Ok(symbols.into_iter().map(convert_symbol).collect())
            }
            Ok(_) => Ok(Vec::new()),
            Err(err) => Err(anyhow::anyhow!("Language server symbols failed: {err:?}")),
        })
    }
}

fn marker_to_diagnostic(marker: &gpui_monaco::Marker) -> WincDiagnostic {
    WincDiagnostic {
        range: lsp_range(marker.range.clone()),
        severity: Some(match marker.severity {
            gpui_monaco::MarkerSeverity::Error => zpad_lsp::Severity::Error,
            gpui_monaco::MarkerSeverity::Warning => zpad_lsp::Severity::Warning,
            gpui_monaco::MarkerSeverity::Info => zpad_lsp::Severity::Information,
            gpui_monaco::MarkerSeverity::Hint => zpad_lsp::Severity::Hint,
        }),
        message: marker.message.to_string(),
        source: marker.source.as_ref().map(|source| source.to_string()),
        code: marker.code.as_ref().map(|code| code.to_string()),
        tags: DiagnosticTags {
            unnecessary: marker.tags.contains(&gpui_monaco::MarkerTag::Unnecessary),
            deprecated: marker.tags.contains(&gpui_monaco::MarkerTag::Deprecated),
        },
    }
}

fn convert_code_action(
    handle: &LspHandle,
    server_id: u64,
    action: zpad_lsp::CodeAction,
) -> anyhow::Result<CodeAction> {
    let key = handle.store_code_action(server_id, action.clone());
    let edit = match &action.edit {
        Some(edit) => Some(convert_workspace_edit(handle, edit.clone())?),
        None => None,
    };
    let command = action.command.as_ref().map(|_| GpuiCommand {
        id: "zpad.lsp.executeCommand".into(),
        title: SharedString::from(action.title.clone()),
        tooltip: None,
        arguments: vec![serde_json::json!({
            "server_id": server_id,
            "action": key,
        })],
    });
    Ok(CodeAction {
        title: SharedString::from(action.title),
        kind: action.kind.map(|kind| CodeActionKind::new(kind)),
        diagnostics: Vec::new(),
        edit,
        command,
        is_preferred: action.preferred,
        disabled: action.disabled.map(SharedString::from),
        data: Some(serde_json::json!({ "zpad_lsp_action": key })),
        is_ai: false,
        ranges: Vec::new(),
    })
}

struct LspCodeActionProvider {
    handle: LspHandle,
}

impl CodeActionProvider for LspCodeActionProvider {
    fn provide_code_actions(
        &self,
        context: &ProviderContext,
        range: StdRange<PointUtf16>,
        action_context: &CodeActionContext,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<CodeAction>>> {
        let diagnostics: Vec<WincDiagnostic> = action_context
            .markers
            .iter()
            .map(marker_to_diagnostic)
            .collect();
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::Actions {
                range: lsp_range(range),
                diagnostics,
            }),
            REQUEST_TIMEOUT,
        ) else {
            return ready(Vec::new());
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |handle, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::Actions(actions))) => {
                let mut converted = Vec::new();
                for action in actions {
                    converted.push(convert_code_action(&handle, response.server_id, action)?);
                }
                Ok(converted)
            }
            Ok(_) => Ok(Vec::new()),
            Err(err) => Err(anyhow::anyhow!(
                "Language server code actions failed: {err:?}"
            )),
        })
    }

    fn resolve_code_action(
        &self,
        action: &CodeAction,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<CodeAction>>> {
        let key = action
            .data
            .as_ref()
            .and_then(|data| data.get("zpad_lsp_action"))
            .and_then(|key| key.as_u64())?;
        let winc = self.handle.code_action(key)?;
        if !winc.needs_resolve() {
            return None;
        }
        let server_id = self.handle.code_action_server(key)?;
        let rx = self.handle.request_on_server(
            server_id,
            Request::Interactive(InteractiveRequest::ResolveAction(Box::new(winc))),
            REQUEST_TIMEOUT,
        )?;
        let handle = self.handle.clone();
        let original = action.clone();
        Some(spawn_lsp(
            cx,
            rx,
            handle,
            move |handle, response| match response.result {
                Ok(Response::Interactive(InteractiveResponse::ResolvedAction(action))) => {
                    handle.update_code_action(key, (*action).clone());
                    convert_code_action(&handle, server_id, *action)
                }
                Ok(_) => Ok(original.clone()),
                Err(err) => Err(anyhow::anyhow!("Resolving code action failed: {err:?}")),
            },
        ))
    }
}

struct LspRenameProvider {
    handle: LspHandle,
}

fn word_at(context: &ProviderContext, position: PointUtf16) -> String {
    let rope = context.snapshot.rope();
    if position.row >= rope.line_count() {
        return String::new();
    }
    let line = rope.line(position.row);
    let mut start = line.len();
    let mut end = line.len();
    let mut units = 0u32;
    for (index, ch) in line.char_indices() {
        if units >= position.column {
            start = start.min(index);
            end = index;
            break;
        }
        units += ch.len_utf16() as u32;
    }
    let byte_col = start.min(line.len());
    let mut word_start = byte_col;
    while let Some((index, ch)) = line[..word_start].char_indices().next_back() {
        if ch.is_alphanumeric() || ch == '_' {
            word_start = index;
        } else {
            break;
        }
    }
    let mut word_end = byte_col;
    for ch in line[byte_col..].chars() {
        if ch.is_alphanumeric() || ch == '_' {
            word_end += ch.len_utf8();
        } else {
            break;
        }
    }
    let _ = end;
    line[word_start..word_end].to_string()
}

impl RenameProvider for LspRenameProvider {
    fn resolve_rename_location(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Option<RenameLocation>>>> {
        if !self
            .handle
            .serves_with(resource_of(context), |caps| caps.interactive.rename)
        {
            return None;
        }
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::PrepareRename(lsp_position(position))),
            REQUEST_TIMEOUT,
        ) else {
            return Some(ready(None));
        };
        let handle = self.handle.clone();
        let name = word_at(context, position);
        Some(spawn_lsp(
            cx,
            rx,
            handle,
            move |_, response| match response.result {
                Ok(Response::Interactive(InteractiveResponse::PrepareRename(Some(
                    zpad_lsp::RenameTarget::Range { range: span, .. },
                )))) => Ok(Some(RenameLocation {
                    range: range(span),
                    text: SharedString::from(name),
                })),
                Ok(Response::Interactive(InteractiveResponse::PrepareRename(Some(
                    zpad_lsp::RenameTarget::Default,
                )))) => Ok(None),
                Ok(Response::Interactive(InteractiveResponse::PrepareRename(None))) => Err(
                    anyhow::anyhow!("The language server cannot rename this symbol"),
                ),
                Ok(_) => Ok(None),
                Err(err) => Err(anyhow::anyhow!("Language server rename failed: {err:?}")),
            },
        ))
    }

    fn provide_rename_edits(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        new_name: &str,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<GpuiWorkspaceEdit>>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::Rename {
                position: lsp_position(position),
                name: new_name.to_string(),
            }),
            WORKSPACE_REQUEST_TIMEOUT,
        ) else {
            return error("Language server does not support rename");
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |handle, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::Rename(Some(edit)))) => {
                Ok(Some(convert_workspace_edit(&handle, edit)?))
            }
            Ok(Response::Interactive(InteractiveResponse::Rename(None))) => Ok(None),
            Ok(_) => Ok(None),
            Err(err) => Err(anyhow::anyhow!("Language server rename failed: {err:?}")),
        })
    }
}

struct LspFormattingProvider {
    handle: LspHandle,
}

impl DocumentFormattingProvider for LspFormattingProvider {
    fn provide_document_formatting_edits(
        &self,
        context: &ProviderContext,
        options: FormattingOptions,
        cx: &mut App,
    ) -> Task<anyhow::Result<FormattingEdits>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::Format(zpad_lsp::Formatting {
                range: None,
                tab_size: options.tab_size as usize,
                insert_spaces: options.insert_spaces,
            })),
            WORKSPACE_REQUEST_TIMEOUT,
        ) else {
            return error("Language server does not support formatting");
        };
        let handle = self.handle.clone();
        let context = context.clone();
        spawn_lsp(cx, rx, handle, move |_, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::Format(edits))) => {
                Ok(FormattingEdits::from(convert_text_edits(&context, edits)))
            }
            Ok(_) => Ok(FormattingEdits::default()),
            Err(err) => Err(anyhow::anyhow!(
                "Language server formatting failed: {err:?}"
            )),
        })
    }

    fn display_name(&self) -> Option<SharedString> {
        Some("Language Server".into())
    }
}

struct LspRangeFormattingProvider {
    handle: LspHandle,
}

impl DocumentRangeFormattingProvider for LspRangeFormattingProvider {
    fn provide_document_range_formatting_edits(
        &self,
        context: &ProviderContext,
        range: StdRange<PointUtf16>,
        options: FormattingOptions,
        cx: &mut App,
    ) -> Task<anyhow::Result<FormattingEdits>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::Format(zpad_lsp::Formatting {
                range: Some(lsp_range(range)),
                tab_size: options.tab_size as usize,
                insert_spaces: options.insert_spaces,
            })),
            WORKSPACE_REQUEST_TIMEOUT,
        ) else {
            return error("Language server does not support range formatting");
        };
        let handle = self.handle.clone();
        let context = context.clone();
        spawn_lsp(cx, rx, handle, move |_, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::Format(edits))) => {
                Ok(FormattingEdits::from(convert_text_edits(&context, edits)))
            }
            Ok(_) => Ok(FormattingEdits::default()),
            Err(err) => Err(anyhow::anyhow!(
                "Language server formatting failed: {err:?}"
            )),
        })
    }

    fn display_name(&self) -> Option<SharedString> {
        Some("Language Server".into())
    }
}

struct LspInlayHintsProvider {
    handle: LspHandle,
}

impl InlayHintsProvider for LspInlayHintsProvider {
    fn provide_inlay_hints(
        &self,
        context: &ProviderContext,
        range: StdRange<PointUtf16>,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<GpuiInlayHint>>> {
        if !self.handle.inlay_hints_enabled() {
            return ready(Vec::new());
        }
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::InlayHints(lsp_range(range))),
            REQUEST_TIMEOUT,
        ) else {
            return ready(Vec::new());
        };
        let handle = self.handle.clone();
        let context = context.clone();
        spawn_lsp(cx, rx, handle, move |_, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::InlayHints(hints))) => {
                let rope = context.snapshot.rope();
                Ok(hints
                    .into_iter()
                    .map(|hint| {
                        let parts: Vec<InlayHintLabelPart> = hint
                            .label
                            .into_iter()
                            .map(|part| InlayHintLabelPart {
                                label: SharedString::from(part.value),
                                tooltip: part.tooltip.map(|markup| match markup.kind {
                                    zpad_lsp::MarkupKind::PlainText => {
                                        Documentation::PlainText(SharedString::from(markup.value))
                                    }
                                    _ => Documentation::Markdown(super::markup(markup)),
                                }),
                                location: part.location.map(convert_location),
                                command: None,
                            })
                            .collect();
                        let label = if parts.len() == 1
                            && parts[0].tooltip.is_none()
                            && parts[0].location.is_none()
                        {
                            InlayHintLabel::Text(parts[0].label.clone())
                        } else {
                            InlayHintLabel::Parts(parts)
                        };
                        GpuiInlayHint {
                            position: point(hint.position),
                            label,
                            kind: hint.kind.map(|kind| match kind {
                                zpad_lsp::InlayKind::Type => InlayHintKind::Type,
                                zpad_lsp::InlayKind::Parameter => InlayHintKind::Parameter,
                            }),
                            tooltip: hint.tooltip.map(|markup| match markup.kind {
                                zpad_lsp::MarkupKind::PlainText => {
                                    Documentation::PlainText(SharedString::from(markup.value))
                                }
                                _ => Documentation::Markdown(super::markup(markup)),
                            }),
                            text_edits: hint
                                .text_edits
                                .into_iter()
                                .map(|edit| {
                                    (
                                        rope.clip_range_utf16(super::range(edit.range)),
                                        edit.new_text,
                                    )
                                })
                                .collect(),
                            padding_left: hint.padding_left,
                            padding_right: hint.padding_right,
                        }
                    })
                    .collect())
            }
            Ok(_) => Ok(Vec::new()),
            Err(err) => Err(anyhow::anyhow!(
                "Language server inlay hints failed: {err:?}"
            )),
        })
    }

    fn display_name(&self) -> Option<SharedString> {
        Some("Language Server".into())
    }
}

const CANONICAL_SEMANTIC_TYPES: &[&str] = &[
    "namespace",
    "type",
    "class",
    "enum",
    "interface",
    "struct",
    "typeParameter",
    "parameter",
    "variable",
    "property",
    "enumMember",
    "event",
    "function",
    "method",
    "macro",
    "keyword",
    "modifier",
    "comment",
    "string",
    "number",
    "regexp",
    "operator",
    "decorator",
    "typeAlias",
    "typedef",
    "union",
    "concept",
    "builtinType",
];
const CANONICAL_SEMANTIC_MODIFIERS: &[&str] = &[
    "declaration",
    "definition",
    "readonly",
    "static",
    "deprecated",
    "abstract",
    "async",
    "modification",
    "documentation",
    "defaultLibrary",
];

fn canonical_semantic_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: CANONICAL_SEMANTIC_TYPES
            .iter()
            .map(|name| SharedString::from(*name))
            .collect(),
        token_modifiers: CANONICAL_SEMANTIC_MODIFIERS
            .iter()
            .map(|name| SharedString::from(*name))
            .collect(),
    }
}

fn semantic_mapping(server_types: &[String], server_modifiers: &[String]) -> (Vec<u32>, Vec<u32>) {
    let types = server_types
        .iter()
        .map(|name| {
            CANONICAL_SEMANTIC_TYPES
                .iter()
                .position(|canonical| canonical.eq_ignore_ascii_case(name))
                .unwrap_or(0) as u32
        })
        .collect();
    let modifiers = server_modifiers
        .iter()
        .enumerate()
        .map(|(bit, name)| {
            CANONICAL_SEMANTIC_MODIFIERS
                .iter()
                .position(|canonical| canonical.eq_ignore_ascii_case(name))
                .map(|index| (bit, index as u32))
        })
        .flatten()
        .map(|(bit, target)| (bit as u32, target))
        .collect::<Vec<_>>()
        .into_iter()
        .fold(Vec::new(), |mut map, (bit, target)| {
            map.push((bit, target));
            map
        });
    (
        types,
        modifiers
            .into_iter()
            .map(|(bit, target)| bit | (target << 16))
            .collect(),
    )
}

fn remap_semantic_data(data: Vec<u32>, types: &[u32], modifiers: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(data.len());
    let modifier_map: Vec<(u32, u32)> = modifiers
        .iter()
        .map(|encoded| (*encoded & 0xFFFF, *encoded >> 16))
        .collect();
    for chunk in data.chunks_exact(5) {
        let mut token = [chunk[0], chunk[1], chunk[2], 0u32, 0u32];
        token[3] = types.get(chunk[3] as usize).copied().unwrap_or(0);
        let mut bits = 0u32;
        for (server_bit, canonical_bit) in &modifier_map {
            if chunk[4] & (1u32 << *server_bit) != 0 {
                bits |= 1u32 << *canonical_bit;
            }
        }
        token[4] = bits;
        out.extend_from_slice(&token);
    }
    out
}

fn convert_semantic_result(
    handle: &LspHandle,
    server_id: u64,
    tokens: WincSemanticTokens,
) -> SemanticTokensResult {
    let Some((types, server_mods)) = handle.server_semantic_legend(server_id) else {
        return match tokens {
            WincSemanticTokens::Full { id, data } => {
                SemanticTokensResult::Tokens(GpuiSemanticTokens {
                    result_id: id.map(SharedString::from),
                    data,
                })
            }
            WincSemanticTokens::Delta { id, edits } => {
                SemanticTokensResult::Edits(SemanticTokensEdits {
                    result_id: id.map(SharedString::from),
                    edits: edits
                        .into_iter()
                        .map(|edit| SemanticTokensEdit {
                            start: edit.start,
                            delete_count: edit.delete,
                            data: edit.data,
                        })
                        .collect(),
                })
            }
        };
    };
    let (type_map, modifier_map) = semantic_mapping(&types, &server_mods);
    match tokens {
        WincSemanticTokens::Full { id, data } => SemanticTokensResult::Tokens(GpuiSemanticTokens {
            result_id: id.map(SharedString::from),
            data: remap_semantic_data(data, &type_map, &modifier_map),
        }),
        WincSemanticTokens::Delta { id, edits } => {
            SemanticTokensResult::Edits(SemanticTokensEdits {
                result_id: id.map(SharedString::from),
                edits: edits
                    .into_iter()
                    .map(|edit| SemanticTokensEdit {
                        start: edit.start,
                        delete_count: edit.delete,
                        data: remap_semantic_data(edit.data, &type_map, &modifier_map),
                    })
                    .collect(),
            })
        }
    }
}

struct LspSemanticTokensProvider {
    handle: LspHandle,
}

impl DocumentSemanticTokensProvider for LspSemanticTokensProvider {
    fn legend(&self) -> SemanticTokensLegend {
        canonical_semantic_legend()
    }

    fn provide_document_semantic_tokens(
        &self,
        context: &ProviderContext,
        last_result_id: Option<SharedString>,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<SemanticTokensResult>>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::SemanticFull(
                last_result_id.map(|id| id.to_string()),
            )),
            REQUEST_TIMEOUT,
        ) else {
            return ready(None);
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |handle, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::SemanticFull(tokens))) => Ok(Some(
                convert_semantic_result(&handle, response.server_id, tokens),
            )),
            Ok(_) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "Language server semantic tokens failed: {err:?}"
            )),
        })
    }
}

struct LspRangeSemanticTokensProvider {
    handle: LspHandle,
}

impl DocumentRangeSemanticTokensProvider for LspRangeSemanticTokensProvider {
    fn legend(&self) -> SemanticTokensLegend {
        canonical_semantic_legend()
    }

    fn provide_document_range_semantic_tokens(
        &self,
        context: &ProviderContext,
        range: StdRange<PointUtf16>,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<GpuiSemanticTokens>>> {
        let Some(rx) = self.handle.request(
            resource_of(context),
            Request::Interactive(InteractiveRequest::SemanticRange(lsp_range(range))),
            REQUEST_TIMEOUT,
        ) else {
            return ready(None);
        };
        let handle = self.handle.clone();
        spawn_lsp(cx, rx, handle, |handle, response| match response.result {
            Ok(Response::Interactive(InteractiveResponse::SemanticRange(tokens))) => {
                let data = match convert_semantic_result(&handle, response.server_id, tokens) {
                    SemanticTokensResult::Tokens(tokens) => tokens,
                    SemanticTokensResult::Edits(edits) => GpuiSemanticTokens {
                        result_id: edits.result_id,
                        data: Vec::new(),
                    },
                };
                Ok(Some(data))
            }
            Ok(_) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "Language server semantic tokens failed: {err:?}"
            )),
        })
    }
}

pub fn register_providers(cx: &mut App, handle: LspHandle) {
    let _ = gpui_monaco::providers::register_completion_provider(
        cx,
        LanguageSelector::All,
        LspCompletionProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_hover_provider(
        cx,
        LanguageSelector::All,
        LspHoverProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_definition_provider(
        cx,
        LanguageSelector::All,
        LspDefinitionProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_declaration_provider(
        cx,
        LanguageSelector::All,
        LspDeclarationProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_type_definition_provider(
        cx,
        LanguageSelector::All,
        LspTypeDefinitionProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_implementation_provider(
        cx,
        LanguageSelector::All,
        LspImplementationProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_reference_provider(
        cx,
        LanguageSelector::All,
        LspReferenceProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_document_highlight_provider(
        cx,
        LanguageSelector::All,
        LspDocumentHighlightProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_signature_help_provider(
        cx,
        LanguageSelector::All,
        LspSignatureHelpProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_document_symbol_provider(
        cx,
        LanguageSelector::All,
        LspDocumentSymbolProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_code_action_provider(
        cx,
        LanguageSelector::All,
        LspCodeActionProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_rename_provider(
        cx,
        LanguageSelector::All,
        LspRenameProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_document_formatting_provider(
        cx,
        LanguageSelector::All,
        LspFormattingProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_document_range_formatting_provider(
        cx,
        LanguageSelector::All,
        LspRangeFormattingProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_inlay_hints_provider(
        cx,
        LanguageSelector::All,
        LspInlayHintsProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_document_semantic_tokens_provider(
        cx,
        LanguageSelector::All,
        LspSemanticTokensProvider {
            handle: handle.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_document_range_semantic_tokens_provider(
        cx,
        LanguageSelector::All,
        LspRangeSemanticTokensProvider { handle },
    );
}
