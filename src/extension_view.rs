//! An extension's view: a tab of its own that it describes as data
//! (`den_extension::view::Content`) and den draws. The content lives in the
//! `Extensions` global, by extension, folder and view, so the tab only reads
//! it; what the user does goes back to the extension as `view_action`.
//!
//! Also the dialogs extensions ask with `prompt`.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use den_extension::events;
use den_extension::view::{
    Column, Content, Diff, FieldKind, Graph, Line, MenuItem, Prompt, Row, Span, ToolbarItem,
    ToolbarKind, actions,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    radio::Radio,
    scroll::{Scrollbar, ScrollbarMode},
    v_flex,
};
use gpui_kit::{prelude::FluentBuilder as _, *};
use serde_json::{Map, Value, json};

use crate::diff_list::{DiffList, OpenDiff};
use crate::extensions::{self, Extensions};
use crate::git_graph::{GRAPH_PAD, LANE, continuation, graph_canvas};
use crate::pane::{Pane, PaneEvent};
use crate::preset_icon::parse_color;

pub const EXTENSION_VIEW: &str = "ExtensionView";

type Menus = std::collections::BTreeMap<String, Vec<MenuItem>>;

const ROW_HEIGHT: Pixels = px(24.);
/// A graph column is at least this wide, for its title.
const GRAPH_MIN: f32 = 56.;
/// A column the user narrows stops at this width.
const COLUMN_MIN: f32 = 24.;
/// A column that shares the space left is at least this wide; the table
/// scrolls sideways past that.
const SHARE_MIN: f32 = 160.;
/// The details are at least this many rows tall.
const DETAIL_MIN: usize = 6;
/// The details' text beside the diffs is at least this wide.
const TEXT_MIN: f32 = 160.;
/// How long after a click a second one can make it a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// A column's edge being dragged in the header.
struct ColumnResize;

impl Render for ColumnResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// The details' bottom edge being dragged.
struct DetailResize;

impl Render for DetailResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// The edge between the details' text and their diffs being dragged.
struct TextResize;

impl Render for TextResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// Where the details sit in the list: under row `row`, over `rows` empty
/// rows. The list stays one of equal rows; the details are drawn across them.
#[derive(Clone, Copy, PartialEq)]
struct Placed {
    row: usize,
    rows: usize,
}

/// What the list draws at an index: a row, or the `k`th row under the details.
enum Item {
    Row(usize),
    Under(usize),
}

fn item(ix: usize, placed: Option<Placed>) -> Item {
    match placed {
        Some(p) if ix > p.row + p.rows => Item::Row(ix - p.rows),
        Some(p) if ix > p.row => Item::Under(ix - p.row - 1),
        _ => Item::Row(ix),
    }
}

pub struct ExtensionView {
    id: String,
    view: String,
    root: PathBuf,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    /// The toolbar's text boxes, by item id.
    searches: Vec<(String, Entity<InputState>)>,
    /// The selection last scrolled to, so a new one is scrolled to once.
    scrolled_to: Option<String>,
    /// What a right-click on a span or a line asked for (its menu and data),
    /// set before the row's menu is built; the row's own menu otherwise.
    menu_target: Rc<RefCell<Option<(String, String)>>>,
    /// The widths the user dragged columns to, by column; kept with the tab.
    pub(crate) widths: Vec<Option<f32>>,
    /// In the sidebar rather than a tab, so drawn in the sidebar's colours.
    pub(crate) in_sidebar: bool,
    /// The column being resized: its index, which way it grows with the
    /// mouse, and the mouse's x and the column's width when the drag began.
    resizing: Option<(usize, f32, Pixels, Pixels)>,
    /// Sideways, when the columns are wider than the tab.
    h_scroll: ScrollHandle,
    /// The `fit` columns' widths, by column, and what they were measured
    /// for: the views' revision, the rem size and the fonts.
    fits: Vec<Option<Pixels>>,
    fits_for: Option<(u64, Pixels, SharedString, SharedString)>,
    /// How many rows tall the user dragged the details; kept with the tab.
    pub(crate) detail_rows: Option<usize>,
    /// The details' edge being dragged: the mouse's y and the rows when it began.
    detail_resize: Option<(Pixels, usize)>,
    /// The row the details were last drawn under, so they are brought into
    /// view once when they move.
    detail_at: Option<usize>,
    detail_scroll: ScrollHandle,
    /// The change last clicked in the details: its line is marked and the
    /// diffs scrolled to it.
    picked: Option<Diff>,
    /// The changes shown beside the details, and the views' revision they
    /// were last read at.
    diffs: Option<(Entity<DiffList>, u64, Subscription)>,
    /// How wide the user dragged the details' text, beside the diffs; kept
    /// with the tab.
    pub(crate) detail_width: Option<f32>,
    /// The text's edge being dragged: the mouse's x and the width when it began.
    width_resize: Option<(Pixels, Pixels)>,
    /// A click on a span that a double-click acts on, to select its row.
    late_select: Option<Task<()>>,
    /// Where the details' text is, caught as it paints.
    text_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The root's repository, for the diff; looked up once.
    top: Option<Option<PathBuf>>,
    _subscriptions: Vec<Subscription>,
}

impl ExtensionView {
    pub fn new(id: String, view: String, root: PathBuf, cx: &mut Context<Self>) -> Self {
        extensions::view_event(
            &id,
            events::VIEW_OPENED,
            json!({ "root": root, "view": view }),
            cx,
        );
        let closed = (id.clone(), view.clone(), root.clone());
        cx.on_release(move |_, cx| {
            let (id, view, root) = &closed;
            extensions::view_event(
                id,
                events::VIEW_CLOSED,
                json!({ "root": root, "view": view }),
                cx,
            );
        })
        .detach();
        ExtensionView {
            id,
            view,
            root,
            focus_handle: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            searches: Vec::new(),
            scrolled_to: None,
            menu_target: Rc::default(),
            widths: Vec::new(),
            in_sidebar: false,
            resizing: None,
            h_scroll: ScrollHandle::new(),
            fits: Vec::new(),
            fits_for: None,
            detail_rows: None,
            detail_resize: None,
            detail_at: None,
            detail_scroll: ScrollHandle::new(),
            picked: None,
            diffs: None,
            detail_width: None,
            width_resize: None,
            late_select: None,
            text_bounds: Rc::default(),
            top: None,
            _subscriptions: vec![
                cx.observe_global::<Extensions>(|_, cx| cx.notify()),
                cx.observe_global::<crate::settings::Settings>(|_, cx| cx.notify()),
            ],
        }
    }

