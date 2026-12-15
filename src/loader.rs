use std::{
    collections::HashMap,
    io::{self, BufRead, Cursor, Seek},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
};

use eframe::egui;
use image::{
    DynamicImage, ImageDecoder, ImageError, ImageReader, Limits,
    error::{ParameterError, ParameterErrorKind},
};
use jxl_oxide::integration::JxlDecoder;

use crate::album::{Album, PageKind, PageSource};

const MAX_TEXTURE_SIDE: usize = 4096;
const MAX_TEXTURE_PIXELS: u64 = 8 * 1024 * 1024;

struct Job {
    source: PageSource,
    jpeg_xl: bool,
    max_side: u32,
    thumbnail: bool,
}

type Decoded = Result<egui::ColorImage, String>;

struct Cached {
    texture: Result<egui::TextureHandle, String>,
    keep: bool,
}

pub(crate) struct Loader {
    jobs: SyncSender<Job>,
    completed: Receiver<Option<Decoded>>,
    // Keep at most one outstanding job, even after cancellation, until the worker acknowledges it.
    pending: Option<usize>,
    cancelled: Arc<AtomicBool>,
    cache: HashMap<usize, Cached>,
    stopped: bool,
}

impl Loader {
    pub(crate) fn new(ctx: egui::Context) -> io::Result<Self> {
        let (jobs, work) = mpsc::sync_channel::<Job>(1);
        let (done, completed) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::Builder::new()
            .name("mihari-image-loader".into())
            .spawn(move || {
                while let Ok(job) = work.recv() {
                    let result = (!worker_cancelled.load(Ordering::Relaxed))
                        .then(|| decode(job).map_err(|err| err.to_string()));
                    if done.send(result).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            })?;
        drop(worker);
        Ok(Self {
            jobs,
            completed,
            pending: None,
            cancelled,
            cache: HashMap::new(),
            stopped: false,
        })
    }

    pub(crate) fn update(
        &mut self,
        ctx: &egui::Context,
        album: &Album,
        visible: Range<usize>,
        preload: usize,
    ) {
        let pages = album.pages();
        let start = visible.start.min(pages.len());
        let end = visible.end.min(pages.len()).max(start);
        let (behind, ahead) = if start < end && preload > 0 {
            (
                start.saturating_sub(2),
                end.saturating_add(preload).min(pages.len()),
            )
        } else {
            (start, end)
        };

        self.update_range(ctx, album, start..end, behind..ahead, MAX_TEXTURE_SIDE);
    }

    pub(crate) fn update_single(&mut self, ctx: &egui::Context, album: &Album, index: usize) {
        let start = index.min(album.pages().len());
        let end = start.saturating_add(1).min(album.pages().len());
        self.update_range(ctx, album, start..end, start..end, MAX_TEXTURE_SIDE);
    }

    pub(crate) fn update_range(
        &mut self,
        ctx: &egui::Context,
        album: &Album,
        visible: Range<usize>,
        retained: Range<usize>,
        limit: usize,
    ) {
        let pages = album.pages();
        let (start, end) = (visible.start, visible.end);
        let (behind, ahead) = (retained.start, retained.end);
        let mut keep_pending = false;
        for page in &pages[behind..ahead] {
            if let Some(entry) = self.cache.get_mut(&page.id) {
                entry.keep = true;
            }
            keep_pending |= self.pending == Some(page.id);
        }
        self.cache
            .retain(|_, entry| std::mem::take(&mut entry.keep));

        let max_side = ctx.input(|input| input.max_texture_side).min(limit);
        if let Some(id) = self.pending {
            if !keep_pending {
                self.cancelled.store(true, Ordering::Relaxed);
            }
            match self.completed.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    if !self.cancelled.load(Ordering::Relaxed)
                        && let Some(result) = result
                        && !result.as_ref().is_ok_and(|image| {
                            image.width() > max_side || image.height() > max_side
                        })
                    {
                        let texture = result.map(|image| {
                            ctx.load_texture(
                                format!("page-{id}"),
                                image,
                                egui::TextureOptions::LINEAR,
                            )
                        });
                        self.cache.insert(
                            id,
                            Cached {
                                texture,
                                keep: false,
                            },
                        );
                    }
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.stopped = true;
                }
            }
        }

