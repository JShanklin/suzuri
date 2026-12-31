//! Turns a notebook's code cells into one Rust source file, and keeps track of which part
//! of that file came from which cell.
//!
//! Each cell opens a block that lasts until the end of the notebook. A later cell then
//! sees what the earlier ones declared, and may declare it again, which running a cell
//! twice or reusing a name amounts to in evcxr.

use anyhow::{Context as _, Result};
use language::BufferSnapshot;
use project::Fs;
use regex::Regex;
use std::{collections::BTreeMap, ops::Range, path::Path, sync::LazyLock};
use util::ResultExt as _;

/// Lints that fire on nearly every notebook: a variable is often used only by a cell that
/// is still to be written, and an `impl` is often not in the cell that has the type.
const PROLOGUE: &str = "#![allow(unused, unreachable_code, non_local_definitions)]\n";
/// `async`, because cells may use `.await`, and fallible, because they may use `?`.
const OPENING: &str =
    "fn main() {}\nasync fn notebook() -> Result<(), Box<dyn std::error::Error>> {\n";
const CLOSING: &str = "Ok(())\n}\n";

/// What only a syntax tree can tell about a cell.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Syntax {
    /// Attributes for the whole crate, which Rust allows only at the top of the file.
    inner_attributes: Vec<Range<usize>>,
    /// The start of a final `if`, `match` or block whose value the kernel displays. Rust
    /// takes one that is followed by more code for a statement, which has no value.
    displayed_block: Option<usize>,
}

impl Syntax {
    pub(super) fn of(snapshot: &BufferSnapshot) -> Self {
        let mut syntax = Self::default();
        let Some(layer) = snapshot.syntax_layers().next() else {
            return syntax;
        };
        let root = layer.node();
        let mut last = None;
        for index in 0..root.named_child_count() {
            let Some(node) = root.named_child(index as u32) else {
                continue;
            };
            match node.kind() {
                "inner_attribute_item" => syntax.inner_attributes.push(node.byte_range()),
                "line_comment" | "block_comment" => {}
                _ => last = Some(node),
            }
        }
        if let Some(mut node) = last {
            if node.kind() == "expression_statement" {
                let ends_with_semicolon = node
                    .child(node.child_count().saturating_sub(1))
                    .is_some_and(|child| child.kind() == ";");
                match node.named_child(0) {
                    Some(expression) if !ends_with_semicolon => node = expression,
                    _ => return syntax,
                }
            }
            if matches!(
                node.kind(),
                "if_expression"
                    | "match_expression"
                    | "block"
                    | "unsafe_block"
                    | "loop_expression"
                    | "const_block"
            ) {
                syntax.displayed_block = Some(node.start_byte());
            }
        }
        syntax
    }
}

/// A part of a cell that was copied to the file.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Piece {
    pub(super) cell: usize,
    pub(super) range: Range<usize>,
    start: usize,
}

/// A bracket or quote without its counterpart. The compiler never sees these, because one
/// would make it misread every cell below.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Unbalanced {
    pub(super) cell: usize,
    pub(super) range: Range<usize>,
    pub(super) message: &'static str,
}

#[derive(Clone, Debug, Default)]
pub(super) struct NotebookSource {
    pub(super) text: String,
    pub(super) pieces: Vec<Piece>,
    pub(super) unbalanced: Vec<Unbalanced>,
}

