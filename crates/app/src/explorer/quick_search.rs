//! The card type-to-search opens over the list's bottom-right corner (Listary).
//!
//! Typing in the list sends the keys to the search box; the card brings the box to where the
//! typing happened instead of sending the eye to the top of the window. It holds the very same box
//! entity, so the scopes, the walk and this PC's index run untouched, and only where the first hits
//! are read changes.
//!
//! The box is drawn in one place at a time: while the card holds it the title row shows the query
//! as plain text (`view/context_bar.rs`), since an entity renders once.
//!
//! The card lists the top of the results a window at a time — eight rows are drawn, not thousands,
//! so no `uniform_list` is needed and the slice is arithmetic on the rows. Up and Down move the
//! search's own cursor (`select_index`, the list's function, which skips the section titles) and
//! the window follows it. Enter and Esc stay the box's own (`InputEvent::Confirm`/`Cancel` in
//! `sort_filter.rs`): opening a hit and ending the search are the same code as from the title row.
//! A press on the list itself puts the card away and leaves the search running (`view.rs`).

use std::borrow::Cow;
use std::sync::Arc;

use arke_core::sections::{Layout, Row};
use gpui::{
    Anchor, AnyElement, ClickEvent, Context, KeyDownEvent, MouseButton, MouseDownEvent, Pixels,
    SharedString, Window, anchored, deferred, div, point, prelude::*, svg,
};
use rust_i18n::t;

use super::Explorer;
use super::similar::SimilarRow;
use super::view::cells;
use crate::assets::Icon;
use crate::press_guard::is_double_click;
use crate::theme::{self, UiFont as _};

/// Rows the card draws at most, section titles and hits alike: a glance at what is matching, not
/// the list itself (which holds every hit behind the card).
const MAX_ROWS: usize = 8;

/// What the card is doing. Opened by the first character typed in the list, closed when the
/// search ends or the list is pressed.
#[derive(Default)]
pub(crate) struct QuickSearch {
    /// The card is on screen: it holds the box, and the title row shows the query without it.
    pub(crate) open: bool,
    /// The first of the rows it shows. Kept between frames, so the rows hold still until the
    /// cursor leaves them.
    pub(crate) first_row: usize,
}

/// The card's width: a path's worth of room, and no more of the list covered than that.
fn card_width() -> Pixels {
    theme::scaled_px(520.)
}

/// A row's height, tight: the card is read at a glance.
fn row_height() -> Pixels {
    theme::h_row_tight()
}

