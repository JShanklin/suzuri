//! Turning a Rust notebook into a Cargo project that does the same.
//!
//! What the cells declare goes to the top of `main.rs`, and what they do goes into `main`,
//! in the order of the cells.

use super::rust_analysis::source;
use super::*;
use language::{Buffer, BufferSnapshot};
use project::DirectoryLister;
use workspace::OpenMode;
use workspace::notifications::DetachAndPromptErr as _;

enum ExportedCell {
    /// Without the commands at its top.
    Code(BufferSnapshot),
    Text(String),
}

#[derive(Default)]
struct Program {
    crate_attributes: Vec<String>,
    /// Declarations by what they declare. As in the kernel, a later one replaces an earlier.
    imports: Vec<(String, String)>,
    items: Vec<(String, String)>,
    statements: Vec<String>,
    main: Option<String>,
    /// Whether anything but `main` is called, and `main` is therefore only a part.
    does_more_than_main: bool,
}

impl Program {
    fn new(cells: &[ExportedCell]) -> Self {
        let mut program = Self::default();
        // Text is about what a cell does, so it is not left with the imports at the cell's top.
        let mut texts = String::new();
        for cell in cells {
            match cell {
                ExportedCell::Text(text) => {
                    for line in text.trim().lines() {
                        texts.push_str(format!("// {line}").trim_end());
                        texts.push('\n');
                    }
                }
                ExportedCell::Code(snapshot) => program.add_cell(snapshot, &mut texts),
            }
        }
        if !texts.is_empty() {
            program.statements.push(texts);
        }
        program
    }

    fn add_cell(&mut self, snapshot: &BufferSnapshot, texts: &mut String) {
        let mut comments = String::new();
        let text = snapshot.text();
        let Some(layer) = snapshot.syntax_layers().next() else {
            return;
        };
        let root = layer.node();
        let nodes = (0..root.named_child_count())
            .filter_map(|index| root.named_child(index as u32))
            .collect::<Vec<_>>();
        let last_code = nodes
            .iter()
            .rposition(|node| !matches!(node.kind(), "line_comment" | "block_comment"));
        for (index, node) in nodes.into_iter().enumerate() {
            let Some(code) = text.get(node.byte_range()) else {
                continue;
            };
            let field = |name| {
                node.child_by_field_name(name)
                    .and_then(|field| text.get(field.byte_range()))
            };
            match node.kind() {
                "line_comment" | "block_comment" | "attribute_item" => {
                    comments.push_str(code.trim_end());
                    comments.push('\n');
                    continue;
                }
                "inner_attribute_item" => {
                    self.crate_attributes.push(code.to_string());
                    continue;
                }
                _ => {}
            }
            let is_import = matches!(node.kind(), "use_declaration" | "extern_crate_declaration");
            let mut with_comments = |code: &str| {
                let text = if is_import {
                    String::new()
                } else {
                    std::mem::take(texts)
                };
                format!("{text}{}{code}", std::mem::take(&mut comments))
            };
            match node.kind() {
                "use_declaration" | "extern_crate_declaration" => {
                    let import = with_comments(code);
                    replace(&mut self.imports, code.to_string(), import);
                }
                "function_item" if field("name") == Some("main") => {
                    self.main = Some(with_comments(code));
                }
                "function_item" | "struct_item" | "enum_item" | "union_item" | "trait_item"
                | "mod_item" | "const_item" | "static_item" | "type_item" | "macro_definition" => {
                    let kind = match node.kind() {
                        "function_item" | "const_item" | "static_item" => "value",
                        "macro_definition" => "macro",
                        "mod_item" => "module",
                        _ => "type",
                    };
                    let key = format!("{kind} {}", field("name").unwrap_or(code));
                    let item = with_comments(code);
                    replace(&mut self.items, key, item);
                }
                "impl_item" | "foreign_mod_item" => {
                    let header = code.split('{').next().unwrap_or(code).trim().to_string();
                    let item = with_comments(code);
                    replace(&mut self.items, header, item);
                }
                _ => {
                    self.does_more_than_main |= !is_call_of_main(code);
                    let statement = if Some(index) == last_code {
                        displayed(&node, code)
                    } else {
                        code.to_string()
                    };
                    let statement = with_comments(&statement);
                    self.statements.push(statement);
                }
            }
        }
        texts.push_str(&comments);
    }

