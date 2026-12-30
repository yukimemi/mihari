//! Image dimensions for the gallery, read from headers on a background thread.

use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, Cursor, Seek},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex},
    thread,
};

use eframe::egui;
use image::{ImageDecoder, ImageReader, metadata::Orientation};
use jxl_oxide::integration::JxlDecoder;

use crate::{
    album::{Album, PageKind, PageSource},
    loader::{Content, detect_heif, heif_error},
};

/// Upper bound on queued requests; each frame replaces the queue.
const MAX_QUEUED: usize = 512;

struct Request {
    id: usize,
    source: PageSource,
    jpeg_xl: bool,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Request>,
    in_flight: Option<usize>,
    /// `None` records a failed read so it is not retried every frame.
    done: HashMap<usize, Option<[u32; 2]>>,
    generation: u64,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

pub(crate) struct DimensionLoader {
    shared: Arc<Shared>,
}

impl DimensionLoader {
    pub(crate) fn new(ctx: egui::Context) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("mihari-dimensions".to_owned())
            .spawn(move || worker(&ctx, &worker_shared, read_dimensions))?;
        Ok(Self { shared })
    }

    /// Replaces the queue with the pages at `indices` (album indices, most urgent first)
    /// whose dimensions are not known yet.
    pub(crate) fn request(&self, album: &Album, indices: impl Iterator<Item = usize>) {
        let mut state = self.shared.state.lock().unwrap();
        let pages = album.pages();
        let mut queue = VecDeque::new();
        let mut wanted = false;
        for page in indices
            .filter_map(|index| pages.get(index))
            .filter(|page| page.kind == PageKind::Image)
        {
            if state.in_flight == Some(page.id) {
                wanted = true;
            } else if queue.len() < MAX_QUEUED && !state.done.contains_key(&page.id) {
                queue.push_back(Request {
                    id: page.id,
                    source: album.source(page),
                    jpeg_xl: is_jxl(&page.path),
                });
            }
        }
        if !wanted && state.in_flight.is_some() {
            state.generation += 1;
        }
        state.queue = queue;
        drop(state);
        self.shared.changed.notify_all();
    }

    /// `None`: not read yet; `Some(None)`: unreadable.
    pub(crate) fn get(&self, id: usize) -> Option<Option<[u32; 2]>> {
        self.shared.state.lock().unwrap().done.get(&id).copied()
    }

    pub(crate) fn clear(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.queue.clear();
        state.done.clear();
        state.generation += 1;
    }

    pub(crate) fn invalidate(&self, ids: &[usize]) {
        let mut state = self.shared.state.lock().unwrap();
        for id in ids {
            state.done.remove(id);
        }
        state.queue.retain(|request| !ids.contains(&request.id));
        if state.in_flight.is_some_and(|id| ids.contains(&id)) {
            state.generation += 1;
        }
    }
}

impl Drop for DimensionLoader {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.changed.notify_all();
    }
}

fn is_jxl(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jxl"))
}

fn worker(
    ctx: &egui::Context,
    shared: &Shared,
    read: impl Fn(PageSource, bool) -> image::ImageResult<[u32; 2]>,
) {
    loop {
        let (request, generation) = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if state.closed {
                    return;
                }
                if let Some(request) = state.queue.pop_front() {
                    state.in_flight = Some(request.id);
                    break (request, state.generation);
                }
                state = shared.changed.wait(state).unwrap();
            }
        };
        let id = request.id;
        let size = catch_unwind(AssertUnwindSafe(|| read(request.source, request.jpeg_xl)))
            .ok()
            .and_then(Result::ok);
        let mut state = shared.state.lock().unwrap();
        state.in_flight = None;
        if state.generation == generation {
            state.done.insert(id, size);
        }
        drop(state);
        ctx.request_repaint();
    }
}

/// Displayed size of an image (rotation applied) without decoding its pixels.
pub(crate) fn read_dimensions(source: PageSource, jpeg_xl: bool) -> image::ImageResult<[u32; 2]> {
    match source {
        PageSource::File(path) => from_reader(ImageReader::open(path)?, jpeg_xl),
        PageSource::Archive { archive, index } => from_reader(
            ImageReader::new(Cursor::new(archive.read_entry(index)?)),
            jpeg_xl,
        ),
    }
}

