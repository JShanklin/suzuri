//! What is particular to running a Rust cell: calling the `main` it defines, and telling
//! the time it took to compile from the time it ran.

use std::time::{Duration, SystemTime};

use gpui::Context;
use language::BufferSnapshot;
use regex::Regex;
use std::sync::LazyLock;
use ui::{Tooltip, prelude::*};

use super::{CellEvent, CodeCell};

/// The call that would run the `main` function a cell defines, unless the cell has one.
/// Unlike a program, a notebook only runs what is called.
fn missing_main_call(snapshot: &BufferSnapshot) -> Option<String> {
    static CALL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\bmain\s*\(").ok());

    if snapshot.language()?.name() != "Rust" {
        return None;
    }
    let text = snapshot.text();
    if !text.contains("fn main") {
        return None;
    }
    let layer = snapshot.syntax_layers().next()?;
    let root = layer.node();
    let mut main = None;
    let mut attributes = String::new();
    for index in 0..root.named_child_count() {
        let node = root.named_child(index as u32)?;
        let code = text.get(node.byte_range())?;
        match node.kind() {
            "attribute_item" => {
                attributes.push_str(code);
                continue;
            }
            "function_item" => {
                let name = node.child_by_field_name("name")?;
                if text.get(name.byte_range()) == Some("main") {
                    main = Some((node, attributes.clone()));
                }
            }
            "line_comment" | "block_comment" => continue,
            _ if CALL.as_ref()?.is_match(code) => return None,
            _ => {}
        }
        attributes.clear();
    }
    let (main, attributes) = main?;
    if main
        .child_by_field_name("parameters")
        .is_some_and(|parameters| parameters.named_child_count() > 0)
    {
        return None;
    }
    let before_name =
        text.get(main.start_byte()..main.child_by_field_name("name")?.start_byte())?;
    let returns_result = main
        .child_by_field_name("return_type")
        .and_then(|kind| text.get(kind.byte_range()))
        .is_some_and(|kind| kind.contains("Result"));
    // `#[tokio::main]` and the like make it an ordinary function.
    let is_async = before_name.contains("async") && !attributes.contains("main");
    Some(format!(
        "main(){}{};",
        if is_async { ".await" } else { "" },
        if returns_result { "?" } else { "" },
    ))
}

impl CodeCell {
    fn missing_main_call(&self, cx: &App) -> Option<String> {
        let buffer = self.editor.read(cx).buffer().read(cx).as_singleton()?;
        let buffer = buffer.read(cx);
        // Copying the snapshot at every frame is cheap, but not looking is cheaper.
        if buffer.language()?.name() != "Rust" {
            return None;
        }
        missing_main_call(&buffer.snapshot())
    }

    /// The code to send to the kernel, and what is remembered about the run.
    pub(in crate::notebook) fn code_to_run(&mut self, cx: &App) -> String {
        let source = self.current_source(cx);
        if std::mem::take(&mut self.runs_main)
            && let Some(call) = self.missing_main_call(cx)
        {
            return format!("{source}\n{call}");
        }
        source
    }

    pub(super) fn render_run_main_button(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if self.is_executing {
            return None;
        }
        let call = self.missing_main_call(cx)?;
        Some(
            div().debug_selector(|| format!("run-main-{}", self.id)).child(
                Button::new("run-main", "Run main()")
                    .label_size(LabelSize::XSmall)
                    .start_icon(Icon::new(IconName::PlayFilled).size(IconSize::XSmall))
                    .tooltip(Tooltip::text(format!(
                        "Run this cell and then `{call}`. A notebook does not call main() by itself."
                    )))
                    .on_click(cx.listener(|cell, _, _, cx| {
                        cell.runs_main = true;
                        cx.emit(CellEvent::Run(cell.id.clone()));
                    })),
            ),
        )
    }

    /// When the kernel started on the cell's last run.
    pub(in crate::notebook) fn began_at(&self) -> Option<SystemTime> {
        self.progress.began_at
    }

    pub(in crate::notebook) fn set_compiled_at(
        &mut self,
        compiled_at: SystemTime,
        ended_at: SystemTime,
        cx: &mut Context<Self>,
    ) {
        let Some(began_at) = self.progress.began_at else {
            return;
        };
        if let (Ok(compile_time), Ok(run_time)) = (
            compiled_at.duration_since(began_at),
            ended_at.duration_since(compiled_at),
        ) {
            self.progress.compile_and_run_time = Some((compile_time, run_time));
            cx.notify();
        }
    }

    pub(super) fn finished_label(&self, duration: Duration) -> String {
        match self.progress.compile_and_run_time {
            Some((compile_time, run_time)) => format!(
                "Compiled in {}, ran in {}",
                Self::format_duration(compile_time),
                Self::format_duration(run_time)
            ),
            None => Self::format_duration(duration),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use language::{Buffer, rust_lang};

    #[gpui::test]
    fn test_the_call_a_cell_lacks(cx: &mut TestAppContext) {
        for (source, expected) in [
            ("fn main() { f(); }", Some("main();")),
            ("fn main() {}\n// main()", Some("main();")),
            (
                "fn main() -> Result<(), String> { Ok(()) }",
                Some("main()?;"),
            ),
            ("async fn main() {}", Some("main().await;")),
            ("#[tokio::main]\nasync fn main() {}", Some("main();")),
            ("fn main() {}\nmain();", None),
            ("fn main() {}\nlet a = main ();", None),
            ("fn main(a: i32) {}", None),
            ("mod a { fn main() {} }", None),
            ("fn mainly() {}", None),
        ] {
            let buffer = cx.new(|cx| Buffer::local(source, cx).with_language(rust_lang(), cx));
            cx.run_until_parked();
            let call = buffer.read_with(cx, |buffer, _| missing_main_call(&buffer.snapshot()));
            assert_eq!(call.as_deref(), expected, "{source}");
        }
    }
}