    /// One as `dump` left it: a tab restored with the layout, or the sidebar's.
    pub fn restore(data: &Value, cx: &mut Context<Self>) -> Self {
        let text = |key: &str| data[key].as_str().unwrap_or_default().to_string();
        let mut view = Self::new(text("id"), text("view"), PathBuf::from(text("root")), cx);
        view.widths = serde_json::from_value(data["widths"].clone()).unwrap_or_default();
        view.detail_rows = data["detail_rows"].as_u64().map(|rows| rows as usize);
        view.detail_width = data["detail_width"].as_f64().map(|width| width as f32);
        view
    }

    /// Whether it is extension `id`'s view `view`.
    pub fn is(&self, id: &str, view: &str) -> bool {
        self.id == id && self.view == view
    }

    fn content<'a>(&self, cx: &'a App) -> Option<&'a Content> {
        Extensions::get(cx).view(&self.id, &self.root, &self.view)
    }

    fn rows<'a>(&self, cx: &'a App) -> &'a [Row] {
        self.content(cx)
            .and_then(|c| c.rows.as_deref())
            .unwrap_or_default()
    }

    fn send(
        &self,
        action: &str,
        row: Option<&str>,
        data: Option<&str>,
        value: Option<&str>,
        cx: &App,
    ) {
        let data = json!({ "root": self.root, "view": self.view, "action": action, "row": row, "data": data, "value": value });
        extensions::view_event(&self.id, events::VIEW_ACTION, data, cx);
    }

    /// Select `row`, or close its details if they are open, once a second
    /// click can no longer follow. Opening the details may scroll the rows,
    /// which would put another span under that click.
    fn select_later(&mut self, row: String, cx: &mut Context<Self>) {
        self.late_select = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DOUBLE_CLICK).await;
            _ = this.update(cx, |this, cx| {
                let open = this.content(cx).is_some_and(|content| {
                    content.selected.as_ref() == Some(&row)
                        && content.detail.as_ref().is_some_and(|d| !d.is_empty())
                });
                this.select((!open).then_some(row), cx);
            });
        }));
    }

    /// Select a row (none closes the details) here at once, and tell the extension.
    fn select(&mut self, row: Option<String>, cx: &mut Context<Self>) {
        self.late_select = None;
        let content = cx
            .global_mut::<Extensions>()
            .view_mut(&self.id, &self.root, &self.view);
        content.selected = Some(row.clone().unwrap_or_default());
        if row.is_none() {
            content.detail = Some(Vec::new());
        }
        self.scrolled_to = row.clone();
        self.send(actions::SELECT, row.as_deref(), None, None, cx);
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        if rows.is_empty() {
            return;
        }
        let selected = self.content(cx).and_then(|c| c.selected.as_deref());
        let current = selected.and_then(|s| rows.iter().position(|r| r.id == s));
        let page = 20;
        let last = rows.len() - 1;
        let next = match event.keystroke.key.as_str() {
            "up" => current.map_or(0, |ix| ix.saturating_sub(1)),
            "down" => current.map_or(0, |ix| (ix + 1).min(last)),
            "pageup" => current.map_or(0, |ix| ix.saturating_sub(page)),
            "pagedown" => current.map_or(0, |ix| (ix + page).min(last)),
            "home" => 0,
            "end" => last,
            "enter" => {
                if let Some(ix) = current {
                    let id = rows[ix].id.clone();
                    self.send(actions::OPEN, Some(&id), None, None, cx);
                }
                return cx.stop_propagation();
            }
            "escape" if current.is_some() => {
                self.select(None, cx);
                return cx.stop_propagation();
            }
            _ => return,
        };
        let id = rows[next].id.clone();
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        self.select(Some(id), cx);
        cx.stop_propagation();
    }

    /// A toolbar text box, made the first time it is drawn.
    fn search_input(
        &mut self,
        item: &ToolbarItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some((_, input)) = self.searches.iter().find(|(id, _)| *id == item.id) {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(item.placeholder.clone())
                .default_value(item.value.clone())
        });
        let action = item.id.clone();
        self._subscriptions.push(cx.subscribe(
            &input,
            move |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    let value = input.read(cx).value().to_string();
                    this.send(&action, None, None, Some(&value), cx);
                }
            },
        ));
        self.searches.push((item.id.clone(), input.clone()));
        input
    }

    fn render_toolbar(
        &mut self,
        items: &[ToolbarItem],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let mut bar = h_flex()
            .flex_none()
            .h(px(36.))
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(theme.border);
        for item in items {
            let element = match item.kind {
                ToolbarKind::Button => {
                    let this = cx.weak_entity();
                    let action = item.id.clone();
                    let mut button = Button::new(SharedString::from(format!("tool-{}", item.id)))
                        .small()
                        .ghost()
                        .selected(item.active);
                    if let Some(icon) = crate::ui::lucide_icon(&item.icon, cx) {
                        button = button.icon(icon);
                    }
                    if !item.label.is_empty() {
                        button = button.label(item.label.clone());
                    }
                    let tooltip = if item.tooltip.is_empty() {
                        item.label.clone()
                    } else {
                        item.tooltip.clone()
                    };
                    if !tooltip.is_empty() {
                        button = button.tooltip(tooltip);
                    }
                    button
                        .on_click(move |_, _, cx| {
                            _ = this.update(cx, |this, cx| this.send(&action, None, None, None, cx))
                        })
                        .into_any_element()
                }
                ToolbarKind::Select => {
                    let chosen = item
                        .options
                        .iter()
                        .find(|o| o.value == item.value)
                        .map_or(item.value.clone(), |o| o.label.clone());
                    let label = if item.label.is_empty() {
                        chosen
                    } else {
                        format!("{}: {chosen}", item.label)
                    };
                    let (options, current, action, this) = (
                        item.options.clone(),
                        item.value.clone(),
                        item.id.clone(),
                        cx.weak_entity(),
                    );
                    let mut button = Button::new(SharedString::from(format!("tool-{}", item.id)))
                        .small()
                        .outline()
                        .label(label)
                        .icon(Icon::new(IconName::ChevronDown));
                    if !item.tooltip.is_empty() {
                        button = button.tooltip(item.tooltip.clone());
                    }
                    button
                        .dropdown_menu(move |mut menu, _, _| {
                            menu = menu.max_h(px(420.)).scrollable(true);
                            for option in &options {
                                let (this, action, value) =
                                    (this.clone(), action.clone(), option.value.clone());
                                menu = menu.item(
                                    PopupMenuItem::new(option.label.clone())
                                        .checked(option.value == current)
                                        .on_click(move |_, _, cx| {
                                            _ = this.update(cx, |this, cx| {
                                                this.send(&action, None, None, Some(&value), cx)
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                        .into_any_element()
                }
                ToolbarKind::Search => {
                    let input = self.search_input(item, window, cx);
                    div()
                        .w(px(220.))
                        .child(
                            Input::new(&input).small().cleanable(true).prefix(
                                Icon::new(IconName::Search)
                                    .xsmall()
                                    .text_color(theme.muted_foreground),
                            ),
                        )
                        .into_any_element()
                }
                ToolbarKind::Label => div()
                    .px_1()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(item.label.clone())
                    .into_any_element(),
                ToolbarKind::Spacer => div().flex_1().into_any_element(),
                ToolbarKind::Unknown => continue,
            };
            bar = bar.child(element);
        }
        bar
    }

    /// Each column's width: the user's, its widest cell's (`fit`), fixed,
    /// a graph column's widest graph, or `None` to share the rest.
    fn column_widths(&self, columns: &[Column], cx: &App) -> Vec<Option<Pixels>> {
        let rows = self.rows(cx);
        columns
            .iter()
            .enumerate()
            .map(|(ix, column)| {
                let width = if column.fit {
                    self.fits.get(ix).copied().flatten()
                } else {
                    column.width.map(px).or_else(|| graph_width(rows, ix))
                };
                let dragged = self.widths.get(ix).copied().flatten().map(px);
                dragged.filter(|_| !column.fixed).or(width)
            })
            .collect()
    }

    /// The column an edge between columns `ix` and `ix + 1` resizes, and
    /// which way it grows with the mouse: the one on the side away from the
    /// column that shares the rest, so the edge follows the mouse. A column
    /// sharing the rest beside one that can't be resized is resized itself,
    /// from the width it has now.
    fn resized_by(
        columns: &[Column],
        widths: &[Option<Pixels>],
        ix: usize,
    ) -> Option<(usize, f32)> {
        let (column, sign) = if widths[..=ix].iter().any(Option::is_none) {
            (ix + 1, -1.)
        } else {
            (ix, 1.)
        };
        let resizable = |c: usize| columns.get(c).is_some_and(|c| !c.fixed);
        if resizable(column) && widths.get(column).copied().flatten().is_some() {
            return Some((column, sign));
        }
        (resizable(ix) && widths[ix].is_none()).then_some((ix, 1.))
    }

    /// How wide a column sharing the space left was drawn: the table is the
    /// tab's width, or wider for every sharer's least.
    fn shared_width(&self, widths: &[Option<Pixels>]) -> Pixels {
        let sharers = widths.iter().filter(|w| w.is_none()).count().max(1);
        let others: Pixels = widths.iter().flatten().copied().sum();
        ((self.h_scroll.bounds().size.width - others) / sharers as f32).max(px(SHARE_MIN))
    }

    /// Measure the `fit` columns again if their rows or the fonts changed.
    fn update_fits(&mut self, columns: &[Column], window: &Window, cx: &App) {
        let key = (
            Extensions::get(cx).view_revision(),
            window.rem_size(),
            cx.theme().font_family.clone(),
            crate::settings::mono_font(cx),
        );
        if self.fits_for.as_ref() == Some(&key) {
            return;
        }
        self.fits = (0..columns.len())
            .map(|ix| columns[ix].fit.then(|| self.measure(ix, window, cx)))
            .collect();
        self.fits_for = Some(key);
    }

    /// As wide as column `ix`'s widest cell or its title, as `render_rows`
    /// and the header draw them.
    fn measure(&self, ix: usize, window: &Window, cx: &App) -> Pixels {
        let Some(content) = self.content(cx) else {
            return px(COLUMN_MIN);
        };
        let rows = content.rows.as_deref().unwrap_or_default();
        if let Some(width) = graph_width(rows, ix) {
            return width;
        }
        let rem = window.rem_size();
        let (pad, gap, icon) = (rem * 0.5, rem * 0.25, rem * 0.75);
        let text_system = window.text_system();
        let ui = cx.theme().font_family.clone();
        let mono = crate::settings::mono_font(cx);
        let font_of = |span: &Span, bold: bool| {
            let mut f = font(if span.mono { mono.clone() } else { ui.clone() });
            if bold || span.bold {
                f.weight = FontWeight::SEMIBOLD;
            }
            if span.italic {
                f.style = FontStyle::Italic;
            }
            f
        };
        // Each text once: a column of dates or names repeats a few. Text in
        // the editor's font is as wide as its characters.
        let mut seen = HashMap::new();
        let mut measure_text = |text, f: Font, size: Pixels, mono: bool| {
            crate::ui::text_width(text_system, &mut seen, text, f, size, mono)
        };
        let mut widest =
            content
                .columns
                .as_ref()
                .and_then(|c| c.get(ix))
                .map_or(px(0.), |column| {
                    let mut header = font(ui.clone());
                    header.weight = FontWeight::SEMIBOLD;
                    measure_text(&column.title, header, rem * 0.75, false)
                });
        for row in rows {
            let Some(cell) = row.cells.get(ix) else {
                continue;
            };
            let mut width = gap * cell.spans.len().saturating_sub(1) as f32;
            for span in &cell.spans {
                let badge = !span.background.is_empty();
                let size = rem * if badge { 0.75 } else { 0.875 };
                width += measure_text(&span.text, font_of(span, row.bold), size, span.mono);
                if !span.icon.is_empty() {
                    width += icon + if span.text.is_empty() { px(0.) } else { gap };
                }
                if badge {
                    width += rem * 0.375 * 2.;
                }
            }
            widest = widest.max(width);
        }
        // A pixel to spare, so rounding never cuts the text short.
        (widest + pad * 2.).ceil() + px(1.)
    }

    /// Fit column `ix` to its cells: back to following them for a `fit` or
    /// graph column, else the width they need now.
    fn fit_column(&mut self, ix: usize, window: &Window, cx: &mut Context<Self>) {
        let Some(column) = self
            .content(cx)
            .and_then(|c| c.columns.as_ref()?.get(ix).cloned())
        else {
            return;
        };
        let width =
            (!column.fit && column.width.is_some()).then(|| self.measure(ix, window, cx).as_f32());
        if self.widths.len() <= ix {
            self.widths.resize(ix + 1, None);
        }
        self.widths[ix] = width;
        cx.notify();
    }

    fn render_rows(
        &mut self,
        range: std::ops::Range<usize>,
        widths: &[Option<Pixels>],
        placed: Option<Placed>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let Some(content) = self.content(cx) else {
            return Vec::new();
        };
        let total = content.rows.as_ref().map_or(0, Vec::len);
        let all = content.rows.as_deref().unwrap_or_default();
        // Only the rows on screen are copied out of the global.
        let row_of = |ix| match item(ix, placed) {
            Item::Row(row) => row,
            Item::Under(_) => placed.map_or(0, |p| p.row + 1),
        };
        let first = row_of(range.start);
        let rows: Vec<Row> = all
            .get(first.min(total)..row_of(range.end).min(total))
            .unwrap_or_default()
            .to_vec();
        // The lanes of the graph columns the details sit beside, run on
        // below the selected row, and how far in the details start.
        let lanes: Vec<(Pixels, Graph)> = placed
            .and_then(|p| all.get(p.row))
            .map(|row| {
                row.cells
                    .iter()
                    .zip(widths)
                    .map_while(|(cell, width)| {
                        Some(((*width)?, continuation(cell.graph.as_ref()?)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let detail = placed
            .is_some()
            .then(|| content.detail.clone().unwrap_or_default());
        let selected = content.selected.clone().unwrap_or_default();
        let highlighted = content.highlighted.clone().unwrap_or_default();
        let more = content.more == Some(true);
        let menus = Rc::new(content.menus.clone().unwrap_or_default());
        let focused = self.focus_handle.contains_focused(window, cx);
        let mut elements = Vec::new();
        for ix in range.clone() {
            let row_ix = match item(ix, placed) {
                Item::Row(row) => row,
                Item::Under(k) => {
                    let mut under =
                        h_flex()
                            .h(ROW_HEIGHT)
                            .w_full()
                            .relative()
                            .children(lanes.iter().map(|(width, graph)| {
                                div()
                                    .flex_none()
                                    .w(*width)
                                    .h_full()
                                    .child(graph_canvas(graph.clone(), theme.background))
                            }));
                    // The first of these rows on screen draws the details.
                    if let (Some(p), Some(lines)) = (placed, &detail)
                        && (k == 0 || ix == range.start)
                    {
                        let left: Pixels = lanes.iter().map(|(width, _)| *width).sum();
                        under = under.child(
                            div()
                                .absolute()
                                .left(left)
                                .right_0()
                                .top(ROW_HEIGHT * -(k as f32))
                                .h(ROW_HEIGHT * p.rows as f32)
                                // They scroll on their own, not the list.
                                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                                .child(self.render_detail(lines, p.rows, cx)),
                        );
                    }
                    elements.push(under.into_any_element());
                    continue;
                }
            };
            let Some(row) = rows.get(row_ix - first) else {
                if more && row_ix == total {
                    elements.push(
                        div()
                            .id("load-more")
                            .h(ROW_HEIGHT)
                            .px_3()
                            .flex()
                            .items_center()
                            .text_sm()
                            .italic()
                            .text_color(theme.muted_foreground)
                            .hover(|this| this.bg(theme.list_hover))
                            .child("Load more…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send(actions::MORE, None, None, None, cx)
                            }))
                            .into_any_element(),
                    );
                }
                continue;
            };
            let is_selected = !selected.is_empty() && row.id == selected;
            let found = highlighted.contains(&row.id);
            let mut line = h_flex()
                .id(ix)
                .h(ROW_HEIGHT)
                .w_full()
                .relative()
                .text_sm()
                .when(row.bold, |this| this.font_weight(FontWeight::SEMIBOLD))
                .when(found && !is_selected, |this| {
                    this.bg(theme.yellow.opacity(0.14))
                })
                .when(!is_selected, |this| {
                    this.hover(|this| this.bg(theme.list_hover))
                })
                // The focus outline lies over the row: a border would shorten the
                // graph's lines and leave gaps between rows.
                .when(is_selected, |this| {
                    this.bg(theme.list_active).when(focused, |this| {
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .border_1()
                                .border_color(theme.list_active_border),
                        )
                    })
                });
            for (cell_ix, cell) in row.cells.iter().enumerate() {
                let width = widths.get(cell_ix).copied().flatten();
                let slot = div()
                    .h_full()
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .when(row.dim, |this| this.opacity(0.55));
                let slot = match width {
                    Some(width) => slot.flex_none().w(width),
                    None => slot.flex_1().min_w_0(),
                };
                let slot = match &cell.graph {
                    Some(graph) => slot.child(graph_canvas(graph.clone(), theme.background)),
                    None => slot
                        .px_2()
                        .gap_1()
                        .children(cell.spans.iter().enumerate().map(|(span_ix, span)| {
                            self.render_span(span, &row.id, (ix, cell_ix, span_ix), cx)
                        })),
                };
                line = line.child(slot);
            }
            let row_id = row.id.clone();
            let open_id = row.id.clone();
            let menu = (!row.menu.is_empty()).then(|| row.menu.clone());
            let details_open = placed.is_some_and(|p| p.row == row_ix);
            line = line.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.focus_handle.focus(window, cx);
                if event.click_count() >= 2 {
                    this.send(actions::OPEN, Some(&open_id), None, None, cx);
                } else if details_open {
                    this.select(None, cx);
                } else {
                    this.select(Some(row_id.clone()), cx);
                }
            }));
            let element = self.with_menu(line, menu, row.id.clone(), menus.clone(), cx);
            elements.push(element);
        }
        elements
    }

    /// `element` with a right-click menu: the one a span or line under the
    /// mouse asked for, else `menu`, its picks sent with `row`.
    fn with_menu(
        &self,
        element: Stateful<Div>,
        menu: Option<String>,
        row: String,
        menus: Rc<Menus>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target = self.menu_target.clone();
        let this = cx.weak_entity();
        element
            .context_menu(move |popup, window, cx| {
                let (name, data) = match target.borrow_mut().take() {
                    Some((name, data)) => (Some(name), Some(data)),
                    None => (menu.clone(), None),
                };
                let Some(items) = name.and_then(|name| menus.get(&name)) else {
                    return popup;
                };
                build_menu(popup, items, this.clone(), row.clone(), data, window, cx)
            })
            .into_any_element()
    }

    fn render_span(
        &self,
        span: &Span,
        row: &str,
        key: (usize, usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let color = parse_color(&span.color).unwrap_or(if span.dim {
            theme.muted_foreground
        } else {
            theme.foreground
        });
        let background = parse_color(&span.background);
        let mut element = h_flex()
            .id(SharedString::from(format!(
                "span-{}-{}-{}",
                key.0, key.1, key.2
            )))
            .flex_none()
            .gap_1()
            .items_center()
            .text_color(color)
            .when(span.bold, |this| this.font_weight(FontWeight::SEMIBOLD))
            .when(span.italic, |this| this.italic())
            .when(span.mono, |this| {
                this.font_family(crate::settings::mono_font(cx))
            })
            .when_some(background, |this, bg| {
                this.px_1p5()
                    .h(px(18.))
                    .rounded(px(4.))
                    .text_xs()
                    .bg(bg)
                    .text_color(parse_color(&span.color).unwrap_or(gpui_kit::white()))
            })
            .when_some(crate::ui::lucide_icon(&span.icon, cx), |this, icon| {
                this.child(icon.xsmall())
            })
            .when(background.is_none() && !span.text.is_empty(), |this| {
                this.flex_shrink(1.).min_w_0().truncate()
            })
            .child(span.text.clone());
        if !span.tooltip.is_empty() {
            let tip = span.tooltip.clone();
            element = element.tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            });
        }
        if !span.action.is_empty() {
            let (action, data, row) = (span.action.clone(), span.data.clone(), row.to_string());
            element = element
                .cursor_pointer()
                .hover(|this| this.underline())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.send(&action, Some(&row), Some(&data), None, cx);
                }));
        } else if !span.double_action.is_empty() {
            let (action, data, row) = (
                span.double_action.clone(),
                span.data.clone(),
                row.to_string(),
            );
            element = element.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.focus_handle.focus(window, cx);
                match event.click_count() {
                    0 | 1 => this.select_later(row.clone(), cx),
                    2 => {
                        this.late_select = None;
                        this.send(&action, Some(&row), Some(&data), None, cx);
                    }
                    _ => {}
                }
            }));
        }
        if !span.menu.is_empty() {
            let target = self.menu_target.clone();
            let (menu, data) = (span.menu.clone(), span.data.clone());
            element = element.on_mouse_down(MouseButton::Right, move |_, _, _| {
                *target.borrow_mut() = Some((menu.clone(), data.clone()))
            });
        }
        element.into_any_element()
    }

    /// How many rows tall the details are: as dragged, else most of the list.
    fn detail_rows(&self) -> usize {
        self.detail_rows
            .unwrap_or_else(|| {
                let viewport = self.scroll.0.borrow().base_handle.bounds().size.height;
                (viewport * 0.6 / ROW_HEIGHT) as usize
            })
            .max(DETAIL_MIN)
    }

    /// Scroll row `row` into view, with the `rows` of details under it when
    /// they fit.
    fn reveal(&self, row: usize, rows: usize) {
        let (top, height) = {
            let state = self.scroll.0.borrow();
            let handle = &state.base_handle;
            (-handle.offset().y, handle.bounds().size.height)
        };
        if ROW_HEIGHT * row as f32 >= top && ROW_HEIGHT * (rows + 1) as f32 <= height {
            self.scroll
                .scroll_to_item(row + rows, ScrollStrategy::Nearest);
        } else {
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    /// The changes to show beside `lines`, all of them; their view is made
    /// when they change.
    fn shown_diffs(&mut self, lines: &[Line], cx: &mut Context<Self>) -> Option<Entity<DiffList>> {
        let wanted: Vec<Diff> = lines.iter().filter_map(|l| l.diff.clone()).collect();
        if self.picked.as_ref().is_some_and(|p| !wanted.contains(p)) {
            self.picked = None;
        }
        if wanted.is_empty() || self.in_sidebar {
            self.diffs = None;
            return None;
        }
        let revision = Extensions::get(cx).view_revision();
        if let Some((view, read_at, _)) = &mut self.diffs
            && view.read(cx).diffs() == wanted.as_slice()
        {
            // The uncommitted changes are read again with the details.
            if wanted.iter().any(|d| d.hash.is_none()) && *read_at != revision {
                *read_at = revision;
                view.update(cx, |view, cx| view.reload(cx));
            }
            return Some(view.clone());
        }
        let root = self.root.clone();
        let top = self
            .top
            .get_or_insert_with(|| crate::backend::git::toplevel(&root).ok().flatten())
            .clone()?;
        let view = cx.new(|cx| DiffList::new(top, wanted, cx));
        // A header's Open in Tab does what a double-click on the file's line does.
        let subscription = cx.subscribe(&view, |this, _, OpenDiff(diff), cx| {
            let row = this.content(cx).and_then(|c| {
                let line = c
                    .detail
                    .as_ref()?
                    .iter()
                    .find(|l| l.diff.as_ref() == Some(diff))?;
                Some((line.action.clone(), line.data.clone(), c.selected.clone()?))
            });
            if let Some((action, data, row)) = row.filter(|(action, ..)| !action.is_empty()) {
                this.send(&action, Some(&row), Some(&data), None, cx);
            }
        });
        self.diffs = Some((view.clone(), revision, subscription));
        Some(view)
    }

    /// The details, `rows` rows tall: the lines on the left, the changes
    /// they list on the right.
    fn render_detail(
        &mut self,
        lines: &[Line],
        rows: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let diff = self.shown_diffs(lines, cx);
        let shown = self.picked.clone();
        let menus = Rc::new(
            self.content(cx)
                .and_then(|c| c.menus.clone())
                .unwrap_or_default(),
        );
        let selected = self
            .content(cx)
            .and_then(|c| c.selected.clone())
            .unwrap_or_default();
        let text = v_flex()
            .h_full()
            .relative()
            .map(|this| match (&diff, self.detail_width) {
                (Some(_), Some(width)) => this.flex_none().w(px(width)),
                (Some(_), None) => this
                    .flex_none()
                    .w(relative(0.3))
                    .min_w(px(260.))
                    .max_w(px(480.)),
                (None, _) => this.flex_1().min_w_0(),
            })
            .child({
                let bounds = self.text_bounds.clone();
                canvas(move |area, _, _| bounds.set(area), |_, _, _, _| {})
                    .absolute()
                    .size_full()
            })
            .child(
                h_flex().flex_none().justify_end().px_1().pt_1().child(
                    Button::new("close-detail")
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(IconName::X))
                        .tooltip("Close")
                        .on_click(cx.listener(|this, _, _, cx| this.select(None, cx))),
                ),
            )
            .child(
                div()
                    .id("detail")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.detail_scroll)
                    .px_4()
                    .pb_3()
                    .child(
                        v_flex().children(lines.iter().enumerate().map(|(ix, line)| {
                            let is_shown = line.diff.is_some() && line.diff == shown;
                            let mut element = h_flex()
                                .id(("detail-line", ix))
                                .flex_wrap()
                                .gap_x_1()
                                .min_h(px(22.))
                                .pl(px(16. * line.indent as f32))
                                .text_sm()
                                .when(line.heading, |this| {
                                    this.mt_2().font_weight(FontWeight::SEMIBOLD)
                                })
                                .when(is_shown, |this| this.bg(theme.list_active))
                                .children(line.spans.iter().enumerate().map(|(span_ix, span)| {
                                    self.render_detail_span(span, &selected, (ix, span_ix), cx)
                                }));
                            let (action, data, row) =
                                (line.action.clone(), line.data.clone(), selected.clone());
                            if let Some(diff) = line.diff.clone() {
                                // A click scrolls the diffs to that change; a
                                // double-click does the line's action.
                                element = element
                                    .cursor_pointer()
                                    .rounded(px(3.))
                                    .when(!is_shown, |this| {
                                        this.hover(|this| this.bg(theme.list_hover))
                                    })
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, _, cx| {
                                            if event.click_count() >= 2 && !action.is_empty() {
                                                this.send(
                                                    &action,
                                                    Some(&row),
                                                    Some(&data),
                                                    None,
                                                    cx,
                                                );
                                            } else {
                                                this.picked = Some(diff.clone());
                                                if let Some((view, ..)) = &this.diffs {
                                                    view.update(cx, |view, cx| {
                                                        view.reveal(&diff, cx)
                                                    });
                                                }
                                                cx.notify();
                                            }
                                        },
                                    ));
                            } else if !action.is_empty() {
                                element = element
                                    .cursor_pointer()
                                    .rounded(px(3.))
                                    .hover(|this| this.bg(theme.list_hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send(&action, Some(&row), Some(&data), None, cx)
                                    }));
                            }
                            if line.menu.is_empty() {
                                return element.into_any_element();
                            }
                            let target = self.menu_target.clone();
                            let (menu, data) = (line.menu.clone(), line.data.clone());
                            let element =
                                element.on_mouse_down(MouseButton::Right, move |_, _, _| {
                                    *target.borrow_mut() = Some((menu.clone(), data.clone()))
                                });
                            self.with_menu(element, None, selected.clone(), menus.clone(), cx)
                        })),
                    ),
            )
            .when(diff.is_some(), |this| {
                // Its edge by the diffs drags to widen either.
                this.border_r_1().border_color(theme.border).child(
                    div()
                        .id("detail-width")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(px(5.))
                        .cursor_col_resize()
                        .hover(|this| this.bg(theme.primary.opacity(0.5)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, _| {
                                let width = this.text_bounds.get().size.width;
                                this.width_resize = Some((event.position.x, width));
                            }),
                        )
                        .on_drag(TextResize, |_, _, _, cx| cx.new(|_| TextResize)),
                )
            });
        h_flex()
            .relative()
            .size_full()
            .bg(if self.in_sidebar {
                theme.sidebar
            } else {
                theme.background
            })
            .border_y_1()
            .border_color(theme.border)
            .child(text)
            .children(diff.map(|diff| div().flex_1().min_w_0().h_full().child(diff)))
            // Its bottom edge drags to make them taller or shorter.
            .child(
                div()
                    .id("detail-resize")
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(5.))
                    .cursor_row_resize()
                    .hover(|this| this.bg(theme.primary.opacity(0.5)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, _| {
                            this.detail_resize = Some((event.position.y, rows));
                        }),
                    )
                    .on_drag(DetailResize, |_, _, _, cx| cx.new(|_| DetailResize)),
            )
    }

    /// A span of the details: as in a row, but long text wraps.
    fn render_detail_span(
        &self,
        span: &Span,
        row: &str,
        key: (usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !span.background.is_empty()
            || !span.icon.is_empty()
            || !span.action.is_empty()
            || !span.menu.is_empty()
        {
            return self.render_span(span, row, (usize::MAX, key.0, key.1), cx);
        }
        let theme = cx.theme();
        let color = parse_color(&span.color).unwrap_or(if span.dim {
            theme.muted_foreground
        } else {
            theme.foreground
        });
        // Free to shrink, so text longer than the line wraps rather than
        // running under the diffs.
        div()
            .min_w_0()
            .text_color(color)
            .when(span.bold, |this| this.font_weight(FontWeight::SEMIBOLD))
            .when(span.italic, |this| this.italic())
            .when(span.mono, |this| {
                this.font_family(crate::settings::mono_font(cx))
            })
            .when(span.text.contains('\n'), |this| {
                this.w_full().whitespace_normal()
            })
            .child(span.text.clone())
            .into_any_element()
    }
}

