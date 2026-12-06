use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use eframe::egui;

use crate::album::PageSource;

const MAGIC: &[u8; 8] = b"MIHARI02";
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_PIXELS: usize = 1024 * 1024;
const RESCAN_WRITES: usize = 128;
const FIXED_BYTES: u64 = 32;

struct StableHash(u64);

impl StableHash {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Stamp(Vec<u8>);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MetadataIdentity {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    file_id: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

pub(crate) fn metadata_identity(meta: &Metadata) -> io::Result<MetadataIdentity> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
    }
    Ok(MetadataIdentity {
        len: meta.len(),
        modified: meta.modified()?,
        created: meta.created().ok(),
        #[cfg(unix)]
        file_id: (meta.dev(), meta.ino()),
        #[cfg(unix)]
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

pub(crate) fn source_stamp(source: &PageSource) -> io::Result<Stamp> {
    let (path, entry) = match source {
        PageSource::File(path) => (path.as_path(), None),
        PageSource::Archive { archive, index } => (archive.path(), Some(*index)),
    };
    let path = path.canonicalize()?;
    let identity = metadata_identity(&fs::metadata(&path)?)?;
    if let PageSource::Archive { archive, .. } = source
        && !archive.is_current()?
    {
        return Err(io::Error::other("archive changed"));
    }
    let path_bytes = path.as_os_str().as_encoded_bytes();
    let mut key = Vec::with_capacity(path_bytes.len() + 80);
    key.push(u8::from(entry.is_some()));
    key.extend_from_slice(&(entry.unwrap_or_default() as u64).to_le_bytes());
    key.extend_from_slice(&identity.len.to_le_bytes());
    append_time(&mut key, identity.modified);
    match identity.created {
        Some(time) => {
            key.push(1);
            append_time(&mut key, time);
        }
        None => key.push(0),
    }
    #[cfg(unix)]
    {
        key.extend_from_slice(&identity.file_id.0.to_le_bytes());
        key.extend_from_slice(&identity.file_id.1.to_le_bytes());
        key.extend_from_slice(&identity.changed.0.to_le_bytes());
        key.extend_from_slice(&identity.changed.1.to_le_bytes());
    }
    key.extend_from_slice(path_bytes);
    Ok(Stamp(key))
}

fn append_time(key: &mut Vec<u8>, time: SystemTime) {
    let (negative, duration) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (false, duration),
        Err(error) => (true, error.duration()),
    };
    key.push(u8::from(negative));
    key.extend_from_slice(&duration.as_secs().to_le_bytes());
    key.extend_from_slice(&duration.subsec_nanos().to_le_bytes());
}

pub(crate) struct DiskCache {
    root: Option<PathBuf>,
    max_bytes: u64,
    max_entries: usize,
    bytes: u64,
    entries: usize,
    writes: usize,
}

impl DiskCache {
    pub(crate) fn new() -> Self {
        let root = dirs::cache_dir().map(|dir| dir.join("mihari").join("thumbnails-v1"));
        Self::open(root, MAX_BYTES, MAX_ENTRIES)
    }

    pub(crate) fn open(root: Option<PathBuf>, max_bytes: u64, max_entries: usize) -> Self {
        let root = root.filter(|root| fs::create_dir_all(root).is_ok());
        let mut cache = Self {
            root,
            max_bytes,
            max_entries,
            bytes: 0,
            entries: 0,
            writes: 0,
        };
        cache.prune();
        cache
    }

    pub(crate) fn get(&mut self, stamp: &Stamp, side: u32) -> Option<egui::ColorImage> {
        let path = self.entry_path(stamp, side)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .or_else(|_| File::open(&path))
            .ok()?;
        let result = read_image(&file, stamp, side);
        match result {
            Ok(image) => {
                let _ = file.set_modified(SystemTime::now());
                Some(image)
            }
            Err(_) => {
                drop(file);
                let _ = fs::remove_file(path);
                None
            }
        }
    }

    pub(crate) fn put(&mut self, stamp: &Stamp, side: u32, image: &egui::ColorImage) {
        let Some(path) = self.entry_path(stamp, side) else {
            return;
        };
        let Ok(width) = u32::try_from(image.width()) else {
            return;
        };
        let Ok(height) = u32::try_from(image.height()) else {
            return;
        };
        let Some(count) = pixel_count(width, height, side) else {
            return;
        };
        let size = entry_size(stamp, count);
        if image.pixels().len() != count || size > self.max_bytes || self.max_entries == 0 {
            return;
        }
        if write_image(&path, stamp, side, width, height, image).is_err() {
            return;
        }
        // Treat replacements as additions until the next scan; over-counting only triggers
        // an earlier scan and avoids per-entry filesystem bookkeeping on the hot path.
        self.bytes = self.bytes.saturating_add(size);
        self.entries = self.entries.saturating_add(1);
        self.writes += 1;
        if self.bytes > self.max_bytes
            || self.entries > self.max_entries
            || self.writes >= RESCAN_WRITES
        {
            self.prune();
        }
    }

    fn entry_path(&self, stamp: &Stamp, side: u32) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        let mut hash = StableHash::new();
        hash.write(&stamp.0);
        hash.write(&side.to_le_bytes());
        Some(root.join(format!("{:016x}.thumb", hash.finish())))
    }

    fn prune(&mut self) {
        let Some(root) = &self.root else {
            return;
        };
        let Ok(directory) = fs::read_dir(root) else {
            return;
        };
        let mut entries = Vec::new();
        self.bytes = 0;
        self.entries = 0;
        self.writes = 0;
        let now = SystemTime::now();
        for entry in directory.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let thumbnail = name.strip_suffix(".thumb").is_some_and(|stem| {
                stem.len() == 16 && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
            let temporary = name.starts_with("mihari-") && name.ends_with(".tmp");
            if !thumbnail && !temporary {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            if thumbnail {
                let size = meta.len();
                self.bytes = self.bytes.saturating_add(size);
                self.entries += 1;
                entries.push((modified, entry.path(), size));
            } else if now
                .duration_since(modified)
                .is_ok_and(|age| age > Duration::from_secs(86400))
            {
                // A crashed process may leave an unfinished write behind.
                let _ = fs::remove_file(entry.path());
            }
        }
        if self.bytes <= self.max_bytes && self.entries <= self.max_entries {
            return;
        }
        entries.sort_unstable();
        let target_bytes = if self.bytes > self.max_bytes && self.max_bytes > 8 * MAX_PIXELS as u64
        {
            self.max_bytes - self.max_bytes / 10
        } else {
            self.max_bytes
        };
        let target_entries = if self.entries > self.max_entries {
            self.max_entries - self.max_entries / 10
        } else {
            self.max_entries
        };
        for (_, path, size) in entries {
            if self.bytes <= target_bytes && self.entries <= target_entries {
                break;
            }
            if fs::remove_file(path).is_ok() {
                self.bytes -= size;
                self.entries -= 1;
            }
        }
    }
}

fn pixel_count(width: u32, height: u32, side: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > side || height > side {
        return None;
    }
    let count = (width as usize).checked_mul(height as usize)?;
    (count <= MAX_PIXELS).then_some(count)
}

fn entry_size(stamp: &Stamp, pixels: usize) -> u64 {
    FIXED_BYTES + stamp.0.len() as u64 + pixels as u64 * 4
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid thumbnail cache entry")
}

fn read_image(file: &File, stamp: &Stamp, side: u32) -> io::Result<egui::ColorImage> {
    let len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut header = [0; 16];
    reader.read_exact(&mut header)?;
    if &header[..8] != MAGIC
        || header[8..12] != side.to_le_bytes()
        || u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize != stamp.0.len()
    {
        return Err(invalid());
    }
    let mut buffer = [0; 4096];
    for key in stamp.0.chunks(buffer.len()) {
        let bytes = &mut buffer[..key.len()];
        reader.read_exact(bytes)?;
        if bytes != key {
            return Err(invalid());
        }
    }
    let mut dimensions = [0; 8];
    reader.read_exact(&mut dimensions)?;
    let width = u32::from_le_bytes(dimensions[..4].try_into().unwrap());
    let height = u32::from_le_bytes(dimensions[4..].try_into().unwrap());
    let count = pixel_count(width, height, side).ok_or_else(invalid)?;
    if len != entry_size(stamp, count) {
        return Err(invalid());
    }
    let mut hash = StableHash::new();
    hash.write(&dimensions);
    let mut pixels = Vec::with_capacity(count);
    while pixels.len() < count {
        let chunk = ((count - pixels.len()) * 4).min(buffer.len());
        reader.read_exact(&mut buffer[..chunk])?;
        hash.write(&buffer[..chunk]);
        pixels.extend(buffer[..chunk].as_chunks::<4>().0.iter().map(|pixel| {
            egui::Color32::from_rgba_premultiplied(pixel[0], pixel[1], pixel[2], pixel[3])
        }));
    }
    let mut checksum = [0; 8];
    reader.read_exact(&mut checksum)?;
    if hash.finish().to_le_bytes() != checksum {
        return Err(invalid());
    }
    Ok(egui::ColorImage::new(
        [width as usize, height as usize],
        pixels,
    ))
}

fn write_image(
    path: &Path,
    stamp: &Stamp,
    side: u32,
    width: u32,
    height: u32,
    image: &egui::ColorImage,
) -> io::Result<()> {
    let mut file = tempfile::Builder::new()
        .prefix("mihari-")
        .suffix(".tmp")
        .tempfile_in(path.parent().unwrap())?;
    let mut writer = BufWriter::new(file.as_file_mut());
    writer.write_all(MAGIC)?;
    writer.write_all(&side.to_le_bytes())?;
    let key_len = u32::try_from(stamp.0.len()).map_err(|_| invalid())?;
    writer.write_all(&key_len.to_le_bytes())?;
    writer.write_all(&stamp.0)?;
    let mut dimensions = [0; 8];
    dimensions[..4].copy_from_slice(&width.to_le_bytes());
    dimensions[4..].copy_from_slice(&height.to_le_bytes());
    writer.write_all(&dimensions)?;
    let mut hash = StableHash::new();
    hash.write(&dimensions);
    let mut buffer = [0; 4096];
    for pixels in image.pixels().chunks(buffer.len() / 4) {
        let bytes = &mut buffer[..pixels.len() * 4];
        for (chunk, pixel) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
            *chunk = pixel.to_array();
        }
        hash.write(bytes);
        writer.write_all(bytes)?;
    }
    writer.write_all(&hash.finish().to_le_bytes())?;
    writer.flush()?;
    drop(writer);
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::album::Album;
    use zip::write::SimpleFileOptions;

    #[test]
    fn stable_hash_matches_fnv1a_and_is_independent_of_chunks() {
        let mut hash = StableHash::new();
        hash.write(b"hello");
        assert_eq!(hash.finish(), 0xa430_d846_80aa_bd0b);
        let mut split = StableHash::new();
        split.write(b"he");
        split.write(b"llo");
        assert_eq!(split.finish(), hash.finish());
    }

    fn cache(root: &Path) -> DiskCache {
        DiskCache::open(Some(root.join("cache")), MAX_BYTES, MAX_ENTRIES)
    }

    fn image() -> egui::ColorImage {
        egui::ColorImage::new(
            [2, 1],
            vec![
                egui::Color32::RED,
                egui::Color32::from_rgba_premultiplied(64, 0, 32, 128),
            ],
        )
    }

    fn file_stamp(root: &Path, name: &str) -> Stamp {
        let path = root.join(name);
        fs::write(&path, b"source").unwrap();
        source_stamp(&PageSource::File(path)).unwrap()
    }

    #[test]
    fn persists_pixels_and_isolates_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let stamp = file_stamp(dir.path(), "image.png");
        let image = image();
        let mut disk = cache(dir.path());
        disk.put(&stamp, 96, &image);
        assert!(disk.get(&stamp, 128).is_none());
        let other = egui::ColorImage::filled([1, 1], egui::Color32::BLUE);
        disk.put(&stamp, 128, &other);
        drop(disk);
        let mut disk = cache(dir.path());
        assert_eq!(disk.get(&stamp, 96).unwrap(), image);
        assert_eq!(disk.get(&stamp, 128).unwrap(), other);
    }

    #[test]
    fn source_change_move_and_delete_invalidate_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        fs::write(&path, b"source").unwrap();
        let mut disk = cache(dir.path());
        let stamp = source_stamp(&PageSource::File(path.clone())).unwrap();
        disk.put(&stamp, 96, &image());
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        drop(file);
        let changed = source_stamp(&PageSource::File(path.clone())).unwrap();
        assert_ne!(stamp, changed);
        assert!(disk.get(&changed, 96).is_none());
        fs::write(&path, b"changed source").unwrap();
        let resized = source_stamp(&PageSource::File(path.clone())).unwrap();
        assert_ne!(changed, resized);
        assert!(disk.get(&resized, 96).is_none());
        let moved = dir.path().join("moved.png");
        fs::rename(&path, &moved).unwrap();
        assert!(source_stamp(&PageSource::File(path)).is_err());
        let moved_source = PageSource::File(moved.clone());
        assert_ne!(resized, source_stamp(&moved_source).unwrap());
        fs::remove_file(moved).unwrap();
        assert!(source_stamp(&moved_source).is_err());
    }

