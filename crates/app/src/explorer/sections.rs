//! The search results list's rows: which row is a hit, which is a section title and which is
//! "Similar results" (`arke_core::sections::Layout`).
//!
//! The list is drawn, scrolled and clicked by row, while the results, the selection and the
//! keyboard move by hit: the two meet here. The arithmetic is in core, so it is tested where the
//! app's own tests can't run.

use arke_core::sections::Layout;

use super::similar::SimilarRow;
use super::{Explorer, search::Run};

impl Explorer {
    /// The rows of the search results on screen: two blocks with a title each when the folder's
    /// own search and this PC's are listed together, one block under no title otherwise, and the
    /// note that nothing matches as typed above them when it applies.
    pub(super) fn search_layout(&self) -> Layout {
        let results = self.search.results.as_ref();
        let hits = results.map_or(0, |r| r.hits.len());
        // The row "Similar results" takes, when it is there: the hit it stands before, or the note
        // above everything.
        let similar = self.similar_row();
        let only = matches!(similar, Some((_, SimilarRow::Only)));
        // A "both" list carries the two blocks once they are merged. A half alone keeps the shape
        // its own search gave it: the folder's hits are relative to its root, with no titles —
        // this PC's carry full paths and stand under theirs.
        let merged = self.search.run == Run::Both
            && results.is_some_and(|r| r.here > 0 || r.root.as_os_str().is_empty());
        if merged {
            let here = results.map_or(0, |r| r.here);
            if only {
                Layout::merged_note(hits, here)
            } else {
                Layout::merged(hits, here, similar.map(|(at, _)| at))
            }
        } else if only {
            // One search: the note is the row before its first hit, as the row always was.
            Layout::plain(hits, Some(0))
        } else {
            Layout::plain(hits, similar.map(|(at, _)| at))
        }
    }
}