impl NotebookSource {
    pub(super) fn new<'a>(cells: impl IntoIterator<Item = (usize, &'a str, &'a Syntax)>) -> Self {
        let cells = cells.into_iter().collect::<Vec<_>>();
        let mut source = Self {
            text: PROLOGUE.to_string(),
            ..Self::default()
        };
        for (cell, text, syntax) in &cells {
            for attribute in &syntax.inner_attributes {
                source.copy(*cell, text, attribute.clone());
                source.text.push('\n');
            }
        }
        source.text.push_str(OPENING);
        for (cell, text, syntax) in &cells {
            source.add_cell(*cell, text, syntax);
        }
        for _ in &cells {
            source.text.push_str("}\n");
        }
        source.text.push_str(CLOSING);
        source
    }

    fn copy(&mut self, cell: usize, text: &str, range: Range<usize>) {
        let Some(copied) = text.get(range.clone()) else {
            return;
        };
        self.pieces.push(Piece {
            cell,
            range,
            start: self.text.len(),
        });
        self.text.push_str(copied);
    }

    fn add_cell(&mut self, cell: usize, text: &str, syntax: &Syntax) {
        self.text.push_str("{\n");
        let code_start = code_start(text);
        let balance = Balance::of(text.get(code_start..).unwrap_or_default());

        // Offsets where copying stops, what to insert there, and where it resumes.
        let mut breaks = command_lines(text)
            .map(|line| (line.range, ""))
            .chain(
                syntax
                    .inner_attributes
                    .iter()
                    .map(|range| (range.clone(), "")),
            )
            .chain(balance.stray.iter().map(|offset| {
                let offset = code_start + offset;
                (offset..offset + 1, "")
            }))
            .chain(
                syntax
                    .displayed_block
                    .filter(|offset| *offset >= code_start)
                    .map(|offset| (offset..offset, "let _ = ")),
            )
            .collect::<Vec<_>>();
        breaks.sort_by_key(|(range, _)| (range.start, range.end));

        let mut copied_to = 0;
        for (range, inserted) in breaks {
            if range.start < copied_to {
                continue;
            }
            self.copy(cell, text, copied_to..range.start);
            self.text.push_str(inserted);
            copied_to = range.end;
        }
        self.copy(cell, text, copied_to..text.len());

        // The closing characters go right after the code, so that they also end an
        // unfinished string. Otherwise a final line comment would hide them.
        if balance.unterminated.is_none() {
            self.text.push('\n');
        }
        if let Some((_, closing)) = &balance.unterminated {
            self.text.push_str(closing);
        }
        for (_, closing) in balance.unclosed.iter().rev() {
            self.text.push(*closing);
        }
        // Ends a final expression, whose value the kernel displays.
        self.text.push_str(";\n");

        self.unbalanced
            .extend(balance.stray.iter().map(|offset| Unbalanced {
                cell,
                range: code_start + offset..code_start + offset + 1,
                message: "unexpected closing delimiter",
            }));
        self.unbalanced
            .extend(balance.unclosed.iter().map(|(offset, _)| Unbalanced {
                cell,
                range: code_start + offset..code_start + offset + 1,
                message: "this delimiter is never closed",
            }));
        self.unbalanced
            .extend(balance.unterminated.iter().map(|(offset, _)| Unbalanced {
                cell,
                range: code_start + offset..code_start + offset + 1,
                message: "this string or comment is never closed",
            }));
    }

    /// The offset in the file of an offset in a cell, unless that part was left out.
    pub(super) fn offset_in_file(&self, cell: usize, offset: usize) -> Option<usize> {
        self.pieces
            .iter()
            .find(|piece| {
                piece.cell == cell && piece.range.start <= offset && offset <= piece.range.end
            })
            .map(|piece| piece.start + offset - piece.range.start)
    }

    /// The cell a range of the file was copied from, and the range there.
    pub(super) fn range_in_cell(&self, range: Range<usize>) -> Option<(usize, Range<usize>)> {
        self.pieces.iter().find_map(|piece| {
            let start = range.start.checked_sub(piece.start)? + piece.range.start;
            let end = range.end.checked_sub(piece.start)? + piece.range.start;
            (start <= end && end <= piece.range.end).then_some((piece.cell, start..end))
        })
    }

    /// Like `range_in_cell`, for a range that may end in code no cell has, as an error
    /// about a missing expression does.
    pub(super) fn clipped_range_in_cell(
        &self,
        range: Range<usize>,
    ) -> Option<(usize, Range<usize>)> {
        self.pieces.iter().find_map(|piece| {
            let length = piece.range.len();
            let start = range.start.checked_sub(piece.start)?;
            if start > length {
                return None;
            }
            let end = range.end.saturating_sub(piece.start).clamp(start, length);
            Some((
                piece.cell,
                piece.range.start + start..piece.range.start + end,
            ))
        })
    }
}

struct CommandLine<'a> {
    range: Range<usize>,
    name: &'a str,
    arguments: &'a str,
}

/// evcxr's commands (`:dep`) and shell commands (`!ls`), which come before any code.
fn command_lines(text: &str) -> impl Iterator<Item = CommandLine<'_>> {
    header_lines(text).filter_map(|(start, line)| {
        let range = start..start + line.len();
        if line.starts_with('!') {
            return Some(CommandLine {
                range,
                name: "!",
                arguments: "",
            });
        }
        let command = line.trim_start_matches(' ');
        command.starts_with(':').then(|| {
            let (name, arguments) = command.split_once(' ').unwrap_or((command, ""));
            CommandLine {
                range,
                name,
                arguments: arguments.trim(),
            }
        })
    })
}

