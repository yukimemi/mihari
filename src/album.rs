use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, ErrorKind, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use zip::ZipArchive;

pub(crate) const EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jxl", "png", "webp", "gif", "bmp", "tif", "tiff", "ico", "pbm", "pgm", "ppm",
    "pam", "pnm",
];
pub(crate) const ARCHIVE_EXTENSIONS: &[&str] = &["zip", "cbz"];
const MAX_ENTRY_BYTES: u64 = 128 * 1024 * 1024;

pub(crate) struct Page {
    pub(crate) id: usize,
    pub(crate) path: PathBuf,
}

#[derive(Clone)]
pub(crate) enum PageSource {
    File(PathBuf),
    Archive { archive: Arc<Archive>, index: usize },
}

pub(crate) struct Archive {
    path: PathBuf,
    stamp: crate::thumb_disk::MetadataIdentity,
    zip: Mutex<ZipArchive<BufReader<File>>>,
}

impl Archive {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn is_current(&self) -> io::Result<bool> {
        let metadata = fs::metadata(&self.path)?;
        Ok(self.stamp == crate::thumb_disk::metadata_identity(&metadata)?)
    }

    pub(crate) fn read_entry(&self, index: usize) -> io::Result<Vec<u8>> {
        let mut zip = self
            .zip
            .lock()
            .map_err(|_| io::Error::other("ZIP reader stopped"))?;
        let entry = zip.by_index(index)?;
        let too_large = || io::Error::new(ErrorKind::InvalidData, "ZIP image exceeds 128 MiB");
        if entry.size() > MAX_ENTRY_BYTES {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        entry.take(MAX_ENTRY_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ENTRY_BYTES {
            return Err(too_large());
        }
        Ok(bytes)
    }
}

struct Move {
    page: Page,
    destination: PathBuf,
    index: usize,
}

#[derive(Default)]
pub(crate) struct Album {
    pages: Vec<Page>,
    archive: Option<Arc<Archive>>,
    active: usize,
    spread_shifted: bool,
    history: Vec<Move>,
    jump_back: Vec<usize>,
    jump_forward: Vec<usize>,
}

impl Album {
    pub(crate) fn open(path: &Path, recurse: bool) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let kind = fs::metadata(&path)?.file_type();
        if kind.is_dir() {
            return Self::scan([Ok(path)], recurse);
        }
        if kind.is_file() && has_extension(&path, ARCHIVE_EXTENSIONS) {
            return Self::open_archive(path);
        }
        if !kind.is_file() || !is_image(&path) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "expected a folder, supported image, or ZIP/CBZ archive",
            ));
        }
        let folder = path.parent().unwrap().to_path_buf();
        let mut album = Self::scan([Ok(folder)], recurse)?;
        album.active = album
            .pages
            .iter()
            .position(|page| page.path == path)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "image not found in its folder"))?;
        Ok(album)
    }

    fn open_archive(path: PathBuf) -> io::Result<Self> {
        let file = File::open(&path)?;
        let metadata = file.metadata()?;
        let stamp = crate::thumb_disk::metadata_identity(&metadata)?;
        let zip = ZipArchive::new(BufReader::new(file))?;
        let mut pages = Vec::new();
        for index in 0..zip.len() {
            let entry = zip.by_index_data(index)?;
            if !entry.is_file() {
                continue;
            }
            let Some(path) = entry.enclosed_name() else {
                continue;
            };
            if is_image(&path)
                && !path.components().any(|part| part.as_os_str() == "__MACOSX")
                && !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("._")
            {
                pages.push(Page { id: index, path });
            }
        }
        if pages.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "ZIP archive contains no supported images",
            ));
        }
        pages.sort_unstable_by(|a, b| {
            natord::compare_ignore_case(&a.path.to_string_lossy(), &b.path.to_string_lossy())
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(Self {
            pages,
            archive: Some(Arc::new(Archive {
                path,
                stamp,
                zip: Mutex::new(zip),
            })),
            ..Self::default()
        })
    }

    pub(crate) fn next_archive(&self) -> io::Result<Option<PathBuf>> {
        let Some(archive) = &self.archive else {
            return Ok(None);
        };
        let directory = archive.path.parent().unwrap();
        let mut next: Option<PathBuf> = None;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = PathBuf::from(entry.file_name());
            if has_extension(&name, ARCHIVE_EXTENSIONS)
                && compare_names(&name, &archive.path).is_gt()
                && next
                    .as_ref()
                    .is_none_or(|candidate| compare_names(&name, candidate).is_lt())
                && entry.file_type()?.is_file()
            {
                next = Some(name);
            }
        }
        Ok(next.map(|name| directory.join(name)))
    }

    pub(crate) fn current_directory(&self) -> Option<&Path> {
        match &self.archive {
            Some(archive) => archive.path.parent(),
            None => self.pages.get(self.active)?.path.parent(),
        }
    }

    pub(crate) fn source(&self, page: &Page) -> PageSource {
        match &self.archive {
            Some(archive) => PageSource::Archive {
                archive: Arc::clone(archive),
                index: page.id,
            },
            None => PageSource::File(page.path.clone()),
        }
    }

    pub(crate) fn open_folders(folders: &[PathBuf], recurse: bool) -> io::Result<Self> {
        let roots = folders.iter().map(|path| {
            path.canonicalize()
                .map_err(|error| folder_error(path, error))
        });
        Self::scan(roots, recurse)
    }

    fn scan(
        roots: impl IntoIterator<Item = io::Result<PathBuf>>,
        recurse: bool,
    ) -> io::Result<Self> {
        let mut album = Self::default();
        let mut pending = Vec::new();
        let mut seen = HashSet::new();
        for root in roots {
            pending.push(root?);
            while let Some(folder) = pending.pop() {
                if seen.contains(&folder) {
                    continue;
                }
                album
                    .append_images(&folder, recurse, &mut pending)
                    .map_err(|error| folder_error(&folder, error))?;
                seen.insert(folder);
            }
        }
        Ok(album)
    }

    fn append_images(
        &mut self,
        folder: &Path,
        recurse: bool,
        pending: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        let first_page = self.pages.len();
        let first_dir = pending.len();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() {
                let path = entry.path();
                if is_image(&path) {
                    self.pages.push(Page {
                        id: self.pages.len(),
                        path,
                    });
                }
            } else if recurse && kind.is_dir() && !kind.is_symlink() {
                pending.push(entry.path());
            }
        }
        self.pages[first_page..].sort_unstable_by(|a, b| compare_names(&a.path, &b.path));
        pending[first_dir..].sort_unstable_by(|a, b| compare_names(b, a));
        Ok(())
    }

    pub(crate) fn pages(&self) -> &[Page] {
        &self.pages
    }

    pub(crate) fn active(&self) -> usize {
        self.active
    }

    pub(crate) fn visible(&self, spread: bool, cover: bool) -> Range<usize> {
        let len = self.pages.len();
        if len == 0 {
            return 0..0;
        }
        let active = self.active;
        let first_pair = usize::from(cover != self.spread_shifted);
        if !spread || active < first_pair {
            return active..active + 1;
        }
        let start = active - (active - first_pair) % 2;
        start..(start + 2).min(len)
    }

    pub(crate) fn shift_spread(&mut self, cover: bool, forward: bool) -> bool {
        let start = self.visible(true, cover).start;
        let start = if forward {
            (start + 1 < self.pages.len()).then_some(start + 1)
        } else {
            start.checked_sub(1)
        };
        let Some(start) = start else {
            return false;
        };
        self.spread_shifted = start % 2 != usize::from(cover);
        self.select(start);
        true
    }

    pub(crate) fn jump_to(&mut self, index: usize, spread: bool, cover: bool) -> bool {
        let before = self.visible(spread, cover);
        let old = self.active;
        self.select(index);
        if self.visible(spread, cover) != before {
            Self::push_jump(&mut self.jump_back, self.pages[old].id);
            self.jump_forward.clear();
        }
        self.active != old
    }

    pub(crate) fn jump_pages(
        &mut self,
        count: usize,
        forward: bool,
        spread: bool,
        cover: bool,
    ) -> bool {
        let visible = self.visible(spread, cover);
        if visible.is_empty() || count == 0 {
            return false;
        }
        let mut target = if forward {
            self.active.saturating_add(count).min(self.pages.len() - 1)
        } else {
            self.active.saturating_sub(count)
        };
        if visible.contains(&target) {
            target = if forward {
                if visible.end == self.pages.len() {
                    return false;
                }
                visible.end
            } else {
                let Some(previous) = visible.start.checked_sub(1) else {
                    return false;
                };
                previous
            };
        }
        self.jump_to(target, spread, cover)
    }

    pub(crate) fn traverse_jumps(&mut self, forward: bool, spread: bool, cover: bool) -> bool {
        let visible = self.visible(spread, cover);
        if visible.is_empty() {
            return false;
        }
        let old = self.active;
        loop {
            let stack = if forward {
                &mut self.jump_forward
            } else {
                &mut self.jump_back
            };
            let Some(id) = stack.pop() else {
                return false;
            };
            let Some(index) = self.pages.iter().position(|page| page.id == id) else {
                continue;
            };
            if visible.contains(&index) {
                continue;
            }
            let opposite = if forward {
                &mut self.jump_back
            } else {
                &mut self.jump_forward
            };
            Self::push_jump(opposite, self.pages[old].id);
            self.select(index);
            return true;
        }
    }

    fn push_jump(stack: &mut Vec<usize>, id: usize) {
        if stack.last() != Some(&id) {
            stack.push(id);
        }
    }
    pub(crate) fn select(&mut self, index: usize) {
        self.active = index.min(self.pages.len().saturating_sub(1));
    }

    pub(crate) fn move_active(&mut self, folder: &Path) -> io::Result<()> {
        if self.archive.is_some() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "ZIP archives are read-only",
            ));
        }
        let index = self.active;
        let page = self
            .pages
            .get(index)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no active image to move"))?;
        fs::create_dir_all(folder)?;
        let destination = folder.canonicalize()?.join(page.path.file_name().unwrap());
        move_file(&page.path, &destination)?;
        self.jump_back.retain(|&id| id != page.id);
        self.jump_forward.retain(|&id| id != page.id);

        let page = self.pages.remove(index);
        self.history.push(Move {
            page,
            destination,
            index,
        });
        self.select(index);
        Ok(())
    }

    pub(crate) fn undo(&mut self) -> io::Result<()> {
        let moved = self
            .history
            .last()
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no move to undo"))?;
        move_file(&moved.destination, &moved.page.path)?;

        let moved = self.history.pop().unwrap();
        self.pages.insert(moved.index, moved.page);
        self.active = moved.index;
        Ok(())
    }
}

