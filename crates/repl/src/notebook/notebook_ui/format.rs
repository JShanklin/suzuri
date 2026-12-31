//! Formatting Rust cells with rustfmt, on Format and when the notebook is saved by hand.

use super::rust_analysis::source::{code_start, strings_in};
use super::*;
use futures::AsyncWriteExt as _;
use language::{
    Buffer,
    language_settings::{FormatOnSave, LanguageSettings},
};
use util::command::{Stdio, new_command};
use workspace::notifications::DetachAndPromptErr as _;

/// rustfmt formats whole files, in which statements have to be in a function.
const OPENING: &str = "fn cell() {\n";
const CLOSING: &str = "\n}\n";
const INDENTATION: &str = "    ";

struct Rustfmt {
    folder: PathBuf,
    environment: HashMap<String, String>,
}

impl Rustfmt {
    /// Formats a cell, whose commands (`:dep`) are left as they are.
    async fn format_cell(&self, cell: &str) -> Result<String> {
        let (commands, code) = cell.split_at(code_start(cell));
        if code.trim().is_empty() {
            return Ok(cell.to_string());
        }
        anyhow::ensure!(
            strings_in(code).is_some(),
            "a bracket or quote has no counterpart"
        );
        let formatted = self
            .format_file(format!("{OPENING}{code}{CLOSING}"))
            .await?;
        let formatted = unwrap_function(&formatted).context("rustfmt returned something else")?;
        Ok(format!("{commands}{formatted}"))
    }

    pub(super) async fn format_file(&self, file: String) -> Result<String> {
        let mut rustfmt = new_command("rustfmt");
        // For the user's `rustfmt.toml`. The folder of a remote project is not on this disk.
        if self.folder.is_dir() {
            rustfmt.current_dir(&self.folder);
        }
        let mut rustfmt = rustfmt
            .args(["--edition", "2024", "--emit", "stdout"])
            .envs(&self.environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("could not run rustfmt, which `rustup component add rustfmt` installs")?;
        let mut stdin = rustfmt.stdin.take().context("rustfmt has no input")?;
        stdin.write_all(file.as_bytes()).await?;
        stdin.close().await?;
        drop(stdin);
        let output = rustfmt.output().await?;
        if !output.status.success() {
            let errors = String::from_utf8_lossy(&output.stderr);
            let error = errors
                .lines()
                .find(|line| line.starts_with("error"))
                .unwrap_or("rustfmt failed");
            anyhow::bail!("{error}");
        }
        Ok(String::from_utf8(output.stdout)?)
    }
}

/// Takes the function around the code away again, with the indentation it caused.
fn unwrap_function(file: &str) -> Option<String> {
    let strings = strings_in(file)?;
    let body = file.strip_prefix(OPENING)?.trim_end().strip_suffix('}')?;
    let mut code = String::new();
    let mut offset = OPENING.len();
    for line in body.trim_end().split('\n') {
        let is_in_string = strings
            .iter()
            .any(|string| string.start < offset && offset < string.end);
        code.push_str(match line.strip_prefix(INDENTATION) {
            Some(line) if !is_in_string => line,
            _ => line,
        });
        code.push('\n');
        offset += line.len() + 1;
    }
    code.pop();
    Some(code)
}

impl NotebookEditor {
    fn rustfmt(&self, cx: &mut Context<Self>) -> Task<Rustfmt> {
        let folder = self.kernel_working_directory(cx);
        // The shell knows where rustup put rustfmt. An app started from the desktop may not.
        let environment = self.project.update(cx, |project, cx| {
            project.environment().update(cx, |environment, cx| {
                environment.local_directory_environment(
                    &util::shell::Shell::System,
                    folder.clone().into(),
                    cx,
                )
            })
        });
        cx.background_spawn(async move {
            Rustfmt {
                folder,
                environment: environment.await.unwrap_or_default(),
            }
        })
    }

    pub(super) fn format_program(
        &self,
        program: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let rustfmt = self.rustfmt(cx);
        cx.background_spawn(async move { rustfmt.await.format_file(program).await })
    }

    fn format_cells(
        &self,
        buffers: Vec<Entity<Buffer>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let rustfmt = self.rustfmt(cx);
        cx.spawn(async move |_, cx| {
            let rustfmt = Arc::new(rustfmt.await);
            let mut result = Ok(());
            for buffer in buffers {
                let text = buffer.read_with(cx, |buffer, _| buffer.text());
                let formatted = cx
                    .background_spawn({
                        let rustfmt = rustfmt.clone();
                        let text = text.clone();
                        async move { rustfmt.format_cell(&text).await }
                    })
                    .await;
                match formatted {
                    Ok(formatted) if formatted != text => {
                        let diff = buffer.read_with(cx, |buffer, cx| buffer.diff(formatted, cx));
                        let diff = diff.await;
                        buffer.update(cx, |buffer, cx| {
                            buffer.finalize_last_transaction();
                            buffer.apply_diff(diff, cx);
                            buffer.finalize_last_transaction();
                        });
                    }
                    Ok(_) => {}
                    // The other cells are formatted all the same.
                    Err(error) => result = result.and(Err(error)),
                }
            }
            result
        })
    }

