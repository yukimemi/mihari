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

use crate::album::{Album, PageSource};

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
            .spawn(move || worker(&ctx, &worker_shared))?;
        Ok(Self { shared })
    }

    /// Replaces the queue with the pages at `indices` (album indices, most urgent first)
    /// whose dimensions are not known yet.
    pub(crate) fn request(&self, album: &Album, indices: impl Iterator<Item = usize>) {
        let mut state = self.shared.state.lock().unwrap();
        let pages = album.pages();
        let queue: VecDeque<Request> = indices
            .filter_map(|index| pages.get(index))
            .filter(|page| !state.done.contains_key(&page.id) && state.in_flight != Some(page.id))
            .take(MAX_QUEUED)
            .map(|page| Request {
                id: page.id,
                source: album.source(page),
                jpeg_xl: is_jxl(&page.path),
            })
            .collect();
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

fn worker(ctx: &egui::Context, shared: &Shared) {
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
        let size = catch_unwind(AssertUnwindSafe(|| {
            read_dimensions(request.source, request.jpeg_xl)
        }))
        .ok()
        .and_then(Result::ok);
        let mut state = shared.state.lock().unwrap();
        state.in_flight = None;
        if state.generation == generation {
            state.done.insert(id, size);
            drop(state);
            ctx.request_repaint();
        }
    }
}

/// Displayed size of an image (EXIF rotation applied) without decoding its pixels.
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

    #[test]
    fn exif_rotation_swaps_dimensions_without_decoding() {
        // Little-endian TIFF with one Orientation tag (6, rotate 90° clockwise).
        let exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&[0; 12 * 5], 12, 5, image::ExtendedColorType::L8)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.jpg");
        std::fs::write(&plain, &jpeg).unwrap();
        let mut rotated = b"\xff\xd8\xff\xe1\0\x22Exif\0\0".to_vec();
        rotated.extend_from_slice(exif);
        rotated.extend_from_slice(&jpeg[2..]);
        let rotated_path = dir.path().join("rotated.jpg");
        std::fs::write(&rotated_path, rotated).unwrap();
        let broken = dir.path().join("broken.png");
        std::fs::write(&broken, b"not an image").unwrap();

        assert_eq!(
            read_dimensions(PageSource::File(plain), false).unwrap(),
            [12, 5]
        );
        assert_eq!(
            read_dimensions(PageSource::File(rotated_path), false).unwrap(),
            [5, 12]
        );
        assert!(read_dimensions(PageSource::File(broken), false).is_err());
    }
}
