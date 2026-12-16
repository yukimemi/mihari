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
// Local video containers supported by alhazen-core's native demuxers.
pub(crate) const VIDEO_EXTENSIONS: &[&str] = &["mp4", "m4v", "mov", "mkv", "webm", "ts", "m2ts"];
pub(crate) const ARCHIVE_EXTENSIONS: &[&str] = &["zip", "cbz"];
const MAX_ENTRY_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageKind {
    Image,
    Video,
}

impl PageKind {
    fn from_path(path: &Path, explicit: bool) -> Option<Self> {
        if has_extension(path, EXTENSIONS) {
            Some(Self::Image)
        } else if has_extension(path, VIDEO_EXTENSIONS)
            && (explicit || !has_extension(path, &["ts"]))
        {
            Some(Self::Video)
        } else {
            None
        }
    }
}

pub(crate) struct Page {
    pub(crate) id: usize,
    pub(crate) path: PathBuf,
    pub(crate) kind: PageKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArchiveDirection {
    Previous,
    Next,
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
}

struct MoveBatch {
    id: usize,
    moves: Vec<Move>,
}

#[derive(Default)]
pub(crate) struct BatchResult {
    pub(crate) ids: Vec<usize>,
    pub(crate) error: Option<io::Error>,
}

impl BatchResult {
    fn failed(error: io::Error) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }
}

#[derive(Default)]
pub(crate) struct Album {
    pages: Vec<Page>,
    // Sorted positions delimit image runs without scanning the album on repaint.
    video_indices: Vec<usize>,
    archive: Option<Arc<Archive>>,
    active: usize,
    spread_shifted: bool,
    history: Vec<MoveBatch>,
    next_move_id: usize,
    jump_back: Vec<usize>,
    jump_forward: Vec<usize>,
}

