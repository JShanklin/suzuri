//! Completions and hover in code cells, answered by the notebook's kernel.
//!
//! A cell is not a file, so no language server knows it. The kernel does: it has run the
//! cells above and holds their variables, and most kernels answer `complete_request` and
//! `inspect_request` (evcxr with an embedded rust-analyzer, ipykernel with jedi).

use super::*;
use crate::outputs::html::html_to_markdown;
use collections::HashSet;
use editor::{
    CompletionContext, CompletionProvider, Editor, GotoDefinitionKind, RenameTarget,
    SemanticsProvider,
};
use futures::{channel::oneshot, lock::Mutex};
use gpui::WeakEntity;
use jupyter_protocol::{CompleteReply, CompleteRequest, InspectReply, InspectRequest, MediaType};
use language::{
    Anchor, Buffer, BufferId, BufferRow, BufferSnapshot, CharKind, CharScopeContext, CodeLabel,
    LanguageServerId, ToOffset as _,
};
use project::{
    Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource, DocumentHighlight,
    Hover, HoverBlock, HoverBlockKind, InlayHint, InvalidationStrategy, LocationLink,
    ProjectTransaction,
    lsp_store::{BufferSemanticTokens, CacheInlayHints},
};
use std::{ops::Range, time::Duration};

/// How long to wait for an answer before asking anything else. evcxr's first one takes
/// seconds, because rust-analyzer has to load the standard library.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// The questions the kernel has been asked and not answered.
#[derive(Default)]
pub(super) struct KernelQueries {
    replies: HashMap<String, oneshot::Sender<JupyterMessageContent>>,
    /// Held while a question is unanswered. A kernel answers in order and cannot be told
    /// to skip a question, so asking at every keystroke would put a backlog between the
    /// user and the next cell they run.
    turn: Arc<Mutex<()>>,
}

impl KernelQueries {
    /// Gives up on the answers of a kernel that is being replaced.
    pub(super) fn clear(&mut self) {
        self.replies.clear();
    }
}

impl NotebookEditor {
    pub(super) fn provide_kernel_intelligence(
        &self,
        editor: &Entity<Editor>,
        cx: &mut Context<Self>,
    ) {
        let provider = Rc::new(KernelIntelligence(cx.weak_entity()));
        editor.update(cx, |editor, _| {
            editor.set_completion_provider(Some(provider.clone()));
            editor.set_semantics_provider(Some(provider));
        });
    }

    /// Takes the messages that answer or accompany a completion or hover request. Their
    /// status messages are dropped, or the kernel would look busy at every keystroke.
    pub(super) fn route_kernel_query(&mut self, message: &JupyterMessage) -> bool {
        let Some(parent) = &message.parent_header else {
            return false;
        };
        if !matches!(
            parent.msg_type.as_str(),
            "complete_request" | "inspect_request"
        ) {
            return false;
        }
        if matches!(
            message.content,
            JupyterMessageContent::CompleteReply(_) | JupyterMessageContent::InspectReply(_)
        ) && let Some(reply) = self.kernel_queries.replies.remove(&parent.msg_id)
        {
            // The receiver is gone if the question timed out.
            reply.send(message.content.clone()).ok();
        }
        true
    }

    fn is_running_a_cell(&self, cx: &App) -> bool {
        self.cell_map
            .values()
            .any(|cell| matches!(cell, Cell::Code(cell) if cell.read(cx).is_executing()))
    }

    /// Sends a question, unless the kernel could not answer until a cell is done.
    fn send_kernel_query(
        &mut self,
        message: JupyterMessage,
        cx: &App,
    ) -> Option<oneshot::Receiver<JupyterMessageContent>> {
        if self.is_running_a_cell(cx) {
            return None;
        }
        let Kernel::RunningKernel(kernel) = &self.kernel else {
            return None;
        };
        let message_id = message.header.msg_id.clone();
        kernel.request_tx().try_send(message).log_err()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.kernel_queries.replies.insert(message_id, reply_tx);
        Some(reply_rx)
    }

