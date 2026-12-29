//! Type-to-search: a small search box at the list's bottom-right (Listary).
//!
//! Typing in the list opens this panel without replacing what the main list shows: the list
//! keeps its folder, selection and scroll position. The panel owns its own input, query, results
//! and cursor, and searches the current folder's tree (its own `SearchService`) and this PC's
//! index (`GlobalSearch::search`) in parallel. The two results are merged with the folder's own
//! hits first (`arke_core::sections`).
//!
//! The panel draws at most eight rows so no `uniform_list` is needed. The first hit is selected
//! as soon as results arrive; Up and Down move its own cursor; Enter or a double click opens the
//! hit and closes the panel; Esc or a press on the list closes it and gives the keyboard back to
//! the list.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::index_query::{self as iq, NameMatch};
use arke_core::sections::{Layout, Row};
use arke_core::{Entry, NavKind, SearchHit, SearchResults, SearchService, Selection};
use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, Entity, Focusable as _, MouseButton,
    MouseDownEvent, Pixels, SharedString, Task, Window, anchored, deferred, div, point, prelude::*,
    svg,
};
use rust_i18n::t;

use super::dnd::{DragPreview, DraggedFiles};
use super::ops::OpFollowUp;
use super::view::cells;
use super::{
    AppEvent, Explorer, QuickSearchClear, QuickSearchCursorNext, QuickSearchCursorPrev,
    QuickSearchExtendNext, QuickSearchExtendPrev, QuickSearchNext, QuickSearchPrev,
};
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

/// Selection in the quick search's hits, keyed by full path so a live result refresh keeps the
/// items that are still there.
#[derive(Default)]
pub(crate) struct QuickPick {
    selection: Selection,
    picked: bool,
    keys: Option<(Arc<Vec<Arc<SearchHit>>>, Arc<Vec<Entry>>)>,
}

/// The inline rename box a quick result opens.
pub(super) struct QuickRename {
    path: PathBuf,
    input: Entity<TextInput>,
    _subscription: Vec<gpui::Subscription>,
}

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
    /// Selected hits and their keys (full paths).
    pick: QuickPick,
    /// Rename box in a result row, when one is being renamed.
    renaming: Option<QuickRename>,
    /// The first row the panel's window starts at.
    first_row: usize,
    /// Drops stale index answers when the query changes.
    serial: u64,
    task: Option<Task<()>>,
    /// Watches the PC index's status so a query that ran before its service was ready asks
    /// again once it is.
    watch: Option<gpui::Subscription>,
    /// Paths this panel saw removed by an operation; later results leave them out.
    gone: std::collections::HashSet<PathBuf>,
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
            pick: QuickPick::default(),
            renaming: None,
            first_row: 0,
            serial: 0,
            task: None,
            watch: None,
            gone: std::collections::HashSet::new(),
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
        self.pick = QuickPick::default();
        self.renaming = None;
        self.first_row = 0;
        self.serial = self.serial.wrapping_add(1);
        self.task = None;
        self.gone.clear();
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

/// Full path of a quick hit.
fn quick_hit_path(root: &Path, hit: &SearchHit) -> PathBuf {
    root.join(&*hit.rel)
}

/// Where the cursor lands on a fresh list of `keys`: the remembered hit when it is still there,
/// else the first hit so the panel always has a default selection.
fn quick_search_cursor_for(cursor_key: Option<Arc<str>>, keys: Option<&[Entry]>) -> Option<usize> {
    let keys = keys?;
    if keys.is_empty() {
        return None;
    }
    Some(
        cursor_key
            .and_then(|key| keys.iter().position(|e| e.name == key))
            .unwrap_or(0),
    )
}

/// Key the quick pick files `hit` under: its full path, so a merge or refresh keeps the item.
fn quick_hit_key(root: &Path, hit: &SearchHit) -> Arc<str> {
    Arc::from(quick_hit_path(root, hit).to_string_lossy().into_owned())
}