impl Explorer {
    /// The card, at the list's bottom-right: the box the typing goes to and the rows of hits under
    /// it. `None` unless a type-to-search opened it and a search is running.
    pub(super) fn render_quick_search(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.quick_search.open || !self.search.mode {
            return None;
        }
        let layout = self.search_layout();
        let first = self.quick_search_window(layout);
        let mut rows = self.render_quick_search_rows(layout, first, window, cx);
        if rows.is_empty() {
            // Nothing to list: the card says so in the list's own words rather than standing there
            // as an empty frame.
            rows.push(dim_row(
                if self.search.results.as_ref().is_some_and(|r| r.searching) {
                    t!("list.searching")
                } else {
                    t!("list.no_match")
                },
            ));
        }
        // The list as the last frame laid it out, in window coordinates: the card sits on its
        // corner, which in a split tab is well inside the window and above the status row.
        let list = self.list_bounds.get();
        let corner = point(list.right() - theme::s_24(), list.bottom() - theme::s_24());
        let card = div()
            .id("quick-search")
            .debug_selector(|| "quick-search".to_owned())
            .w(card_width())
            .flex()
            .flex_col()
            .rounded(theme::r_12())
            .bg(theme::overlay())
            .shadow(theme::elev_3())
            .ui_font()
            .text_size(theme::fs_14())
            .text_color(theme::text())
            // Over the list, and the list's underneath: the wheel and a press belong to the card,
            // which must not start a marquee or scroll the rows it covers.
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
            .child(self.render_quick_search_box())
            // Room between the hairline, the hits and the card's bottom edge.
            .child(
                div()
                    .py(theme::s_4())
                    .flex()
                    .flex_col()
                    .children(rows),
            );
        Some(
            // Placed by its own bottom-right corner, so a card of six rows and one of eight hang
            // from the same corner instead of growing down over the list.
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

    /// The card's top row: the search box itself. It already holds the focus `write_query` gave it,
    /// so the characters typed in the list land here without anything being focused again.
    fn render_quick_search_box(&self) -> impl IntoElement {
        div()
            .h(theme::h_ctl())
            .flex_none()
            .px(theme::s_12())
            .flex()
            .items_center()
            .gap(theme::s_8())
            .border_b_1()
            .border_color(theme::line())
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
                    .child(self.filter_input.clone()),
            )
    }

    /// Which row the card starts at: the window slice. It stays where it is and only moves when
    /// the cursor leaves the rows on screen, so a key at the edge scrolls one row rather than
    /// jumping a page.
    fn quick_search_window(&mut self, layout: Layout) -> usize {
        let total = layout.row_count();
        let shown = MAX_ROWS.min(total);
        let mut first = self.quick_search.first_row.min(total.saturating_sub(shown));
        if let Some(row) = self.search.cursor.map(|ix| layout.row_of_hit(ix)) {
            if row < first {
                first = row;
            } else if row >= first + shown {
                first = row + 1 - shown;
            }
        }
        self.quick_search.first_row = first;
        first
    }

    /// Up and Down in the card: the search's cursor, not the list's focus.
    ///
    /// The card carries no `FilterBar` key context, so no `SelectNext` is bound inside it — the
    /// key that moves the focus to the list from the title row's box — and the box's own Up/Down
    /// (its edit menu, which propagates when the menu is closed) is the only handler before this
    /// one.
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

    /// The hit before (`forward` false) or after the cursor's, in the order the list shows them.
    /// Section titles are not stops, the list's "similar results" row (which the card doesn't
    /// draw) is skipped, and the first and last hits hold.
    fn quick_search_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let layout = self.search_layout();
        let last = layout.row_count().saturating_sub(1);
        let Some(cursor) = self.search.cursor else {
            // Nothing lit yet: the first key lights the first hit, whichever way it goes.
            if let Some(ix) = (0..=last).find_map(|row| layout.hit_at_row(row)) {
                self.select_index(ix, cx);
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
                self.select_index(ix, cx);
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

    /// The rows of the window `first..`, in the order the list shows them: the section titles of a
    /// merged search, then each hit's icon, name and folder.
    fn render_quick_search_rows(
        &self,
        layout: Layout,
        first: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(results) = self.search.results.as_ref() else {
            return Vec::new();
        };
        // "Search in this folder": the hits are relative to the folder searched, as in the list.
        let base = self.search_in_name().map(std::path::PathBuf::from);
        let cursor = self.search.cursor;
        let scale = window.scale_factor();
        let mut rows = Vec::with_capacity(MAX_ROWS);
        for row in first..(first + MAX_ROWS).min(layout.row_count()) {
            match layout.row(row) {
                Some(Row::HereTitle) => rows.push(dim_row(t!("scope.section_here"))),
                Some(Row::ElsewhereTitle) => rows.push(dim_row(t!("scope.section_elsewhere"))),
                // Nothing matched as typed and these are the near ones: the list's own note, in
                // the list's own words, above them. The row that opens and closes those hits is
                // the list's, a keystroke away in the box: the card lists what matches.
                Some(Row::Similar) => {
                    if matches!(self.similar_row(), Some((_, SimilarRow::Only))) {
                        rows.push(dim_row(t!("list.similar_only")));
                    }
                }
                None => {}
                Some(Row::Hit(ix)) => {
                    if let Some(hit) = results.hits.get(ix) {
                        let location = cells::hit_location(base.as_deref(), hit);
                        rows.push(hit_row(ix, hit, location, cursor == Some(ix), scale, cx));
                    }
                }
            }
        }
        rows
    }
}

/// A line of the card that is no hit: a block's title ("This folder", "Other places"), or the word
/// that nothing matches. Small and dim as the list's own titles, and taking no click.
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

/// One hit: its icon, its name, and its folder dimmed beside it — the list's own name and Location
/// columns squeezed onto one line, which is all the card has room for.
///
/// The row's own two gestures, not the list's item events: a press only selects (the list's press
/// hands the keyboard to the list and opens on the second press, which would take the box's focus
/// — and the card — away at human clicking speed), and a double click opens what is selected. The
/// box keeps the keys throughout, so typing goes on into the query after a click.
fn hit_row(
    ix: usize,
    hit: &arke_core::SearchHit,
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
        // The hit the list's cursor is on, in the list's own selection colour: Enter opens it, and
        // the card says which one that is as the arrows move it.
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
                // The folder: dimmer, and the first thing cut when the line is short.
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
        // A press selects the row and nothing else: the box keeps the keyboard (and the card
        // stays) while the mouse is used on it.
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| this.select_index(ix, cx)),
        )
        // A double click opens it, in this tab: `open_index` navigates here or hands a file to the
        // shell. The list takes the keyboard back first, as the box's Enter does (#76), so the
        // folder that opened doesn't take the next keystroke into the search box.
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            if is_double_click(event.click_count()) {
                window.focus(&this.list_focus, cx);
                this.open_index(ix, cx);
            }
        }))
        .into_any_element()
}