    fn is_async(&self) -> bool {
        self.uses_generated_main()
            && self
                .statements
                .iter()
                .any(|statement| statement.contains(".await"))
    }

    fn uses_generated_main(&self) -> bool {
        self.main.is_none() || self.does_more_than_main
    }

    fn into_source(mut self) -> String {
        let mut source = String::new();
        let mut add = |part: &str| {
            source.push_str(part);
            source.push('\n');
        };
        let is_async = self.is_async();
        let uses_generated_main = self.uses_generated_main();
        for attribute in &self.crate_attributes {
            add(attribute);
        }
        add("");
        for (_, import) in &self.imports {
            add(import);
        }
        for (_, item) in &self.items {
            add("");
            add(item);
        }
        add("");
        let main = self.main.take();
        if let (Some(main), false) = (&main, uses_generated_main) {
            add(main);
            return source;
        }
        if is_async {
            add("#[tokio::main]");
        }
        add(if is_async {
            "async fn main() -> Result<(), Box<dyn std::error::Error>> {"
        } else {
            "fn main() -> Result<(), Box<dyn std::error::Error>> {"
        });
        if let Some(main) = &main {
            // Inside, it is what the cells' calls of `main` refer to.
            add(main);
            add("");
        }
        for statement in &self.statements {
            add(statement);
        }
        add("Ok(())\n}");
        source
    }
}

fn replace(declarations: &mut Vec<(String, String)>, key: String, code: String) {
    declarations.retain(|(existing, _)| *existing != key);
    declarations.push((key, code));
}

fn is_call_of_main(code: &str) -> bool {
    let call = code.trim_end_matches([';', '?']).trim_end();
    call.trim_end_matches(".await")
        .strip_prefix("main")
        .is_some_and(|arguments| arguments.replace(char::is_whitespace, "") == "()")
}

/// The end of a cell. The kernel displays its value if it is an expression.
fn displayed(node: &language::Node, code: &str) -> String {
    let expression = if node.kind() == "expression_statement" {
        node.named_child(0).unwrap_or(*node)
    } else {
        *node
    };
    let has_no_value = code.ends_with(';')
        || is_call_of_main(code)
        || match expression.kind() {
            "let_declaration"
            | "for_expression"
            | "while_expression"
            | "loop_expression"
            | "assignment_expression"
            | "compound_assignment_expr"
            // These may have one. More often they are there for what they do.
            | "if_expression"
            | "match_expression"
            | "block"
            | "unsafe_block" => true,
            "macro_invocation" => ["print", "eprint", "assert", "write"]
                .iter()
                .any(|name| code.starts_with(name)),
            _ => false,
        };
    if !has_no_value {
        format!("println!(\"{{:?}}\", {code});")
    } else if code.ends_with([';', '}']) {
        code.to_string()
    } else {
        format!("{code};")
    }
}

fn package_name(notebook: &str) -> String {
    let mut name = notebook
        .to_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if !name.starts_with(|character: char| character.is_ascii_alphabetic()) {
        name.insert_str(0, "notebook-");
    }
    name.trim_end_matches('-').to_string()
}

impl NotebookEditor {
    pub(super) fn is_rust(&self, cx: &App) -> bool {
        self.cell_map.values().any(|cell| {
            matches!(cell, Cell::Code(cell) if cell
                .read(cx)
                .editor()
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .and_then(|buffer| buffer.read(cx).language().map(|language| language.name()))
                .is_some_and(|name| name == "Rust"))
        })
    }