impl Album {
    pub(crate) fn open(path: &Path, recurse: bool) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let kind = fs::metadata(&path)?.file_type();
        if kind.is_dir() {
            return Self::scan([Ok(path)], recurse, None);
        }
        if kind.is_file() && has_extension(&path, ARCHIVE_EXTENSIONS) {
            return Self::open_archive(path);
        }
        if !kind.is_file() || PageKind::from_path(&path, true).is_none() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "expected a folder, supported image or video, or ZIP/CBZ archive",
            ));
        }
        let folder = path.parent().unwrap().to_path_buf();
        let explicit_ts = has_extension(&path, &["ts"]).then_some(path.as_path());
        let mut album = Self::scan([Ok(folder)], recurse, explicit_ts)?;
        album.active = album
            .pages
            .iter()
            .position(|page| page.path == path)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "file not found in its folder"))?;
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
            if has_extension(&path, EXTENSIONS)
                && !path.components().any(|part| part.as_os_str() == "__MACOSX")
                && !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("._")
            {
                pages.push(Page {
                    id: index,
                    path,
                    kind: PageKind::Image,
                });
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

    pub(crate) fn adjacent_archive(
        &self,
        direction: ArchiveDirection,
    ) -> io::Result<Option<PathBuf>> {
        let Some(archive) = &self.archive else {
            return Ok(None);
        };
        let target = match direction {
            ArchiveDirection::Previous => Ordering::Less,
            ArchiveDirection::Next => Ordering::Greater,
        };
        let directory = archive.path.parent().unwrap();
        let mut adjacent: Option<PathBuf> = None;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = PathBuf::from(entry.file_name());
            if has_extension(&name, ARCHIVE_EXTENSIONS)
                && compare_names(&name, &archive.path) == target
                && adjacent
                    .as_ref()
                    .is_none_or(|candidate| compare_names(&name, candidate) == target.reverse())
                && entry.file_type()?.is_file()
            {
                adjacent = Some(name);
            }
        }
        Ok(adjacent.map(|name| directory.join(name)))
    }

    pub(crate) fn current_directory(&self) -> Option<&Path> {
        match &self.archive {
            Some(archive) => archive.path.parent(),
            None => self.pages.get(self.active)?.path.parent(),
        }
    }

    pub(crate) fn is_archive(&self) -> bool {
        self.archive.is_some()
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
        Self::scan(roots, recurse, None)
    }

    fn scan(
        roots: impl IntoIterator<Item = io::Result<PathBuf>>,
        recurse: bool,
        explicit_ts: Option<&Path>,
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
                    .append_pages(&folder, recurse, &mut pending, explicit_ts)
                    .map_err(|error| folder_error(&folder, error))?;
                seen.insert(folder);
            }
        }
        album.rebuild_video_indices();
        Ok(album)
    }

    fn append_pages(
        &mut self,
        folder: &Path,
        recurse: bool,
        pending: &mut Vec<PathBuf>,
        explicit_ts: Option<&Path>,
    ) -> io::Result<()> {
        let first_page = self.pages.len();
        let first_dir = pending.len();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() {
                let path = entry.path();
                if let Some(kind) = PageKind::from_path(&path, explicit_ts == Some(path.as_path()))
                {
                    self.pages.push(Page { id: 0, path, kind });
                }
            } else if recurse && kind.is_dir() && !kind.is_symlink() {
                pending.push(entry.path());
            }
        }
        self.pages[first_page..].sort_unstable_by(|a, b| compare_names(&a.path, &b.path));
        // Local IDs preserve the original album order even while some pages are moved out.
        for (index, page) in self.pages[first_page..].iter_mut().enumerate() {
            page.id = first_page + index;
        }
        pending[first_dir..].sort_unstable_by(|a, b| compare_names(b, a));
        Ok(())
    }

    pub(crate) fn pages(&self) -> &[Page] {
        &self.pages
    }

    pub(crate) fn active(&self) -> usize {
        self.active
    }

    pub(crate) fn page_by_id(&self, id: usize) -> Option<&Page> {
        self.page_index(id).map(|index| &self.pages[index])
    }

    fn page_index(&self, id: usize) -> Option<usize> {
        if self.is_archive() {
            self.pages.iter().position(|page| page.id == id)
        } else {
            self.pages.binary_search_by_key(&id, |page| page.id).ok()
        }
    }

    pub(crate) fn video_pages(&self) -> impl Iterator<Item = &Page> {
        self.video_indices
            .iter()
            .map(move |&index| &self.pages[index])
    }

    fn rebuild_video_indices(&mut self) {
        self.video_indices.clear();
        self.video_indices.extend(
            self.pages
                .iter()
                .enumerate()
                .filter_map(|(index, page)| (page.kind == PageKind::Video).then_some(index)),
        );
    }

    fn image_run(&self) -> Range<usize> {
        let boundary = self
            .video_indices
            .partition_point(|&index| index < self.active);
        let start = if boundary == 0 {
            0
        } else {
            self.video_indices[boundary - 1] + 1
        };
        let end = self
            .video_indices
            .get(boundary)
            .copied()
            .unwrap_or(self.pages.len());
        start..end
    }

    fn run_has_cover(cover: bool, run_start: usize) -> bool {
        cover && run_start == 0
    }

    fn visible_image_spread(&self, cover: bool, run: &Range<usize>) -> Range<usize> {
        let first_pair =
            run.start + usize::from(Self::run_has_cover(cover, run.start) != self.spread_shifted);
        if self.active < first_pair {
            return self.active..self.active + 1;
        }
        let start = self.active - (self.active - first_pair) % 2;
        start..(start + 2).min(run.end)
    }

    pub(crate) fn visible(&self, spread: bool, cover: bool) -> Range<usize> {
        let Some(page) = self.pages.get(self.active) else {
            return 0..0;
        };
        if !spread || page.kind == PageKind::Video {
            return self.active..self.active + 1;
        }
        self.visible_image_spread(cover, &self.image_run())
    }

    /// Moves one displayed spread (or single page), without recording a jump.
    pub(crate) fn step_display(
        &mut self,
        forward: bool,
        wrap: bool,
        spread: bool,
        cover: bool,
    ) -> bool {
        let visible = self.visible(spread, cover);
        let len = self.pages.len();
        if visible.is_empty() || wrap && visible.len() == len {
            return false;
        }
        self.active = if forward {
            if visible.end < len {
                visible.end
            } else if wrap {
                0
            } else {
                return false;
            }
        } else if let Some(previous) = visible.start.checked_sub(1) {
            previous
        } else if wrap {
            len - 1
        } else {
            return false;
        };
        if !forward {
            self.active = self.visible(spread, cover).start;
        }
        true
    }

    pub(crate) fn shift_spread(&mut self, cover: bool, forward: bool) -> bool {
        let Some(Page {
            kind: PageKind::Image,
            ..
        }) = self.pages.get(self.active)
        else {
            return false;
        };
        let run = self.image_run();
        let start = self.visible_image_spread(cover, &run).start;
        let shifted = if forward {
            start + 1
        } else if let Some(previous) = start.checked_sub(1) {
            previous
        } else {
            return false;
        };
        if !run.contains(&shifted) {
            return false;
        }
        self.spread_shifted =
            !(shifted - run.start).is_multiple_of(2) != Self::run_has_cover(cover, run.start);
        self.select(shifted);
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
        let index = self.active;
        if self.pages.get(index).is_none() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "no active file to move",
            ));
        }
        self.move_one_at(index, folder)
    }

    pub(crate) fn move_by_id(&mut self, id: usize, folder: &Path) -> io::Result<usize> {
        if self
            .pages
            .get(self.active)
            .is_some_and(|page| page.id == id)
        {
            let index = self.active;
            self.move_active(folder)?;
            return Ok(index);
        }
        let index = self
            .page_index(id)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "file is no longer in the album"))?;
        self.move_one_at(index, folder)?;
        Ok(index)
    }

    fn move_one_at(&mut self, index: usize, folder: &Path) -> io::Result<()> {
        let folder = self.prepare_destination(folder)?;
        let moved = self.move_page(index, &folder)?;
        self.record_move(vec![moved]);
        Ok(())
    }

    pub(crate) fn finish_released_move(
        &mut self,
        source: &Path,
        destination: PathBuf,
    ) -> Option<(usize, usize)> {
        let index = self
            .pages
            .iter()
            .position(|page| page.kind == PageKind::Video && page.path == source)?;
        let moved = self.remove_moved_page(index, destination);
        let id = moved.page.id;
        self.record_move(vec![moved]);
        Some((id, index))
    }

    pub(crate) fn move_selected(&mut self, ids: &HashSet<usize>, folder: &Path) -> BatchResult {
        let Some(last) = self.pages.iter().rposition(|page| ids.contains(&page.id)) else {
            return BatchResult::default();
        };
        let folder = match self.prepare_destination(folder) {
            Ok(folder) => folder,
            Err(error) => return BatchResult::failed(error),
        };
        let mut result = BatchResult::default();
        let mut moves = Vec::new();
        let mut failures = 0;
        for index in (0..=last).rev() {
            if !ids.contains(&self.pages[index].id) {
                continue;
            }
            match self.move_page(index, &folder) {
                Ok(moved) => {
                    result.ids.push(moved.page.id);
                    moves.push(moved);
                }
                Err(error) => {
                    failures += 1;
                    result.error.get_or_insert(error);
                }
            }
        }
        if !moves.is_empty() {
            self.record_move(moves);
        }
        result.error = batch_error(result.error, failures);
        result
    }

    fn prepare_destination(&self, folder: &Path) -> io::Result<PathBuf> {
        if self.is_archive() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "ZIP archives are read-only",
            ));
        }
        prepare_destination(folder)
    }

    fn move_page(&mut self, index: usize, folder: &Path) -> io::Result<Move> {
        let destination = move_to_folder(&self.pages[index].path, folder, None)?;
        Ok(self.remove_moved_page(index, destination))
    }

    fn remove_moved_page(&mut self, index: usize, destination: PathBuf) -> Move {
        let page = self.pages.remove(index);
        self.jump_back.retain(|&id| id != page.id);
        self.jump_forward.retain(|&id| id != page.id);
        self.active -= usize::from(index < self.active);
        Move { page, destination }
    }

    fn record_move(&mut self, moves: Vec<Move>) {
        self.history.push(MoveBatch {
            id: self.next_move_id,
            moves,
        });
        self.next_move_id += 1;
        if !self.video_indices.is_empty() {
            self.rebuild_video_indices();
        }
        self.select(self.active);
    }

    pub(crate) fn latest_move(&self) -> Option<usize> {
        self.history.last().map(|batch| batch.id)
    }

    fn move_batch_index(&self, id: usize) -> Option<usize> {
        self.history
            .binary_search_by_key(&id, |batch| batch.id)
            .ok()
    }

    pub(crate) fn undo_sources(
        &self,
        id: Option<usize>,
    ) -> impl Iterator<Item = (&Path, PageKind)> {
        id.and_then(|id| self.move_batch_index(id))
            .into_iter()
            .flat_map(move |index| &self.history[index].moves)
            .map(|moved| (moved.destination.as_path(), moved.page.kind))
    }

    pub(crate) fn undo_batch(&mut self, id: Option<usize>, select_restored: bool) -> BatchResult {
        let Some(batch_index) = id.and_then(|id| self.move_batch_index(id)) else {
            return BatchResult::failed(io::Error::new(ErrorKind::NotFound, "no move to undo"));
        };
        let batch = &mut self.history[batch_index];
        let mut result = BatchResult::default();
        let mut pending = Vec::new();
        let mut first = None;
        let had_selection = !self.pages.is_empty();
        while let Some(moved) = batch.moves.pop() {
            match move_file(&moved.destination, &moved.page.path, None) {
                Ok(()) => {
                    let index = self.pages.partition_point(|page| page.id < moved.page.id);
                    first.get_or_insert(index);
                    result.ids.push(moved.page.id);
                    self.pages.insert(index, moved.page);
                    if had_selection && index <= self.active {
                        self.active += 1;
                    }
                }
                Err(error) => {
                    result
                        .error
                        .get_or_insert_with(|| file_error(&moved.page.path, error));
                    pending.push(moved);
                }
            }
        }
        result.error = batch_error(result.error, pending.len());
        if pending.is_empty() {
            self.history.remove(batch_index);
        } else {
            pending.reverse();
            batch.moves = pending;
        }
        if let Some(index) = first {
            self.rebuild_video_indices();
            if select_restored {
                self.active = index;
            }
        }
        result
    }
}

