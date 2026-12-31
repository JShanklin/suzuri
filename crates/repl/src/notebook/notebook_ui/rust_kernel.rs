//! What a notebook asks of evcxr besides running cells: the variables there are, what the
//! compiler said about a cell, and how much to optimize.
//!
//! evcxr offers these as commands (`:vars`), which are run like cells. The user did not run
//! them, so their results are not shown, and they are left out of the execution counts.

use super::*;
use jupyter_protocol::{ExecuteInput, ExecutionCount, ExecutionState, MediaType};
use std::{borrow::Cow, time::SystemTime};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Optimization {
    FastCompile,
    FastRun,
}

impl Optimization {
    fn command(self) -> &'static str {
        match self {
            Self::FastCompile => ":opt 0",
            Self::FastRun => ":opt 2",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Variable {
    pub(super) name: SharedString,
    pub(super) kind: SharedString,
}

enum Purpose {
    SetOption,
    ListVariables,
    /// With the code that was run.
    ExplainErrors(CellId, SharedString),
}

struct HiddenRun {
    purpose: Purpose,
    result: String,
}

#[derive(Default)]
pub(super) struct RustKernel {
    /// Kept when they are done. Their last messages come over different channels, in no
    /// particular order.
    hidden_runs: HashMap<String, HiddenRun>,
    /// How many hidden runs the kernel has counted.
    counted: usize,
    /// What the user chose, which outlives the kernel, and what this kernel was told.
    optimization: Option<Optimization>,
    sent_optimization: Option<Optimization>,
    pub(super) variables: Vec<Variable>,
}

impl RustKernel {
    /// evcxr optimizes unless it is told not to.
    pub(super) fn optimization(&self) -> Optimization {
        self.optimization.unwrap_or(Optimization::FastRun)
    }

    pub(super) fn set_optimization(&mut self, optimization: Optimization) {
        self.optimization = Some(optimization);
    }

    /// Forgets the kernel, which is being replaced.
    pub(super) fn kernel_stopped(&mut self) {
        *self = Self {
            optimization: self.optimization,
            ..Self::default()
        };
    }
}

fn read_variables(text: &str) -> Vec<Variable> {
    text.lines()
        .filter_map(|line| {
            let (name, kind) = line.split_once(": ")?;
            Some(Variable {
                name: name.to_string().into(),
                kind: kind.to_string().into(),
            })
        })
        .collect()
}

impl NotebookEditor {
    pub(super) fn has_rust_kernel(&self) -> bool {
        self.kernel_specification
            .as_ref()
            .is_some_and(|kernel| kernel.language().eq_ignore_ascii_case("rust"))
    }

    /// Runs a command. The kernel gets to it once it is done with what it was sent before.
    fn run_hidden(&mut self, command: &str, purpose: Purpose) {
        let Kernel::RunningKernel(kernel) = &self.kernel else {
            return;
        };
        let message: JupyterMessage = ExecuteRequest {
            code: command.to_string(),
            store_history: false,
            ..Default::default()
        }
        .into();
        let id = message.header.msg_id.clone();
        if kernel.request_tx().try_send(message).log_err().is_some() {
            self.rust_kernel.hidden_runs.insert(
                id,
                HiddenRun {
                    purpose,
                    result: String::new(),
                },
            );
        }
    }

    /// Called right before a cell is sent to the kernel.
    pub(super) fn before_cell_is_sent(&mut self) {
        let chosen = self.rust_kernel.optimization;
        if self.has_rust_kernel()
            && matches!(self.kernel, Kernel::RunningKernel(_))
            && chosen != self.rust_kernel.sent_optimization
            && let Some(optimization) = chosen
        {
            self.run_hidden(optimization.command(), Purpose::SetOption);
            self.rust_kernel.sent_optimization = chosen;
        }
    }

    /// Called right after. Asking now rather than when the cell is done gets the answer in
    /// before the next cell, which may already be waiting, changes it.
    pub(super) fn after_cell_was_sent(&mut self, cell_id: &CellId, cx: &App) {
        if !self.has_rust_kernel() {
            return;
        }
        let Some(Cell::Code(cell)) = self.cell_map.get(cell_id) else {
            return;
        };
        let source = cell.read(cx).current_source(cx).into();
        self.run_hidden(
            ":last_error_json",
            Purpose::ExplainErrors(cell_id.clone(), source),
        );
        if self.shows_variables() {
            self.list_variables();
        }
    }

    pub(super) fn list_variables(&mut self) {
        if self.has_rust_kernel() {
            self.run_hidden(":vars", Purpose::ListVariables);
        }
    }

    /// Takes the messages about hidden runs. What a cell prints late, or from a thread, is
    /// reported as printed by whatever is running by then, so that is left for the cell.
    pub(super) fn route_hidden_run<'a>(
        &mut self,
        message: &'a JupyterMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Cow<'a, JupyterMessage>> {
        let parent = message
            .parent_header
            .as_ref()
            .map(|parent| parent.msg_id.clone());
        let Some((id, run)) = parent.and_then(|id| {
            let run = self.rust_kernel.hidden_runs.get_mut(&id)?;
            Some((id, run))
        }) else {
            return Some(self.with_visible_count(message));
        };
        match &message.content {
            JupyterMessageContent::ExecuteInput(_) => self.rust_kernel.counted += 1,
            JupyterMessageContent::ExecuteResult(result) => {
                for media in &result.data.content {
                    if let MediaType::Plain(text) = media {
                        run.result.push_str(text);
                    }
                }
            }
            JupyterMessageContent::ErrorOutput(error) => run.result.push_str(&error.evalue),
            JupyterMessageContent::Status(status)
                if matches!(status.execution_state, ExecutionState::Idle) =>
            {
                let result = std::mem::take(&mut run.result);
                self.finish_hidden_run(&id, &result, cx);
            }
            JupyterMessageContent::StreamContent(_) | JupyterMessageContent::DisplayData(_) => {
                if let Purpose::ExplainErrors(cell_id, _) = &run.purpose
                    && let Some(Cell::Code(cell)) = self.cell_map.get(cell_id)
                {
                    cell.update(cx, |cell, cx| cell.handle_message(message, window, cx));
                    self.outputs_changed(false, cx);
                }
            }
            _ => {}
        }
        None
    }

    fn finish_hidden_run(&mut self, id: &str, result: &str, cx: &mut Context<Self>) {
        let Some(run) = self.rust_kernel.hidden_runs.get(id) else {
            return;
        };
        match &run.purpose {
            Purpose::SetOption => {}
            Purpose::ListVariables => {
                self.rust_kernel.variables = read_variables(result);
                cx.notify();
            }
            Purpose::ExplainErrors(cell_id, source) => {
                if let Some(Cell::Code(cell)) = self.cell_map.get(cell_id) {
                    let source = source.clone();
                    cell.update(cx, |cell, cx| cell.add_error_help(result, source, cx));
                }
            }
        }
    }

    /// The message with the execution count it would have without the hidden runs.
    fn with_visible_count<'a>(&self, message: &'a JupyterMessage) -> Cow<'a, JupyterMessage> {
        let hidden = self.rust_kernel.counted;
        if hidden == 0 {
            return Cow::Borrowed(message);
        }
        let visible = |count: ExecutionCount| ExecutionCount(count.0.saturating_sub(hidden));
        let mut message = Cow::Borrowed(message);
        match &message.content {
            JupyterMessageContent::ExecuteInput(ExecuteInput {
                execution_count, ..
            }) => {
                let count = visible(*execution_count);
                if let JupyterMessageContent::ExecuteInput(input) = &mut message.to_mut().content {
                    input.execution_count = count;
                }
            }
            JupyterMessageContent::ExecuteResult(result) => {
                let count = visible(result.execution_count);
                if let JupyterMessageContent::ExecuteResult(result) = &mut message.to_mut().content
                {
                    result.execution_count = count;
                }
            }
            _ => {}
        }
        message
    }