    /// The manifest and `main.rs` of a project that does what the notebook does.
    fn cargo_project(
        &self,
        name: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<(String, String)>> {
        let mut commands = Vec::new();
        let mut cells = Vec::new();
        for id in &self.cell_order {
            match self.cell_map.get(id) {
                Some(Cell::Code(cell)) => {
                    let cell = cell.read(cx);
                    let text = cell.current_source(cx);
                    let language = cell
                        .editor()
                        .read(cx)
                        .buffer()
                        .read(cx)
                        .as_singleton()
                        .and_then(|buffer| buffer.read(cx).language().cloned());
                    commands.extend(source::dependency_commands(&text));
                    // Parsed on its own, because commands are not Rust and confuse the parser.
                    let code = text[source::code_start(&text)..].to_string();
                    let buffer = cx.new(|cx| {
                        let mut buffer = Buffer::local(code, cx);
                        buffer.set_language(language, cx);
                        buffer
                    });
                    cells.push(Err(buffer));
                }
                Some(Cell::Markdown(cell)) => {
                    cells.push(Ok(cell.read(cx).current_source(cx)));
                }
                _ => {}
            }
        }
        let folder = self.kernel_working_directory(cx);
        let fs = self.project.read(cx).fs().clone();
        cx.spawn(async move |this, cx| {
            let mut exported = Vec::new();
            for cell in cells {
                exported.push(match cell {
                    Ok(text) => ExportedCell::Text(text),
                    Err(buffer) => {
                        buffer
                            .read_with(cx, |buffer, _| buffer.parsing_idle())
                            .await;
                        ExportedCell::Code(buffer.read_with(cx, |buffer, _| buffer.snapshot()))
                    }
                });
            }
            let mut dependencies = source::dependencies(commands, &folder, fs.as_ref()).await;
            let program = Program::new(&exported);
            if program.is_async() && !dependencies.contains_key("tokio") {
                let tokio = toml::Table::from_iter([
                    ("version".to_string(), "1".into()),
                    ("features".to_string(), vec!["full"].into()),
                ]);
                dependencies.insert("tokio".to_string(), tokio.into());
            }
            let manifest = source::manifest(&name, dependencies)?;
            let program = program.into_source();
            let formatted = this
                .update(cx, |this, cx| this.format_program(program.clone(), cx))?
                .await;
            // The program is right even if rustfmt is missing or cannot read it.
            let program = formatted.log_err().unwrap_or(program);
            Ok((manifest, program))
        })
    }

    pub(super) fn export_cargo_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((workspace, _)) = self.workspace.clone() else {
            return;
        };
        let project = self.project.clone();
        let fs = project.read(cx).fs().clone();
        let path = self.notebook_item.read(cx).project_path.path.clone();
        let suggested = package_name(path.file_stem().unwrap_or("notebook"));
        let export = cx.spawn_in(window, async move |this, cx| {
            let chosen = workspace.update_in(cx, |workspace, window, cx| {
                let lister = DirectoryLister::Local(project, fs.clone());
                workspace.prompt_for_new_path(lister, Some(suggested), window, cx)
            })?;
            let Some(folder) = chosen.await?.and_then(|paths| paths.into_iter().next()) else {
                return Ok(());
            };
            let name = folder.file_name().unwrap_or_default().to_string_lossy();
            let (manifest, program) = this
                .update(cx, |this, cx| this.cargo_project(package_name(&name), cx))?
                .await?;
            write_project(&folder, manifest, program, fs.as_ref()).await?;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_workspace_for_paths(
                        OpenMode::NewWindow,
                        vec![folder],
                        window,
                        cx,
                    )
                })?
                .await?;
            Ok(())
        });
        export.detach_and_prompt_err(
            "Could not export the notebook",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    }
}

