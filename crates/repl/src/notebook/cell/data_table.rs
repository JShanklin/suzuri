//! A table of data that can be sorted by a column and scrolled, for results with many
//! rows. Only the rows on screen are laid out.

use std::{cmp::Ordering, ops::Range, rc::Rc};

use gpui::{Div, ScrollHandle, Stateful, UniformListScrollHandle, uniform_list};
use jupyter_protocol::media::datatable::TabularDataResource;
use serde_json::Value;
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{ScrollAxes, Scrollbars, Tooltip, WithScrollbar as _, prelude::*};

/// How many rows are shown at once.
const VISIBLE_ROWS: usize = 15;
/// Longer values are cut off, in characters. The tooltip has the whole value.
const MAX_COLUMN_WIDTH: usize = 40;
/// Room for the arrow that shows how the table is sorted.
const SORT_ARROW_WIDTH: Pixels = px(18.);

#[derive(Debug, Default, PartialEq)]
pub(super) struct TableData {
    columns: Vec<TableColumn>,
    rows: Vec<Vec<SharedString>>,
    /// How many rows the data has, of which `rows` may be only some.
    total_rows: usize,
}

#[derive(Debug, PartialEq)]
struct TableColumn {
    name: SharedString,
    kind: Option<SharedString>,
}

impl TableData {
    /// Reads a data frame as polars prints it. `None` for any other text.
    pub(super) fn from_polars(text: &str) -> Option<Self> {
        let mut lines = text.trim().lines();
        let shape = lines.next()?.strip_prefix("shape: (")?.strip_suffix(')')?;
        let (row_count, column_count) = shape.split_once(", ")?;
        // Rust and Python group the digits differently.
        let count = |digits: &str| digits.replace([',', '_'], "").parse::<usize>().ok();
        let (total_rows, column_count) = (count(row_count)?, count(column_count)?);
        lines.next()?.strip_prefix('┌')?;

        let cells = |line: &str| {
            let line = line.strip_prefix('│')?.strip_suffix('│')?;
            Some(
                line.split('┆')
                    .map(|cell| SharedString::from(cell.trim().to_string()))
                    .collect::<Vec<_>>(),
            )
        };
        let mut header = Vec::new();
        for line in lines.by_ref() {
            if line.starts_with('╞') {
                break;
            }
            header.push(cells(line)?);
        }
        // A name, a dashed line and a type. Polars wraps names that are too long.
        let [names, _, kinds] = header.as_slice() else {
            return None;
        };
        let columns = names
            .iter()
            .zip(kinds)
            .map(|(name, kind)| TableColumn {
                name: name.clone(),
                kind: Some(kind.clone()),
            })
            .collect::<Vec<_>>();

        let mut rows = Vec::new();
        let mut rows_left_out = false;
        for line in lines {
            if line.starts_with('└') {
                break;
            }
            let row = cells(line)?;
            if row.len() != columns.len() {
                return None;
            }
            if !rows_left_out && row.iter().all(|cell| cell == "…") {
                rows_left_out = true;
            } else {
                rows.push(row);
            }
        }
        // Otherwise a value was wrapped over several lines, or columns were left out.
        let is_whole = columns.len() == column_count && (rows_left_out || rows.len() == total_rows);
        is_whole.then_some(Self {
            columns,
            rows,
            total_rows,
        })
    }

    pub(super) fn from_resource(table: &TabularDataResource) -> Option<Self> {
        let rows = table.data.as_ref()?;
        let fields = &table.schema.fields;
        let rows = rows
            .iter()
            .map(|row| {
                fields
                    .iter()
                    .map(|field| {
                        SharedString::from(match row.get(&field.name) {
                            Some(Value::String(text)) => text.clone(),
                            Some(Value::Null) | None => String::new(),
                            Some(value) => value.to_string(),
                        })
                    })
                    .collect()
            })
            .collect::<Vec<_>>();
        Some(Self {
            columns: fields
                .iter()
                .map(|field| TableColumn {
                    name: field.name.clone().into(),
                    kind: None,
                })
                .collect(),
            total_rows: rows.len(),
            rows,
        })
    }