    fn rust_buffer(&self, id: &CellId, cx: &App) -> Option<Entity<Buffer>> {
        let Cell::Code(cell) = self.cell_map.get(id)? else {
            return None;
        };
        let buffer = cell
            .read(cx)
            .editor()
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()?;
        (buffer.read(cx).language()?.name() == "Rust").then_some(buffer)
    }

    /// Formats the selected cell in place of its editor, which would ask a language server.
    pub(super) fn capture_format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(buffer) = self
            .cell_order
            .get(self.selected_cell_index)
            .and_then(|id| self.rust_buffer(id, cx))
        else {
            return;
        };
        cx.stop_propagation();
        self.format_cells(vec![buffer], cx).detach_and_prompt_err(
            "Could not format the cell",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    }

    /// Formats the cells that are to be formatted when saved. Autosave, which the user does
    /// not ask for, leaves them alone while they type.
    pub(super) fn format_for_save(
        &self,
        options: &SaveOptions,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        if !options.format || options.autosave {
            return None;
        }
        let buffers = self
            .cell_order
            .iter()
            .filter_map(|id| self.rust_buffer(id, cx))
            .filter(|buffer| {
                let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
                settings.format_on_save != FormatOnSave::Off
            })
            .collect::<Vec<_>>();
        (!buffers.is_empty()).then(|| self.format_cells(buffers, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::super::autosave::tests::open_in_workspace;
    use super::super::disk_sync::tests::{notebook_json, sources};
    use super::*;
    use gpui::TestAppContext;
    use language::rust_lang;

    fn format(cell: &str) -> Result<String> {
        let rustfmt = Rustfmt {
            folder: std::env::temp_dir(),
            environment: HashMap::default(),
        };
        smol::block_on(rustfmt.format_cell(cell))
    }

    #[test]
    fn test_a_cell_is_formatted_without_its_commands() {
        for (cell, expected) in [
            (
                ":dep  a = \"1\"\n\nlet a=1;\nfn f( ){ a( ) }",
                ":dep  a = \"1\"\n\nlet a = 1;\nfn f() {\n    a()\n}",
            ),
            ("a+1", "a + 1"),
            (
                "use b;\nuse a;\n// note\nif a{1}else{2}",
                "use a;\nuse b;\n// note\nif a { 1 } else { 2 }",
            ),
            (":dep a", ":dep a"),
            ("", ""),
            (
                "let a=\"one\n    two\n  three\";let b=r#\"\n    \"x\"\"#;",
                "let a = \"one\n    two\n  three\";\nlet b = r#\"\n    \"x\"\"#;",
            ),
        ] {
            let formatted = format(cell).unwrap();
            assert_eq!(formatted, expected);
            assert_eq!(format(&formatted).unwrap(), expected, "formatting twice");
        }
    }

    #[test]
    fn test_code_that_does_not_parse_is_an_error() {
        for cell in ["let a = ;", "f(", "} fn g() {", "let s = \"a"] {
            assert!(format(cell).is_err(), "{cell}");
        }
    }

    #[gpui::test]
    async fn test_saving_by_hand_formats(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (_, project, notebook, cx) =
            open_in_workspace(notebook_json(&["let a=1;", "f(", "let b=2;"], true), cx).await;
        notebook.update(cx, |notebook, cx| {
            for id in notebook.cell_order.clone() {
                if let Some(Cell::Code(cell)) = notebook.cell_map.get(&id) {
                    cell.update(cx, |cell, cx| cell.set_language(Some(rust_lang()), cx));
                }
            }
        });
        let save = |autosave, cx: &mut gpui::VisualTestContext| {
            let options = SaveOptions {
                autosave,
                ..Default::default()
            };
            notebook.update_in(cx, |notebook, window, cx| {
                Item::save(notebook, options, project.clone(), window, cx)
            })
        };
        save(true, cx).await.unwrap();
        assert_eq!(sources(&notebook, cx), ["let a=1;", "f(", "let b=2;"]);
        save(false, cx).await.unwrap();
        assert_eq!(sources(&notebook, cx), ["let a = 1;", "f(", "let b = 2;"]);
        notebook.read_with(cx, |notebook, cx| assert!(!Item::is_dirty(notebook, cx)));
    }
}