/// A column of graphs is as wide as its widest graph; `None` for one without.
fn graph_width(rows: &[Row], ix: usize) -> Option<Pixels> {
    let lanes = rows
        .iter()
        .filter_map(|r| r.cells.get(ix)?.graph.as_ref())
        .map(Graph::lanes)
        .fold(0., f32::max);
    (lanes > 0.).then(|| px((GRAPH_PAD * 2. + lanes * LANE).max(GRAPH_MIN)))
}

/// `items` in `popup`; a pick sends the item's id with `row` and `data`.
fn build_menu(
    mut popup: PopupMenu,
    items: &[MenuItem],
    this: WeakEntity<ExtensionView>,
    row: String,
    data: Option<String>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    for item in items {
        if item.separator {
            popup = popup.separator();
        } else if !item.submenu.is_empty() {
            let (sub, this, row, data) = (
                item.submenu.clone(),
                this.clone(),
                row.clone(),
                data.clone(),
            );
            popup = popup.submenu(item.label.clone(), window, cx, move |popup, window, cx| {
                build_menu(
                    popup,
                    &sub,
                    this.clone(),
                    row.clone(),
                    data.clone(),
                    window,
                    cx,
                )
            });
        } else {
            let (this, action, row, data) =
                (this.clone(), item.id.clone(), row.clone(), data.clone());
            let mut entry = PopupMenuItem::new(item.label.clone())
                .disabled(item.disabled)
                .on_click(move |_, _, cx| {
                    _ = this.update(cx, |this, cx| {
                        this.send(&action, Some(&row), data.as_deref(), None, cx)
                    });
                });
            if let Some(icon) = crate::ui::lucide_icon(&item.icon, cx) {
                entry = entry.icon(icon);
            }
            popup = popup.item(entry);
        }
    }
    popup
}