    /// Finds out when a cell that has just ended was done compiling. evcxr does not say, but
    /// each compilation leaves a library behind.
    pub(super) fn measure_compile_time(
        &self,
        cell: &Entity<super::super::CodeCell>,
        cx: &mut Context<Self>,
    ) {
        let Kernel::RunningKernel(kernel) = &self.kernel else {
            return;
        };
        let (Some(folder), Some(began_at)) = (kernel.build_folder(), cell.read(cx).began_at())
        else {
            return;
        };
        let folder = folder.to_path_buf();
        let ended_at = SystemTime::now();
        let compiled_at =
            cx.background_spawn(async move { last_compilation(&folder, began_at, ended_at) });
        cell.update(cx, |_, cx| {
            cx.spawn(async move |cell, cx| {
                let Some(compiled_at) = compiled_at.await else {
                    return;
                };
                cell.update(cx, |cell, cx| {
                    if cell.began_at() == Some(began_at) {
                        cell.set_compiled_at(compiled_at, ended_at, cx);
                    }
                })
                .ok();
            })
            .detach();
        });
    }
}

/// The time at which the last library was compiled in evcxr's folder, within a period.
fn last_compilation(folder: &Path, start: SystemTime, end: SystemTime) -> Option<SystemTime> {
    let entries = |folder: PathBuf| {
        std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
    };
    // `target/debug`, or `target/x86_64-unknown-linux-gnu/debug` and the like.
    let target = folder.join("target");
    entries(target.clone())
        .map(|entry| entry.path().join("debug"))
        .chain([target.join("debug")])
        .flat_map(entries)
        .filter(|entry| entry.file_name().to_string_lossy().contains("code_"))
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .filter(|modified| (start..=end).contains(modified))
        .max()
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::kernel_intelligence::tests::{Requests, answer, open_with_kernel};
    use super::*;
    use crate::kernels::LocalKernelSpecification;
    use gpui::{TestAppContext, VisualTestContext};
    use jupyter_protocol::{
        ErrorOutput, ExecuteReply, ExecuteResult, JupyterKernelspec, Media, ReplyStatus, Status,
        StreamContent,
    };
    use serde_json::json;

    /// Opens a notebook whose kernel says it is evcxr.
    pub(in super::super) async fn open_with_rust_kernel<'a>(
        sources: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (Entity<NotebookEditor>, Requests, &'a mut VisualTestContext) {
        let (notebook, requests, cx) = open_with_kernel(sources, cx).await;
        notebook.update(cx, |notebook, _| {
            notebook.kernel_specification =
                Some(KernelSpecification::Jupyter(LocalKernelSpecification {
                    name: "rust".into(),
                    path: PathBuf::new(),
                    kernelspec: JupyterKernelspec {
                        argv: Vec::new(),
                        display_name: "Rust".into(),
                        language: "rust".into(),
                        interrupt_mode: None,
                        metadata: None,
                        env: None,
                    },
                }));
        });
        (notebook, requests, cx)
    }

    pub(in super::super) fn next(requests: &mut Requests) -> Option<(JupyterMessage, String)> {
        let message = requests.try_recv().ok()?;
        match &message.content {
            JupyterMessageContent::ExecuteRequest(request) => {
                let code = request.code.clone();
                Some((message, code))
            }
            _ => next(requests),
        }
    }

    fn run(notebook: &Entity<NotebookEditor>, index: usize, cx: &mut VisualTestContext) {
        notebook.update_in(cx, |notebook, window, cx| {
            let id = notebook.cell_order[index].clone();
            notebook.execute_cell(id, window, cx);
        });
        cx.run_until_parked();
    }

    /// Has the kernel say it began a run, and which number it is.
    fn begin(
        notebook: &Entity<NotebookEditor>,
        request: &JupyterMessage,
        count: usize,
        cx: &mut VisualTestContext,
    ) {
        let input = ExecuteInput {
            code: String::new(),
            execution_count: ExecutionCount(count),
        };
        answer(notebook, request, input, cx);
    }

    pub(in super::super) fn finish(
        notebook: &Entity<NotebookEditor>,
        request: &JupyterMessage,
        status: ReplyStatus,
        cx: &mut VisualTestContext,
    ) {
        answer(notebook, request, Status::idle(), cx);
        let reply = ExecuteReply {
            status,
            ..Default::default()
        };
        answer(notebook, request, reply, cx);
    }

    fn saved_cell(
        notebook: &Entity<NotebookEditor>,
        index: usize,
        cx: &VisualTestContext,
    ) -> serde_json::Value {
        notebook.read_with(cx, |notebook, cx| {
            let Some(Cell::Code(cell)) = notebook.cell_map.get(&notebook.cell_order[index]) else {
                panic!("expected a code cell");
            };
            serde_json::to_value(cell.read(cx).to_nbformat_cell(cx)).unwrap()
        })
    }

    #[gpui::test]
    async fn test_hidden_runs_are_neither_shown_nor_counted(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_rust_kernel(&["let a = 1;", "a"], cx).await;
        run(&notebook, 0, cx);
        run(&notebook, 1, cx);
        let (first, code) = next(&mut requests).unwrap();
        assert_eq!(code, "let a = 1;");
        let (hidden, code) = next(&mut requests).unwrap();
        assert_eq!(code, ":last_error_json");
        let (second, _) = next(&mut requests).unwrap();

        begin(&notebook, &first, 2, cx);
        finish(&notebook, &first, ReplyStatus::Ok, cx);
        begin(&notebook, &hidden, 3, cx);
        // Printed by the cell, but reported after it ended.
        answer(&notebook, &hidden, StreamContent::stdout("late\n"), cx);
        let nothing = ErrorOutput {
            ename: "Error".into(),
            evalue: String::new(),
            traceback: vec![],
        };
        answer(&notebook, &hidden, nothing, cx);
        finish(&notebook, &hidden, ReplyStatus::Error, cx);
        begin(&notebook, &second, 4, cx);
        let result = ExecuteResult::new(
            ExecutionCount(4),
            Media::new(vec![MediaType::Plain("1".into())]),
        );
        answer(&notebook, &second, result, cx);
        finish(&notebook, &second, ReplyStatus::Ok, cx);

        let first = saved_cell(&notebook, 0, cx);
        assert_eq!(first["execution_count"], 2);
        assert_eq!(first["outputs"].as_array().unwrap().len(), 1, "{first}");
        assert_eq!(first["outputs"][0]["name"], "stdout");
        let second = saved_cell(&notebook, 1, cx);
        assert_eq!(second["execution_count"], 3);
        assert_eq!(second["outputs"][0]["execution_count"], 3);
    }

    #[gpui::test]
    async fn test_a_compile_error_gets_its_fix(cx: &mut TestAppContext) {
        let source = "let p = q;";
        let (notebook, mut requests, cx) = open_with_rust_kernel(&[source], cx).await;
        run(&notebook, 0, cx);
        let (cell, _) = next(&mut requests).unwrap();
        let (hidden, _) = next(&mut requests).unwrap();
        let error = |evalue: String| ErrorOutput {
            ename: "Error".into(),
            evalue,
            traceback: vec![],
        };
        begin(&notebook, &cell, 2, cx);
        answer(&notebook, &cell, error("no `q`".into()), cx);
        finish(&notebook, &cell, ReplyStatus::Error, cx);
        let span = |replacement: Option<&str>| {
            json!({
                "file_name": "src/lib.rs", "is_primary": true, "expansion": null,
                "line_start": 9, "line_end": 9, "column_start": 9, "column_end": 10,
                "text": [{ "text": source }], "suggested_replacement": replacement,
                "suggestion_applicability": replacement.map(|_| "MaybeIncorrect"),
            })
        };
        let diagnostic = json!({
            "message": "no `q`", "spans": [span(None)],
            "code": { "code": "E0425", "explanation": "No such name." },
            "children": [{ "message": "a similar name", "spans": [span(Some("p"))] }],
        });
        answer(&notebook, &hidden, error(format!("{diagnostic}\n")), cx);
        finish(&notebook, &hidden, ReplyStatus::Error, cx);

        notebook.update_in(cx, |notebook, window, cx| {
            let Some(Cell::Code(cell)) = notebook.cell_map.get(&notebook.cell_order[0]) else {
                panic!("expected a code cell");
            };
            cell.update(cx, |cell, cx| {
                assert_eq!(cell.fix_titles(), ["A similar name"]);
                cell.apply_first_fix(window, cx);
                assert_eq!(cell.current_source(cx), "let p = p;");
            });
        });
        // Only the kernel's own message is saved.
        let saved = saved_cell(&notebook, 0, cx);
        assert_eq!(saved["outputs"].as_array().unwrap().len(), 1, "{saved}");
    }

    #[gpui::test]
    async fn test_variables_follow_the_cells_that_run(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_rust_kernel(&["let a = 1;"], cx).await;
        notebook.update(cx, |notebook, cx| notebook.toggle_variables(cx));
        assert_eq!(next(&mut requests).unwrap().1, ":vars");
        run(&notebook, 0, cx);
        let codes = std::iter::from_fn(|| next(&mut requests)).collect::<Vec<_>>();
        let (request, code) = codes.last().unwrap();
        assert_eq!(code, ":vars");
        let result = ExecuteResult::new(
            ExecutionCount(3),
            Media::new(vec![MediaType::Plain(
                "a: i32\nm: HashMap<String, a::B>\n".into(),
            )]),
        );
        answer(&notebook, request, result, cx);
        finish(&notebook, request, ReplyStatus::Ok, cx);
        notebook.update(cx, |notebook, cx| {
            let variables = notebook
                .rust_kernel
                .variables
                .iter()
                .map(|variable| (variable.name.as_ref(), variable.kind.as_ref()))
                .collect::<Vec<_>>();
            assert_eq!(variables, [("a", "i32"), ("m", "HashMap<String, a::B>")]);
            notebook.stop_running_cells(cx);
            assert!(notebook.rust_kernel.variables.is_empty());
        });
    }

    #[gpui::test]
    async fn test_every_new_kernel_is_told_how_much_to_optimize(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_rust_kernel(&["1"], cx).await;
        let sent = |requests: &mut Requests| {
            std::iter::from_fn(|| next(requests))
                .map(|(_, code)| code)
                .filter(|code| code != ":last_error_json")
                .collect::<Vec<_>>()
        };
        run(&notebook, 0, cx);
        assert_eq!(sent(&mut requests), ["1"]);
        notebook.update(cx, |notebook, _| {
            notebook
                .rust_kernel
                .set_optimization(Optimization::FastCompile)
        });
        run(&notebook, 0, cx);
        run(&notebook, 0, cx);
        assert_eq!(sent(&mut requests), [":opt 0", "1", "1"]);
        notebook.update(cx, |notebook, cx| notebook.stop_running_cells(cx));
        run(&notebook, 0, cx);
        assert_eq!(sent(&mut requests), [":opt 0", "1"]);
    }

    #[gpui::test]
    async fn test_other_kernels_are_asked_nothing(cx: &mut TestAppContext) {
        let (notebook, mut requests, cx) = open_with_kernel(&["a = 1"], cx).await;
        run(&notebook, 0, cx);
        assert_eq!(next(&mut requests).unwrap().1, "a = 1");
        assert!(next(&mut requests).is_none());
    }

    #[test]
    fn test_the_last_compilation_of_a_run_is_found() {
        let folder = tempfile::tempdir().unwrap();
        let libraries = folder.path().join("target/x86_64-unknown-linux-gnu/debug");
        std::fs::create_dir_all(&libraries).unwrap();
        let start = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        let at = |seconds| start + std::time::Duration::from_secs(seconds);
        for (name, seconds) in [
            ("libcode_1.so", 1),
            ("libcode_2.so", 3),
            ("libcode_3.so", 9),
            ("libserde.so", 4),
        ] {
            let file = std::fs::File::create(libraries.join(name)).unwrap();
            file.set_modified(at(seconds)).unwrap();
        }
        let find = |from, to| last_compilation(folder.path(), at(from), at(to));
        assert_eq!(find(0, 5), Some(at(3)));
        assert_eq!(find(5, 8), None);
    }
}