    /// The order of the rows when sorted by a column. Missing values come last either way.
    fn sorted(&self, sort: Option<Sort>) -> Vec<usize> {
        let mut order = (0..self.rows.len()).collect::<Vec<_>>();
        let Some(sort) = sort else {
            return order;
        };
        let value = |row: usize| -> &str {
            self.rows
                .get(row)
                .and_then(|row| row.get(sort.column))
                .map_or("", |value| value.as_ref())
        };
        order.sort_by(|left, right| {
            let (left, right) = (value(*left), value(*right));
            match (is_missing(left), is_missing(right)) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    let order = match (number(left), number(right)) {
                        (Some(left), Some(right)) => left.total_cmp(&right),
                        // Numbers before text, so that the order is one and the same
                        // however a mixed column starts out.
                        (Some(_), None) => Ordering::Less,
                        (None, Some(_)) => Ordering::Greater,
                        (None, None) => left.cmp(right),
                    };
                    if sort.descending {
                        order.reverse()
                    } else {
                        order
                    }
                }
            }
        });
        order
    }

    /// Whether to align a column to the right.
    fn is_numeric(&self, column: usize) -> bool {
        let mut values = self
            .rows
            .iter()
            .filter_map(|row| row.get(column))
            .filter(|value| !is_missing(value))
            .peekable();
        values.peek().is_some() && values.all(|value| number(value).is_some())
    }

    /// The most characters a column has in one cell, within limits.
    fn width_in_characters(&self, index: usize) -> usize {
        let header = self.columns.get(index).map_or(0, |column| {
            let kind = column
                .kind
                .as_ref()
                .map_or(0, |kind| kind.chars().count() + 1);
            column.name.chars().count() + kind
        });
        self.rows
            .iter()
            .filter_map(|row| row.get(index))
            .map(|value| value.chars().count())
            .fold(header, usize::max)
            .clamp(1, MAX_COLUMN_WIDTH)
    }
}

fn is_missing(value: &str) -> bool {
    matches!(value, "" | "null" | "NaN")
}

