//! Type-to-search: a small search box at the list's bottom-right (Listary).
//!
//! Typing in the list opens this panel without replacing what the main list shows: the list
//! keeps its folder, selection and scroll position. The panel owns its own input, query, results
//! and cursor, and searches the current folder's tree (its own `SearchService`) and this PC's
//! index (`GlobalSearch::search`) in parallel. The two results are merged with the folder's own
//! hits first (`arke_core::sections`).
//!
//! The panel draws at most eight rows so no `uniform_list` is needed. Up and Down move its own
//! cursor; Enter or a double click opens the hit and closes the panel; Esc or a press on the
//! list closes it and gives the keyboard back to the list.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::index_query::{self as iq, NameMatch};
use arke_core::sections::{Layout, Row};
use arke_core::{NavKind, SearchHit, SearchResults, SearchService};
use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, Entity, Focusable as _, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, SharedString, Task, Window, anchored, deferred, div,
    point, prelude::*, svg,
};
use rust_i18n::t;

use super::view::cells;
use super::{AppEvent, Explorer};
use crate::assets::Icon;
use crate::global_search::GlobalSearch;
use crate::press_guard::is_double_click;
use crate::settings::{
    QUICK_SEARCH_ROWS_DEFAULT, QUICK_SEARCH_ROWS_MAX, QUICK_SEARCH_ROWS_MIN, SettingsStore,
};
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{self, UiFont as _};

/// How many index hits the panel asks for, and how many "other places" hits it keeps below the
/// folder's own.
const PC_HITS: usize = 200;

/// The independent state of type-to-search. Opened by the first character typed in the list,
/// closed by Esc, a press on the list, or opening a hit.
pub(crate) struct QuickSearch {
    pub(crate) open: bool,
    input: Entity<TextInput>,
    pub(crate) query: String,
    /// Walks the folder shown and its subfolders.
    service: SearchService,
    /// Root and include-hidden flag the folder walk was started with.
    root: Option<(PathBuf, bool)>,
    /// The folder walk's last results and this PC's last results, kept apart for merging.
    here: Option<SearchResults>,
    elsewhere: Option<SearchResults>,
    /// The merged results on screen.
    pub(super) results: Option<SearchResults>,
    /// The hit the keyboard cursor is on.
    pub(super) cursor: Option<usize>,
    /// The first row the panel's window starts at.
    first_row: usize,
    /// Drops stale index answers when the query changes.
    serial: u64,
    task: Option<Task<()>>,
    /// Watches the PC index's status so a query that ran before its service was ready asks
    /// again once it is.
    watch: Option<gpui::Subscription>,
}

impl QuickSearch {
    pub(super) fn new(
        input: Entity<TextInput>,
        fs: Arc<dyn arke_core::Fs>,
        events_tx: flume::Sender<AppEvent>,
    ) -> Self {
        let tx = events_tx.clone();
        let service = SearchService::with_index(
            fs,
            Arc::new(move |results| {
                let _ = tx.send(AppEvent::QuickSearch(results));
            }),
            Some(Arc::new(crate::global_search::indexed_tree)),
        );
        Self {
            open: false,
            input,
            query: String::new(),
            service,
            root: None,
            here: None,
            elsewhere: None,
            results: None,
            cursor: None,
            first_row: 0,
            serial: 0,
            task: None,
            watch: None,
        }
    }

    /// Stops the background work and clears the panel's state.
    fn reset(&mut self) {
        self.open = false;
        self.query.clear();
        self.service.stop();
        self.root = None;
        self.here = None;
        self.elsewhere = None;
        self.results = None;
        self.cursor = None;
        self.first_row = 0;
        self.serial = self.serial.wrapping_add(1);
        self.task = None;
    }
}

/// The panel's width: a path's worth of room, and no more of the list covered than that.
fn panel_width() -> Pixels {
    theme::scaled_px(420.)
}

/// A row's height, tight: the panel is read at a glance.
fn row_height() -> Pixels {
    theme::h_row_tight()
}

