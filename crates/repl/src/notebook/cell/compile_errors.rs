//! What rustc knows about a cell that did not compile: where each error is, what its code
//! means, and the edits that would fix it.
//!
//! evcxr puts a cell's code in a file of its own, `src/lib.rs`, and reports positions
//! there. It copies the lines unchanged, so a line's text says where in the cell it is.

use serde::Deserialize;
use std::ops::Range;

#[derive(Clone, Debug, PartialEq)]
pub(in crate::notebook) struct CompileError {
    pub(super) message: String,
    pub(super) code: Option<String>,
    /// rustc's description of the code, in Markdown.
    pub(super) explanation: Option<String>,
    /// Where the error is in the cell, in bytes. `None` if it is in code evcxr wrote.
    pub(super) range: Option<Range<usize>>,
    pub(super) fixes: Vec<Fix>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Fix {
    pub(super) title: String,
    pub(super) edits: Vec<(Range<usize>, String)>,
}

#[derive(Deserialize)]
struct Diagnostic {
    message: String,
    code: Option<DiagnosticCode>,
    #[serde(default)]
    spans: Vec<Span>,
    #[serde(default)]
    children: Vec<Diagnostic>,
}

#[derive(Deserialize)]
struct DiagnosticCode {
    code: String,
    explanation: Option<String>,
}

/// Lines and columns count from one, and columns are in characters.
#[derive(Deserialize)]
struct Span {
    file_name: String,
    is_primary: bool,
    line_start: usize,
    line_end: usize,
    column_start: usize,
    column_end: usize,
    text: Vec<SpanLine>,
    suggested_replacement: Option<String>,
    suggestion_applicability: Option<String>,
    expansion: Option<Expansion>,
}

#[derive(Deserialize)]
struct SpanLine {
    text: String,
}

#[derive(Deserialize)]
struct Expansion {
    span: Box<Span>,
}

impl Span {
    /// The part of the cell's own code that this is about, rather than the inside of a
    /// macro it calls.
    fn in_cell_code(&self) -> Option<&Span> {
        if self.file_name.ends_with("lib.rs") {
            return Some(self);
        }
        self.expansion.as_ref()?.span.in_cell_code()
    }

    fn position(&self) -> (usize, usize, usize, usize) {
        (
            self.line_start,
            self.column_start,
            self.line_end,
            self.column_end,
        )
    }

