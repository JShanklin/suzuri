//! The button in the gutter that deletes a cell.

use super::*;
use gpui::AnyWindowHandle;
use ui::Tooltip;

/// Asks the notebook, which owns the cells, to delete the one that emits it. The window is
/// the one that was clicked in.
pub(in crate::notebook) struct DeleteRequested(pub(in crate::notebook) AnyWindowHandle);

impl EventEmitter<DeleteRequested> for CodeCell {}
impl EventEmitter<DeleteRequested> for MarkdownCell {}

pub(super) fn delete_button<T: EventEmitter<DeleteRequested> + 'static>(
    cx: &Context<T>,
) -> IconButton {
    IconButton::new("delete-cell", IconName::Trash)
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted)
        .shape(IconButtonShape::Square)
        .tooltip(Tooltip::text("Delete Cell"))
        .on_click(cx.listener(|_, _, window, cx| {
            cx.emit(DeleteRequested(window.window_handle()));
        }))
}