fn number(value: &str) -> Option<f64> {
    value.replace('_', "").parse().ok()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sort {
    column: usize,
    descending: bool,
}

pub(super) struct DataTable {
    data: Rc<TableData>,
    /// For each column, its width in characters and whether it has numbers.
    layout: Vec<(usize, bool)>,
    sort: Option<Sort>,
    order: Vec<usize>,
    rows_scroll: UniformListScrollHandle,
    columns_scroll: ScrollHandle,
}

impl DataTable {
    pub(super) fn new(data: TableData) -> Self {
        Self {
            layout: (0..data.columns.len())
                .map(|column| (data.width_in_characters(column), data.is_numeric(column)))
                .collect(),
            order: data.sorted(None),
            data: Rc::new(data),
            sort: None,
            rows_scroll: UniformListScrollHandle::new(),
            columns_scroll: ScrollHandle::new(),
        }
    }

    /// Sorts by a column, then the other way, then not at all.
    fn toggle_sort(&mut self, column: usize, cx: &mut Context<Self>) {
        self.sort = match self.sort {
            Some(sort) if sort.column == column && sort.descending => None,
            Some(sort) if sort.column == column => Some(Sort {
                column,
                descending: true,
            }),
            _ => Some(Sort {
                column,
                descending: false,
            }),
        };
        self.order = self.data.sorted(self.sort);
        cx.notify();
    }

    fn cell(width: Pixels, is_numeric: bool, cx: &App) -> Div {
        h_flex()
            .flex_none()
            .w(width)
            .h_full()
            .px_2()
            .border_r_1()
            .border_color(cx.theme().colors().border_variant)
            .when(is_numeric, |this| this.justify_end())
    }

    fn render_header(&self, widths: &[Pixels], cx: &mut Context<Self>) -> Div {
        h_flex().h_full().children(
            self.data
                .columns
                .iter()
                .zip(widths)
                .zip(&self.layout)
                .enumerate()
                .map(|(index, ((column, width), (_, is_numeric)))| {
                    let arrow = self.sort.filter(|sort| sort.column == index).map(|sort| {
                        if sort.descending {
                            IconName::ArrowDown
                        } else {
                            IconName::ArrowUp
                        }
                    });
                    Self::cell(*width, *is_numeric, cx)
                        .id(("column", index))
                        .debug_selector(|| format!("table-column-{index}"))
                        .gap_1()
                        .cursor_pointer()
                        .hover(|this| this.bg(cx.theme().colors().element_hover))
                        .tooltip(Tooltip::text(format!("Sort by {}", column.name)))
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_sort(index, cx)))
                        .child(
                            div()
                                .truncate()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child(column.name.clone()),
                        )
                        .children(column.kind.clone().map(|kind| {
                            div()
                                .flex_none()
                                .text_color(cx.theme().colors().text_muted)
                                .child(kind)
                        }))
                        .children(arrow.map(|arrow| {
                            Icon::new(arrow).size(IconSize::XSmall).color(Color::Accent)
                        }))
                }),
        )
    }

    fn render_rows(
        &self,
        range: Range<usize>,
        widths: &[Pixels],
        height: Pixels,
        cx: &App,
    ) -> Vec<Stateful<Div>> {
        range
            .filter_map(|index| {
                let row = self.data.rows.get(*self.order.get(index)?)?;
                Some(
                    h_flex()
                        .id(index)
                        .h(height)
                        .when(index % 2 == 1, |this| {
                            this.bg(cx.theme().colors().element_background.opacity(0.4))
                        })
                        .children(row.iter().zip(widths).zip(&self.layout).enumerate().map(
                            |(column, ((value, width), (_, is_numeric)))| {
                                let is_cut_off = value.chars().count() > MAX_COLUMN_WIDTH;
                                Self::cell(*width, *is_numeric, cx)
                                    .id(("cell", column))
                                    .when(is_missing(value), |this| {
                                        this.text_color(cx.theme().colors().text_disabled)
                                    })
                                    .when(is_cut_off, |this| {
                                        this.tooltip(Tooltip::text(value.clone()))
                                    })
                                    .child(div().truncate().child(value.clone()))
                            },
                        )),
                )
            })
            .collect()
    }
}

impl Render for DataTable {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = ThemeSettings::get_global(cx);
        let font_size = settings.buffer_font_size(cx);
        let font_id = window.text_system().resolve_font(&settings.buffer_font);
        let character = window
            .text_system()
            .em_advance(font_id, font_size)
            .unwrap_or(font_size);
        let widths = self
            .layout
            .iter()
            // The padding, the border and a rounded-up character.
            .map(|(characters, _)| character * (*characters as f32 + 1.) + px(17.))
            .zip(0..)
            .map(|(width, index)| match self.sort {
                Some(sort) if sort.column == index => width + SORT_ARROW_WIDTH,
                _ => width,
            })
            .collect::<Vec<_>>();
        let table_width = widths.iter().fold(px(0.), |sum, width| sum + *width);
        let row_height = (window.line_height() * 1.2).round();
        let row_count = self.order.len();
        let rows = uniform_list(
            "rows",
            row_count,
            cx.processor({
                let widths = widths.clone();
                move |this, range, _, cx| this.render_rows(range, &widths, row_height, cx)
            }),
        )
        .h(row_height * row_count.min(VISIBLE_ROWS) as f32)
        .w_full()
        .track_scroll(&self.rows_scroll);

