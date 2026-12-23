//! One list from two searches: the folder's own hits (it and everything below it) first, then this
//! PC's, minus what the folder's search already found (Listary, `explorer::scope::Scope::Both`).
//!
//! The folder's hits are relative to the folder walked; the merged list takes full paths in `rel`
//! instead (as "This PC"'s results do, `to_results`), so opening a hit needs no root and the two
//! searches' hits sit in one list. The folder's own hits stay first whatever the index scored: what
//! the user is looking at comes first, the rest of the PC is the footnote below it.

use std::path::Path;
use std::sync::Arc;

use crate::search::{SearchHit, SearchResults};

/// Most "elsewhere" hits kept after the folder's own. The index answers up to 1000; a couple of
/// hundred reads as the folder's results with the rest of the PC under them, and keeps the list
/// from turning into a whole-drive dump the moment a letter is typed.
pub const MAX_ELSEWHERE: usize = 200;

/// `here`'s hits first (full paths in `rel`), then `pc`'s hits whose path isn't below `here.root`
/// (`pc`'s hits already carry full paths), at most `cap` of them: the merged hits, and how many of
/// them lead (the folder's own).
#[must_use]
pub fn merge(here: &SearchResults, pc: &SearchResults, cap: usize) -> (Vec<Arc<SearchHit>>, usize) {
    let root = here.root.as_path();
    let mut hits: Vec<Arc<SearchHit>> =
        Vec::with_capacity(here.hits.len() + cap.min(pc.hits.len()));
    for hit in here.hits.iter() {
        // The folder's hits are relative to it; the merged list takes full paths.
        if Path::new(&*hit.rel).is_absolute() {
            hits.push(Arc::clone(hit));
            continue;
        }
        hits.push(Arc::new(SearchHit {
            rel: Arc::from(root.join(&*hit.rel).to_string_lossy().as_ref()),
            entry: hit.entry.clone(),
            snippet: hit.snippet.clone(),
        }));
    }
    let own = hits.len();
    let mut taken = 0;
    for hit in pc.hits.iter() {
        if taken >= cap {
            break;
        }
        // The folder's own search covers it and everything below it: a hit in there is one of its
        // own, already listed or left out for a reason of its own (hidden, deleted since).
        if !root.as_os_str().is_empty() && crate::path::is_within(Path::new(&*hit.rel), root) {
            continue;
        }
        hits.push(Arc::clone(hit));
        taken += 1;
    }
    (hits, own)
}

/// What one row of the results list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// The title above the folder's own hits.
    HereTitle,
    /// The title above this PC's hits.
    ElsewhereTitle,
    /// "Similar results": a row of its own, not a hit.
    Similar,
    /// Hit `ix` of the list.
    Hit(usize),
}

/// A results list's rows: the section titles of a merged list, the hits, and the "similar results"
/// row among them.
///
/// The list is drawn and scrolled a screen at a time, and a search can hold thousands of hits: the
/// row of a hit is arithmetic here, not a table rebuilt whenever the results change. It lives in
/// core so the arithmetic is tested where tests run, the app's tests being Windows-only.
///
/// Rows run `[here title]`, the folder's own hits (the "similar results" row among them, before
/// hit `similar`), `[elsewhere title]`, then this PC's hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Hits in the list.
    hits: usize,
    /// The folder's own hits at the start; the rest are this PC's. A plain list is all its own.
    here: usize,
    /// The hit the "similar results" row sits before, when it is drawn.
    similar: Option<usize>,
    /// Nothing in the list matches as typed: a note saying so is the first row, above both blocks
    /// and their titles (`SimilarRow::Only` in the app).
    note: bool,
    /// The list merges the folder's search and this PC's: each non-empty block gets a title.
    merged: bool,
}