impl EventEmitter<PaneEvent> for ExtensionView {}

impl Focusable for ExtensionView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Pane for ExtensionView {
    fn kind(&self) -> &'static str {
        EXTENSION_VIEW
    }

    fn icon(&self, _: &App) -> IconName {
        IconName::Blocks
    }

    fn icon_element(&self, cx: &App) -> Option<AnyElement> {
        let kind = Extensions::get(cx).view_kind(&self.id, &self.view)?;
        Some(
            crate::ui::lucide_icon(&kind.icon, cx)?
                .small()
                .into_any_element(),
        )
    }

    fn label(&self, cx: &App) -> SharedString {
        let title = self.content(cx).and_then(|c| c.title.clone());
        let title = title.or_else(|| {
            Extensions::get(cx)
                .view_kind(&self.id, &self.view)
                .map(|v| v.title.clone())
        });
        title.unwrap_or_else(|| self.view.clone()).into()
    }

    fn dump(&self, _: &App) -> Value {
        json!({ "id": self.id, "view": self.view, "root": self.root, "widths": self.widths, "detail_rows": self.detail_rows, "detail_width": self.detail_width })
    }
}

impl Render for ExtensionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let base = v_flex()
            .size_full()
            .bg(if self.in_sidebar {
                theme.sidebar
            } else {
                theme.background
            })
            .track_focus(&self.focus_handle)
            .key_context("ExtensionView");
        if Extensions::get(cx)
            .view_kind(&self.id, &self.view)
            .is_none()
        {
            return base
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(format!(
                    "The extension \"{}\" isn't running, or has no view \"{}\".",
                    self.id, self.view
                ));
        }
        let (toolbar, columns, detail, message, count, selected) = match self.content(cx) {
            Some(c) => (
                c.toolbar.clone().unwrap_or_default(),
                c.columns.clone().unwrap_or_default(),
                c.detail.clone().unwrap_or_default(),
                c.message.clone().unwrap_or_default(),
                c.rows.as_ref().map_or(0, Vec::len) + usize::from(c.more == Some(true)),
                c.selected.clone().filter(|s| !s.is_empty()),
            ),
            None => Default::default(),
        };

        let selected_row = selected
            .as_ref()
            .and_then(|s| self.rows(cx).iter().position(|r| &r.id == s));
        // A selection made by the extension (a search's next match) is scrolled to.
        if selected != self.scrolled_to {
            if let Some(ix) = selected_row {
                self.scroll.scroll_to_item(ix, ScrollStrategy::Center);
            }
            self.scrolled_to = selected;
        }
        // The details open under the selected row, and come into view when they move.
        let placed = selected_row
            .filter(|_| !detail.is_empty())
            .map(|row| Placed {
                row,
                rows: self.detail_rows(),
            });
        if placed.map(|p| p.row) != self.detail_at {
            if let Some(p) = placed {
                self.reveal(p.row, p.rows);
                self.detail_scroll.set_offset(point(px(0.), px(0.)));
            }
            self.detail_at = placed.map(|p| p.row);
        }
        let count = count + placed.map_or(0, |p| p.rows);

        self.update_fits(&columns, window, cx);
        let widths = self.column_widths(&columns, cx);
        let shared = self.shared_width(&widths);
        let header = columns.iter().any(|c| !c.title.is_empty()).then(|| {
            h_flex()
                .flex_none()
                .h(px(26.))
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .border_b_1()
                .border_color(theme.border)
                .children(columns.iter().enumerate().map(|(ix, column)| {
                    let slot = div()
                        .h_full()
                        .flex()
                        .items_center()
                        .relative()
                        .child(div().px_2().truncate().child(column.title.clone()));
                    let slot = match widths.get(ix).copied().flatten() {
                        Some(width) => slot.flex_none().w(width),
                        None => slot.flex_1().min_w_0(),
                    };
                    let resized = (ix + 1 < columns.len())
                        .then(|| Self::resized_by(&columns, &widths, ix))
                        .flatten();
                    slot.when_some(resized, |this, (column, sign)| {
                        let start = widths[column].unwrap_or(shared);
                        this.child(
                            div()
                                .id(("column-resize", ix))
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .right(px(-3.))
                                .w(px(6.))
                                .cursor_col_resize()
                                .hover(|this| this.bg(theme.primary.opacity(0.5)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                        if event.click_count >= 2 {
                                            this.resizing = None;
                                            this.fit_column(column, window, cx);
                                        } else {
                                            this.resizing =
                                                Some((column, sign, event.position.x, start));
                                        }
                                    }),
                                )
                                .on_drag(ColumnResize, |_, _, _, cx| cx.new(|_| ColumnResize)),
                        )
                    })
                }))
        });
        let list = if count == 0 {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(message)
                .into_any_element()
        } else {
            let widths = Rc::new(widths.clone());
            let mut list = uniform_list(
                "extension-view-rows",
                count,
                cx.processor(move |this, range, window, cx| {
                    this.render_rows(range, &widths, placed, window, cx)
                }),
            )
            .track_scroll(&self.scroll)
            .size_full();
            // A sideways swipe scrolls the table, not the rows.
            list.style().restrict_scroll_to_axis = Some(true);
            list.into_any_element()
        };
        let table_width: Pixels = widths.iter().map(|w| w.unwrap_or(px(SHARE_MIN))).sum();
        let list = div()
            .id("extension-view-list")
            .relative()
            .size_full()
            .on_key_down(cx.listener(Self::on_key))
            .on_drag_move::<ColumnResize>(cx.listener(
                |this, event: &DragMoveEvent<ColumnResize>, _, cx| {
                    let Some((column, sign, x, start)) = this.resizing else {
                        return;
                    };
                    let width = (start + (event.event.position.x - x) * sign).max(px(COLUMN_MIN));
                    if this.widths.len() <= column {
                        this.widths.resize(column + 1, None);
                    }
                    this.widths[column] = Some(width.as_f32());
                    cx.notify();
                },
            ))
            .on_drag_move::<DetailResize>(cx.listener(
                |this, event: &DragMoveEvent<DetailResize>, _, cx| {
                    let Some((y, start)) = this.detail_resize else {
                        return;
                    };
                    let rows = (start as f32 + (event.event.position.y - y) / ROW_HEIGHT).round();
                    let rows = Some((rows.max(0.) as usize).max(DETAIL_MIN));
                    if this.detail_rows != rows {
                        this.detail_rows = rows;
                        cx.notify();
                    }
                },
            ))
            .on_drag_move::<TextResize>(cx.listener(
                |this, event: &DragMoveEvent<TextResize>, _, cx| {
                    let Some((x, start)) = this.width_resize else {
                        return;
                    };
                    let width = (start + event.event.position.x - x).max(px(TEXT_MIN));
                    this.detail_width = Some(width.as_f32());
                    cx.notify();
                },
            ))
            .child(
                div()
                    .id("extension-view-table")
                    .size_full()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(&self.h_scroll)
                    .child(
                        v_flex()
                            .h_full()
                            .w_full()
                            .min_w(table_width)
                            .children(header)
                            .child(div().flex_1().min_h_0().child(list)),
                    ),
            )
            // Shown while columns are out of view; it hides when they all fit.
            .child(
                Scrollbar::horizontal(&self.h_scroll)
                    .id("extension-view-scrollbar")
                    .mode(ScrollbarMode::Always),
            );

        base.when(!toolbar.is_empty(), |this| {
            this.child(self.render_toolbar(&toolbar, window, cx))
        })
        .child(div().flex_1().min_h_0().child(list))
    }
}