        let note = match self.data.total_rows {
            total if total > row_count => format!("{row_count} of {total} rows"),
            1 => "1 row".to_string(),
            total => format!("{total} rows"),
        };
        v_flex()
            .id("data-table")
            .w_full()
            .items_start()
            .gap_1()
            .font_buffer(cx)
            .text_size(font_size)
            .child(
                div()
                    .max_w_full()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .pb_2()
                    .child(
                        div()
                            .id("columns")
                            .max_w_full()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&self.columns_scroll)
                            .child(
                                v_flex()
                                    .w(table_width)
                                    .child(
                                        div()
                                            .h(row_height)
                                            .border_b_1()
                                            .border_color(cx.theme().colors().border)
                                            .bg(cx.theme().colors().element_background)
                                            .child(self.render_header(&widths, cx)),
                                    )
                                    .child(rows),
                            ),
                    )
                    .custom_scrollbars(
                        Scrollbars::for_settings::<editor::EditorSettingsScrollbarProxy>()
                            .id("columns-scrollbar")
                            .show_along(ScrollAxes::Horizontal)
                            .tracked_scroll_handle(&self.columns_scroll)
                            .notify_content(),
                        window,
                        cx,
                    )
                    .when(row_count > VISIBLE_ROWS, |this| {
                        this.custom_scrollbars(
                            Scrollbars::for_settings::<editor::EditorSettingsScrollbarProxy>()
                                .id("rows-scrollbar")
                                .show_along(ScrollAxes::Vertical)
                                .tracked_scroll_handle(&self.rows_scroll)
                                .notify_content(),
                            window,
                            cx,
                        )
                    }),
            )
            .child(Label::new(note).size(LabelSize::XSmall).color(Color::Muted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FRAME: &str = "shape: (1_000, 2)
┌─────┬──────────┐
│ id  ┆ a name   │
│ --- ┆ ---      │
│ i64 ┆ str      │
╞═════╪══════════╡
│ 10  ┆ b | c    │
│ 9   ┆ null     │
│ …   ┆ …        │
│ 200 ┆ a        │
└─────┴──────────┘
";

    fn column(data: &TableData, column: usize, sort: Option<Sort>) -> Vec<&str> {
        data.sorted(sort)
            .into_iter()
            .map(|row| data.rows[row][column].as_ref())
            .collect()
    }

    fn by(column: usize, descending: bool) -> Option<Sort> {
        Some(Sort { column, descending })
    }

    #[test]
    fn test_a_polars_data_frame_is_read() {
        let data = TableData::from_polars(FRAME).unwrap();
        assert_eq!(data.total_rows, 1000);
        assert_eq!(data.columns[1].name, "a name");
        assert_eq!(data.columns[0].kind, Some("i64".into()));
        assert_eq!(column(&data, 1, None), ["b | c", "null", "a"]);
        assert!(data.is_numeric(0) && !data.is_numeric(1));
    }

    #[test]
    fn test_numbers_sort_as_numbers_and_missing_values_last() {
        let data = TableData::from_polars(FRAME).unwrap();
        assert_eq!(column(&data, 0, by(0, false)), ["9", "10", "200"]);
        assert_eq!(column(&data, 0, by(0, true)), ["200", "10", "9"]);
        assert_eq!(column(&data, 1, by(1, false)), ["a", "b | c", "null"]);
        assert_eq!(column(&data, 1, by(1, true)), ["b | c", "a", "null"]);
    }

    #[test]
    fn test_text_that_is_not_a_whole_table_stays_text() {
        for text in [
            "",
            "shape: (3,)\nSeries: 'a' [i64]\n[\n\t1\n]",
            "shape: (2, 2)",
            // A wrapped value takes a second line.
            &FRAME
                .replace("1_000", "2")
                .replace("│ …   ┆ …        │\n", ""),
            // Columns were left out.
            &FRAME.replace(", 2)", ", 30)"),
        ] {
            assert_eq!(TableData::from_polars(text), None, "{text}");
        }
    }

    #[test]
    fn test_a_table_resource_is_read() {
        let resource = serde_json::from_value(json!({
            "schema": { "fields": [{ "name": "a", "type": "integer" }, { "name": "b", "type": "string" }] },
            "data": [{ "a": 2, "b": "x" }, { "a": 1, "b": null }],
        }))
        .unwrap();
        let data = TableData::from_resource(&resource).unwrap();
        assert_eq!(column(&data, 0, by(0, false)), ["1", "2"]);
        assert_eq!(column(&data, 1, None), ["x", ""]);
    }
}