impl Layout {
    /// One search's hits: no section titles.
    #[must_use]
    pub const fn plain(hits: usize, similar: Option<usize>) -> Self {
        Self {
            hits,
            here: hits,
            // After the last hit is a row of its own too (the closed row under the exact hits).
            similar: match similar {
                Some(at) if at <= hits => Some(at),
                _ => None,
            },
            note: false,
            merged: false,
        }
    }

    /// Two searches' hits in one list: the first `here` are the folder's own, the rest this PC's.
    #[must_use]
    pub const fn merged(hits: usize, here: usize, similar: Option<usize>) -> Self {
        let here = if here > hits { hits } else { here };
        Self {
            hits,
            here,
            // At the end of the folder's block the row sits before this PC's title: it is the
            // folder's own exact hits it closes. Past that there is nowhere to draw it.
            similar: match similar {
                Some(at) if at <= here => Some(at),
                _ => None,
            },
            note: false,
            merged: true,
        }
    }

    /// Two searches' hits under a note that nothing in them matches as typed: the note is the
    /// list's first row, above both blocks' titles.
    #[must_use]
    pub const fn merged_note(hits: usize, here: usize) -> Self {
        let here = if here > hits { hits } else { here };
        Self {
            hits,
            here,
            similar: None,
            note: true,
            merged: true,
        }
    }

    /// Rows in the list.
    #[must_use]
    pub const fn row_count(self) -> usize {
        self.second_start() + (self.hits - self.first())
    }

    /// The row hit `ix` is drawn at.
    #[must_use]
    pub const fn row_of_hit(self, ix: usize) -> usize {
        let first = self.first();
        if ix < first {
            let mut row = self.first_start() + ix;
            // The "similar results" row above it pushed it down one.
            match self.similar {
                Some(at) if ix >= at => row += 1,
                _ => {}
            }
            row
        } else {
            self.second_start() + (ix - first)
        }
    }

    /// The hit drawn at `row`; `None` for a title, for "similar results", and past the last row.
    #[must_use]
    pub const fn hit_at_row(self, row: usize) -> Option<usize> {
        match self.similar_row() {
            Some(at) if at == row => return None,
            _ => {}
        }
        match self.here_title_row() {
            Some(at) if at == row => return None,
            _ => {}
        }
        match self.elsewhere_row() {
            Some(at) if at == row => return None,
            _ => {}
        }
        if row < self.first_start() {
            return None;
        }
        let first = self.first();
        if row < self.second_start() {
            let offset = row - self.first_start();
            let ix = match self.similar {
                Some(at) if offset > at => offset - 1,
                _ => offset,
            };
            return if ix < first { Some(ix) } else { None };
        }
        let ix = first + (row - self.second_start());
        if ix < self.hits { Some(ix) } else { None }
    }

    /// What `row` shows; `None` past the last row.
    #[must_use]
    pub const fn row(self, row: usize) -> Option<Row> {
        match self.similar_row() {
            Some(at) if at == row => return Some(Row::Similar),
            _ => {}
        }
        match self.here_title_row() {
            Some(at) if at == row => return Some(Row::HereTitle),
            _ => {}
        }
        match self.elsewhere_row() {
            Some(at) if at == row => return Some(Row::ElsewhereTitle),
            _ => {}
        }
        match self.hit_at_row(row) {
            Some(ix) => Some(Row::Hit(ix)),
            None => None,
        }
    }

    /// The "similar results" row, when it is drawn: the note above everything, or the row in the
    /// folder's block.
    #[must_use]
    pub const fn similar_row(self) -> Option<usize> {
        if self.note {
            return Some(0);
        }
        match self.similar {
            Some(at) => Some(self.first_start() + at),
            None => None,
        }
    }

    /// The row of the folder's block title, when it has one.
    const fn here_title_row(self) -> Option<usize> {
        if !self.here_title() {
            return None;
        }
        Some(if self.note { 1 } else { 0 })
    }

    /// The folder's own hits: the first block.
    const fn first(self) -> usize {
        if self.merged { self.here } else { self.hits }
    }