fn folder_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("scanning {}: {error}", path.display()),
    )
}

fn file_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn batch_error(first: Option<io::Error>, count: usize) -> Option<io::Error> {
    if count <= 1 {
        first
    } else {
        first.map(|first| {
            io::Error::new(
                first.kind(),
                format!("{count} files failed (first: {first})"),
            )
        })
    }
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

fn prepare_destination(folder: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(folder)?;
    folder.canonicalize()
}

pub(crate) fn move_released_video(
    source: &Path,
    folder: &Path,
    original: &same_file::Handle,
) -> io::Result<PathBuf> {
    let folder = prepare_destination(folder)?;
    move_to_folder(source, &folder, Some(original))
}

fn move_to_folder(
    source: &Path,
    folder: &Path,
    original: Option<&same_file::Handle>,
) -> io::Result<PathBuf> {
    let destination = folder.join(source.file_name().unwrap());
    move_file(source, &destination, original).map_err(|error| file_error(source, error))?;
    Ok(destination)
}

fn checked_move_source(
    source: &Path,
    original: &same_file::Handle,
) -> io::Result<same_file::Handle> {
    let changed = || io::Error::other("file changed while waiting");
    let metadata = fs::symlink_metadata(source).map_err(|error| match error.kind() {
        ErrorKind::NotFound => changed(),
        _ => error,
    })?;
    if !metadata.is_file() {
        return Err(changed());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Do not follow a symlink or block on a FIFO swapped in after symlink_metadata.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let current = same_file::Handle::from_file(options.open(source)?)?;
    if &current != original {
        return Err(changed());
    }
    Ok(current)
}

fn move_file(
    source: &Path,
    destination: &Path,
    original: Option<&same_file::Handle>,
) -> io::Result<()> {
    if source == destination {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "the source is already in the destination folder",
        ));
    }
    let checked = original
        .map(|original| checked_move_source(source, original))
        .transpose()?;
    match renamore::rename_exclusive(source, destination) {
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {}
        result => return result,
    }

    let temp = {
        let unchecked;
        let mut input = if let Some(checked) = &checked {
            checked.as_file()
        } else {
            unchecked = File::open(source)?;
            &unchecked
        };
        let mut temp = tempfile::NamedTempFile::new_in(destination.parent().unwrap())?;
        io::copy(&mut input, temp.as_file_mut())?;
        #[cfg(unix)]
        temp.as_file()
            .set_permissions(input.metadata()?.permissions())?;
        temp
    };
    drop(checked);
    temp.as_file().sync_all()?;
    drop(
        temp.persist_noclobber(destination)
            .map_err(|error| error.error)?,
    );

    // If deletion fails, leave the complete destination copy and the album unchanged.
    let remove_source = || {
        if let Some(original) = original {
            // Copying and publishing can take a while; don't delete a replacement.
            checked_move_source(source, original)?;
        }
        fs::remove_file(source)
    };
    remove_source().map_err(|error| {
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
                    kind: PageKind::Image,
                })
                .collect(),
            ..Album::default()
        }
    }

    #[test]
    fn ambiguous_ts_files_require_an_explicit_open() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        fs::write(folder.path().join("1.png"), [])?;
        fs::write(folder.path().join("2.ts"), b"export const page = 2;\n")?;
        let video = folder.path().join("3.TS");
        fs::write(&video, [])?;
        fs::write(folder.path().join("4.m2ts"), [])?;
        fs::write(folder.path().join("5.png"), [])?;
        let names = |album: &Album| {
            album
                .pages()
                .iter()
                .map(|page| {
                    page.path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&Album::open(folder.path(), false)?),
            ["1.png", "4.m2ts", "5.png"]
        );
        let album = Album::open(&video, false)?;
        assert_eq!(names(&album), ["1.png", "3.TS", "4.m2ts", "5.png"]);
        assert_eq!(album.active(), 1);
        assert_eq!(album.pages()[1].kind, PageKind::Video);
        Ok(())
    }

    #[test]
    fn local_media_interleave_naturally_and_positional_video_selects_its_page() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("subdir");
        fs::create_dir(&child).unwrap();
        for name in [
            "scene10.png",
            "scene2.MP4",
            "scene1.png",
            "scene3.avi",
            "scene4.m4a",
        ] {
            fs::write(dir.path().join(name), []).unwrap();
        }
        fs::write(child.join("scene20.webm"), []).unwrap();
        let video = dir.path().join("scene2.MP4");
        let album = Album::open(&video, true).unwrap();
        assert_eq!(album.active(), 1);
        assert!(matches!(
            album.source(&album.pages()[album.active()]),
            PageSource::File(path) if path == video.canonicalize().unwrap()
        ));
        let listed = album
            .pages()
            .iter()
            .map(|page| (page.path.file_name().unwrap().to_str().unwrap(), page.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("scene1.png", PageKind::Image),
                ("scene2.MP4", PageKind::Video),
                ("scene10.png", PageKind::Image),
                ("scene20.webm", PageKind::Video),
            ]
        );
        assert_eq!(
            Album::open(&dir.path().join("scene3.avi"), false)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn archives_ignore_video_entries_even_when_they_have_supported_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("album.cbz");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        for name in ["pages/10.png", "pages/4.MP4", "pages/2.PNG"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
        }
        drop(zip.finish().unwrap());
        let album = Album::open(&path, false).unwrap();
        assert_eq!(
            album
                .pages()
                .iter()
                .map(|page| (page.path.file_name().unwrap().to_str().unwrap(), page.kind))
                .collect::<Vec<_>>(),
            [("2.PNG", PageKind::Image), ("10.png", PageKind::Image)]
        );
        assert_eq!(album.visible(true, false), 0..2);

        let path = dir.path().join("videos.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        zip.start_file("video.mkv", zip::write::SimpleFileOptions::default())
            .unwrap();
        drop(zip.finish().unwrap());
        assert_eq!(
            Album::open(&path, false).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn mixed_spreads_step_both_ways_and_wrap_at_displayed_bounds() {
        let mut album = album(12);
        for index in [3, 4, 9] {
            album.pages[index].kind = PageKind::Video;
        }
        album.rebuild_video_indices();
        let paired = [0..2, 2..3, 3..4, 4..5, 5..7, 7..9, 9..10, 10..12];
        let covers = [0..1, 1..3, 3..4, 4..5, 5..7, 7..9, 9..10, 10..12];
        for (cover, expected) in [(false, &paired[..]), (true, &covers[..])] {
            album.select(0);
            assert!(!album.step_display(false, false, true, cover));
            for range in &expected[..expected.len() - 1] {
                assert_eq!(&album.visible(true, cover), range);
                assert!(album.step_display(true, false, true, cover));
            }
            // Movement is based on the displayed range, not the selected side.
            album.select(11);
            assert_eq!(album.visible(true, cover), *expected.last().unwrap());
            assert!(!album.step_display(true, false, true, cover));
            assert!(album.step_display(true, true, true, cover));
            assert_eq!(album.visible(true, cover), expected[0]);
            for range in expected.iter().rev() {
                assert!(album.step_display(false, true, true, cover));
                assert_eq!(album.active(), range.start);
                assert_eq!(&album.visible(true, cover), range);
            }
        }
    }

    #[test]
    fn mixed_spread_shift_is_relative_to_the_image_run_and_does_not_cross_video() {
        for (video, cover) in [(2, false), (2, true), (0, true)] {
            let mut album = album(7);
            album.pages[video].kind = PageKind::Video;
            album.rebuild_video_indices();
            let first_image = video + 1;
            album.select(first_image);
            assert_eq!(album.visible(true, cover), first_image..first_image + 2);
            assert!(!album.shift_spread(cover, false));
            assert!(album.shift_spread(cover, true));
            assert_eq!(album.visible(true, cover), first_image + 1..first_image + 3);
            assert!(album.shift_spread(cover, false));
            assert_eq!(album.visible(true, cover), first_image..first_image + 2);
            album.select(video);
            assert!(!album.shift_spread(cover, true));
            assert!(!album.shift_spread(cover, false));
            assert_eq!(album.visible(true, cover), video..video + 1);
        }
    }

    #[test]
    fn moving_and_restoring_video_updates_image_run_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["1.png", "2.mov", "3.png"] {
            fs::write(dir.path().join(name), []).unwrap();
        }
        let mut album = Album::open(&dir.path().join("2.mov"), false).unwrap();
        let video_id = album.pages()[album.active()].id;
        assert_eq!(album.visible(true, false), 1..2);
        let moved = album.move_selected(&HashSet::from([video_id]), &dir.path().join("sorted"));
        assert_eq!(moved.ids, [video_id]);
        assert!(moved.error.is_none());
        assert_eq!(album.visible(true, false), 0..2);
        let undone = album.undo_batch(album.latest_move(), true);
        assert_eq!(undone.ids, [video_id]);
        assert!(undone.error.is_none());
        assert_eq!(album.visible(true, false), 1..2);
        album.select(0);
        assert_eq!(album.visible(true, false), 0..1);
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
        let undone = a.undo_batch(a.latest_move(), true);
        assert_eq!(undone.ids.len(), 1);
        assert!(undone.error.is_none());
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

    #[test]
    fn move_selection_descending_and_undo_batch_in_original_order() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..6 {
            fs::write(dir.path().join(format!("{i}.png")), [i]).unwrap();
        }
        let mut a = Album::open(dir.path(), false).unwrap();
        let original: Vec<_> = a.pages().iter().map(|page| page.id).collect();
        let sorted = dir.path().join("sorted");
        fs::create_dir(&sorted).unwrap();
        fs::write(sorted.join("2.png"), [99]).unwrap();
        a.select(3);

        let result = a.move_selected(
            &HashSet::from([original[1], original[2], original[4]]),
            &sorted,
        );
        assert_eq!(result.ids, [original[4], original[1]]);
        assert_eq!(result.error.unwrap().kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            a.pages().iter().map(|page| page.id).collect::<Vec<_>>(),
            [original[0], original[2], original[3], original[5]]
        );
        assert_eq!(a.pages()[a.active()].id, original[3]);
        assert_eq!(fs::read(sorted.join("2.png")).unwrap(), [99]);
        assert_eq!(fs::read(dir.path().join("2.png")).unwrap(), [2]);
        assert!(!dir.path().join("1.png").exists());
        assert!(!dir.path().join("4.png").exists());

        let result = a.undo_batch(a.latest_move(), true);
        assert_eq!(result.ids, [original[1], original[4]]);
        assert!(result.error.is_none());
        assert_eq!(
            a.pages().iter().map(|page| page.id).collect::<Vec<_>>(),
            original
        );
        assert_eq!(a.active(), 1);
        assert_eq!(fs::read(dir.path().join("1.png")).unwrap(), [1]);
        assert_eq!(fs::read(dir.path().join("4.png")).unwrap(), [4]);
        assert_eq!(
            a.undo_batch(a.latest_move(), true).error.unwrap().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn delayed_undo_restores_its_own_batch_after_a_new_move() {
        let dir = tempfile::tempdir().unwrap();
        let sorted = dir.path().join("sorted");
        for name in ["1.png", "2.mp4", "3.png"] {
            fs::write(dir.path().join(name), []).unwrap();
        }
        let mut album = Album::open(dir.path(), false).unwrap();
        album.select(1);
        album.move_active(&sorted).unwrap();
        let pending = album.latest_move();
        album.select(0);
        album.move_active(&sorted).unwrap();

        let undone = album.undo_batch(pending, false);
        assert!(undone.error.is_none());
        assert!(dir.path().join("2.mp4").exists());
        assert!(sorted.join("1.png").exists());
        assert_eq!(
            album.pages()[album.active()].path.file_name().unwrap(),
            "3.png"
        );

        let undone = album.undo_batch(album.latest_move(), true);
        assert!(undone.error.is_none());
        assert_eq!(
            album
                .pages()
                .iter()
                .map(|page| page.path.file_name().unwrap().to_str().unwrap())
                .collect::<Vec<_>>(),
            ["1.png", "2.mp4", "3.png"]
        );
    }

    #[test]
    fn partial_undo_can_retry_without_reordering_pages() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..7 {
            fs::write(dir.path().join(format!("{i}.png")), [i]).unwrap();
        }
        let mut a = Album::open(dir.path(), false).unwrap();
        let original: Vec<_> = a.pages().iter().map(|page| page.id).collect();
        let sorted = dir.path().join("sorted");
        let result = a.move_selected(
            &HashSet::from([original[0], original[2], original[5]]),
            &sorted,
        );
        assert_eq!(result.ids, [original[5], original[2], original[0]]);
        assert!(result.error.is_none());
        fs::write(dir.path().join("0.png"), [99]).unwrap();
        fs::write(dir.path().join("5.png"), [99]).unwrap();

        let result = a.undo_batch(a.latest_move(), true);
        assert_eq!(result.ids, [original[2]]);
        assert_eq!(result.error.unwrap().kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            a.pages().iter().map(|page| page.id).collect::<Vec<_>>(),
            [
                original[1],
                original[2],
                original[3],
                original[4],
                original[6]
            ]
        );
        assert_eq!(a.active(), 1);
        fs::remove_file(dir.path().join("5.png")).unwrap();
        let result = a.undo_batch(a.latest_move(), true);
        assert_eq!(result.ids, [original[5]]);
        assert!(result.error.is_some());
        assert_eq!(
            a.pages().iter().map(|page| page.id).collect::<Vec<_>>(),
            [
                original[1],
                original[2],
                original[3],
                original[4],
                original[5],
                original[6]
            ]
        );
        fs::remove_file(dir.path().join("0.png")).unwrap();
        let result = a.undo_batch(a.latest_move(), true);
        assert_eq!(result.ids, [original[0]]);
        assert!(result.error.is_none());
        assert_eq!(
            a.pages().iter().map(|page| page.id).collect::<Vec<_>>(),
            original
        );
        assert_eq!(a.active(), 0);
        assert_eq!(
            a.undo_batch(a.latest_move(), true).error.unwrap().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn adjacent_archive_follows_natural_order_and_ignores_non_archives() {
        use std::io::Write as _;
        use zip::{ZipWriter, write::SimpleFileOptions};

        let dir = tempfile::tempdir().unwrap();
        let write_archive = |name: &str| {
            let path = dir.path().join(name);
            let mut zip = ZipWriter::new(File::create(&path).unwrap());
            zip.start_file("01.ppm", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"P6\n1 1\n255\n\x11\x22\x33").unwrap();
            drop(zip.finish().unwrap());
            path.canonicalize().unwrap()
        };

        let vol1 = write_archive("vol1.zip");
        let vol2 = write_archive("vol2.cbz");
        let vol10 = write_archive("vol10.CBZ");
        fs::write(dir.path().join("vol0.png"), []).unwrap();
        fs::write(dir.path().join("vol3.txt"), []).unwrap();
        fs::create_dir(dir.path().join("vol0.zip")).unwrap();
        fs::create_dir(dir.path().join("vol3.cbz")).unwrap();

        let first = Album::open(&vol1, false).unwrap();
        assert_eq!(
            first.adjacent_archive(ArchiveDirection::Previous).unwrap(),
            None
        );
        assert_eq!(
            first.adjacent_archive(ArchiveDirection::Next).unwrap(),
            Some(vol2.clone())
        );

        let middle = Album::open(&vol2, false).unwrap();
        assert_eq!(
            middle.adjacent_archive(ArchiveDirection::Previous).unwrap(),
            Some(vol1.clone())
        );
        assert_eq!(
            middle.adjacent_archive(ArchiveDirection::Next).unwrap(),
            Some(vol10.clone())
        );

        let last = Album::open(&vol10, false).unwrap();
        assert_eq!(
            last.adjacent_archive(ArchiveDirection::Previous).unwrap(),
            Some(vol2)
        );
        assert_eq!(last.adjacent_archive(ArchiveDirection::Next).unwrap(), None);

        let folder = Album::open(dir.path(), false).unwrap();
        assert_eq!(
            folder.adjacent_archive(ArchiveDirection::Previous).unwrap(),
            None
        );
        assert_eq!(
            folder.adjacent_archive(ArchiveDirection::Next).unwrap(),
            None
        );
    }
}