    /// Asks the kernel once it has answered the previous question. Dropping the task
    /// before that withdraws the question.
    fn query_kernel(
        &self,
        message: JupyterMessage,
        cx: &mut Context<Self>,
    ) -> Task<Option<JupyterMessageContent>> {
        let turn = self.kernel_queries.turn.clone();
        cx.spawn(async move |this, cx| {
            let turn = turn.lock_owned().await;
            let message_id = message.header.msg_id.clone();
            let reply = this
                .update(cx, |this, cx| this.send_kernel_query(message, cx))
                .ok()??;
            let (answer_tx, answer_rx) = oneshot::channel();
            // Detached, so that the turn lasts until the kernel is free even if nobody
            // wants the answer any more.
            cx.spawn(async move |cx| {
                let timeout = cx.background_executor().timer(REPLY_TIMEOUT);
                futures::select_biased! {
                    reply = reply.fuse() => {
                        if let Ok(reply) = reply {
                            answer_tx.send(reply).ok();
                        }
                    }
                    _ = timeout.fuse() => {
                        log::warn!("the kernel did not answer a completion or hover request");
                        this.update(cx, |this, _| {
                            this.kernel_queries.replies.remove(&message_id);
                        })
                        .ok();
                    }
                }
                drop(turn);
            })
            .detach();
            answer_rx.await.ok()
        })
    }
}

struct KernelIntelligence(WeakEntity<NotebookEditor>);

impl KernelIntelligence {
    fn query(&self, message: JupyterMessage, cx: &mut App) -> Task<Option<JupyterMessageContent>> {
        let notebook = self.0.clone();
        // Editors ask while they are being updated, possibly by the notebook itself.
        cx.spawn(async move |cx| {
            notebook
                .update(cx, |notebook, cx| notebook.query_kernel(message, cx))
                .ok()?
                .await
        })
    }
}

impl CompletionProvider for KernelIntelligence {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: Anchor,
        _trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let snapshot = buffer.read(cx).snapshot();
        let code = snapshot.text();
        let offset = buffer_position.to_offset(&snapshot);
        let request = CompleteRequest {
            cursor_pos: code[..offset].chars().count(),
            code,
        };
        let reply = self.query(request.into(), cx);
        cx.background_spawn(async move {
            Ok(match reply.await {
                Some(JupyterMessageContent::CompleteReply(reply)) => {
                    completions_from_reply(&reply, offset, &snapshot)
                        .into_iter()
                        .collect()
                }
                _ => Vec::new(),
            })
        })
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        text: &str,
        trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        let mut characters = text.chars();
        let (Some(character), None) = (characters.next(), characters.next()) else {
            return false;
        };
        let snapshot = buffer.read(cx).snapshot();
        match character {
            '.' => true,
            // A path separator. A single colon ends a line of Python.
            ':' => {
                let offset = position.to_offset(&snapshot);
                snapshot.reversed_chars_at(offset).take(2).eq([':', ':'])
            }
            _ => {
                trigger_in_words
                    && snapshot
                        .char_classifier_at(position)
                        .scope_context(Some(CharScopeContext::Completion))
                        .is_word(character)
            }
        }
    }
}

/// The byte offset of the character at `index`, or the end of the text.
fn byte_offset(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(offset, _)| offset)
}