fn folder_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("scanning {}: {error}", path.display()),
    )
}

fn is_image(path: &Path) -> bool {
    has_extension(path, EXTENSIONS)
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            extensions
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

pub(crate) fn compare_names(a: &Path, b: &Path) -> Ordering {
    let a = a.file_name().unwrap();
    let b = b.file_name().unwrap();
    natord::compare_ignore_case(&a.to_string_lossy(), &b.to_string_lossy()).then_with(|| a.cmp(b))
}

fn move_file(source: &Path, destination: &Path) -> io::Result<()> {
    if source == destination {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "the source is already in the destination folder",
        ));
    }
    match renamore::rename_exclusive(source, destination) {
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {}
        result => return result,
    }

    let mut input = File::open(source)?;
    let mut temp = tempfile::NamedTempFile::new_in(destination.parent().unwrap())?;
    io::copy(&mut input, temp.as_file_mut())?;
    #[cfg(unix)]
    temp.as_file()
        .set_permissions(input.metadata()?.permissions())?;
    drop(input);
    temp.as_file().sync_all()?;
    drop(
        temp.persist_noclobber(destination)
            .map_err(|error| error.error)?,
    );

    // If deletion fails, leave the complete destination copy and the album unchanged.
    fs::remove_file(source).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "copied to {} but could not remove {}: {error}",
                destination.display(),
                source.display(),
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(len: usize) -> Album {
        Album {
            pages: (0..len)
                .map(|id| Page {
                    id,
                    path: PathBuf::new(),
                })
                .collect(),
            ..Album::default()
        }
    }

    #[test]
    fn single_page_jumps_and_history_branch() {
        let mut a = album(21);
        assert!(a.jump_pages(10, true, false, true));
        assert_eq!(a.active(), 10);
        assert!(a.jump_pages(5, false, false, true));
        assert_eq!(a.active(), 5);
        assert!(a.jump_pages(usize::MAX, true, false, true));
        assert_eq!(a.active(), 20);
        assert!(!a.jump_pages(10, true, false, true));
        assert!(a.traverse_jumps(false, false, true));
        assert_eq!(a.active(), 5);
        assert!(a.traverse_jumps(false, false, true));
        assert_eq!(a.active(), 10);
        assert!(a.traverse_jumps(true, false, true));
        assert_eq!(a.active(), 5);
        assert!(!a.jump_to(5, false, true));
        assert!(a.traverse_jumps(true, false, true));
        assert_eq!(a.active(), 20);
        assert!(a.traverse_jumps(false, false, true));
        assert!(a.jump_to(0, false, true));
        assert!(!a.traverse_jumps(true, false, true));
        assert!(a.traverse_jumps(false, false, true));
        assert_eq!(a.active(), 5);
    }

    #[test]
    fn spread_jumps_preserve_active_offset_and_pairing() {
        for cover in [false, true] {
            let mut a = album(20);
            let first = usize::from(cover);
            a.select(first);
            assert!(a.jump_pages(1, true, true, cover));
            assert_eq!(a.visible(true, cover), first + 2..first + 4);
            assert!(a.jump_pages(5, true, true, cover));
            assert_eq!(a.active(), first + 7);
            assert!(a.jump_pages(5, false, true, cover));
            assert_eq!(a.active(), first + 2);
            assert!(a.shift_spread(cover, true));
            assert!(a.jump_pages(1, true, true, cover));
            assert_eq!(a.visible(true, cover), first + 5..first + 7);
            assert!(a.jump_pages(usize::MAX, false, true, cover));
            assert_eq!(a.active(), 0);
            assert!(!a.jump_pages(1, false, true, cover));
            assert!(a.jump_pages(usize::MAX, true, true, cover));
            assert_eq!(a.active(), 19);
            assert!(!a.jump_pages(1, true, true, cover));
        }
        for len in [0, 1, 2] {
            let mut a = album(len);
            assert!(!a.jump_pages(10, true, true, false));
            assert!(!a.traverse_jumps(false, true, false));
        }
    }

    #[test]
    fn history_uses_stable_ids_after_moves_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..6 {
            fs::write(dir.path().join(format!("{i}.png")), []).unwrap();
        }
        let mut a = Album::open(dir.path(), false).unwrap();
        a.jump_to(2, false, false);
        a.jump_to(4, false, false);
        a.select(2);
        a.move_active(&dir.path().join("sorted")).unwrap();
        a.select(3);
        assert!(a.traverse_jumps(false, false, false));
        assert_eq!(a.active(), 0);
        assert!(a.traverse_jumps(true, false, false));
        assert_eq!(a.pages()[a.active()].path.file_name().unwrap(), "4.png");
        a.undo().unwrap();
        assert_eq!(a.active(), 2);
        assert!(a.traverse_jumps(false, false, false));
        assert_eq!(a.active(), 0);
        assert!(!a.traverse_jumps(false, false, false));
        assert!(
            !Album::open(dir.path(), false)
                .unwrap()
                .traverse_jumps(false, false, false)
        );
    }
}