        if self.stopped || max_side == 0 {
            return;
        }
        if let Some(page) = pages[start..end]
            .iter()
            .chain(pages[end..ahead].iter())
            .chain(pages[behind..start].iter().rev())
            .find(|page| page.kind == PageKind::Image && !self.cache.contains_key(&page.id))
        {
            self.cancelled.store(false, Ordering::Relaxed);
            let job = Job {
                source: album.source(page),
                jpeg_xl: page
                    .path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jxl")),
                max_side: max_side as u32,
                thumbnail: false,
            };
            if self.jobs.try_send(job).is_ok() {
                self.pending = Some(page.id);
            } else {
                self.stopped = true;
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.cache.clear();
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub(crate) fn invalidate(&mut self, id: usize) {
        self.cache.remove(&id);
        if self.pending == Some(id) {
            self.cancelled.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn get(&self, id: usize) -> Option<Result<&egui::TextureHandle, &str>> {
        if let Some(entry) = self.cache.get(&id) {
            Some(entry.texture.as_ref().map_err(String::as_str))
        } else if self.stopped {
            Some(Err("Image decoder stopped"))
        } else {
            None
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        // Closing the sender wakes an idle worker. An active decode exits without joining here.
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn decode_thumbnail(
    source: PageSource,
    jpeg_xl: bool,
    max_side: u32,
) -> image::ImageResult<egui::ColorImage> {
    decode(Job {
        source,
        jpeg_xl,
        max_side,
        thumbnail: true,
    })
}

pub(crate) fn decode_original(
    source: PageSource,
    jpeg_xl: bool,
) -> image::ImageResult<image::RgbaImage> {
    let image = decode_source(source, jpeg_xl, None, false)?;
    Limits::default().reserve(u64::from(image.width()) * u64::from(image.height()) * 4)?;
    Ok(image.into_rgba8())
}

fn decode(job: Job) -> image::ImageResult<egui::ColorImage> {
    let image = decode_source(job.source, job.jpeg_xl, Some(job.max_side), job.thumbnail)?;
    Ok(color_image(image))
}

fn decode_source(
    source: PageSource,
    jpeg_xl: bool,
    max_side: Option<u32>,
    thumbnail: bool,
) -> image::ImageResult<DynamicImage> {
    match source {
        PageSource::File(path) => {
            decode_reader(ImageReader::open(path)?, jpeg_xl, max_side, thumbnail)
        }
        PageSource::Archive { archive, index } => {
            let bytes = archive.read_entry(index)?;
            decode_reader(
                ImageReader::new(Cursor::new(bytes)),
                jpeg_xl,
                max_side,
                thumbnail,
            )
        }
    }
}

fn decode_reader(
    reader: ImageReader<impl BufRead + Seek>,
    jpeg_xl: bool,
    max_side: Option<u32>,
    thumbnail: bool,
) -> image::ImageResult<DynamicImage> {
    if jpeg_xl {
        // JPEG XL decoding already applies the codestream orientation.
        decode_image(
            JxlDecoder::new(reader.into_inner())?,
            max_side,
            false,
            thumbnail,
        )
    } else {
        decode_image(
            reader.with_guessed_format()?.into_decoder()?,
            max_side,
            true,
            thumbnail,
        )
    }
}

fn decode_image(
    mut decoder: impl ImageDecoder,
    max_side: Option<u32>,
    apply_exif_orientation: bool,
    thumbnail: bool,
) -> image::ImageResult<DynamicImage> {
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(ImageError::Parameter(ParameterError::from_kind(
            ParameterErrorKind::DimensionMismatch,
        )));
    }
    // Match ImageReader::decode's allocation accounting while retaining access to metadata.
    let mut limits = Limits::default();
    if thumbnail {
        limits.max_alloc = Some(256 * 1024 * 1024);
    }
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = if apply_exif_orientation {
        Some(decoder.orientation()?)
    } else {
        None
    };
    let mut image = DynamicImage::from_decoder(decoder)?;

    // Both limits are invariant under rotation, so reduce the buffer before transforming it.
    let pixels = u64::from(width) * u64::from(height);
    if let Some(max_side) = max_side
        && (width > max_side || height > max_side || pixels > MAX_TEXTURE_PIXELS)
    {
        let scale = (f64::from(max_side) / f64::from(width.max(height)))
            .min((MAX_TEXTURE_PIXELS as f64 / pixels as f64).sqrt());
        let scaled = |side| (f64::from(side) * scale).floor().max(1.0) as u32;
        image = image.thumbnail_exact(scaled(width), scaled(height));
    }
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Ok(image)
}

fn color_image(image: DynamicImage) -> egui::ColorImage {
    let size = [image.width() as usize, image.height() as usize];
    match image {
        DynamicImage::ImageRgb8(buffer) => egui::ColorImage::from_rgb(size, buffer.as_raw()),
        DynamicImage::ImageRgba8(buffer) => {
            egui::ColorImage::from_rgba_unmultiplied(size, buffer.as_raw())
        }
        DynamicImage::ImageLuma8(buffer) => egui::ColorImage::from_gray(size, buffer.as_raw()),
        image => egui::ColorImage::from_rgba_unmultiplied(size, image.into_rgba8().as_raw()),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::File, io::Write};

    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    use super::*;

    // Little-endian TIFF with one Orientation tag (6, rotate 90° clockwise).
    const EXIF_ROTATE_90: &[u8] =
        b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";

    #[test]
    fn original_decode_preserves_dimensions_and_alpha() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("wide.png");
        image::RgbaImage::from_pixel(4097, 2, image::Rgba([17, 32, 64, 100])).save(&path)?;
        let original = decode_original(PageSource::File(path.clone()), false)?;
        assert_eq!(original.dimensions(), (4097, 2));
        assert_eq!(*original.get_pixel(4096, 1), image::Rgba([17, 32, 64, 100]));
        let preview = decode_thumbnail(PageSource::File(path), false, 64)?;
        assert_eq!(preview.resolution(), [64, 1]);
        Ok(())
    }

    #[test]
    fn jpeg_xl_ignores_exif_orientation() -> image::ImageResult<()> {
        // Lossless 12×5 red image with the default codestream orientation.
        let codestream = b"\xff\x0a\x20\x00\x16\x80\x48\x08\x00\x01\x00\x38\x00\x4b\x18\x8b\
                           \x15\x80\x5d\xd2\x7f\x14\x89\x75\x48\xfc\x01";
        let mut bytes = b"\0\0\0\x0cJXL \x0d\x0a\x87\x0a\0\0\0\x14ftypjxl \0\0\0\0jxl ".to_vec();
        bytes.extend_from_slice(b"\0\0\0\x26Exif\0\0\0\0");
        bytes.extend_from_slice(EXIF_ROTATE_90);
        bytes.extend_from_slice(b"\0\0\0\x23jxlc");
        bytes.extend_from_slice(codestream);

        let mut decoder = JxlDecoder::new(Cursor::new(&bytes))?;
        assert_eq!(
            decoder.orientation()?,
            image::metadata::Orientation::Rotate90
        );
        let image = decode_reader(ImageReader::new(Cursor::new(bytes)), true, None, false)?;
        assert_eq!((image.width(), image.height()), (12, 5));
        Ok(())
    }

    #[test]
    fn jpeg_applies_exif_orientation() -> image::ImageResult<()> {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode(
            &[0; 12 * 5],
            12,
            5,
            image::ExtendedColorType::L8,
        )?;
        let mut bytes = b"\xff\xd8\xff\xe1\0\x22Exif\0\0".to_vec();
        bytes.extend_from_slice(EXIF_ROTATE_90);
        bytes.extend_from_slice(&jpeg[2..]);

        let image = decode_reader(ImageReader::new(Cursor::new(bytes)), false, None, false)?;
        assert_eq!((image.width(), image.height()), (5, 12));
        Ok(())
    }

    #[test]
    fn archive_pages_follow_natural_path_order_and_cannot_be_moved() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("漫画.CBZ");
        let mut zip = ZipWriter::new(File::create(&path)?);
        for (name, rgb, method) in [
            ("章10/page2.ppm", [0, 0, 255], CompressionMethod::Stored),
            ("章2/page10.ppm", [0, 255, 0], CompressionMethod::Deflated),
            ("__MACOSX/page1.ppm", [0, 0, 0], CompressionMethod::Stored),
            ("章2/._page2.ppm", [0, 0, 0], CompressionMethod::Stored),
            ("章2/page2.PPM", [255, 0, 0], CompressionMethod::Stored),
        ] {
            let options = SimpleFileOptions::default().compression_method(method);
            zip.start_file(name, options)?;
            zip.write_all(b"P6\n1 1\n255\n")?;
            zip.write_all(&rgb)?;
        }
        zip.start_file("ComicInfo.xml", SimpleFileOptions::default())?;
        zip.write_all(b"<ComicInfo/>")?;
        drop(zip.finish()?);

        let mut album = Album::open(&path, false)?;
        let destination = dir.path().join("sorted");
        assert_eq!(
            album.move_active(&destination).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!destination.exists());

        let pages = album
            .pages()
            .iter()
            .map(|page| {
                let image = decode(Job {
                    source: album.source(page),
                    jpeg_xl: false,
                    max_side: 4096,
                    thumbnail: false,
                })?;
                Ok((
                    page.path.file_name().unwrap().to_str().unwrap(),
                    image.pixels()[0],
                ))
            })
            .collect::<image::ImageResult<Vec<_>>>()?;
        assert_eq!(
            pages,
            [
                ("page2.PPM", egui::Color32::RED),
                ("page10.ppm", egui::Color32::GREEN),
                ("page2.ppm", egui::Color32::BLUE),
            ]
        );
        Ok(())
    }
}