fn completions_from_reply(
    reply: &CompleteReply,
    cursor: usize,
    snapshot: &BufferSnapshot,
) -> Option<CompletionResponse> {
    if reply.matches.is_empty() {
        return None;
    }
    let code = snapshot.text();
    let start = byte_offset(&code, reply.cursor_start).min(cursor);
    let end = byte_offset(&code, reply.cursor_end).max(cursor);
    let replace_range = snapshot.anchor_before(start)..snapshot.anchor_after(end);

    // Not part of the protocol, but both ipykernel and evcxr say what each match is.
    let kinds = reply
        .metadata
        .get("_jupyter_types_experimental")
        .and_then(|types| types.as_array())
        .filter(|types| types.len() == reply.matches.len());
    let completions = reply
        .matches
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let field = |name| kinds.and_then(|kinds| kinds.get(index)?.get(name)?.as_str());
            // evcxr writes the parameters' names between the parentheses, which would not
            // compile if they were inserted. It marks these matches with an ellipsis.
            let name = match text.split_once('(') {
                Some((name, _)) if field("text").is_some_and(|text| text.ends_with("(…)")) => {
                    name
                }
                _ => text,
            };
            let label = match field("type").filter(|kind| !kind.is_empty() && *kind != "<unknown>")
            {
                Some(kind) => CodeLabel::new(format!("{text} {kind}"), 0..name.len(), Vec::new()),
                None => CodeLabel::new(text.clone(), 0..name.len(), Vec::new()),
            };
            Completion {
                replace_range: replace_range.clone(),
                new_text: name.to_string(),
                label,
                documentation: None,
                source: CompletionSource::Custom,
                icon_path: None,
                icon_color: None,
                match_start: Some(replace_range.start),
                snippet_deduplication_key: None,
                insert_text_mode: None,
                confirm: None,
                group: None,
            }
        })
        .collect();
    Some(CompletionResponse {
        completions,
        display_options: CompletionDisplayOptions::default(),
        is_incomplete: false,
    })
}

/// Where to ask about the symbol at `position`, and the symbol's range.
///
/// Kernels look at what is before the cursor, so the whole word has to be. evcxr also
/// recognizes a method only by the parenthesis after it, which ipykernel accepts.
fn hover_target(snapshot: &BufferSnapshot, position: Anchor) -> Option<(usize, Range<Anchor>)> {
    let (word, kind) = snapshot.surrounding_word(position, None);
    if kind != Some(CharKind::Word) {
        return None;
    }
    let cursor = match snapshot.chars_at(word.end).next() {
        Some('(') => word.end + 1,
        _ => word.end,
    };
    Some((
        cursor,
        snapshot.anchor_before(word.start)..snapshot.anchor_after(word.end),
    ))
}

fn hover_from_reply(
    reply: &InspectReply,
    range: Range<Anchor>,
    language: Option<Arc<Language>>,
) -> Option<Hover> {
    if !reply.found {
        return None;
    }
    let content = &reply.data.content;
    let markdown = content
        .iter()
        .find_map(|media| match media {
            MediaType::Markdown(text) => Some(text.clone()),
            _ => None,
        })
        // evcxr sends its documentation as HTML, and as text without any formatting.
        .or_else(|| {
            content.iter().find_map(|media| match media {
                MediaType::Html(html) => html_to_markdown(html).log_err(),
                _ => None,
            })
        });
    let block = match markdown {
        Some(text) => HoverBlock {
            text,
            kind: HoverBlockKind::Markdown,
        },
        None => HoverBlock {
            text: content.iter().find_map(|media| match media {
                MediaType::Plain(text) => Some(terminal::strip_ansi_text(text.as_bytes())),
                _ => None,
            })?,
            kind: HoverBlockKind::PlainText,
        },
    };
    Some(Hover {
        contents: vec![block],
        range: Some(range),
        language,
    })
}

/// Only hover: the kernel protocol has no request for the rest.
impl SemanticsProvider for KernelIntelligence {
    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<Hover>>>> {
        let snapshot = buffer.read(cx).snapshot();
        let (cursor, range) = hover_target(&snapshot, position)?;
        let language = snapshot.language().cloned();
        let code = snapshot.text();
        let request = InspectRequest {
            cursor_pos: code[..cursor].chars().count(),
            code,
            detail_level: Some(0),
        };
        let reply = self.query(request.into(), cx);
        Some(cx.background_spawn(async move {
            match reply.await? {
                JupyterMessageContent::InspectReply(reply) => {
                    Some(vec![hover_from_reply(&reply, range, language)?])
                }
                _ => None,
            }
        }))
    }