    /// The folder's block has hits to put a title above.
    const fn here_title(self) -> bool {
        self.merged && self.here > 0
    }

    /// This PC's block has hits to put a title above.
    const fn elsewhere_title(self) -> bool {
        self.merged && self.hits > self.here
    }

    /// First row of the folder's own hits: under the note and its title, when it has them.
    const fn first_start(self) -> usize {
        let mut row = 0;
        if self.note {
            row += 1;
        }
        if self.here_title() {
            row += 1;
        }
        row
    }

    /// The row of this PC's title, when it has one.
    const fn elsewhere_row(self) -> Option<usize> {
        if !self.elsewhere_title() {
            return None;
        }
        let mut row = self.first_start() + self.first();
        if self.similar.is_some() {
            row += 1;
        }
        Some(row)
    }

    /// First row of this PC's hits: under its title, when it has one.
    const fn second_start(self) -> usize {
        let mut row = self.first_start() + self.first();
        if self.similar.is_some() {
            row += 1;
        }
        if self.elsewhere_title() {
            row += 1;
        }
        row
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{Entry, EntryKind};
    use crate::service::Gen;

    fn results(root: &str, rels: &[&str]) -> SearchResults {
        let hits: Vec<Arc<SearchHit>> = rels
            .iter()
            .map(|rel| {
                let name = Path::new(rel)
                    .file_name()
                    .map_or_else(|| (*rel).to_owned(), |n| n.to_string_lossy().into_owned());
                Arc::new(SearchHit {
                    rel: Arc::from(*rel),
                    entry: Entry::new(name.as_str(), EntryKind::File, 0, None, 0),
                    snippet: None,
                })
            })
            .collect();
        SearchResults {
            generation: Gen::default(),
            root: PathBuf::from(root),
            matched: u32::try_from(hits.len()).unwrap_or(u32::MAX),
            hits: Arc::new(hits),
            scanned: 0,
            errors: 0,
            searching: false,
            truncated: false,
            contents: false,
            read: 0,
            similar: 0,
            similar_here: 0,
            here: 0,
        }
    }

    fn rels(hits: &[Arc<SearchHit>]) -> Vec<String> {
        hits.iter().map(|h| h.rel.to_string()).collect()
    }

    use std::path::PathBuf;

    /// `root` with `rel` below it, as this system writes it: merge joins and compares with `Path`,
    /// which reads the separators of the system it runs on, and these tests run on both.
    fn under(root: &str, rel: &str) -> String {
        Path::new(root).join(rel).to_string_lossy().into_owned()
    }

    /// Search results whose hits are `paths` as they stand.
    fn results_at(paths: &[String]) -> SearchResults {
        let rels: Vec<&str> = paths.iter().map(String::as_str).collect();
        results("", &rels)
    }

    // Paths use `/` throughout: `Path` takes it on every system, and `under` writes the full path
    // the way the merge does on this one.
    const WORK: &str = "D:/Work";
    const WINDOWS: &str = "C:/Windows";

    #[test]
    fn the_folders_hits_come_first_as_full_paths() {
        let here = results(WORK, &["a.txt", "sub/b.txt"]);
        let pc = results_at(&[under(WINDOWS, "c.txt")]);
        let (hits, own) = merge(&here, &pc, MAX_ELSEWHERE);
        assert_eq!(own, 2);
        assert_eq!(
            rels(&hits),
            [
                under(WORK, "a.txt"),
                under(WORK, "sub/b.txt"),
                under(WINDOWS, "c.txt"),
            ]
        );
    }

    #[test]
    fn what_the_folder_s_own_search_covers_is_not_listed_again() {
        let here = results(WORK, &["a.txt"]);
        let pc = results_at(&[
            under(WORK, "a.txt"),
            under(WORK, "sub/b.txt"),
            under(WINDOWS, "c.txt"),
        ]);
        let (hits, own) = merge(&here, &pc, MAX_ELSEWHERE);
        assert_eq!(own, 1);
        assert_eq!(rels(&hits), [under(WORK, "a.txt"), under(WINDOWS, "c.txt")]);
    }

    #[test]
    fn elsewhere_stops_at_the_cap() {
        let here = results(WORK, &["a.txt"]);
        let pc = results_at(&["C:/a".to_owned(), "C:/b".to_owned(), "C:/c".to_owned()]);
        let (hits, own) = merge(&here, &pc, 2);
        assert_eq!(own, 1);
        assert_eq!(
            rels(&hits),
            [under(WORK, "a.txt"), "C:/a".to_owned(), "C:/b".to_owned()]
        );
    }

    #[test]
    fn similar_hits_of_the_folder_stay_with_them() {
        // The folder's own similar hits are at the end of its hits, and so at the end of the first
        // block: the section boundary counts them in.
        let here = results(WORK, &["exact.txt", "simlar.txt"]);
        let pc = results_at(&[under(WINDOWS, "c.txt")]);
        let (hits, own) = merge(&here, &pc, MAX_ELSEWHERE);
        assert_eq!(own, 2);
        assert_eq!(hits.len(), 3);
    }

    /// One search alone: the hits and the similar row, no titles at all.
    #[test]
    fn a_plain_list_has_no_titles() {
        let rows = Layout::plain(3, None);
        assert_eq!(rows.row_count(), 3);
        assert_eq!(rows.row(0), Some(Row::Hit(0)));
        assert_eq!(rows.row(2), Some(Row::Hit(2)));
        assert_eq!(rows.row(3), None);
        // The closed row under the last hit is a row of its own.
        let rows = Layout::plain(3, Some(3));
        assert_eq!(rows.row_count(), 4);
        assert_eq!(rows.row(3), Some(Row::Similar));
        assert_eq!(rows.row(2), Some(Row::Hit(2)));
        assert_eq!(rows.row(4), None);
    }

    /// Two searches: a title above each block, in this order, and none above an empty block.
    #[test]
    fn a_merged_list_titles_both_blocks() {
        let rows = Layout::merged(5, 2, None);
        assert_eq!(rows.row_count(), 7);
        assert_eq!(rows.row(0), Some(Row::HereTitle));
        assert_eq!(rows.row(1), Some(Row::Hit(0)));
        assert_eq!(rows.row(2), Some(Row::Hit(1)));
        assert_eq!(rows.row(3), Some(Row::ElsewhereTitle));
        assert_eq!(rows.row(4), Some(Row::Hit(2)));
        assert_eq!(rows.row(6), Some(Row::Hit(4)));
        assert_eq!(rows.row(7), None);
        // The folder's search found nothing: only this PC's block, under its title.
        let rows = Layout::merged(2, 0, None);
        assert_eq!(rows.row_count(), 3);
        assert_eq!(rows.row(0), Some(Row::ElsewhereTitle));
        assert_eq!(rows.row(1), Some(Row::Hit(0)));
        // This PC found nothing: only the folder's block.
        let rows = Layout::merged(2, 2, None);
        assert_eq!(rows.row_count(), 3);
        assert_eq!(rows.row(0), Some(Row::HereTitle));
        assert_eq!(rows.row(1), Some(Row::Hit(0)));
        assert_eq!(rows.row(3), None);
    }

    /// The similar row sits in the folder's block, after the exact hits that block has before it.
    #[test]
    fn the_similar_row_moves_the_hits_below_it_down() {
        // Two exact hits in the folder's block, the row, then its similar hit, then this PC's.
        let rows = Layout::merged(5, 3, Some(2));
        assert_eq!(rows.row_count(), 8);
        assert_eq!(rows.row(0), Some(Row::HereTitle));
        assert_eq!(rows.row(1), Some(Row::Hit(0)));
        assert_eq!(rows.row(2), Some(Row::Hit(1)));
        assert_eq!(rows.row(3), Some(Row::Similar));
        assert_eq!(rows.row(4), Some(Row::Hit(2)));
        assert_eq!(rows.row(5), Some(Row::ElsewhereTitle));
        assert_eq!(rows.row(6), Some(Row::Hit(3)));
        assert_eq!(rows.row(7), Some(Row::Hit(4)));
        assert_eq!(rows.row(8), None);
        // One search alone: the row sits where its hit index says, no title above it.
        let rows = Layout::plain(2, Some(2));
        assert_eq!(rows.row(0), Some(Row::Hit(0)));
        assert_eq!(rows.row(2), Some(Row::Similar));
    }

    /// A row and its hit convert both ways, and a row no hit is drawn at has none.
    #[test]
    fn rows_and_hits_convert_both_ways() {
        for rows in [
            Layout::plain(4, None),
            Layout::plain(4, Some(2)),
            Layout::plain(0, Some(0)),
            Layout::merged(6, 3, None),
            Layout::merged(6, 3, Some(1)),
            Layout::merged(3, 0, None),
            Layout::merged_note(4, 2),
            Layout::merged_note(3, 0),
        ] {
            for ix in 0..rows.hits {
                let row = rows.row_of_hit(ix);
                assert_eq!(rows.hit_at_row(row), Some(ix), "{rows:?} hit {ix}");
                assert_eq!(rows.row(row), Some(Row::Hit(ix)));
            }
            for row in 0..rows.row_count() {
                if let Some(ix) = rows.hit_at_row(row) {
                    assert_eq!(rows.row_of_hit(ix), row, "{rows:?} row {row}");
                }
            }
        }
    }

    /// The row at the end of the folder's block sits before this PC's title; one past that is not
    /// drawn at all rather than in the wrong block.
    #[test]
    fn a_similar_row_stays_in_the_folder_s_block() {
        // At the block's end: after its hits, before this PC's title.
        let rows = Layout::merged(5, 2, Some(2));
        assert_eq!(rows.row_count(), 8);
        assert_eq!(rows.row(0), Some(Row::HereTitle));
        assert_eq!(rows.row(2), Some(Row::Hit(1)));
        assert_eq!(rows.row(3), Some(Row::Similar));
        assert_eq!(rows.row(4), Some(Row::ElsewhereTitle));
        // Past the folder's block: no row at all.
        let rows = Layout::merged(5, 2, Some(3));
        assert_eq!(
            rows.row_count(),
            7,
            "the titles and the hits, no similar row"
        );
        assert_eq!(rows.row(2), Some(Row::Hit(1)));
        assert_eq!(rows.similar_row(), None);
    }

    /// Nothing matches as typed: a note above both blocks, before their titles.
    #[test]
    fn a_note_is_the_first_row_of_a_merged_list() {
        let rows = Layout::merged_note(4, 2);
        assert_eq!(rows.row_count(), 7);
        assert_eq!(rows.row(0), Some(Row::Similar));
        assert_eq!(rows.row(1), Some(Row::HereTitle));
        assert_eq!(rows.row(2), Some(Row::Hit(0)));
        assert_eq!(rows.row(3), Some(Row::Hit(1)));
        assert_eq!(rows.row(4), Some(Row::ElsewhereTitle));
        assert_eq!(rows.row(5), Some(Row::Hit(2)));
        assert_eq!(rows.row(6), Some(Row::Hit(3)));
        assert_eq!(rows.row(7), None);
        // This PC alone, under the note: one title.
        let rows = Layout::merged_note(2, 0);
        assert_eq!(rows.row_count(), 4);
        assert_eq!(rows.row(0), Some(Row::Similar));
        assert_eq!(rows.row(1), Some(Row::ElsewhereTitle));
        assert_eq!(rows.row(2), Some(Row::Hit(0)));
        assert_eq!(rows.hit_at_row(0), None);
        assert_eq!(rows.hit_at_row(1), None);
        assert_eq!(rows.hit_at_row(2), Some(0));
        assert_eq!(rows.row_of_hit(0), 2);
    }
}