/// The commands, comments and blank lines at the top of a cell. evcxr takes everything
/// from the first line of code on for code.
fn header_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut start = 0;
    text.split('\n')
        .map(move |line| {
            let line_start = start;
            start += line.len() + 1;
            (line_start, line)
        })
        .take_while(|(_, line)| {
            let trimmed = line.trim_start();
            line.starts_with('!')
                || line.trim_start_matches(' ').starts_with(':')
                || trimmed.is_empty()
                || trimmed.starts_with("//")
        })
}

pub(in crate::notebook) fn code_start(text: &str) -> usize {
    header_lines(text)
        .last()
        .map_or(0, |(start, line)| (start + line.len() + 1).min(text.len()))
}

/// The brackets and quotes of a piece of Rust code that lack their counterpart.
#[derive(Debug, Default, PartialEq)]
struct Balance {
    stray: Vec<usize>,
    unclosed: Vec<(usize, char)>,
    unterminated: Option<(usize, String)>,
}

/// The strings of a piece of code that has no unbalanced brackets or quotes, or else `None`.
pub(in crate::notebook) fn strings_in(code: &str) -> Option<Vec<Range<usize>>> {
    let mut strings = Vec::new();
    let balance = Balance::scan(code, |range| strings.push(range));
    (balance == Balance::default()).then_some(strings)
}

impl Balance {
    fn of(code: &str) -> Self {
        Self::scan(code, |_| {})
    }

    fn scan(code: &str, mut found_string: impl FnMut(Range<usize>)) -> Self {
        let mut balance = Self::default();
        let bytes = code.as_bytes();
        let at = |index: usize| bytes.get(index).copied().unwrap_or_default();
        let find = |pattern: &str, from: usize| {
            code.get(from..)
                .and_then(|rest| rest.find(pattern))
                .map(|offset| from + offset + pattern.len())
        };
        let mut index = 0;
        while index < bytes.len() {
            let start = index;
            index += 1;
            match at(start) {
                b'/' if at(start + 1) == b'/' => {
                    index = find("\n", start).unwrap_or(bytes.len());
                }
                b'/' if at(start + 1) == b'*' => {
                    let mut depth = 1;
                    index = start + 2;
                    while depth > 0 && index < bytes.len() {
                        match (at(index), at(index + 1)) {
                            (b'/', b'*') => {
                                depth += 1;
                                index += 2;
                            }
                            (b'*', b'/') => {
                                depth -= 1;
                                index += 2;
                            }
                            _ => index += 1,
                        }
                    }
                    if depth > 0 {
                        balance.unterminated = Some((start, "*/".repeat(depth)));
                        break;
                    }
                }
                b'"' => match string_end(bytes, index) {
                    Some(end) => {
                        index = end;
                        found_string(start..end);
                    }
                    None => {
                        balance.unterminated = Some((start, "\"".to_string()));
                        break;
                    }
                },
                b'\'' => {
                    // A lifetime has no closing quote.
                    if at(index) == b'\\' {
                        index = find("'", index + 2).unwrap_or(bytes.len());
                    } else if let Some(character) =
                        code.get(index..).and_then(|rest| rest.chars().next())
                        && at(index + character.len_utf8()) == b'\''
                    {
                        index += character.len_utf8() + 1;
                    }
                }
                byte if byte == b'_' || byte.is_ascii_alphanumeric() || !byte.is_ascii() => {
                    while at(index) == b'_' || at(index).is_ascii_alphanumeric() || at(index) > 127
                    {
                        index += 1;
                    }
                    if matches!(&bytes[start..index], b"r" | b"br" | b"cr") {
                        let hashes = bytes[index..]
                            .iter()
                            .take_while(|byte| **byte == b'#')
                            .count();
                        if at(index + hashes) == b'"' {
                            let closing = format!("\"{}", "#".repeat(hashes));
                            match find(&closing, index + hashes + 1) {
                                Some(end) => {
                                    index = end;
                                    found_string(start..end);
                                }
                                None => {
                                    balance.unterminated = Some((start, closing));
                                    break;
                                }
                            }
                        }
                    }
                }
                b'(' => balance.unclosed.push((start, ')')),
                b'[' => balance.unclosed.push((start, ']')),
                b'{' => balance.unclosed.push((start, '}')),
                closing @ (b')' | b']' | b'}') => {
                    match balance
                        .unclosed
                        .iter()
                        .rposition(|(_, expected)| *expected == closing as char)
                    {
                        // Drops the brackets left open inside this pair as well. The
                        // compiler recovers from those at the pair's end.
                        Some(opening) => balance.unclosed.truncate(opening),
                        None => balance.stray.push(start),
                    }
                }
                _ => {}
            }
        }
        balance
    }
}

