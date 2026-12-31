//! A panel beside the cells: the variables of a Rust kernel, or the places where a name is
//! used in the notebook.

use super::*;
use editor::Editor;
use language::{Buffer, Point, ToPoint as _};
use ui::{ListItem, ListItemSpacing};
use workspace::notifications::DetachAndPromptErr as _;

const WIDTH: Pixels = px(280.);

pub(super) enum SidePanel {
    Variables,
    References {
        name: SharedString,
        references: Vec<Reference>,
    },
}

pub(super) struct Reference {
    buffer: Entity<Buffer>,
    range: std::ops::Range<Point>,
    /// Where it is, for the user.
    place: SharedString,
    line: SharedString,
}

impl NotebookEditor {
    pub(super) fn shows_variables(&self) -> bool {
        matches!(self.side_panel, Some(SidePanel::Variables))
    }

    pub(super) fn toggle_variables(&mut self, cx: &mut Context<Self>) {
        if self.shows_variables() {
            self.side_panel = None;
        } else {
            self.side_panel = Some(SidePanel::Variables);
            self.list_variables();
        }
        cx.notify();
    }

    /// Lists the uses of the name at the cursor. The editor's own list opens files, which
    /// cells are not.
    pub(super) fn capture_find_references(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Cell::Code(cell)) = self.get_selected_cell() else {
            return;
        };
        let editor = cell.read(cx).editor().clone();
        if !editor.focus_handle(cx).is_focused(window) {
            return;
        }
        let Some((buffer, position)) = editor.update(cx, |editor, cx| {
            let head = editor.selections.newest_anchor().head();
            editor.buffer().read(cx).text_anchor_for_position(head, cx)
        }) else {
            return;
        };
        cx.stop_propagation();
        let snapshot = buffer.read(cx).snapshot();
        let (word, _) = snapshot.surrounding_word(position, None);
        let name = snapshot.text_for_range(word).collect::<String>().into();
        let locations = self.rust_analysis.update(cx, |analysis, cx| {
            analysis.references(&buffer, position, cx)
        });
        cx.spawn_in(window, async move |this, cx| {
            let locations = locations.await?;
            this.update(cx, |this, cx| {
                let references = locations
                    .into_iter()
                    .map(|location| this.describe(location, cx))
                    .collect();
                this.side_panel = Some(SidePanel::References { name, references });
                cx.notify();
            })
        })
        .detach_and_prompt_err(
            "Could not find the references",
            window,
            cx,
            |error, _, _| Some(format!("{error:#}")),
        );
    }

    fn describe(&self, location: language::Location, cx: &App) -> Reference {
        let buffer = location.buffer.read(cx);
        let range = location.range.start.to_point(buffer)..location.range.end.to_point(buffer);
        let line = buffer
            .text_for_range(
                Point::new(range.start.row, 0)
                    ..Point::new(range.start.row, buffer.line_len(range.start.row)),
            )
            .collect::<String>();
        let cell = self.cell_order.iter().position(|id| {
            self.cell_map
                .get(id)
                .and_then(|cell| cell.editor(cx))
                .and_then(|editor| editor.read(cx).buffer().read(cx).as_singleton())
                .is_some_and(|cell| cell == location.buffer)
        });
        let place = match (cell, buffer.file()) {
            (Some(index), _) => format!("Cell {}", index + 1),
            (None, Some(file)) => file.file_name(cx).to_string(),
            (None, None) => String::new(),
        };
        Reference {
            place: format!("{place}, line {}", range.start.row + 1).into(),
            line: line.trim().to_string().into(),
            range,
            buffer: location.buffer,
        }
    }

    fn open_reference(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(SidePanel::References { references, .. }) = &self.side_panel else {
            return;
        };
        let Some(reference) = references.get(index) else {
            return;
        };
        let (buffer, range) = (reference.buffer.clone(), reference.range.clone());
        let is_in_cell = self.rust_analysis.update(cx, |analysis, cx| {
            analysis.reveal(&buffer, range.clone(), window, cx)
        });
        if is_in_cell {
            return;
        }
        let Some((workspace, _)) = self.workspace.clone() else {
            return;
        };
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let editor = workspace.open_project_item::<Editor>(
                        None, buffer, true, true, false, false, window, cx,
                    );
                    editor.update(cx, |editor, cx| {
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_ranges([range.start..range.start])
                        });
                    });
                })
                .log_err();
        });
    }

    pub(super) fn render_side_panel(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (title, empty, rows) = match self.side_panel.as_ref()? {
            SidePanel::Variables => (
                "Variables".to_string(),
                match self.kernel {
                    Kernel::RunningKernel(_) => "No variables yet. Run a cell that has a `let`.",
                    _ => "The kernel is not running.",
                },
                self.rust_kernel
                    .variables
                    .iter()
                    .enumerate()
                    .map(|(index, variable)| {
                        ListItem::new(("variable", index))
                            .spacing(ListItemSpacing::Sparse)
                            .tooltip(Tooltip::text(format!(
                                "{}: {}",
                                variable.name, variable.kind
                            )))
                            .child(
                                v_flex()
                                    .w_full()
                                    .child(
                                        Label::new(variable.name.clone())
                                            .buffer_font(cx)
                                            .truncate(),
                                    )
                                    .child(
                                        Label::new(variable.kind.clone())
                                            .buffer_font(cx)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate(),
                                    ),
                            )
                    })
                    .collect::<Vec<_>>(),
            ),
            SidePanel::References { name, references } => (
                match references.len() {
                    1 => format!("1 reference to {name}"),
                    count => format!("{count} references to {name}"),
                },
                "None were found. rust-analyzer may still be loading the notebook.",
                references
                    .iter()
                    .enumerate()
                    .map(|(index, reference)| {
                        ListItem::new(("reference", index))
                            .spacing(ListItemSpacing::Sparse)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_reference(index, window, cx)
                            }))
                            .child(
                                v_flex()
                                    .w_full()
                                    .child(
                                        Label::new(reference.line.clone())
                                            .buffer_font(cx)
                                            .truncate(),
                                    )
                                    .child(
                                        Label::new(reference.place.clone())
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    ),
                            )
                    })
                    .collect(),
            ),
        };
        let is_empty = rows.is_empty();
        Some(
            v_flex()
                .flex_none()
                .w(WIDTH)
                .h_full()
                .border_l_1()
                .border_color(cx.theme().colors().border)
                .child(
                    h_flex()
                        .justify_between()
                        .px_2()
                        .py_1()
                        .border_b_1()
                        .border_color(cx.theme().colors().border)
                        .child(Label::new(title).truncate())
                        .child(
                            IconButton::new("close-side-panel", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Close"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.side_panel = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    v_flex()
                        .id("side-panel-rows")
                        .flex_1()
                        .overflow_y_scroll()
                        .when(is_empty, |this| {
                            this.p_2().child(Label::new(empty).color(Color::Muted))
                        })
                        .children(rows),
                ),
        )
    }
}