impl Explorer {
    /// Opens the type-to-search panel with `text` in its own box, without changing the folder
    /// list, its selection, or the top search box.
    pub(crate) fn quick_search_open_with(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search.open = true;
        self.quick_search.query = text.to_owned();
        self.quick_search.root = None;
        self.quick_search.here = None;
        self.quick_search.elsewhere = None;
        self.quick_search.results = None;
        self.quick_search.cursor = None;
        self.quick_search.first_row = 0;
        let input = self.quick_search.input.clone();
        input.update(cx, |input, cx| {
            input.replace_text(text.to_owned(), cx);
            let end = input.text().len();
            input.select_range(end..end, cx);
        });
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.quick_search_run(cx);
        cx.notify();
    }

    /// Closes the panel and lets go of its results and background search.
    pub(crate) fn quick_search_close(&mut self, cx: &mut Context<Self>) {
        if !self.quick_search.open && self.quick_search.query.is_empty() {
            return;
        }
        self.quick_search.reset();
        let input = self.quick_search.input.clone();
        input.update(cx, |input, cx| input.set_text("", cx));
        cx.notify();
    }

    /// Keeps the keyboard in the panel's own box.
    fn quick_search_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.quick_search.input.read(cx).focus_handle(cx);
        if !focus.is_focused(window) {
            window.focus(&focus, cx);
        }
    }

    /// The query in the panel's box changed: rerun both searches.
    pub(super) fn on_quick_search_event(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed => {
                if !self.quick_search.open {
                    return;
                }
                let query = self.quick_search.input.read(cx).query_text();
                if query == self.quick_search.query {
                    return;
                }
                self.quick_search.query = query;
                self.quick_search.cursor = None;
                self.quick_search.first_row = 0;
                self.quick_search_run(cx);
                cx.notify();
            }
            InputEvent::Confirm => {
                if !self.quick_search.open {
                    return;
                }
                if self.quick_search.query.trim().is_empty() {
                    self.quick_search_close(cx);
                    window.focus(&self.list_focus, cx);
                    return;
                }
                let ix = self.quick_search.cursor.unwrap_or(0);
                self.quick_search_open_hit(ix, window, cx);
            }
            InputEvent::Cancel => {
                self.quick_search_close(cx);
                window.focus(&self.list_focus, cx);
            }
        }
    }

    /// Starts or updates both searches for the panel's current query.
    fn quick_search_run(&mut self, cx: &mut Context<Self>) {
        self.quick_search.here = None;
        self.quick_search.elsewhere = None;
        self.quick_search.results = None;
        self.quick_search.cursor = None;
        self.quick_search.first_row = 0;
        if !self.quick_search.open || self.quick_search.query.trim().is_empty() {
            self.quick_search.service.stop();
            self.quick_search.root = None;
            self.quick_search.serial = self.quick_search.serial.wrapping_add(1);
            self.quick_search.task = None;
            cx.notify();
            return;
        }
        let clock = crate::platform::sys::clock();
        if let Some(root) = self.current_path().map(Path::to_path_buf) {
            let key = (root.clone(), self.display.show_hidden);
            let query = iq::Query {
                names: NameMatch::Exact,
                ..iq::Query::parse(&self.quick_search.query, clock)
            };
            let listing = self.root_listing(&root);
            if self.quick_search.root.as_ref() == Some(&key) {
                self.quick_search.service.set_listed(query, listing);
            } else {
                self.quick_search.service.start_listed(
                    root,
                    self.display.show_hidden,
                    query,
                    listing,
                );
                self.quick_search.root = Some(key);
            }
        } else {
            self.quick_search.service.stop();
            self.quick_search.root = None;
        }
        self.quick_search_global(cx);
        cx.notify();
    }

    /// Watches the PC index's status for as long as the panel may be open, asking again when the
    /// index service becomes ready or its content changes.
    fn quick_search_watch_global(&mut self, cx: &mut Context<Self>) {
        if self.quick_search.watch.is_some() {
            return;
        }
        let Some(global) = GlobalSearch::global(cx) else {
            return;
        };
        self.quick_search.watch = Some(cx.observe(&global, |this: &mut Self, _, cx| {
            if this.quick_search.open && !this.quick_search.query.trim().is_empty() {
                this.quick_search_global(cx);
            }
        }));
    }

    /// Queries this PC's index for the panel's query in the background.
    fn quick_search_global(&mut self, cx: &mut Context<Self>) {
        self.quick_search_watch_global(cx);
        self.quick_search.serial = self.quick_search.serial.wrapping_add(1);
        let serial = self.quick_search.serial;
        self.quick_search.task = None;
        let query = iq::without_content(&self.quick_search.query)
            .trim()
            .to_string();
        if query.is_empty() {
            self.quick_search.elsewhere = None;
            return;
        }
        let here = self.current_path().map(Path::to_path_buf);
        let search = GlobalSearch::global(cx).and_then(|g| {
            let g = g.read(cx);
            if !g.enabled() {
                None
            } else {
                g.search(query, PC_HITS, false, iq::BestBy::Match, here, cx)
            }
        });
        let Some(search) = search else {
            self.quick_search.elsewhere = None;
            return;
        };
        self.quick_search.task = Some(cx.spawn(async move |this, cx| {
            let found = search.await;
            let _ = this.update(cx, |this, cx| {
                if !this.quick_search.open || this.quick_search.serial != serial {
                    return;
                }
                this.quick_search.task = None;
                let generation = this.quick_search.service.current_gen();
                this.quick_search.elsewhere = Some(super::scope::to_results(found, generation));
                this.quick_search_merge(cx);
            });
        }));
    }

    /// A folder walk result arrived: keep it and merge it with the index result.
    pub(super) fn handle_quick_search(&mut self, results: SearchResults, cx: &mut Context<Self>) {
        if !self.quick_search.open || results.generation != self.quick_search.service.current_gen()
        {
            return;
        }
        self.quick_search.here = Some(results);
        self.quick_search_merge(cx);
    }

    /// Puts the folder walk's and this PC's hits into one list, the folder's own first.
    fn quick_search_merge(&mut self, cx: &mut Context<Self>) {
        let here = self.quick_search.here.clone();
        let elsewhere = self.quick_search.elsewhere.clone();
        let results = match (&here, &elsewhere) {
            (Some(here), Some(pc)) => {
                let (hits, own) =
                    arke_core::sections::merge(here, pc, arke_core::sections::MAX_ELSEWHERE);
                let similar = here.similar.saturating_add(pc.similar);
                Some(SearchResults {
                    generation: here.generation,
                    root: PathBuf::new(),
                    hits: Arc::new(hits),
                    matched: here.matched.saturating_add(pc.matched),
                    scanned: here.scanned,
                    errors: here.errors,
                    searching: here.searching || pc.searching,
                    truncated: here.truncated || pc.truncated,
                    contents: here.contents,
                    read: here.read,
                    similar,
                    similar_here: here.similar,
                    here: own,
                })
            }
            (Some(here), None) => Some(here.clone()),
            (None, Some(pc)) => Some(pc.clone()),
            (None, None) => None,
        };
        let len = results.as_ref().map_or(0, |r| r.hits.len());
        self.quick_search.cursor = self
            .quick_search
            .cursor
            .filter(|_| len > 0)
            .map(|ix| ix.min(len - 1));
        self.quick_search.results = results;
        cx.notify();
    }

    /// The rows of the panel's results: section titles of a merged search, then hits.
    fn quick_search_layout(&self) -> Layout {
        let Some(results) = self.quick_search.results.as_ref() else {
            return Layout::plain(0, None);
        };
        let hits = results.hits.len();
        if self.quick_search.here.is_some() && self.quick_search.elsewhere.is_some() {
            Layout::merged(hits, results.here, None)
        } else {
            Layout::plain(hits, None)
        }
    }

    /// The panel, at the list's bottom-right: results above and the search box fixed at the
    /// bottom. `None` unless type-to-search opened it.
    pub(super) fn render_quick_search(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.quick_search.open {
            return None;
        }
        let max_rows = self.quick_search_max_rows(cx);
        let layout = self.quick_search_layout();
        let first = self.quick_search_window(layout, max_rows);
        let mut rows = self.render_quick_search_rows(layout, first, max_rows, window, cx);
        if rows.is_empty() && !self.quick_search.query.trim().is_empty() {
            let searching = self
                .quick_search
                .results
                .as_ref()
                .is_none_or(|r| r.searching);
            rows.push(dim_row(if searching {
                t!("list.searching")
            } else {
                t!("list.no_match")
            }));
        }
        let list = self.list_bounds.get();
        let width =
            panel_width().min((list.size.width - theme::s_32()).max(theme::scaled_px(240.)));
        let max_height = (list.size.height - theme::s_32()).max(theme::h_ctl() * 5.);
        let corner = point(list.right() - theme::s_16(), list.bottom() - theme::s_16());
        let card = div()
            .id("quick-search")
            .debug_selector(|| "quick-search".to_owned())
            .w(width)
            .max_h(max_height)
            .flex()
            .flex_col()
            .rounded(theme::r_12())
            .bg(theme::overlay())
            .shadow(theme::elev_3())
            .ui_font()
            .text_size(theme::fs_14())
            .text_color(theme::text())
            // Over the list, and the list's underneath: the wheel and a press belong to the
            // panel, which must not start a marquee or scroll the rows it covers.
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(
                MouseButton::Left,
                |_: &MouseDownEvent, _, cx| cx.stop_propagation(),
            )
            .on_mouse_down(
                MouseButton::Right,
                |_: &MouseDownEvent, _, cx| cx.stop_propagation(),
            )
            .on_key_down(cx.listener(Self::quick_search_key))
            .when(!rows.is_empty(), |d| {
                d.child(
                    div()
                        .py(theme::s_4())
                        .flex_none()
                        .border_b_1()
                        .border_color(theme::line())
                        .flex()
                        .flex_col()
                        .children(rows),
                )
            })
            .child(self.render_quick_search_box());
        Some(
            deferred(
                anchored()
                    .anchor(Anchor::BottomRight)
                    .snap_to_window_with_margin(theme::s_8())
                    .position(corner)
                    .child(card),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// The panel's bottom row: its own search box.
    fn render_quick_search_box(&self) -> impl IntoElement {
        div()
            .h(theme::h_ctl())
            .flex_none()
            .px(theme::s_12())
            .flex()
            .items_center()
            .gap(theme::s_8())
            .child(
                svg()
                    .path(Icon::Search.path())
                    .size(theme::icon_sm())
                    .flex_none()
                    .text_color(theme::text_muted()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.quick_search.input.clone()),
            )
    }

    /// Rows the panel draws, configured in Settings and clamped to its bounds.
    fn quick_search_max_rows(&self, cx: &App) -> usize {
        SettingsStore::try_global(cx).map_or(QUICK_SEARCH_ROWS_DEFAULT, |s| {
            s.read(cx)
                .settings
                .quick_search_rows_count()
                .clamp(QUICK_SEARCH_ROWS_MIN, QUICK_SEARCH_ROWS_MAX)
        })
    }

    /// Which row the panel starts at: the window slice. It stays where it is and only moves when
    /// the cursor leaves the rows on screen.
    fn quick_search_window(&mut self, layout: Layout, max_rows: usize) -> usize {
        let total = layout.row_count();
        let shown = max_rows.min(total);
        let mut first = self.quick_search.first_row.min(total.saturating_sub(shown));
        if let Some(row) = self.quick_search.cursor.map(|ix| layout.row_of_hit(ix)) {
            if row < first {
                first = row;
            } else if row >= first + shown {
                first = row + 1 - shown;
            }
        }
        self.quick_search.first_row = first;
        first
    }

    /// Up and Down in the panel: move its own cursor, not the list's.
    fn quick_search_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let forward = match event.keystroke.key.as_str() {
            "up" => false,
            "down" => true,
            _ => return,
        };
        cx.stop_propagation();
        self.quick_search_step(forward, cx);
    }

    /// The hit before (`forward` false) or after the panel's cursor.
    fn quick_search_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let layout = self.quick_search_layout();
        let last = layout.row_count().saturating_sub(1);
        let Some(cursor) = self.quick_search.cursor else {
            if let Some(ix) = (0..=last).find_map(|row| layout.hit_at_row(row)) {
                self.quick_search.cursor = Some(ix);
                cx.notify();
            }
            return;
        };
        let on = layout.row_of_hit(cursor);
        let mut row = if forward {
            on + 1
        } else {
            on.saturating_sub(1)
        };
        while row <= last {
            if let Some(ix) = layout.hit_at_row(row) {
                self.quick_search.cursor = Some(ix);
                cx.notify();
                return;
            }
            if forward {
                row += 1;
            } else if row == 0 {
                return;
            } else {
                row -= 1;
            }
        }
    }

    /// The rows of the panel's window `first..`: section titles of a merged search and hits.
    fn render_quick_search_rows(
        &self,
        layout: Layout,
        first: usize,
        max_rows: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(results) = self.quick_search.results.as_ref() else {
            return Vec::new();
        };
        let cursor = self.quick_search.cursor;
        let scale = window.scale_factor();
        let base = (!results.root.as_os_str().is_empty()).then_some(results.root.as_path());
        let mut rows = Vec::with_capacity(max_rows);
        for row in first..(first + max_rows).min(layout.row_count()) {
            match layout.row(row) {
                Some(Row::HereTitle) => rows.push(dim_row(t!("scope.section_here"))),
                Some(Row::ElsewhereTitle) => rows.push(dim_row(t!("scope.section_elsewhere"))),
                Some(Row::Similar) | None => {}
                Some(Row::Hit(ix)) => {
                    if let Some(hit) = results.hits.get(ix) {
                        let location = cells::hit_location(base, hit);
                        rows.push(hit_row(ix, hit, location, cursor == Some(ix), scale, cx));
                    }
                }
            }
        }
        rows
    }

    /// A click on a hit row: moves the panel's cursor and keeps the keyboard in its box.
    fn quick_search_select(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.quick_search.cursor = Some(ix);
        self.quick_search_focus(window, cx);
        cx.notify();
    }

    /// Opens hit `ix` of the panel: a folder in this tab, a file with the shell, and closes the
    /// panel.
    fn quick_search_open_hit(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((root, hit)) = self
            .quick_search
            .results
            .as_ref()
            .and_then(|r| r.hits.get(ix).map(|hit| (r.root.clone(), Arc::clone(hit))))
        else {
            return;
        };
        let path = root.join(&*hit.rel);
        let is_dir = hit.entry.is_dir_like();
        self.quick_search_close(cx);
        window.focus(&self.list_focus, cx);
        if is_dir {
            self.navigate(path, NavKind::New, cx);
        } else {
            self.open_file(path, cx);
        }
    }
}