fn string_end(bytes: &[u8], mut index: usize) -> Option<usize> {
    while let Some(byte) = bytes.get(index) {
        match byte {
            b'\\' => index += 2,
            b'"' => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

/// What the `:dep` commands of a cell ask for.
pub(in crate::notebook) fn dependency_commands(text: &str) -> Vec<String> {
    command_lines(text)
        .filter(|command| command.name == ":dep")
        .map(|command| command.arguments.to_string())
        .collect()
}

/// The folder a `:dep` command names instead of a crate, as in `:dep ../my-crate`.
fn dependency_folder(command: &str) -> Option<&str> {
    let folder = command.split(['=', ' ']).next()?;
    (folder.starts_with('.') || folder.starts_with('/')).then_some(folder)
}

fn package_name(manifest: &str) -> Result<String> {
    let manifest = manifest.parse::<toml::Table>()?;
    manifest
        .get("package")
        .and_then(|package| package.get("name")?.as_str())
        .map(str::to_string)
        .context("the manifest names no package")
}

/// Reads the `:dep` commands of a notebook in this folder. A mistake in one is logged; the
/// kernel reports it where the command was run.
pub(in crate::notebook) async fn dependencies(
    commands: Vec<String>,
    notebook_folder: &Path,
    fs: &dyn Fs,
) -> BTreeMap<String, toml::Value> {
    let mut dependencies = BTreeMap::new();
    for command in commands {
        let dependency = match dependency_folder(&command) {
            Some(folder) => {
                let manifest = notebook_folder.join(folder).join("Cargo.toml");
                fs.load(&manifest)
                    .await
                    .and_then(|manifest| package_name(&manifest))
                    .map(|name| {
                        let path = local_path(notebook_folder, folder);
                        let value = toml::Table::from_iter([("path".to_string(), path)]);
                        (name, value.into())
                    })
            }
            None => parse_dependency(&command, notebook_folder),
        };
        if let Some((name, value)) = dependency.log_err() {
            dependencies.insert(name, value);
        }
    }
    dependencies
}

/// Reads a `:dep` command as evcxr does. Paths are relative to the notebook's folder.
fn parse_dependency(command: &str, notebook_folder: &Path) -> Result<(String, toml::Value)> {
    static DEPENDENCY: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new("^([^= ]+) *(?:= *(.+))?$").ok());
    let captures = DEPENDENCY
        .as_ref()
        .and_then(|regex| regex.captures(command))
        .with_context(|| format!("`{command}` names no crate"))?;
    let name = captures[1].to_string();
    let mut value = match captures.get(2) {
        Some(value) => format!("value = {}", value.as_str())
            .parse::<toml::Table>()?
            .remove("value")
            .context("the dependency has no value")?,
        None => toml::Value::String("*".to_string()),
    };
    if let Some(path) = value.get_mut("path")
        && let Some(relative) = path.as_str()
    {
        *path = local_path(notebook_folder, relative);
    }
    Ok((name, value))
}

fn local_path(notebook_folder: &Path, path: &str) -> toml::Value {
    toml::Value::String(notebook_folder.join(path).to_string_lossy().into_owned())
}

pub(in crate::notebook) fn manifest(
    name: &str,
    dependencies: BTreeMap<String, toml::Value>,
) -> Result<String> {
    let mut package = toml::Table::new();
    package.insert("name".into(), name.into());
    package.insert("version".into(), "0.0.0".into());
    package.insert("edition".into(), "2024".into());
    package.insert("publish".into(), false.into());
    let mut manifest = toml::Table::new();
    manifest.insert("package".into(), package.into());
    // Keeps Cargo from looking for a workspace in the folders above.
    manifest.insert("workspace".into(), toml::Table::new().into());
    manifest.insert(
        "dependencies".into(),
        dependencies.into_iter().collect::<toml::Table>().into(),
    );
    Ok(toml::to_string(&manifest)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(cells: &[&str]) -> NotebookSource {
        let syntax = Syntax::default();
        NotebookSource::new(
            cells
                .iter()
                .enumerate()
                .map(|(index, text)| (index, *text, &syntax)),
        )
    }

    #[test]
    fn test_offsets_map_between_cells_and_file() {
        let cells = [
            ":dep serde = \"1\"\n// note\nlet a = 1;",
            "!ls\nlet b = a; // end",
        ];
        let source = source(&cells);
        assert!(!source.text.contains(":dep") && !source.text.contains("!ls"));
        for (cell, needle) in [(0, "let a"), (0, "note"), (1, "b = a"), (1, "end")] {
            let offset = cells[cell].find(needle).unwrap();
            let in_file = source.offset_in_file(cell, offset).unwrap();
            assert!(source.text[in_file..].starts_with(needle), "{needle}");
            assert_eq!(
                source.range_in_cell(in_file..in_file + needle.len()),
                Some((cell, offset..offset + needle.len()))
            );
        }
        assert_eq!(source.offset_in_file(0, 3), None, "inside a command");
        assert_eq!(source.range_in_cell(0..3), None, "generated code");
        // A final comment must not hide what follows the cell.
        assert!(source.text.contains("// end\n;"));
    }

    #[test]
    fn test_range_past_the_cell_is_clipped() {
        let source = source(&["let a ="]);
        let start = source.offset_in_file(0, 6).unwrap();
        assert_eq!(source.range_in_cell(start..start + 5), None);
        assert_eq!(
            source.clipped_range_in_cell(start..start + 5),
            Some((0, 6..7))
        );
    }

    #[test]
    fn test_unfinished_cell_does_not_reach_the_next() {
        for (unfinished, expected) in [
            ("fn f() { g(", "fn f() { g(\n)};\n"),
            ("let s = \"text", "let s = \"text\";\n"),
            ("let s = r#\"text\"", "let s = r#\"text\"\"#;\n"),
            ("/* /* a */", "/* /* a */*/;\n"),
            ("let a = 1; }", "let a = 1; \n;\n"),
        ] {
            let source = source(&[unfinished, "let b = 1;"]);
            assert!(source.text.contains(expected), "{}", source.text);
            assert!(!source.unbalanced.is_empty());
            assert!(source.unbalanced.iter().all(|entry| entry.cell == 0));
            assert_eq!(Balance::of(&source.text), Balance::default());
        }
    }

    #[test]
    fn test_brackets_in_text_are_not_brackets() {
        for code in [
            "let a = '('; let b = '\\''; let c = '\\u{28}';",
            "fn f<'a>(x: &'a str) -> &'a str { x }",
            "let s = \"(\\\"[\"; // {",
            "let s = r##\"(\"# {\"##; let r#type = 1;",
            "/* ( /* [ */ { */ let é = 'é';",
        ] {
            assert_eq!(Balance::of(code), Balance::default(), "{code}");
        }
    }

    #[test]
    fn test_dependencies() {
        let text = ":dep serde = { version = \"1\", features = [\"derive\"] }\n:dep itoa\n\
            :efmt json\n:dep local = { path = \"../local\" }\nlet a = 1;\n:dep ignored";
        let commands = dependency_commands(text);
        assert_eq!(commands.len(), 3);
        let dependencies = commands
            .iter()
            .map(|command| parse_dependency(command, Path::new("/notes")).unwrap())
            .collect::<BTreeMap<_, _>>();
        let manifest = manifest("cells", dependencies)
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        let dependencies = &manifest["dependencies"];
        assert_eq!(
            dependencies["serde"]["features"][0].as_str(),
            Some("derive")
        );
        assert_eq!(dependencies["itoa"].as_str(), Some("*"));
        assert_eq!(
            dependencies["local"]["path"].as_str(),
            Path::new("/notes").join("../local").to_str()
        );

        assert!(parse_dependency("serde = {", Path::new("/")).is_err());
        assert_eq!(dependency_folder("../my-crate"), Some("../my-crate"));
        assert_eq!(dependency_folder("serde = \"1\""), None);
        assert_eq!(package_name("[package]\nname = \"a\"").unwrap(), "a");
    }
}