    fn inline_values(
        &self,
        _: Entity<Buffer>,
        _: Range<Anchor>,
        _: &mut App,
    ) -> Option<Task<Result<Vec<InlayHint>>>> {
        None
    }

    fn applicable_inlay_chunks(
        &self,
        _: &Entity<Buffer>,
        _: &[Range<Anchor>],
        _: &mut App,
    ) -> Vec<Range<BufferRow>> {
        Vec::new()
    }

    fn invalidate_inlay_hints(&self, _: &HashSet<BufferId>, _: &mut App) {}

    fn inlay_hints(
        &self,
        _: InvalidationStrategy,
        _: Entity<Buffer>,
        _: Vec<Range<Anchor>>,
        _: Option<(clock::Global, HashSet<Range<BufferRow>>)>,
        _: &mut App,
    ) -> Option<HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>>> {
        None
    }

    fn semantic_tokens(
        &self,
        _: Entity<Buffer>,
        _: &mut App,
    ) -> Option<Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>> {
        None
    }

    fn supports_inlay_hints(&self, _: &Entity<Buffer>, _: &mut App) -> bool {
        false
    }

    fn supports_semantic_tokens(&self, _: &Entity<Buffer>, _: &mut App) -> bool {
        false
    }

    fn document_highlights(
        &self,
        _: &Entity<Buffer>,
        _: Anchor,
        _: &mut App,
    ) -> Option<Task<Result<Vec<DocumentHighlight>>>> {
        None
    }