/// The hit as an entry named by its full path, for `Selection`.
fn quick_hit_entry(root: &Path, hit: &SearchHit) -> Entry {
    let mut entry = hit.entry.clone();
    entry.name = quick_hit_key(root, hit);
    entry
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
        self.quick_search.pick = QuickPick::default();
        self.quick_search.renaming = None;
        self.quick_search.first_row = 0;
        let input = self.quick_search.input.clone();
        input.update(cx, |input, cx| {
            input.replace_text(text.to_owned(), cx);
            let end = input.text().len();
            input.select_range(end..end, cx);
            input.set_yield_to_items(false);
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
        input.update(cx, |input, cx| {
            input.set_text("", cx);
            input.set_yield_to_items(false);
        });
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
                self.quick_search.pick = QuickPick::default();
                self.quick_search.first_row = 0;
                self.quick_search_sync_input(cx);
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
                if self.quick_search_has_selection() {
                    let targets = self.quick_search_selected_items();
                    let files: Vec<PathBuf> = targets
                        .iter()
                        .filter(|(_, is_dir)| !*is_dir)
                        .map(|(path, _)| path.clone())
                        .collect();
                    if files.len() > 1 {
                        self.quick_search_close(cx);
                        window.focus(&self.list_focus, cx);
                        self.open_files(files, cx);
                        return;
                    }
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

    /// The panel's hits as entries named by full path, for `Selection`.
    fn quick_search_keys(&mut self) -> Option<Arc<Vec<Entry>>> {
        let (hits, root) = {
            let results = self.quick_search.results.as_ref()?;
            (Arc::clone(&results.hits), results.root.clone())
        };
        if let Some((of, keys)) = &self.quick_search.pick.keys
            && Arc::ptr_eq(of, &hits)
        {
            return Some(Arc::clone(keys));
        }
        let keys: Arc<Vec<Entry>> =
            Arc::new(hits.iter().map(|hit| quick_hit_entry(&root, hit)).collect());
        self.quick_search.pick.keys = Some((hits, Arc::clone(&keys)));
        Some(keys)
    }

    /// Whether the panel has a result selected, so item actions apply instead of text editing.
    pub(crate) fn quick_search_has_selection(&self) -> bool {
        !self.quick_search_selected_hits().is_empty()
    }

    /// Whether an inline rename box is open in the panel.
    pub(crate) fn quick_search_renaming(&self) -> bool {
        self.quick_search.renaming.is_some()
    }

    /// Selected hits in list order, with full paths.
    pub(crate) fn quick_search_selected_hits(&self) -> Vec<(PathBuf, Arc<SearchHit>)> {
        let Some(results) = self.quick_search.results.as_ref() else {
            return Vec::new();
        };
        let at = |hit: &Arc<SearchHit>| (quick_hit_path(&results.root, hit), Arc::clone(hit));
        if !self.quick_search.pick.picked {
            return self
                .quick_search
                .cursor
                .and_then(|ix| results.hits.get(ix))
                .map(at)
                .into_iter()
                .collect();
        }
        if self.quick_search.pick.selection.is_empty() {
            return Vec::new();
        }
        results
            .hits
            .iter()
            .filter(|hit| {
                self.quick_search
                    .pick
                    .selection
                    .contains(&quick_hit_key(&results.root, hit))
            })
            .map(at)
            .collect()
    }

    /// Selected hits with whether each is a folder (menus, shelf, drag).
    pub(crate) fn quick_search_selected_items(&self) -> Vec<(PathBuf, bool)> {
        self.quick_search_selected_hits()
            .into_iter()
            .map(|(path, hit)| (path, hit.entry.is_dir_like()))
            .collect()
    }

    /// Dragged from quick hit `ix`: the selection if it is in it, else just that hit.
    pub(crate) fn quick_search_drag_items(&self, ix: usize) -> Vec<(PathBuf, bool)> {
        let Some(results) = self.quick_search.results.as_ref() else {
            return Vec::new();
        };
        let Some(hit) = results.hits.get(ix) else {
            return Vec::new();
        };
        if self.quick_search_hit_selected(ix, hit) && self.quick_search_has_selection() {
            self.quick_search_selected_items()
        } else {
            vec![(quick_hit_path(&results.root, hit), hit.entry.is_dir_like())]
        }
    }

    /// Focus handle the quick search box returns to when a menu closes.
    pub(crate) fn quick_search_focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.quick_search.input.read(cx).focus_handle(cx)
    }

    /// Whether `ix` is selected, for drawing its row.
    fn quick_search_hit_selected(&self, ix: usize, hit: &SearchHit) -> bool {
        let Some(results) = self.quick_search.results.as_ref() else {
            return false;
        };
        if self.quick_search.pick.picked {
            self.quick_search
                .pick
                .selection
                .contains(&quick_hit_key(&results.root, hit))
        } else {
            self.quick_search.cursor == Some(ix)
        }
    }

    /// Before the first explicit gesture, the cursor hit counts as the selection; make it real.
    fn quick_search_adopt_implicit(&mut self, keys: &[Entry]) {
        if self.quick_search.pick.picked {
            return;
        }
        self.quick_search.pick.picked = true;
        self.quick_search.pick.selection = Selection::default();
        if let Some(ix) = self.quick_search.cursor {
            self.quick_search.pick.selection.select_only(keys, ix);
        }
    }

    /// Selects only hit `ix`.
    fn quick_search_select_only(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(keys) = self.quick_search_keys() else {
            return;
        };
        self.quick_search.pick.picked = true;
        self.quick_search.pick.selection.select_only(&keys, ix);
        self.quick_search.cursor = Some(ix);
        self.quick_search_sync_input(cx);
        cx.notify();
    }

    /// Shift+click/arrow: selects from the anchor to hit `ix`.
    fn quick_search_extend(&mut self, ix: usize, additive: bool, cx: &mut Context<Self>) {
        let Some(keys) = self.quick_search_keys() else {
            return;
        };
        self.quick_search_adopt_implicit(&keys);
        self.quick_search
            .pick
            .selection
            .extend_to(&keys, ix, additive);
        self.quick_search.cursor = Some(ix);
        self.quick_search_sync_input(cx);
        cx.notify();
    }

    /// Ctrl+arrow: moves the cursor without changing the selection.
    fn quick_search_move_cursor(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(keys) = self.quick_search_keys() else {
            return;
        };
        self.quick_search_adopt_implicit(&keys);
        self.quick_search.pick.selection.move_cursor(&keys, ix);
        self.quick_search.cursor = Some(ix);
        self.quick_search_sync_input(cx);
        cx.notify();
    }

    /// Drops hits an operation removed from the panel now, and keeps them out of later results.
    pub(super) fn quick_search_forget(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if !self.quick_search.open || paths.is_empty() {
            return;
        }
        self.quick_search.gone.extend(paths.iter().cloned());
        let cursor_key = self.quick_search.cursor.and_then(|ix| {
            self.quick_search
                .results
                .as_ref()
                .and_then(|r| r.hits.get(ix).map(|hit| quick_hit_key(&r.root, hit)))
        });
        if let Some(results) = self.quick_search.results.take() {
            self.quick_search.results = Some(self.quick_search_without_gone(results));
        }
        let keys = self.quick_search_keys();
        self.quick_search.cursor =
            quick_search_cursor_for(cursor_key, keys.as_ref().map(|k| k.as_slice()));
        if self.quick_search.pick.picked
            && let Some(keys) = keys.as_ref()
        {
            self.quick_search.pick.selection.retain_existing(keys);
            if self.quick_search.pick.selection.is_empty() {
                self.quick_search.pick.picked = false;
                self.quick_search.cursor = quick_search_cursor_for(None, Some(keys.as_slice()));
            }
        }
        self.quick_search_sync_input(cx);
        cx.notify();
    }

    /// `results` without the hits this panel's operations removed.
    fn quick_search_without_gone(&self, mut results: SearchResults) -> SearchResults {
        if self.quick_search.gone.is_empty() {
            return results;
        }
        let gone = |hit: &Arc<SearchHit>| {
            self.quick_search
                .gone
                .contains(&quick_hit_path(&results.root, hit))
        };
        if !results.hits.iter().any(gone) {
            return results;
        }
        let len = results.hits.len();
        let here = if results.here > 0 {
            results.here.min(len)
        } else {
            len
        };
        let here_kept = results.hits[..here].iter().filter(|hit| !gone(hit)).count();
        let kept: Vec<_> = results
            .hits
            .iter()
            .filter(|hit| !gone(hit))
            .cloned()
            .collect();
        let dropped = len - kept.len();
        results.matched = results
            .matched
            .saturating_sub(u32::try_from(dropped).unwrap_or(u32::MAX));
        results.hits = Arc::new(kept);
        if results.here > 0 {
            results.here = here_kept;
        }
        results.similar = 0;
        results.similar_here = 0;
        results
    }

    /// Starts or updates both searches for the panel's current query, clearing what was shown.
    fn quick_search_run(&mut self, cx: &mut Context<Self>) {
        self.quick_search.here = None;
        self.quick_search.elsewhere = None;
        self.quick_search.results = None;
        self.quick_search.cursor = None;
        self.quick_search.first_row = 0;
        self.quick_search_start(cx);
    }

    /// Re-runs both searches keeping the selection and cursor until the new results are in.
    pub(super) fn quick_search_refresh(&mut self, cx: &mut Context<Self>) {
        if !self.quick_search.open || self.quick_search.query.trim().is_empty() {
            return;
        }
        self.quick_search_start(cx);
    }

    /// Starts or updates both searches for the panel's current query.
    fn quick_search_start(&mut self, cx: &mut Context<Self>) {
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
        let cursor_key = self.quick_search.cursor.and_then(|ix| {
            self.quick_search
                .results
                .as_ref()
                .and_then(|r| r.hits.get(ix).map(|hit| quick_hit_key(&r.root, hit)))
        });
        let results = results.map(|results| self.quick_search_without_gone(results));
        self.quick_search.results = results;
        let keys = self.quick_search_keys();
        self.quick_search.cursor =
            quick_search_cursor_for(cursor_key, keys.as_ref().map(|k| k.as_slice()));
        if self.quick_search.pick.picked
            && let Some(keys) = keys.as_ref()
        {
            self.quick_search.pick.selection.retain_existing(keys);
            if self.quick_search.pick.selection.is_empty() {
                self.quick_search.pick.picked = false;
                self.quick_search.cursor = quick_search_cursor_for(None, Some(keys.as_slice()));
            }
        }
        self.quick_search_sync_input(cx);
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
            .key_context("QuickSearch")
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

    /// Keeps the input's item-key yielding in step with whether a result is selected.
    fn quick_search_sync_input(&mut self, cx: &mut Context<Self>) {
        let yield_to_items = self.quick_search_has_selection();
        let input = self.quick_search.input.clone();
        input.update(cx, |input, _| input.set_yield_to_items(yield_to_items));
    }

    /// Moves the panel cursor (`forward`, Shift extends, Ctrl moves the cursor alone).
    fn quick_search_move(
        &mut self,
        forward: bool,
        extend: bool,
        cursor_only: bool,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_step(forward, extend, cursor_only, cx);
    }

    pub(super) fn quick_search_prev(
        &mut self,
        _: &QuickSearchPrev,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_move(false, false, false, cx);
    }

    pub(super) fn quick_search_next(
        &mut self,
        _: &QuickSearchNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_move(true, false, false, cx);
    }

    pub(super) fn quick_search_extend_prev(
        &mut self,
        _: &QuickSearchExtendPrev,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_move(false, true, false, cx);
    }

    pub(super) fn quick_search_extend_next(
        &mut self,
        _: &QuickSearchExtendNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_move(true, true, false, cx);
    }

    pub(super) fn quick_search_cursor_prev(
        &mut self,
        _: &QuickSearchCursorPrev,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_move(false, false, true, cx);
    }

    pub(super) fn quick_search_cursor_next(
        &mut self,
        _: &QuickSearchCursorNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_move(true, false, true, cx);
    }

    /// Esc: closes the panel and gives the keyboard back to the list.
    pub(super) fn quick_search_clear(
        &mut self,
        _: &QuickSearchClear,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_close(cx);
        window.focus(&self.list_focus, cx);
    }

    /// The hit before (`forward` false) or after the panel's cursor, selecting it as a list does.
    fn quick_search_step(
        &mut self,
        forward: bool,
        extend: bool,
        cursor_only: bool,
        cx: &mut Context<Self>,
    ) {
        let layout = self.quick_search_layout();
        let last = layout.row_count().saturating_sub(1);
        let target = match self.quick_search.cursor {
            Some(cursor) => {
                let on = layout.row_of_hit(cursor);
                let mut row = if forward {
                    on + 1
                } else {
                    on.saturating_sub(1)
                };
                loop {
                    if row <= last
                        && let Some(ix) = layout.hit_at_row(row)
                    {
                        break Some(ix);
                    }
                    if forward {
                        if row >= last {
                            break None;
                        }
                        row += 1;
                    } else if row == 0 {
                        break None;
                    } else {
                        row -= 1;
                    }
                }
            }
            None => (0..=last).find_map(|row| layout.hit_at_row(row)),
        };
        let Some(ix) = target else {
            return;
        };
        if extend {
            self.quick_search_extend(ix, false, cx);
        } else if cursor_only {
            self.quick_search_move_cursor(ix, cx);
        } else {
            self.quick_search_select_only(ix, cx);
        }
    }

    /// Ctrl+Enter: opens the selected folder(s) in new tabs; a selected file opens its folder
    /// here with the file selected.
    pub(super) fn quick_search_open_in_new_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = self.menu_targets();
        if targets.is_empty() {
            return;
        }
        if Self::open_folders_in_tabs(&targets, cx) {
            return;
        }
        match targets.as_slice() {
            [(path, true)] => cx.emit(super::ExplorerEvent::OpenInNewTab {
                path: path.clone(),
                activate: true,
            }),
            [(path, false)] => {
                let Some(parent) = path.parent() else {
                    return;
                };
                let Some(name) = path
                    .file_name()
                    .map(|n| Arc::from(n.to_string_lossy().into_owned()))
                else {
                    return;
                };
                self.navigate_selecting(parent.to_path_buf(), NavKind::New, Some(name), cx);
                window.focus(&self.list_focus, cx);
            }
            _ => {}
        }
    }

    /// Whether a quick hit is cut and not pasted yet, for drawing it faded.
    fn quick_search_hit_cut(&self, path: &Path, cx: &App) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let name: Arc<str> = Arc::from(name.to_string_lossy().as_ref());
        self.cut_flags_in(parent, &[name], cx) == [true]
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
                        let path = quick_hit_path(&results.root, hit);
                        let selected = self.quick_search_hit_selected(ix, hit);
                        let renaming = self
                            .quick_search
                            .renaming
                            .as_ref()
                            .filter(|rename| rename.path == path)
                            .map(|rename| &rename.input);
                        let cut = self.quick_search_hit_cut(&path, cx);
                        rows.push(hit_row(
                            ix,
                            hit,
                            location,
                            selected,
                            cursor == Some(ix),
                            cut,
                            renaming,
                            scale,
                            cx,
                        ));
                    }
                }
            }
        }
        rows
    }

    /// A left press on a hit row: selects it as a file list does (plain, Ctrl, Shift) and keeps
    /// the keyboard in the panel's box.
    fn quick_search_press(
        &mut self,
        ix: usize,
        m: gpui::Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(keys) = self.quick_search_keys() else {
            return;
        };
        self.quick_search_adopt_implicit(&keys);
        self.quick_search.pick.picked = true;
        if m.shift {
            self.quick_search
                .pick
                .selection
                .extend_to(&keys, ix, m.control);
        } else if m.control {
            self.quick_search.pick.selection.toggle(&keys, ix);
        } else {
            self.quick_search.pick.selection.select_only(&keys, ix);
        }
        self.quick_search.cursor = Some(ix);
        self.quick_search_sync_input(cx);
        self.quick_search_focus(window, cx);
        cx.notify();
    }

    /// Right press on a hit row: only a selected row opens the menu; an unselected row is left
    /// alone.
    fn quick_search_right_press(
        &mut self,
        ix: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let selected = self
            .quick_search
            .results
            .as_ref()
            .and_then(|r| r.hits.get(ix))
            .is_some_and(|hit| self.quick_search_hit_selected(ix, hit));
        if !selected {
            return;
        }
        self.quick_search.cursor = Some(ix);
        self.open_context_menu(event.position, window, cx);
    }

    /// Starts renaming the selected hit in place (F2 or the menu's Rename).
    pub(in crate::explorer) fn quick_search_start_rename(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor_path = self.quick_search.results.as_ref().and_then(|results| {
            self.quick_search
                .cursor
                .and_then(|ix| results.hits.get(ix))
                .map(|hit| (quick_hit_path(&results.root, hit), Arc::clone(hit)))
        });
        let Some((path, hit)) =
            cursor_path.or_else(|| self.quick_search_selected_hits().into_iter().next())
        else {
            return;
        };
        let Some(leaf) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return;
        };
        let is_dir = hit.entry.is_dir_like();
        let range = arke_core::path::rename_selection(&leaf, is_dir);
        let input = cx.new(|cx| {
            let mut input = TextInput::new("", cx);
            input.set_text(leaf, cx);
            input.select_range(range, cx);
            input
        });
        let focus = input.read(cx).focus_handle(cx);
        let subscriptions =
            vec![
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::Confirm => this.quick_search_commit_rename(window, cx),
                        InputEvent::Cancel => this.quick_search_cancel_rename(window, cx),
                        InputEvent::Changed => {}
                    }
                }),
                cx.on_blur(&focus, window, |this, window, cx| {
                    this.quick_search_commit_rename(window, cx);
                }),
            ];
        self.quick_search.renaming = Some(QuickRename {
            path,
            input,
            _subscription: subscriptions,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn quick_search_commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = self.quick_search.renaming.take() else {
            return;
        };
        let typed = rename.input.read(cx).text().trim().to_owned();
        let same = rename
            .path
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == typed);
        if !typed.is_empty() && !same && super::ops::commit_problem(&typed).is_none() {
            let op = crate::shell::FileOp::Rename {
                path: rename.path,
                new_name: typed,
            };
            self.run_op(op, OpFollowUp::default(), cx);
        }
        self.quick_search_focus(window, cx);
        cx.notify();
    }

    fn quick_search_cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.quick_search.renaming = None;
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

    pub(crate) fn quick_search_renaming_for_test(&self) -> bool {
        self.quick_search_renaming()
    }

    pub(crate) fn quick_search_right_press_for_test(
        &mut self,
        ix: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quick_search_right_press(ix, event, window, cx);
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

/// One hit: its icon, its name, and its folder dimmed beside it. A selected row is washed, a cut
/// item is faded, and while renaming the name is a box.
#[expect(clippy::too_many_arguments, reason = "the row's state is explicit")]
fn hit_row(
    ix: usize,
    hit: &SearchHit,
    location: String,
    selected: bool,
    cursor: bool,
    cut: bool,
    renaming: Option<&Entity<TextInput>>,
    scale: f32,
    cx: &mut Context<Explorer>,
) -> AnyElement {
    let entry = &hit.entry;
    if let Some(input) = renaming {
        return div()
            .id(("quick-search-rename", ix))
            .h(row_height())
            .mx(theme::s_4())
            .px(theme::s_8())
            .flex()
            .items_center()
            .gap(theme::s_8())
            .rounded(theme::r_8())
            .bg(theme::list_selection(true))
            .child(cells::entry_visual(
                entry,
                None,
                theme::icon(),
                theme::icon(),
                scale,
            ))
            .child(div().flex_1().min_w_0().child(input.clone()))
            .into_any_element();
    }
    let source = cx.entity().downgrade();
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
        .when(selected, |d| d.bg(theme::list_selection(true)))
        .when(cursor && !selected, |d| d.bg(theme::wash()))
        .when(cut, |d| d.opacity(0.55))
        .hover(|s| s.bg(theme::wash()))
        .on_drag(DraggedFiles::from_list(source, ix), |dragged, grab, _, cx| {
            let preview = DragPreview::start(dragged, grab, cx);
            cx.new(|_| preview)
        })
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
        // A press selects as a file list does: plain, Ctrl and Shift, and keeps the box focused.
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                this.quick_search_press(ix, event.modifiers, window, cx);
            }),
        )
        // Right press: only an already selected row opens the menu.
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                this.quick_search_right_press(ix, event, window, cx);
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