async fn write_project(
    folder: &Path,
    manifest: String,
    program: String,
    fs: &dyn project::Fs,
) -> Result<()> {
    let files = [
        (folder.join("Cargo.toml"), manifest),
        (folder.join("src").join("main.rs"), program),
    ];
    for (path, _) in &files {
        anyhow::ensure!(
            fs.metadata(path).await?.is_none(),
            "{} already exists",
            path.display()
        );
    }
    fs.create_dir(&folder.join("src")).await?;
    for (path, contents) in files {
        fs.atomic_write(path, contents).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::autosave::tests::open_in_workspace;
    use super::super::disk_sync::tests::notebook_json;
    use super::*;
    use gpui::TestAppContext;
    use language::rust_lang;

    async fn export(cells: &[&str], cx: &mut TestAppContext) -> (String, String) {
        cx.executor().allow_parking();
        let (_, _, notebook, cx) = open_in_workspace(notebook_json(cells, true), cx).await;
        notebook
            .update(cx, |notebook, cx| {
                for cell in notebook.cell_map.values() {
                    if let Cell::Code(cell) = cell {
                        cell.update(cx, |cell, cx| cell.set_language(Some(rust_lang()), cx));
                    }
                }
                notebook.cargo_project("exported".into(), cx)
            })
            .await
            .unwrap()
    }

    #[gpui::test]
    async fn test_declarations_and_statements_are_sorted_out(cx: &mut TestAppContext) {
        let (manifest, program) = export(
            &[
                ":dep a = \"1\"\n:opt 0\n// Setup.\nuse a::B;\nlet mut n = 1;\n#[derive(Debug)]\nstruct P;",
                "fn f() -> i32 { 1 }\nn += f();\nn",
                "use a::B;\n/// Newer.\nfn f() -> i32 { 2 }\nprintln!(\"{n}\")",
                "if n > 1 { f(); }",
            ],
            cx,
        )
        .await;
        assert_eq!(
            program,
            r#"// Setup.
use a::B;

#[derive(Debug)]
struct P;

/// Newer.
fn f() -> i32 {
    2
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut n = 1;
    n += f();
    println!("{:?}", n);
    println!("{n}");
    if n > 1 {
        f();
    }
    Ok(())
}
"#
            // The import is declared again, without the comment.
            .replace("// Setup.\n", "")
        );
        let manifest = manifest.parse::<toml::Table>().unwrap();
        assert_eq!(manifest["package"]["name"].as_str(), Some("exported"));
        assert_eq!(manifest["dependencies"]["a"].as_str(), Some("1"));
    }

    #[gpui::test]
    fn test_text_stays_with_the_code_it_is_about(cx: &mut TestAppContext) {
        let code = "// Std.\nuse std::fmt;\nlet a = 1;\n// End.";
        let buffer = cx.new(|cx| Buffer::local(code, cx).with_language(rust_lang(), cx));
        cx.run_until_parked();
        let program = Program::new(&[
            ExportedCell::Text("# Sum\n\nAll of it.".into()),
            ExportedCell::Code(buffer.read_with(cx, |buffer, _| buffer.snapshot())),
        ]);
        assert_eq!(program.imports[0].1, "// Std.\nuse std::fmt;");
        assert_eq!(
            program.statements,
            ["// # Sum\n//\n// All of it.\nlet a = 1;", "// End.\n"]
        );
    }

    #[gpui::test]
    async fn test_a_notebook_that_only_runs_main_keeps_it(cx: &mut TestAppContext) {
        let (_, program) = export(
            &["fn main() -> Result<(), String> { Ok(()) }", "main()?;"],
            cx,
        )
        .await;
        assert_eq!(
            program,
            "fn main() -> Result<(), String> {\n    Ok(())\n}\n"
        );
    }

    #[gpui::test]
    async fn test_main_can_be_one_of_the_things_called(cx: &mut TestAppContext) {
        let (manifest, program) = export(&["fn main() {}\nmain();\nf().await;"], cx).await;
        assert!(
            program.starts_with("#[tokio::main]\nasync fn main()"),
            "{program}"
        );
        assert!(program.contains("    fn main() {}\n"), "{program}");
        assert!(manifest.contains("tokio"), "{manifest}");
    }

    #[gpui::test]
    async fn test_nothing_is_overwritten(cx: &mut TestAppContext) {
        let fs = project::FakeFs::new(cx.executor());
        let folder = Path::new(util::path!("/project"));
        let write = |program: &str| {
            let (fs, program) = (fs.clone(), program.to_string());
            async move { write_project(folder, String::new(), program, fs.as_ref()).await }
        };
        write("one").await.unwrap();
        assert!(write("two").await.is_err());
        let main = folder.join("src").join("main.rs");
        assert_eq!(project::Fs::load(fs.as_ref(), &main).await.unwrap(), "one");
    }

    #[test]
    fn test_package_names() {
        assert_eq!(package_name("My Notes (2)"), "my-notes-2");
        assert_eq!(package_name("2024"), "notebook-2024");
        assert_eq!(package_name("é"), "notebook");
    }
}