    fn definitions(
        &self,
        _: &Entity<Buffer>,
        _: Anchor,
        _: GotoDefinitionKind,
        _: &mut App,
    ) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
        None
    }

    fn range_for_rename(
        &self,
        _: &Entity<Buffer>,
        _: Anchor,
        _: &mut App,
    ) -> Task<Result<Option<RenameTarget>>> {
        Task::ready(Ok(None))
    }

    fn perform_rename(
        &self,
        _: &Entity<Buffer>,
        _: Anchor,
        _: String,
        _: Option<LanguageServerId>,
        _: &mut App,
    ) -> Option<Task<Result<ProjectTransaction>>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::autosave::tests::open_in_workspace;
    use super::super::disk_sync::tests::{cell_editor, edit_cell, notebook_json, sources};
    use super::*;
    use futures::channel::mpsc;
    use gpui::{TestAppContext, VisualTestContext};
    use jupyter_protocol::{ExecuteInput, ExecutionState, KernelInfoReply, ReplyStatus, Status};
    use serde_json::json;

    #[derive(Debug)]
    struct AskedKernel {
        request_tx: mpsc::Sender<JupyterMessage>,
        working_directory: PathBuf,
        execution_state: ExecutionState,
    }

    impl crate::kernels::RunningKernel for AskedKernel {
        fn request_tx(&self) -> mpsc::Sender<JupyterMessage> {
            self.request_tx.clone()
        }

        fn stdin_tx(&self) -> mpsc::Sender<JupyterMessage> {
            mpsc::channel(1).0
        }

        fn working_directory(&self) -> &PathBuf {
            &self.working_directory
        }

        fn execution_state(&self) -> &ExecutionState {
            &self.execution_state
        }

        fn set_execution_state(&mut self, state: ExecutionState) {
            self.execution_state = state;
        }

        fn kernel_info(&self) -> Option<&KernelInfoReply> {
            None
        }

        fn set_kernel_info(&mut self, _: KernelInfoReply) {}

        fn force_shutdown(&mut self, _: &mut Window, _: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn kill(&mut self) {}
    }

    type Requests = mpsc::Receiver<JupyterMessage>;

    async fn open_with_kernel<'a>(
        sources: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (Entity<NotebookEditor>, Requests, &'a mut VisualTestContext) {
        let (_, _, notebook, cx) = open_in_workspace(notebook_json(sources, true), cx).await;
        let (request_tx, requests) = mpsc::channel(100);
        notebook.update(cx, |notebook, _| {
            notebook.kernel = Kernel::RunningKernel(Box::new(AskedKernel {
                request_tx,
                working_directory: PathBuf::from("/"),
                execution_state: ExecutionState::Idle,
            }));
        });
        (notebook, requests, cx)
    }

    fn type_text(
        notebook: &Entity<NotebookEditor>,
        index: usize,
        text: &str,
        cx: &mut VisualTestContext,
    ) {
        cell_editor(notebook, index, cx).update_in(cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            // Moving the cursor closes the completion menu.
            if !editor.has_visible_completions_menu() {
                editor.move_to_end(&Default::default(), window, cx);
            }
            for character in text.chars() {
                editor.handle_input(&character.to_string(), window, cx);
            }
        });
        cx.run_until_parked();
    }

    fn completion_request(requests: &mut Requests) -> Option<(JupyterMessage, String, usize)> {
        let message = requests.try_recv().ok()?;
        let JupyterMessageContent::CompleteRequest(request) = &message.content else {
            panic!("expected a completion request, got {message:?}");
        };
        let (code, cursor) = (request.code.clone(), request.cursor_pos);
        Some((message, code, cursor))
    }

    fn answer(
        notebook: &Entity<NotebookEditor>,
        request: &JupyterMessage,
        reply: impl Into<JupyterMessage>,
        cx: &mut VisualTestContext,
    ) {
        let reply = reply.into().with_parent(request);
        notebook.update_in(cx, |notebook, window, cx| {
            notebook.route(&reply, window, cx)
        });
        cx.run_until_parked();
    }

    fn matches(matches: &[&str], start: usize, end: usize) -> CompleteReply {
        CompleteReply {
            matches: matches.iter().map(|text| text.to_string()).collect(),
            cursor_start: start,
            cursor_end: end,
            ..Default::default()
        }
    }

    fn shown(
        notebook: &Entity<NotebookEditor>,
        index: usize,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        cell_editor(notebook, index, cx).read_with(cx, |editor, _| {
            editor
                .current_completions()
                .unwrap_or_default()
                .iter()
                .map(|completion| completion.label.text.clone())
                .collect()
        })
    }

    #[gpui::test]
    async fn test_typing_completes_from_the_kernel(cx: &mut TestAppContext) {
        // The text before the cursor has characters of two and four bytes.
        let (notebook, mut requests, cx) = open_with_kernel(&["let é = \"🦀\"; numbers"], cx).await;
        type_text(&notebook, 0, ".", cx);
        let (request, code, cursor) = completion_request(&mut requests).unwrap();
        assert_eq!(code, "let é = \"🦀\"; numbers.");
        assert_eq!(cursor, code.chars().count());

        let mut reply = matches(&["push(value)", "pop"], cursor, cursor);
        reply.metadata.insert(
            "_jupyter_types_experimental".into(),
            json!([{ "type": "function", "text": "push(…)" }, { "type": "<unknown>" }]),
        );
        answer(&notebook, &request, reply, cx);
        let mut labels = shown(&notebook, 0, cx);
        labels.sort();
        assert_eq!(labels, ["pop", "push(value) function"]);

        type_text(&notebook, 0, "pu", cx);
        cell_editor(&notebook, 0, cx)
            .update_in(cx, |editor, window, cx| {
                editor.confirm_completion(&Default::default(), window, cx)
            })
            .unwrap()
            .await
            .unwrap();
        assert_eq!(sources(&notebook, cx), ["let é = \"🦀\"; numbers.push"]);
    }

    #[gpui::test]
    async fn test_cells_added_later_complete_too(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_kernel(&["one"], cx).await;
        notebook.update_in(cx, |notebook, window, cx| {
            notebook.add_code_block(window, cx)
        });
        cx.run_until_parked();
        type_text(&notebook, 1, "x", cx);
        assert_eq!(completion_request(&mut requests).unwrap().1, "x");
    }

    #[gpui::test]
    async fn test_a_colon_completes_only_a_path(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_kernel(&["Vec"], cx).await;
        type_text(&notebook, 0, ":", cx);
        assert!(completion_request(&mut requests).is_none());
        type_text(&notebook, 0, ":", cx);
        assert_eq!(completion_request(&mut requests).unwrap().1, "Vec::");
    }

    #[gpui::test]
    async fn test_one_question_at_a_time(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_kernel(&[""], cx).await;
        for character in ["a", "b", "c"] {
            type_text(&notebook, 0, character, cx);
        }
        let (first, code, _) = completion_request(&mut requests).unwrap();
        assert_eq!(code, "a");
        assert!(completion_request(&mut requests).is_none());

        // What was typed meanwhile is asked about once, not once per key.
        answer(&notebook, &first, matches(&[], 0, 0), cx);
        let (_, code, _) = completion_request(&mut requests).unwrap();
        assert_eq!(code, "abc");
        assert!(completion_request(&mut requests).is_none());

        // A kernel that never answers does not end completions for good.
        type_text(&notebook, 0, "d", cx);
        assert!(completion_request(&mut requests).is_none());
        cx.executor().advance_clock(REPLY_TIMEOUT);
        cx.run_until_parked();
        assert_eq!(completion_request(&mut requests).unwrap().1, "abcd");

        // Nor does one that is replaced.
        type_text(&notebook, 0, "e", cx);
        assert!(completion_request(&mut requests).is_none());
        notebook.update(cx, |notebook, cx| notebook.stop_running_cells(cx));
        cx.run_until_parked();
        assert_eq!(completion_request(&mut requests).unwrap().1, "abcde");
    }

    #[gpui::test]
    async fn test_a_busy_kernel_is_not_asked(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_kernel(&["one", ""], cx).await;
        let Cell::Code(running) = notebook.read_with(cx, |notebook, _| {
            notebook.cell_map[&notebook.cell_order[0]].clone()
        }) else {
            panic!("expected a code cell");
        };
        running.update(cx, |cell, _| cell.start_execution());
        type_text(&notebook, 1, "x", cx);
        assert!(completion_request(&mut requests).is_none());
        running.update(cx, |cell, _| cell.finish_execution());
        type_text(&notebook, 1, "y", cx);
        assert_eq!(completion_request(&mut requests).unwrap().1, "xy");
    }

    #[gpui::test]
    async fn test_questions_do_not_make_the_kernel_look_busy(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_kernel(&[""], cx).await;
        type_text(&notebook, 0, "x", cx);
        let (request, ..) = completion_request(&mut requests).unwrap();
        answer(&notebook, &request, Status::busy(), cx);
        notebook.read_with(cx, |notebook, _| {
            assert!(matches!(notebook.kernel.status(), KernelStatus::Idle));
        });
    }

    #[gpui::test]
    async fn test_hover_asks_about_the_whole_word(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_kernel(&["é.push(4)"], cx).await;
        let editor = cell_editor(&notebook, 0, cx);
        let hover_at = |offset: usize, cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let buffer = editor.buffer().read(cx).as_singleton().unwrap();
                let position = buffer.read(cx).anchor_before(offset);
                editor
                    .semantics_provider()
                    .unwrap()
                    .hover(&buffer, position, cx)
            })
        };
        assert!(hover_at("é.push(4)".len(), cx).is_none());

        let hover = hover_at("é.p".len(), cx).unwrap();
        cx.run_until_parked();
        let request = requests.try_recv().unwrap();
        let JupyterMessageContent::InspectRequest(inspect) = &request.content else {
            panic!("expected an inspect request");
        };
        assert_eq!(inspect.cursor_pos, "é.push(".chars().count());
        let reply = InspectReply {
            found: true,
            data: MediaType::Plain("\u{1b}[31mSignature:\u{1b}[39m push(object)".into()).into(),
            status: ReplyStatus::Ok,
            ..Default::default()
        };
        answer(&notebook, &request, reply, cx);
        let hover = hover.await.unwrap();
        assert_eq!(hover[0].contents[0].text, "Signature: push(object)");

        let hover = hover_at(0, cx).unwrap();
        cx.run_until_parked();
        let request = requests.try_recv().unwrap();
        let reply = InspectReply {
            found: true,
            data: jupyter_protocol::Media::new(vec![
                MediaType::Plain("mut é: Vec".into()),
                MediaType::Html(
                    "<pre><code class=\"language-rust\">mut é: Vec&lt;i32&gt;\n</code></pre>"
                        .into(),
                ),
            ]),
            ..Default::default()
        };
        answer(&notebook, &request, reply, cx);
        let hover = hover.await.unwrap();
        assert_eq!(hover[0].contents[0].kind, HoverBlockKind::Markdown);
        assert_eq!(
            hover[0].contents[0].text.trim(),
            "```\nmut é: Vec<i32>\n```"
        );

        let hover = hover_at(0, cx).unwrap();
        cx.run_until_parked();
        let request = requests.try_recv().unwrap();
        answer(&notebook, &request, InspectReply::default(), cx);
        assert!(hover.await.is_none());
    }

    #[gpui::test]
    async fn test_a_build_is_shown_in_the_cell_that_waits_for_it(cx: &mut TestAppContext) {
        let (notebook, _requests, cx) = open_with_kernel(&["one", "two"], cx).await;
        let cells = notebook.read_with(cx, |notebook, _| {
            notebook
                .cell_order
                .iter()
                .filter_map(|id| match &notebook.cell_map[id] {
                    Cell::Code(cell) => Some(cell.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        for cell in &cells {
            cell.update(cx, |cell, _| cell.start_execution());
        }
        let begin = |index: usize, cx: &mut VisualTestContext| {
            let input: JupyterMessage = ExecuteInput {
                code: String::new(),
                execution_count: jupyter_protocol::ExecutionCount::new(1),
            }
            .into();
            cells[index].update_in(cx, |cell, window, cx| {
                cell.handle_message(&input, window, cx)
            });
        };
        let label = |index: usize, cx: &mut VisualTestContext| {
            cells[index].read_with(cx, |cell, _| cell.running_label())
        };
        begin(0, cx);
        notebook.update(cx, |notebook, cx| {
            notebook.kernel_logged("   Compiling serde v1.0.0", cx);
            notebook.kernel_logged("something else", cx);
        });
        assert!(label(0, cx).starts_with("Compiling serde v1.0.0…"));
        assert!(label(1, cx).starts_with("Running…"));

        cells[0].update(cx, |cell, _| {
            cell.finish_execution();
            cell.start_execution();
        });
        assert!(label(0, cx).starts_with("Running…"));
    }

    #[gpui::test]
    async fn test_clearing_one_cell_leaves_the_others(cx: &mut TestAppContext) {
        let (notebook, _requests, cx) = open_with_kernel(&["one", "two"], cx).await;
        let cells = notebook.read_with(cx, |notebook, _| {
            notebook
                .cell_order
                .iter()
                .filter_map(|id| match &notebook.cell_map[id] {
                    Cell::Code(cell) => Some(cell.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        for cell in &cells {
            let printed: JupyterMessage = jupyter_protocol::StreamContent::stdout("text").into();
            cell.update_in(cx, |cell, window, cx| {
                cell.handle_message(&printed, window, cx)
            });
        }
        notebook.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        let button = cx.debug_bounds("clear-output-cell-0").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        // Before the autosave that this leads to.
        assert!(notebook.read_with(cx, |notebook, _| notebook.synced_contents.outputs_changed));
        assert!(!cells[0].read_with(cx, |cell, _| cell.has_outputs()));
        assert!(cells[1].read_with(cx, |cell, _| cell.has_outputs()));
    }
}