    fn write_archive(path: &Path, bytes: &[u8]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for name in ["one.png", "two.png"] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn archive_entries_and_changes_are_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.cbz");
        write_archive(&path, b"source");
        let album = Album::open(&path, false).unwrap();
        let first = album.source(&album.pages()[0]);
        let second = album.source(&album.pages()[1]);
        let stamp = source_stamp(&first).unwrap();
        let other = source_stamp(&second).unwrap();
        assert_ne!(stamp, other);
        let mut disk = cache(dir.path());
        disk.put(&stamp, 96, &image());
        assert!(disk.get(&other, 96).is_none());
        let replacement = dir.path().join("replacement.cbz");
        write_archive(&replacement, b"a different source with different length");
        fs::rename(&path, dir.path().join("old.cbz")).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(source_stamp(&first).is_err());
        let album = Album::open(&path, false).unwrap();
        let current = source_stamp(&album.source(&album.pages()[0])).unwrap();
        assert_ne!(stamp, current);
        assert!(disk.get(&current, 96).is_none());
    }

    #[test]
    fn corrupt_entries_are_misses_and_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let stamp = file_stamp(dir.path(), "image.png");
        let mut disk = cache(dir.path());
        let image = image();
        let path = disk.entry_path(&stamp, 96).unwrap();
        disk.put(&stamp, 96, &image);
        let valid = fs::read(&path).unwrap();
        for offset in [
            0,
            8,
            16,
            16 + stamp.0.len(),
            valid.len() - 9,
            valid.len() - 1,
        ] {
            let mut broken = valid.clone();
            broken[offset] ^= 0x80;
            fs::write(&path, broken).unwrap();
            assert!(disk.get(&stamp, 96).is_none(), "offset {offset}");
            assert!(!path.exists());
        }
        let mut swapped = valid.clone();
        let dimensions = 16 + stamp.0.len();
        swapped.swap(dimensions, dimensions + 4);
        fs::write(&path, swapped).unwrap();
        assert!(disk.get(&stamp, 96).is_none());
        for invalid in [&valid[..valid.len() - 1], &valid[..8]] {
            fs::write(&path, invalid).unwrap();
            assert!(disk.get(&stamp, 96).is_none());
        }
        let mut trailing = valid;
        trailing.push(0);
        fs::write(&path, trailing).unwrap();
        assert!(disk.get(&stamp, 96).is_none());
        disk.put(&stamp, 96, &image);
        assert_eq!(disk.get(&stamp, 96).unwrap(), image);
        disk.put(&stamp, 1, &image);
        assert!(!disk.entry_path(&stamp, 1).unwrap().exists());
    }

    #[test]
    fn evicts_old_entries_and_refreshes_hits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let a = file_stamp(dir.path(), "a.png");
        let b = file_stamp(dir.path(), "b.png");
        let c = file_stamp(dir.path(), "c.png");
        let image = image();
        let mut disk = DiskCache::open(Some(root.clone()), MAX_BYTES, 2);
        disk.put(&a, 96, &image);
        disk.put(&b, 96, &image);
        for stamp in [&a, &b] {
            let file = OpenOptions::new()
                .write(true)
                .open(disk.entry_path(stamp, 96).unwrap())
                .unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1))
                .unwrap();
        }
        assert_eq!(disk.get(&a, 96).unwrap(), image);
        disk.put(&c, 96, &image);
        assert!(disk.get(&a, 96).is_some());
        assert!(disk.get(&b, 96).is_none());
        assert!(disk.get(&c, 96).is_some());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        let limit = entry_size(&c, image.pixels().len());
        let mut disk = DiskCache::open(Some(root), limit, MAX_ENTRIES);
        assert!(disk.bytes <= limit);
        assert_eq!(disk.entries, 1);
        disk.put(&a, 96, &image);
        assert!(disk.bytes <= limit);
        assert_eq!(disk.entries, 1);
    }

    #[test]
    fn disabled_cache_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let stamp = file_stamp(dir.path(), "image.png");
        let path = dir.path().join("not-a-dir");
        fs::write(&path, b"file").unwrap();
        let mut disk = DiskCache::open(Some(path), MAX_BYTES, MAX_ENTRIES);
        disk.put(&stamp, 96, &image());
        assert!(disk.get(&stamp, 96).is_none());
    }
}