    /// Finds the span in the cell. `likely_lines` settle which of several equal lines it is.
    fn locate(&self, source: &str, likely_lines: &[usize]) -> Option<Range<usize>> {
        let first = &self.text.first()?.text;
        let last = &self.text.last()?.text;
        let height = self.line_end.checked_sub(self.line_start)?;
        let lines = lines_with_offsets(source).collect::<Vec<_>>();
        let matching = (0..lines.len())
            .filter_map(|index| {
                let start = position_in_line(lines.get(index)?, first, self.column_start)?;
                let end = position_in_line(lines.get(index + height)?, last, self.column_end)?;
                (start <= end).then_some((index + 1, start..end))
            })
            .collect::<Vec<_>>();
        matching
            .iter()
            .find(|(line, _)| likely_lines.contains(line))
            .or(matching.first())
            .map(|(_, range)| range.clone())
    }
}

fn lines_with_offsets(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut start = 0;
    source.split('\n').map(move |line| {
        let line_start = start;
        start += line.len() + 1;
        (line_start, line)
    })
}

/// The offset of a column of `reported`, which evcxr copied from this line, or from a part
/// of it if the line has several statements.
fn position_in_line(line: &(usize, &str), reported: &str, column: usize) -> Option<usize> {
    let (line_start, line) = line;
    let code = reported.trim();
    if code.is_empty() {
        return None;
    }
    let indentation = reported.len() - reported.trim_start().len();
    let column = reported
        .char_indices()
        .nth(column.checked_sub(1)?)
        .map_or(reported.len(), |(offset, _)| offset);
    let code_start = line.find(code)?;
    let offset = code_start + column.saturating_sub(indentation).min(code.len());
    Some(line_start + offset)
}

/// Reads rustc's errors, one JSON object per line, about a cell with this source.
/// `traceback` is what evcxr printed for them. It quotes the lines with their numbers.
pub(in crate::notebook) fn parse(
    diagnostics: &str,
    source: &str,
    traceback: &str,
) -> Vec<CompileError> {
    let likely_lines = quoted_lines(traceback);
    diagnostics
        .lines()
        .filter_map(|line| serde_json::from_str::<Diagnostic>(line).ok())
        .map(|diagnostic| {
            let range = diagnostic
                .spans
                .iter()
                .filter(|span| span.is_primary)
                .filter_map(Span::in_cell_code)
                .find_map(|span| span.locate(source, &likely_lines));
            let mut fixes = Vec::new();
            for child in &diagnostic.children {
                for fix in fixes_of(child, source, &likely_lines) {
                    if !fixes.contains(&fix) {
                        fixes.push(fix);
                    }
                }
            }
            let (code, explanation) = match diagnostic.code {
                Some(code) => (
                    Some(code.code),
                    code.explanation.as_deref().map(readable_explanation),
                ),
                None => (None, None),
            };
            CompileError {
                message: diagnostic.message,
                code,
                explanation,
                range,
                fixes,
            }
        })
        .collect()
}

/// The line numbers in the left margin of evcxr's report.
fn quoted_lines(traceback: &str) -> Vec<usize> {
    traceback
        .lines()
        .filter_map(|line| {
            let mut plain = String::new();
            let mut characters = line.chars();
            while let Some(character) = characters.next() {
                if character == '\u{1b}' {
                    characters.by_ref().find(|character| *character == 'm');
                } else {
                    plain.push(character);
                }
            }
            plain.split_once('│')?.0.trim().parse().ok()
        })
        .collect()
}

fn fixes_of(help: &Diagnostic, source: &str, likely_lines: &[usize]) -> Vec<Fix> {
    let suggestions = help
        .spans
        .iter()
        .filter_map(|span| {
            let is_complete = matches!(
                span.suggestion_applicability.as_deref(),
                Some("MachineApplicable" | "MaybeIncorrect")
            );
            Some((
                span,
                span.suggested_replacement
                    .as_ref()
                    .filter(|_| is_complete)?,
            ))
        })
        .collect::<Vec<_>>();
    if suggestions.len() != help.spans.len() {
        return Vec::new();
    }
    let edit = |(span, replacement): &(&Span, &String)| {
        if let Some(range) = span.locate(source, likely_lines) {
            return Some((range, replacement.to_string()));
        }
        // rustc wants an import at the top of the file, above what evcxr put there.
        let start = first_line_of_code(source);
        replacement
            .starts_with("use ")
            .then(|| (start..start, format!("{}\n", replacement.trim_end())))
    };
    let title = |replacement: &str, is_choice: bool| {
        let replacement = replacement.trim();
        if replacement.starts_with("use ") {
            return format!("Add `{replacement}`");
        }
        let mut message = help.message.trim_end_matches(':').to_string();
        if let Some(first) = message.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        if is_choice {
            message = format!("{message}: `{replacement}`");
        }
        message
    };

    // Several replacements for the same code are a choice between them. Replacements in
    // different places belong together.
    let is_choice = suggestions.len() > 1
        && suggestions
            .windows(2)
            .all(|pair| pair[0].0.position() == pair[1].0.position());
    if is_choice {
        suggestions
            .iter()
            .filter_map(|suggestion| {
                Some(Fix {
                    title: title(suggestion.1, true),
                    edits: vec![edit(suggestion)?],
                })
            })
            .collect()
    } else {
        let Some(first) = suggestions.first() else {
            return Vec::new();
        };
        suggestions
            .iter()
            .map(edit)
            .collect::<Option<Vec<_>>>()
            .map(|mut edits| {
                edits.sort_by_key(|(range, _)| (range.start, range.end));
                Fix {
                    title: title(first.1, false),
                    edits,
                }
            })
            .into_iter()
            .collect()
    }
}

/// Past the `:dep` and shell commands, which evcxr accepts only at the top of a cell.
fn first_line_of_code(source: &str) -> usize {
    lines_with_offsets(source)
        .find(|(_, line)| {
            let line = line.trim_start();
            !line.is_empty() && !line.starts_with([':', '!'])
        })
        .map_or(source.len(), |(start, _)| start)
}

/// Leaves out what rustc's explanations have only for its own tests: the options of the
/// examples, and the lines that rustdoc hides.
fn readable_explanation(explanation: &str) -> String {
    let mut readable = String::new();
    let mut in_code = false;
    for line in explanation.lines() {
        if let Some(options) = line.strip_prefix("```") {
            in_code = !in_code;
            let is_text = options.starts_with("text") || options.starts_with("none");
            readable.push_str(if in_code && !is_text {
                "```rust"
            } else {
                "```"
            });
        } else if in_code && (line == "#" || line.starts_with("# ")) {
            continue;
        } else {
            readable.push_str(line);
        }
        readable.push('\n');
    }
    readable
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn span(line: usize, columns: Range<usize>, text: &str) -> Value {
        json!({
            "file_name": "src/lib.rs", "is_primary": true, "expansion": null,
            "line_start": line, "line_end": line,
            "column_start": columns.start, "column_end": columns.end,
            "text": [{ "text": text }],
            "suggested_replacement": null, "suggestion_applicability": null,
        })
    }

    fn suggestion(mut span: Value, replacement: &str) -> Value {
        span["suggested_replacement"] = replacement.into();
        span["suggestion_applicability"] = "MaybeIncorrect".into();
        span
    }

    fn error(spans: Vec<Value>, children: Vec<(&str, Vec<Value>)>) -> String {
        let children = children
            .into_iter()
            .map(|(message, spans)| json!({ "message": message, "code": null, "spans": spans }))
            .collect::<Vec<_>>();
        json!({
            "message": "it is wrong", "code": { "code": "E0001", "explanation": null },
            "spans": spans, "children": children,
        })
        .to_string()
    }

    fn apply(fix: &Fix, source: &str) -> String {
        let mut fixed = source.to_string();
        for (range, replacement) in fix.edits.iter().rev() {
            fixed.replace_range(range.clone(), replacement);
        }
        fixed
    }

    #[test]
    fn test_errors_are_found_in_the_cell() {
        let source = ":dep a\nlet é = 1; let s: String = é.len();\n  foo(1)";
        let diagnostics = [
            error(vec![span(94, 17..24, "let s: String = é.len();")], vec![]),
            error(vec![span(112, 3..6, "  foo(1)")], vec![]),
            error(vec![span(3, 1..4, "fn written_by_evcxr() {")], vec![]),
        ]
        .join("\n");
        let found = parse(&diagnostics, source, "")
            .into_iter()
            .map(|error| error.range.map(|range| &source[range]))
            .collect::<Vec<_>>();
        assert_eq!(found, [Some("é.len()"), Some("foo"), None]);
    }

    #[test]
    fn test_the_report_tells_equal_lines_apart() {
        let source = "x = 1;\nfoo();\nfoo();";
        let diagnostics = error(vec![span(50, 1..4, "foo();")], vec![]);
        let report = " \u{1b}[38;5;246m3 │\u{1b}[0m foo();";
        assert_eq!(parse(&diagnostics, source, report)[0].range, Some(14..17));
        assert_eq!(parse(&diagnostics, source, "")[0].range, Some(7..10));
    }

    #[test]
    fn test_an_error_in_a_macro_is_where_the_macro_is_called() {
        let mut inside = span(900, 1..2, "$crate::format()");
        inside["file_name"] = "/rustc/library/std/src/macros.rs".into();
        inside["expansion"] = json!({ "span": span(18, 1..5, "log!(p);") });
        let found = parse(&error(vec![inside], vec![]), "log!(p);", "");
        assert_eq!(found[0].range, Some(0..4));
    }

    #[test]
    fn test_fixes() {
        let source = ":dep a\nlet m = Map::new();\nlet s = f(m.y);";
        let line = "let s = f(m.y);";
        let top = span(2, 1..1, "#[unsafe(no_mangle)]");
        let diagnostics = error(
            vec![span(5, 9..12, "let m = Map::new();")],
            vec![
                ("no edits", vec![]),
                (
                    "consider importing one of these",
                    vec![
                        suggestion(top.clone(), "use a::Map;\n\n"),
                        suggestion(top, "use b::Map;\n\n"),
                    ],
                ),
                (
                    "a field with a similar name exists",
                    vec![suggestion(span(6, 13..14, line), "x")],
                ),
                (
                    "wrap the value:",
                    vec![
                        suggestion(span(6, 14..14, line), ")"),
                        suggestion(span(6, 11..11, line), "Some("),
                    ],
                ),
            ],
        );
        let fixes = &parse(&diagnostics, source, "")[0].fixes;
        let fixed = fixes
            .iter()
            .map(|fix| (fix.title.as_str(), apply(fix, source)))
            .collect::<Vec<_>>();
        let expected = [
            (
                "Add `use a::Map;`",
                ":dep a\nuse a::Map;\nlet m = Map::new();\nlet s = f(m.y);",
            ),
            (
                "Add `use b::Map;`",
                ":dep a\nuse b::Map;\nlet m = Map::new();\nlet s = f(m.y);",
            ),
            (
                "A field with a similar name exists",
                ":dep a\nlet m = Map::new();\nlet s = f(m.x);",
            ),
            (
                "Wrap the value",
                ":dep a\nlet m = Map::new();\nlet s = f(Some(m.y));",
            ),
        ];
        assert_eq!(fixed.len(), expected.len());
        for ((title, text), (expected_title, expected_text)) in fixed.iter().zip(expected) {
            assert_eq!((*title, text.as_str()), (expected_title, expected_text));
        }
    }

    #[test]
    fn test_incomplete_suggestions_are_not_offered() {
        let mut placeholder = suggestion(span(5, 1..2, "f();"), "/* value */");
        placeholder["suggestion_applicability"] = "HasPlaceholders".into();
        let diagnostics = error(vec![], vec![("provide the argument", vec![placeholder])]);
        assert!(parse(&diagnostics, "f();", "")[0].fixes.is_empty());
    }

    #[test]
    fn test_explanations_lose_what_is_for_rustc() {
        assert_eq!(
            readable_explanation(
                "Wrong:\n\n```compile_fail,E0425\n# fn main() {\nx;\n#[derive(A)]\n# }\n```\n# Title"
            ),
            "Wrong:\n\n```rust\nx;\n#[derive(A)]\n```\n# Title\n"
        );
    }
}
