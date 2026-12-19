use crate::album::{Page, compare_names};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SortMode {
    #[default]
    Album,
    NameAsc,
    NameDesc,
}

impl SortMode {
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Album => Self::NameAsc,
            Self::NameAsc => Self::NameDesc,
            Self::NameDesc => Self::Album,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Album => "album order",
            Self::NameAsc => "name ↑",
            Self::NameDesc => "name ↓",
        }
    }
}

/// Display order of the gallery: a filtered, sorted projection of the album's pages.
///
/// The album itself is never reordered. `order` holds album indices in display order;
/// `None` is the identity (album order, no filter).
#[derive(Default)]
pub(crate) struct View {
    pub(crate) query: String,
    pub(crate) sort: SortMode,
    order: Option<Vec<usize>>,
    names: Vec<String>,
    sorted: Vec<usize>,
    sorted_mode: Option<SortMode>,
}

impl View {
    pub(crate) fn len(&self, total: usize) -> usize {
        self.order.as_ref().map_or(total, Vec::len)
    }

    pub(crate) fn album_index(&self, display: usize, total: usize) -> Option<usize> {
        match &self.order {
            Some(order) => order.get(display).copied(),
            None => (display < total).then_some(display),
        }
    }

    pub(crate) fn order(&self) -> Option<&[usize]> {
        self.order.as_deref()
    }

    /// Forgets cached names and sort results; required when the album's pages changed.
    pub(crate) fn invalidate(&mut self) {
        self.names.clear();
        self.sorted.clear();
        self.sorted_mode = None;
    }

    /// Recomputes the display order and returns the previous one.
    pub(crate) fn rebuild(&mut self, pages: &[Page]) -> Option<Vec<usize>> {
        let needle = self.query.trim().to_lowercase();
        if self.sort == SortMode::Album && needle.is_empty() {
            return self.order.take();
        }
        if self.names.len() != pages.len() {
            self.invalidate();
            self.names = pages.iter().map(name).collect();
        }
        if self.sort != SortMode::Album && self.sorted_mode != Some(self.sort) {
            let descending = self.sort == SortMode::NameDesc;
            self.sorted = (0..pages.len()).collect();
            self.sorted.sort_by(|&a, &b| {
                let order = compare_names(&pages[a].path, &pages[b].path);
                let order = if descending { order.reverse() } else { order };
                order.then_with(|| a.cmp(&b))
            });
            self.sorted_mode = Some(self.sort);
        }
        let mut order: Vec<usize> = if self.sort == SortMode::Album {
            (0..pages.len()).collect()
        } else {
            self.sorted.clone()
        };
        if !needle.is_empty() {
            order.retain(|&index| self.names[index].contains(&needle));
        }
        self.order.replace(order)
    }
}

fn name(page: &Page) -> String {
    page.path
        .file_name()
        .unwrap_or(page.path.as_os_str())
        .to_string_lossy()
        .to_lowercase()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn pages(names: &[&str]) -> Vec<Page> {
        names
            .iter()
            .enumerate()
            .map(|(id, name)| Page {
                id,
                path: format!("dir/{name}").into(),
                kind: crate::album::PageKind::Image,
            })
            .collect()
    }

    #[test]
    fn natural_sort_breaks_ties_by_album_index() {
        let pages = pages(&["a10.png", "a2.PNG", "A2.png", "a1.png", "other/A2.png"]);
        let mut view = View {
            sort: SortMode::NameAsc,
            ..View::default()
        };
        view.rebuild(&pages);
        assert_eq!(view.order(), Some(&[3, 2, 4, 1, 0][..]));
        view.sort = SortMode::NameDesc;
        view.rebuild(&pages);
        assert_eq!(view.order(), Some(&[0, 1, 2, 4, 3][..]));
        view.sort = SortMode::Album;
        view.rebuild(&pages);
        assert_eq!(view.order(), None);
        assert_eq!(view.len(pages.len()), 5);
    }

    #[test]
    fn filter_is_case_insensitive_and_can_be_empty() {
        let pages = pages(&["Cat.png", "dog.png", "bobcat.png"]);
        let mut view = View {
            query: "CAT".to_owned(),
            ..View::default()
        };
        view.rebuild(&pages);
        assert_eq!(view.order(), Some(&[0, 2][..]));
        view.sort = SortMode::NameAsc;
        view.rebuild(&pages);
        assert_eq!(view.order(), Some(&[2, 0][..]));
        view.query = "zzz".to_owned();
        view.rebuild(&pages);
        assert_eq!(view.len(pages.len()), 0);
        assert_eq!(view.album_index(0, pages.len()), None);
    }

    #[test]
    fn ten_thousand_items_build_quickly() {
        let names: Vec<String> = (0..10_000)
            .map(|i| format!("img{}.png", 9999 - i))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let pages = pages(&refs);
        let mut view = View {
            sort: SortMode::NameAsc,
            ..View::default()
        };
        let start = std::time::Instant::now();
        view.rebuild(&pages);
        view.query = "9".to_owned();
        view.rebuild(&pages);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(view.order().unwrap()[0], 9990);
    }
}