/// Ask what `prompt` asks in a dialog over `window`; the answer goes to
/// extension `id` as `prompt_answered`, with null for a cancel.
pub fn prompt(id: String, root: PathBuf, prompt: Prompt, window: &mut Window, cx: &mut App) {
    let inputs: Vec<(String, Entity<InputState>)> = prompt
        .fields
        .iter()
        .filter(|f| f.kind == FieldKind::Text)
        .map(|f| {
            (
                f.id.clone(),
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(f.placeholder.clone())
                        .default_value(f.value.clone())
                }),
            )
        })
        .collect();
    // The checkboxes' and choices' values, as they are set.
    let picks: Rc<RefCell<Map<String, Value>>> = Rc::new(RefCell::new(
        prompt
            .fields
            .iter()
            .filter_map(|f| match f.kind {
                FieldKind::Checkbox => Some((f.id.clone(), Value::Bool(f.value == "true"))),
                FieldKind::Choice => Some((f.id.clone(), Value::String(f.value.clone()))),
                _ => None,
            })
            .collect(),
    ));
    let answered = Rc::new(std::cell::Cell::new(false));
    let answer = {
        let (id, root, prompt_id, answered) = (
            id.clone(),
            root.clone(),
            prompt.id.clone(),
            answered.clone(),
        );
        Rc::new(move |values: Value, cx: &App| {
            if !answered.replace(true) {
                extensions::view_event(
                    &id,
                    events::PROMPT_ANSWERED,
                    json!({ "root": root, "id": prompt_id, "values": values }),
                    cx,
                );
            }
        })
    };
    let first = inputs.first().map(|(_, input)| input.clone());
    window.open_alert_dialog(cx, move |dialog, _, cx| {
        let fields = v_flex()
            .gap_3()
            .w_full()
            .children(prompt.fields.iter().filter_map(|field| {
                let label =
                    (!field.label.is_empty()).then(|| div().text_sm().child(field.label.clone()));
                Some(match field.kind {
                    FieldKind::Text => {
                        let input = inputs.iter().find(|(id, _)| *id == field.id)?.1.clone();
                        v_flex()
                            .gap_1()
                            .children(label)
                            .child(Input::new(&input))
                            .into_any_element()
                    }
                    FieldKind::Checkbox => {
                        let checked = picks
                            .borrow()
                            .get(&field.id)
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let (picks, key) = (picks.clone(), field.id.clone());
                        Checkbox::new(SharedString::from(format!("prompt-{}", field.id)))
                            .label(field.label.clone())
                            .checked(checked)
                            .on_click(move |checked, window, _| {
                                picks
                                    .borrow_mut()
                                    .insert(key.clone(), Value::Bool(*checked));
                                window.refresh();
                            })
                            .into_any_element()
                    }
                    FieldKind::Choice => {
                        let current = picks
                            .borrow()
                            .get(&field.id)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        v_flex()
                            .gap_1()
                            .children(label)
                            .children(field.options.iter().map(|option| {
                                let (picks, key, value) =
                                    (picks.clone(), field.id.clone(), option.value.clone());
                                Radio::new(SharedString::from(format!(
                                    "prompt-{}-{}",
                                    field.id, option.value
                                )))
                                .label(option.label.clone())
                                .checked(option.value == current)
                                .on_click(move |_, window, _| {
                                    picks
                                        .borrow_mut()
                                        .insert(key.clone(), Value::String(value.clone()));
                                    window.refresh();
                                })
                            }))
                            .into_any_element()
                    }
                    FieldKind::Unknown => return None,
                })
            }));
        let (ok_inputs, ok_picks, ok_fields, ok_answer) = (
            inputs.clone(),
            picks.clone(),
            prompt.fields.clone(),
            answer.clone(),
        );
        let (cancel_answer, close_answer) = (answer.clone(), answer.clone());
        let mut dialog = dialog
            .title(prompt.title.clone())
            .show_cancel(true)
            .ok_text(if prompt.ok.is_empty() {
                "OK".to_string()
            } else {
                prompt.ok.clone()
            })
            .when(!prompt.message.is_empty(), |this| {
                this.description(prompt.message.clone())
            })
            .child(fields)
            .on_ok(move |_, _, cx| {
                let mut values = ok_picks.borrow().clone();
                for (key, input) in &ok_inputs {
                    let text = input.read(cx).value().trim().to_string();
                    if text.is_empty() && ok_fields.iter().any(|f| f.id == *key && f.required) {
                        return false;
                    }
                    values.insert(key.clone(), Value::String(text));
                }
                ok_answer(Value::Object(values), cx);
                true
            })
            .on_cancel(move |_, _, cx| {
                cancel_answer(Value::Null, cx);
                true
            })
            .on_close(move |_, _, cx| close_answer(Value::Null, cx));
        if prompt.danger {
            dialog = dialog.ok_variant(gpui_kit::component::button::ButtonVariant::Danger);
        }
        let _ = cx;
        dialog
    });
    if let Some(input) = first {
        window.defer(cx, move |window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx))
        });
    }
}