fn from_reader(
    reader: ImageReader<impl BufRead + Seek>,
    jpeg_xl: bool,
) -> image::ImageResult<[u32; 2]> {
    if jpeg_xl {
        // The thumbnail/preview decoder applies only the codestream orientation, which the
        // decoder already reflects in its dimensions.
        let (width, height) = JxlDecoder::new(reader.into_inner())?.dimensions();
        return Ok([width, height]);
    }
    let reader = match detect_heif(reader)? {
        Content::Heif(reader) => {
            let info = heifer::read_info_reader(reader).map_err(heif_error)?;
            // The decoder shows only a primary image, never frames of a bare sequence.
            if !info.has_primary_image {
                let error = heifer::Error::Unsupported("HEIF without a primary image".into());
                return Err(heif_error(error.into()));
            }
            return Ok([info.width, info.height]);
        }
        Content::Other(reader) => reader,
    };
    let mut decoder = reader.with_guessed_format()?.into_decoder()?;
    let (width, height) = decoder.dimensions();
    Ok(
        if matches!(
            decoder.orientation()?,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        ) {
            [height, width]
        } else {
            [width, height]
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        sync::mpsc,
        time::{Duration, Instant},
    };
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    const EXIF_ROTATE_90: &[u8] =
        b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";

    #[test]
    fn exif_rotation_swaps_dimensions_without_decoding() -> image::ImageResult<()> {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode(
            &[0; 12 * 5],
            12,
            5,
            image::ExtendedColorType::L8,
        )?;
        let mut exif = EXIF_ROTATE_90.to_vec();
        assert_eq!(
            from_reader(ImageReader::new(Cursor::new(&jpeg)), false)?,
            [12, 5]
        );
        for orientation in 1..=8 {
            exif[18] = orientation;
            let mut bytes = b"\xff\xd8\xff\xe1\0\x22Exif\0\0".to_vec();
            bytes.extend_from_slice(&exif);
            bytes.extend_from_slice(&jpeg[2..]);
            let expected = if orientation >= 5 { [5, 12] } else { [12, 5] };
            assert_eq!(
                from_reader(ImageReader::new(Cursor::new(bytes)), false)?,
                expected,
                "EXIF orientation {orientation}"
            );
        }
        assert!(from_reader(ImageReader::new(Cursor::new(b"not an image")), false).is_err());
        Ok(())
    }

    #[test]
    fn jpeg_xl_dimensions_ignore_exif_orientation() -> image::ImageResult<()> {
        let codestream = b"\xff\x0a\x20\x00\x16\x80\x48\x08\x00\x01\x00\x38\x00\x4b\x18\x8b\
                           \x15\x80\x5d\xd2\x7f\x14\x89\x75\x48\xfc\x01";
        let mut bytes = b"\0\0\0\x0cJXL \x0d\x0a\x87\x0a\0\0\0\x14ftypjxl \0\0\0\0jxl ".to_vec();
        bytes.extend_from_slice(b"\0\0\0\x26Exif\0\0\0\0");
        bytes.extend_from_slice(EXIF_ROTATE_90);
        bytes.extend_from_slice(b"\0\0\0\x23jxlc");
        bytes.extend_from_slice(codestream);
        assert_eq!(
            from_reader(ImageReader::new(Cursor::new(bytes)), true)?,
            [12, 5]
        );
        Ok(())
    }

    #[test]
    fn heic_dimensions_apply_container_rotation_once() -> image::ImageResult<()> {
        let bytes: &[u8] = include_bytes!("testdata/rotated-p3.heic");
        assert_eq!(
            from_reader(ImageReader::new(Cursor::new(bytes)), false)?,
            [5, 12]
        );
        Ok(())
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(Instant::now() < deadline, "dimension worker timed out");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn worker_reads_archive_dimensions() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("images.cbz");
        let mut zip = ZipWriter::new(fs::File::create(&path)?);
        zip.start_file(
            "image.ppm",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )?;
        zip.write_all(b"P6\n12 5\n255\n")?;
        drop(zip.finish()?);
        let album = Album::open(&path, false)?;
        let loader = DimensionLoader::new(egui::Context::default())?;
        let id = album.pages()[0].id;
        loader.request(&album, [0].into_iter());
        wait_for(|| loader.get(id).is_some());
        assert_eq!(loader.get(id), Some(Some([12, 5])));
        Ok(())
    }

    #[test]
    fn worker_discards_stale_results_and_caches_failure() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for name in ["0.ppm", "1.ppm", "2.ppm"] {
            fs::write(dir.path().join(name), b"P6\n12 5\n255\n")?;
        }
        let album = Album::open(dir.path(), false)?;
        let ids: Vec<_> = album.pages().iter().map(|page| page.id).collect();
        let loader = DimensionLoader {
            shared: Arc::new(Shared::default()),
        };
        let shared = Arc::clone(&loader.shared);
        let (started, requests) = mpsc::channel();
        let (complete, results) = mpsc::channel::<Option<[u32; 2]>>();
        let handle = thread::spawn(move || {
            worker(&egui::Context::default(), &shared, |source, _| {
                let PageSource::File(path) = source else {
                    panic!("expected file")
                };
                started.send(path).map_err(std::io::Error::other)?;
                results
                    .recv()
                    .map_err(std::io::Error::other)?
                    .ok_or_else(|| std::io::Error::other("unreadable").into())
            });
        });
        let expect = |index: usize| {
            assert_eq!(
                requests.recv_timeout(Duration::from_secs(3)).unwrap(),
                album.pages()[index].path
            );
        };
        loader.request(&album, [0, 2].into_iter());
        expect(0);
        loader.request(&album, [1].into_iter());
        complete.send(Some([12, 5]))?;
        expect(1);
        assert_eq!(loader.get(ids[0]), None);
        loader.clear();
        complete.send(Some([12, 5]))?;
        wait_for(|| loader.shared.state.lock().unwrap().in_flight.is_none());
        assert_eq!(loader.get(ids[1]), None);
        loader.request(&album, [1].into_iter());
        expect(1);
        complete.send(None)?;
        wait_for(|| loader.get(ids[1]).is_some());
        assert_eq!(loader.get(ids[1]), Some(None));
        loader.request(&album, [1, 2].into_iter());
        expect(2);
        complete.send(Some([5, 12]))?;
        wait_for(|| loader.get(ids[2]).is_some());
        assert_eq!(loader.get(ids[2]), Some(Some([5, 12])));
        loader.invalidate(&[ids[1]]);
        assert_eq!(loader.get(ids[1]), None);
        assert_eq!(loader.get(ids[2]), Some(Some([5, 12])));
        drop(loader);
        handle.join().unwrap();
        Ok(())
    }
}