#[cfg(test)]
impl Explorer {
    pub(crate) fn quick_search_hits_for_test(&self) -> Vec<String> {
        self.quick_search
            .results
            .as_ref()
            .filter(|r| !r.searching)
            .map_or_default(|r| r.hits.iter().map(|h| h.rel.to_string()).collect())
    }

    pub(crate) fn quick_search_row_count_for_test(&self) -> usize {
        self.quick_search_layout().row_count()
    }
}

/// A line of the panel that is no hit: a block's title ("This folder", "Other places"), or the
/// word that nothing matches. Small and dim as the list's own titles, and taking no click.
fn dim_row(label: Cow<'static, str>) -> AnyElement {
    div()
        .h(row_height())
        .px(theme::s_12())
        .flex()
        .items_center()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(theme::fs_12())
                .text_color(theme::text_subtle())
                .child(label.into_owned()),
        )
        .into_any_element()
}

/// One hit: its icon, its name, and its folder dimmed beside it.
fn hit_row(
    ix: usize,
    hit: &SearchHit,
    location: String,
    cursor: bool,
    scale: f32,
    cx: &mut Context<Explorer>,
) -> AnyElement {
    let entry = &hit.entry;
    div()
        .id(("quick-search-hit", ix))
        .h(row_height())
        .mx(theme::s_4())
        .px(theme::s_8())
        .flex()
        .items_center()
        .gap(theme::s_8())
        .rounded(theme::r_8())
        .cursor_pointer()
        .when(cursor, |d| d.bg(theme::list_selection(true)))
        .hover(|s| s.bg(theme::wash()))
        .child(cells::entry_visual(
            entry,
            None,
            theme::icon(),
            theme::icon(),
            scale,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_baseline()
                .gap(theme::s_8())
                .child(
                    div()
                        .flex_shrink(1.)
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(Arc::clone(&entry.name))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_subtle())
                        .child(location),
                ),
        )
        // A press moves the panel's cursor only: the box keeps the keyboard.
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                this.quick_search_select(ix, window, cx);
            }),
        )
        // A double click opens the hit and closes the panel.
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            if is_double_click(event.click_count()) {
                this.quick_search_open_hit(ix, window, cx);
            }
        }))
        .into_any_element()
}
