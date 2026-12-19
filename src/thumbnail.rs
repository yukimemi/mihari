use std::{
    collections::{HashMap, VecDeque},
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui;

use crate::{
    album::{Album, PageKind, PageSource},
    loader::decode_thumbnail,
    thumb_disk::{DiskCache, Stamp, source_stamp},
};

const MAX_SIDE: usize = 512;
const MAX_TEXTURE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 2048;
const MAX_PENDING: usize = 256;
const MAX_READY: usize = 8;
const MAX_UPLOADS: usize = 4;
const UPLOAD_BUDGET: Duration = Duration::from_millis(4);
const REVALIDATE_AFTER: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq, Hash)]
struct SourceKey {
    path: PathBuf,
    entry: Option<usize>,
    side: u32,
}

impl SourceKey {
    fn identity(source: &PageSource) -> (&Path, Option<usize>) {
        match source {
            PageSource::File(path) => (path, None),
            PageSource::Archive { archive, index } => (archive.path(), Some(*index)),
        }
    }

    fn new(source: &PageSource, side: u32) -> Self {
        let (path, entry) = Self::identity(source);
        Self {
            path: path.to_owned(),
            entry,
            side,
        }
    }

    fn matches(&self, source: &PageSource, side: u32) -> bool {
        let (path, entry) = Self::identity(source);
        self.side == side && self.entry == entry && self.path == path
    }
}

type Key = Arc<SourceKey>;

#[derive(Clone, Copy)]
struct Demand {
    visible: bool,
    rank: u64,
}

struct Job {
    key: Key,
    source: PageSource,
    jpeg_xl: bool,
    previous: Option<Stamp>,
    visible: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ticket {
    generation: u64,
    sequence: u64,
}

struct Active {
    ticket: Ticket,
    visible_only: bool,
}

enum Decoded {
    Unchanged,
    Image(Stamp, Arc<egui::ColorImage>),
    Error(String),
}

struct Completed {
    key: Key,
    ticket: Ticket,
    result: Decoded,
}

#[derive(Default)]
struct Schedule {
    demand: HashMap<Key, Demand>,
    pending: VecDeque<Job>,
    active: HashMap<Key, Active>,
    ready: VecDeque<Completed>,
    generation: u64,
    sequence: u64,
    queue_peak: usize,
    cancelled: u64,
    stopped: bool,
}

impl Schedule {
    fn replace(&mut self, demand: &mut HashMap<Key, Demand>, pending: &mut VecDeque<Job>) {
        let previous_active = self.active.len();
        self.active.retain(|key, active| {
            demand
                .get(key)
                .is_some_and(|item| item.visible || !active.visible_only)
        });
        self.cancelled += (previous_active - self.active.len()) as u64;
        self.ready.retain(|item| {
            self.active
                .get(&item.key)
                .is_some_and(|active| active.ticket == item.ticket)
        });
        pending.retain(|job| !self.active.contains_key(&job.key));
        pending.truncate(MAX_PENDING);
        self.queue_peak = self.queue_peak.max(pending.len());
        std::mem::swap(&mut self.demand, demand);
        std::mem::swap(&mut self.pending, pending);
        demand.clear();
        pending.clear();
    }

    fn reset(&mut self) {
        self.generation += 1;
        self.sequence = 0;
        self.demand.clear();
        self.pending.clear();
        self.cancelled += self.active.len() as u64;
        self.active.clear();
        self.ready.clear();
    }

    fn take(&mut self, visible_only: bool) -> Option<(Job, Ticket)> {
        if visible_only && !self.pending.front()?.visible {
            return None;
        }
        let job = self.pending.pop_front()?;
        self.sequence += 1;
        let ticket = Ticket {
            generation: self.generation,
            sequence: self.sequence,
        };
        self.active.insert(
            Arc::clone(&job.key),
            Active {
                ticket,
                visible_only,
            },
        );
        Some((job, ticket))
    }

    fn current(&self, key: &Key, ticket: Ticket) -> bool {
        self.active
            .get(key)
            .is_some_and(|active| active.ticket == ticket)
    }

    fn publish(&mut self, item: Completed) {
        debug_assert!(self.ready.len() < MAX_READY);
        // A completed visible job may still be useful when it moves to overscan.
        self.active.get_mut(&item.key).unwrap().visible_only = false;
        self.ready.push_back(item);
    }

    fn pop(&mut self) -> Option<(Completed, Demand)> {
        // A backlog of prefetch results must not delay uploads for the current viewport.
        let index = self
            .ready
            .iter()
            .position(|item| self.demand[&item.key].visible)
            .unwrap_or(0);
        let item = self.ready.remove(index)?;
        debug_assert!(self.current(&item.key, item.ticket));
        let demand = self.demand[&item.key];
        self.active.remove(&item.key);
        Some((item, demand))
    }
}

#[derive(Default)]
struct Counters {
    decodes: AtomicU64,
    disk_hits: AtomicU64,
    failures: AtomicU64,
    unchanged: AtomicU64,
    memory_hits: AtomicU64,
}

impl Counters {
    fn report(&self, queue_peak: usize, cancelled: u64) -> String {
        format!(
            "thumbnail stats: decodes={} disk-hits={} cancelled={cancelled} failures={} unchanged={} memory-hits={} queue-peak={queue_peak}",
            self.decodes.load(Relaxed),
            self.disk_hits.load(Relaxed),
            self.failures.load(Relaxed),
            self.unchanged.load(Relaxed),
            self.memory_hits.load(Relaxed),
        )
    }
}

#[derive(Default)]
struct Work {
    schedule: Mutex<Schedule>,
    changed: Condvar,
    disk: OnceLock<Mutex<DiskCache>>,
    counters: Counters,
}

impl Work {
    fn disk(&self) -> &Mutex<DiskCache> {
        self.disk.get_or_init(|| Mutex::new(DiskCache::new()))
    }

    fn next(&self, visible_only: bool) -> Option<(Job, Ticket)> {
        let mut schedule = self.schedule.lock().unwrap();
        loop {
            if schedule.stopped {
                return None;
            }
            if let Some(work) = schedule.take(visible_only) {
                return Some(work);
            }
            schedule = self.changed.wait(schedule).unwrap();
        }
    }

    fn current(&self, key: &Key, ticket: Ticket) -> bool {
        self.schedule.lock().unwrap().current(key, ticket)
    }

    fn publish(&self, item: Completed) -> bool {
        let mut schedule = self.schedule.lock().unwrap();
        loop {
            if !schedule.current(&item.key, item.ticket) {
                return false;
            }
            if schedule.ready.len() < MAX_READY {
                schedule.publish(item);
                return true;
            }
            schedule = self.changed.wait(schedule).unwrap();
        }
    }

    fn still_demanded(&self, key: &Key, ticket: Ticket) -> bool {
        let schedule = self.schedule.lock().unwrap();
        schedule.generation == ticket.generation && schedule.demand.contains_key(key)
    }

    fn reset(&self, stop: bool) {
        let mut schedule = self.schedule.lock().unwrap();
        schedule.reset();
        schedule.stopped = stop;
        self.changed.notify_all();
    }
}

fn worker(ctx: egui::Context, work: Arc<Work>, visible_only: bool) {
    while let Some((job, ticket)) = work.next(visible_only) {
        let key = Arc::clone(&job.key);
        let Some((result, persist)) = process(job, &work, ticket) else {
            continue;
        };
        if matches!(&result, Decoded::Error(_)) {
            work.counters.failures.fetch_add(1, Relaxed);
        }
        if work.publish(Completed {
            key: Arc::clone(&key),
            ticket,
            result,
        }) {
            ctx.request_repaint();
            // The GPU upload need not wait for disk encoding or eviction.
            if let Some((stamp, image)) = persist
                && work.still_demanded(&key, ticket)
            {
                let mut disk = work.disk().lock().unwrap();
                if work.still_demanded(&key, ticket) {
                    disk.put(&stamp, key.side, &image);
                }
            }
        }
    }
}

type Persistence = Option<(Stamp, Arc<egui::ColorImage>)>;

fn process(job: Job, work: &Work, ticket: Ticket) -> Option<(Decoded, Persistence)> {
    let current = || work.current(&job.key, ticket);
    if !current() {
        return None;
    }
    let stamp = match source_stamp(&job.source) {
        Ok(stamp) => stamp,
        Err(error) => return Some((Decoded::Error(error.to_string()), None)),
    };
    if !current() {
        return None;
    }
    if job.previous.as_ref() == Some(&stamp) {
        work.counters.unchanged.fetch_add(1, Relaxed);
        return Some((Decoded::Unchanged, None));
    }
    let disk_image = {
        let mut disk = work.disk().lock().unwrap();
        if !current() {
            return None;
        }
        disk.get(&stamp, job.key.side)
    };
    let (image, generated) = if let Some(image) = disk_image {
        work.counters.disk_hits.fetch_add(1, Relaxed);
        (image, false)
    } else {
        if !current() {
            return None;
        }
        work.counters.decodes.fetch_add(1, Relaxed);
        match guarded_decode(|| decode_thumbnail(job.source.clone(), job.jpeg_xl, job.key.side)) {
            Ok(image) => (image, true),
            Err(error) => return Some((Decoded::Error(error), None)),
        }
    };
    if !current() {
        return None;
    }
    match source_stamp(&job.source) {
        Ok(after) if after == stamp => {}
        Ok(_) => return Some((Decoded::Error("Thumbnail source changed".into()), None)),
        Err(error) => return Some((Decoded::Error(error.to_string()), None)),
    }
    let image = Arc::new(image);
    let persist = generated.then(|| (stamp.clone(), Arc::clone(&image)));
    Some((Decoded::Image(stamp, image), persist))
}

fn guarded_decode<E: std::fmt::Display>(
    decode: impl FnOnce() -> Result<egui::ColorImage, E>,
) -> Result<egui::ColorImage, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode))
        .map_err(|_| "thumbnail decoder panicked".to_owned())?
        .map_err(|error| error.to_string())
}

struct CacheEntry {
    texture: Result<egui::TextureHandle, String>,
    stamp: Option<Stamp>,
    next_check: Instant,
    rank: u64,
    bytes: usize,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, CacheEntry>,
    bytes: usize,
    visible_entries: usize,
}

impl Cache {
    fn insert(&mut self, key: Key, entry: CacheEntry) {
        self.bytes += entry.bytes;
        if let Some(old) = self.entries.insert(key, entry) {
            self.bytes -= old.bytes;
        }
        self.trim();
    }

    fn trim(&mut self) {
        while self.bytes > MAX_TEXTURE_BYTES
            || self.entries.len() > MAX_CACHE_ENTRIES.max(self.visible_entries)
        {
            let key = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.rank)
                .map(|(key, _)| Arc::clone(key))
                .unwrap();
            self.bytes -= self.entries.remove(&key).unwrap().bytes;
        }
    }

    fn apply(
        &mut self,
        ctx: &egui::Context,
        item: Completed,
        demand: Demand,
        now: Instant,
    ) -> Duration {
        let (texture, stamp, bytes, delay) = match item.result {
            Decoded::Unchanged => {
                if let Some(entry) = self.entries.get_mut(&item.key) {
                    entry.rank = demand.rank;
                    entry.next_check = now + REVALIDATE_AFTER;
                }
                return REVALIDATE_AFTER;
            }
            Decoded::Image(stamp, image) => {
                let bytes = std::mem::size_of_val(image.pixels());
                let texture = ctx.load_texture(
                    "gallery-thumbnail",
                    egui::ImageData::Color(image),
                    egui::TextureOptions::LINEAR,
                );
                (Ok(texture), Some(stamp), bytes, REVALIDATE_AFTER)
            }
            Decoded::Error(error) => (Err(error), None, 0, RETRY_AFTER),
        };
        self.insert(
            item.key,
            CacheEntry {
                texture,
                stamp,
                next_check: now + delay,
                rank: demand.rank,
                bytes,
            },
        );
        delay
    }
}

struct PageKey {
    key: Key,
    frame: u64,
}

pub(crate) struct ThumbnailLoader {
    work: Arc<Work>,
    cache: Cache,
    by_id: HashMap<usize, PageKey>,
    demand: HashMap<Key, Demand>,
    pending: VecDeque<Job>,
    clock: u64,
    frame: u64,
    side: u32,
    previous_start: Option<usize>,
    forward: bool,
    log_stats: bool,
}

impl ThumbnailLoader {
    pub(crate) fn new(ctx: egui::Context) -> io::Result<Self> {
        let work = Arc::new(Work::default());
        Self::with_work(ctx, work)
    }

    fn with_work(ctx: egui::Context, work: Arc<Work>) -> io::Result<Self> {
        // One worker can prefetch; the other remains available for visible work.
        for visible_only in [true, false] {
            let shared = Arc::clone(&work);
            let ctx = ctx.clone();
            if let Err(error) = thread::Builder::new()
                .name("mihari-thumbnail".into())
                .spawn(move || worker(ctx, shared, visible_only))
            {
                work.reset(true);
                return Err(error);
            }
        }
        Ok(Self {
            work,
            cache: Cache::default(),
            by_id: HashMap::new(),
            demand: HashMap::new(),
            pending: VecDeque::new(),
            clock: 0,
            frame: 0,
            side: 0,
            previous_start: None,
            forward: true,
            log_stats: std::env::var_os("MIHARI_THUMBNAIL_STATS").is_some(),
        })
    }

    #[cfg(test)]
    pub(crate) fn update_range(
        &mut self,
        ctx: &egui::Context,
        album: &Album,
        visible: Range<usize>,
        retained: Range<usize>,
        limit: usize,
    ) {
        self.update_order(ctx, album, None, visible, retained, limit);
    }

    /// `order` maps display indices to album indices (`None` is the identity).
    pub(crate) fn update_order(
        &mut self,
        ctx: &egui::Context,
        album: &Album,
        order: Option<&[usize]>,
        visible: Range<usize>,
        retained: Range<usize>,
        limit: usize,
    ) {
        let max_texture_side = ctx.input(|input| input.max_texture_side);
        let requested = ((limit as f32 * ctx.pixels_per_point()).ceil() as usize)
            .div_ceil(32)
            .saturating_mul(32)
            .min(max_texture_side)
            .min(MAX_SIDE);
        // Reserve enough space for every visible thumbnail, including square images.
        // Reduce resolution on unusually dense viewports rather than omit cells or
        // continuously evict and reload visible textures.
        let pages = album.pages();
        let page_at = |index: usize| &pages[order.map_or(index, |order| order[index])];
        let visible_images = visible
            .clone()
            .filter(|&index| page_at(index).kind == PageKind::Image)
            .count();
        let budget_side = (MAX_TEXTURE_BYTES / 4 / visible_images.max(1)).isqrt();
        let side = requested.min(budget_side.max(1)) as u32;
        if self.side != side {
            self.clear();
            self.side = side;
        }
        if side == 0 || visible.is_empty() {
            self.clear();
            return;
        }
        if let Some(previous) = self.previous_start
            && previous != visible.start
        {
            self.forward = previous < visible.start;
        }
        self.previous_start = Some(visible.start);

        self.cache.visible_entries = visible_images;
        let capacity = MAX_CACHE_ENTRIES
            .max(visible_images)
            .min(MAX_TEXTURE_BYTES / (4 * (side as usize).pow(2)));
        let now = Instant::now();
        self.frame += 1;
        self.clock += capacity as u64;
        let mut next_check = None;
        for (offset, (page, visible)) in priority(visible, retained, self.forward)
            .map(|(index, visible)| (page_at(index), visible))
            .filter(|(page, _)| page.kind == PageKind::Image)
            .take(capacity)
            .enumerate()
        {
            let source = album.source(page);
            let entry = self.by_id.entry(page.id).or_insert_with(|| PageKey {
                key: Arc::new(SourceKey::new(&source, side)),
                frame: self.frame,
            });
            if !entry.key.matches(&source, side) {
                entry.key = Arc::new(SourceKey::new(&source, side));
            }
            entry.frame = self.frame;
            let key = Arc::clone(&entry.key);
            let rank = self.clock - offset as u64;
            self.demand
                .insert(Arc::clone(&key), Demand { visible, rank });
            let previous = if let Some(cached) = self.cache.entries.get_mut(&key) {
                cached.rank = rank;
                if now < cached.next_check {
                    if self.log_stats {
                        self.work.counters.memory_hits.fetch_add(1, Relaxed);
                    }
                    next_check = Some(
                        next_check
                            .map_or(cached.next_check, |old: Instant| old.min(cached.next_check)),
                    );
                    continue;
                }
                cached.stamp.clone()
            } else {
                None
            };
            self.pending.push_back(Job {
                key,
                source,
                jpeg_xl: page
                    .path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("jxl")),
                previous,
                visible,
            });
        }
        self.cache.trim();
        self.by_id.retain(|_, entry| entry.frame == self.frame);
        self.work
            .schedule
            .lock()
            .unwrap()
            .replace(&mut self.demand, &mut self.pending);
        self.work.changed.notify_all();
        if let Some(check) = next_check {
            ctx.request_repaint_after(check.saturating_duration_since(now));
        }

        let upload_start = Instant::now();
        for _ in 0..MAX_UPLOADS {
            let completed = self.work.schedule.lock().unwrap().pop();
            let Some((item, demand)) = completed else {
                break;
            };
            self.work.changed.notify_all();
            let delay = self.cache.apply(ctx, item, demand, Instant::now());
            ctx.request_repaint_after(delay);
            if upload_start.elapsed() >= UPLOAD_BUDGET {
                break;
            }
        }
        if !self.work.schedule.lock().unwrap().ready.is_empty() {
            ctx.request_repaint();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.work.reset(false);
        if self.previous_start.is_some() {
            self.report_stats();
        }
        self.by_id.clear();
        self.cache.visible_entries = 0;
        self.cache.trim();
        self.previous_start = None;
        self.forward = true;
    }

    pub(crate) fn invalidate(&mut self, id: usize) {
        let Some(entry) = self.by_id.remove(&id) else {
            return;
        };
        let key = entry.key;
        if let Some(cached) = self.cache.entries.remove(&key) {
            self.cache.bytes -= cached.bytes;
        }
        let mut schedule = self.work.schedule.lock().unwrap();
        schedule.demand.remove(&key);
        schedule.pending.retain(|job| job.key != key);
        schedule.ready.retain(|item| item.key != key);
        if schedule.active.remove(&key).is_some() {
            schedule.cancelled += 1;
        }
        drop(schedule);
        self.work.changed.notify_all();
    }

    fn report_stats(&self) {
        if self.log_stats {
            let schedule = self.work.schedule.lock().unwrap();
            if schedule.queue_peak > 0 {
                eprintln!(
                    "{}",
                    self.work
                        .counters
                        .report(schedule.queue_peak, schedule.cancelled)
                );
            }
        }
    }

    pub(crate) fn get(&self, id: usize) -> Option<Result<&egui::TextureHandle, &str>> {
        let key = &self.by_id.get(&id)?.key;
        Some(
            self.cache
                .entries
                .get(key)?
                .texture
                .as_ref()
                .map_err(String::as_str),
        )
    }
}

impl Drop for ThumbnailLoader {
    fn drop(&mut self) {
        self.work.reset(true);
        self.report_stats();
    }
}

fn priority(
    visible: Range<usize>,
    retained: Range<usize>,
    forward: bool,
) -> impl Iterator<Item = (usize, bool)> {
    let ahead = visible.end..retained.end;
    let behind = retained.start..visible.start;
    let groups = if forward {
        [
            (visible, true, false),
            (ahead, false, false),
            (behind, false, true),
        ]
    } else {
        [
            (visible, true, false),
            (behind, false, true),
            (ahead, false, false),
        ]
    };
    groups.into_iter().flat_map(|(range, visible, reverse)| {
        let (start, end) = (range.start, range.end);
        range.map(move |index| {
            let index = if reverse {
                end - (index - start) - 1
            } else {
                index
            };
            (index, visible)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_gallery_loads_only_mapped_pages() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for i in 0..4 {
            std::fs::write(
                folder.path().join(format!("{i}.ppm")),
                b"P6\n1 1\n255\n\x80\x80\x80",
            )?;
        }
        let album = Album::open(folder.path(), false)?;
        let ctx = egui::Context::default();
        let work = Arc::new(Work::default());
        assert!(
            work.disk
                .set(Mutex::new(DiskCache::open(None, 0, 0)))
                .is_ok()
        );
        let mut loader = ThumbnailLoader::with_work(ctx.clone(), work)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let order = [3, 1];
        loop {
            loader.update_order(&ctx, &album, Some(&order), 0..2, 0..2, 96);
            assert!(loader.get(album.pages()[0].id).is_none());
            assert!(loader.get(album.pages()[2].id).is_none());
            if order
                .iter()
                .all(|&i| matches!(loader.get(album.pages()[i].id), Some(Ok(_))))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "filtered thumbnails did not load"
            );
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    #[test]
    fn decoder_panic_becomes_error_and_next_decode_succeeds() {
        let failed = guarded_decode::<io::Error>(|| panic!("decoder panic"));
        assert_eq!(failed.unwrap_err(), "thumbnail decoder panicked");
        let image = egui::ColorImage::filled([1, 1], egui::Color32::WHITE);
        assert_eq!(
            guarded_decode(|| Ok::<_, io::Error>(image.clone())).unwrap(),
            image
        );
    }

    #[test]
    #[ignore = "real-file browsing measurement"]
    fn navigation_10k_files() -> anyhow::Result<()> {
        let images = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let mut ppm = b"P6\n64 64\n255\n".to_vec();
        ppm.resize(ppm.len() + 64 * 64 * 3, 128);
        for index in 0..10_000 {
            std::fs::write(images.path().join(format!("{index:05}.ppm")), &ppm)?;
        }
        let album = Album::open(images.path(), false)?;
        assert_eq!(album.pages().len(), 10_000);
        let ctx = egui::Context::default();
        for phase in ["cold", "warm"] {
            let work = Arc::new(Work::default());
            assert!(
                work.disk
                    .set(Mutex::new(DiskCache::open(
                        Some(cache.path().to_owned()),
                        256 * 1024 * 1024,
                        4096,
                    )))
                    .is_ok()
            );
            let mut loader = ThumbnailLoader::with_work(ctx.clone(), Arc::clone(&work))?;
            loader.log_stats = true;
            let mut timings = Vec::new();
            let started = Instant::now();
            for row in (0..200).chain([990usize]) {
                let top = row * 10;
                let frame = Instant::now();
                loader.update_range(
                    &ctx,
                    &album,
                    top..top + 60,
                    top.saturating_sub(50)..(top + 110).min(10_000),
                    96,
                );
                timings.push(frame.elapsed());
                thread::sleep(Duration::from_millis(2));
            }
            let jumped = Instant::now();
            loop {
                loader.update_range(&ctx, &album, 9900..9960, 9850..10_000, 96);
                if (9900..9960).all(|index| {
                    loader
                        .get(album.pages()[index].id)
                        .is_some_and(|result| result.is_ok())
                }) {
                    break;
                }
                assert!(jumped.elapsed() < Duration::from_secs(30));
                thread::sleep(Duration::from_millis(1));
            }
            let settle = jumped.elapsed();
            // Let the last visible writes finish before reopening the disk cache.
            loop {
                let mut disk = work.disk().lock().unwrap();
                let persisted = (9900..9960).all(|index| {
                    let stamp = source_stamp(&album.source(&album.pages()[index])).unwrap();
                    disk.get(&stamp, loader.side).is_some()
                });
                drop(disk);
                if persisted {
                    break;
                }
                assert!(jumped.elapsed() < Duration::from_secs(30));
                thread::sleep(Duration::from_millis(1));
            }
            drop(loader);
            let timeout = Instant::now() + Duration::from_secs(10);
            while Arc::strong_count(&work) > 1 {
                assert!(Instant::now() < timeout);
                thread::sleep(Duration::from_millis(1));
            }
            timings.sort_unstable();
            let schedule = work.schedule.lock().unwrap();
            eprintln!(
                "10k files {phase}: total={:?} settle-after-jump={settle:?} update-p95={:?} update-p99={:?} {}",
                started.elapsed(),
                timings[timings.len() * 95 / 100],
                timings[timings.len() * 99 / 100],
                work.counters
                    .report(schedule.queue_peak, schedule.cancelled),
            );
            assert!(work.counters.decodes.load(Relaxed) < 2500);
            if phase == "warm" {
                assert!(work.counters.disk_hits.load(Relaxed) >= 60);
            }
        }
        Ok(())
    }

    fn key(index: usize, side: u32) -> Key {
        Arc::new(SourceKey {
            path: PathBuf::from(format!("page-{index}")),
            entry: None,
            side,
        })
    }

    fn job(key: Key, visible: bool) -> Job {
        Job {
            source: PageSource::File(key.path.clone()),
            key,
            visible,
            jpeg_xl: false,
            previous: None,
        }
    }

    fn demand(schedule: &mut Schedule, items: &[(Key, bool)]) {
        let mut wanted = HashMap::new();
        let mut pending = VecDeque::new();
        for (key, visible) in items {
            wanted.insert(
                Arc::clone(key),
                Demand {
                    visible: *visible,
                    rank: 0,
                },
            );
            pending.push_back(job(Arc::clone(key), *visible));
        }
        schedule.replace(&mut wanted, &mut pending);
    }

    fn result(key: Key, ticket: Ticket) -> Completed {
        Completed {
            key,
            ticket,
            result: Decoded::Error("synthetic error".into()),
        }
    }

    #[test]
    fn visible_then_direction_then_opposite() {
        assert_eq!(
            priority(4..7, 2..9, true).collect::<Vec<_>>(),
            [
                (4, true),
                (5, true),
                (6, true),
                (7, false),
                (8, false),
                (3, false),
                (2, false)
            ]
        );
        assert_eq!(
            priority(4..7, 2..9, false).collect::<Vec<_>>(),
            [
                (4, true),
                (5, true),
                (6, true),
                (3, false),
                (2, false),
                (7, false),
                (8, false)
            ]
        );
    }

    #[test]
    fn visible_worker_reserved_and_uploads_prioritized() {
        let mut schedule = Schedule::default();
        let a = key(1, 96);
        let b = key(2, 96);
        demand(
            &mut schedule,
            &[(Arc::clone(&a), true), (Arc::clone(&b), false)],
        );
        let (visible, visible_ticket) = schedule.take(true).unwrap();
        assert_eq!(visible.key, a);
        assert!(schedule.take(true).is_none());
        let (prefetch, prefetch_ticket) = schedule.take(false).unwrap();
        assert_eq!(prefetch.key, b);
        schedule.publish(result(prefetch.key, prefetch_ticket));
        schedule.publish(result(visible.key, visible_ticket));
        assert_eq!(schedule.pop().unwrap().0.key, a);
        assert_eq!(schedule.pop().unwrap().0.key, b);
    }

    #[test]
    fn replacement_cancels_stale_jobs_and_filters_old_results() {
        let work = Work::default();
        let a = key(1, 96);
        let b = key(2, 96);
        let larger = key(1, 224);
        let old_ticket = {
            let mut schedule = work.schedule.lock().unwrap();
            demand(&mut schedule, &[(Arc::clone(&a), true)]);
            let (_, ticket) = schedule.take(true).unwrap();
            demand(&mut schedule, &[(Arc::clone(&b), true)]);
            assert!(!schedule.current(&a, ticket));
            demand(&mut schedule, &[(Arc::clone(&a), true)]);
            let (_, next) = schedule.take(true).unwrap();
            assert_ne!(ticket, next);
            assert!(schedule.current(&a, next));
            ticket
        };
        assert!(!work.publish(result(Arc::clone(&a), old_ticket)));
        work.reset(false);
        let new_ticket = {
            let mut schedule = work.schedule.lock().unwrap();
            demand(&mut schedule, &[(Arc::clone(&larger), true)]);
            let (_, ticket) = schedule.take(true).unwrap();
            ticket
        };
        assert_ne!(old_ticket.generation, new_ticket.generation);
        assert!(work.publish(result(Arc::clone(&larger), new_ticket)));
        {
            let mut schedule = work.schedule.lock().unwrap();
            demand(&mut schedule, &[(b, true)]);
            assert!(schedule.pop().is_none());
            assert!(schedule.active.is_empty());
        }
    }

    #[test]
    fn queue_is_replaced_and_capped() {
        let mut schedule = Schedule::default();
        let items: Vec<_> = (0..MAX_PENDING * 4)
            .map(|index| (key(index, 96), true))
            .collect();
        demand(&mut schedule, &items);
        assert_eq!(schedule.pending.len(), MAX_PENDING);
        let last = key(9999, 96);
        demand(&mut schedule, &[(Arc::clone(&last), true)]);
        assert_eq!(schedule.pending.len(), 1);
        assert_eq!(schedule.take(false).unwrap().0.key, last);
    }

    #[test]
    fn memory_lru_is_size_aware_bounded_and_errors_expire() {
        let now = Instant::now();
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let ticket = Ticket {
            generation: 0,
            sequence: 0,
        };
        let first = key(1, 96);
        let resized = key(1, 128);
        let old = key(0, 96);
        for (rank, key) in [
            (0, Arc::clone(&old)),
            (1, Arc::clone(&first)),
            (2, Arc::clone(&resized)),
        ] {
            let delay = cache.apply(
                &ctx,
                result(key, ticket),
                Demand {
                    visible: true,
                    rank,
                },
                now,
            );
            assert_eq!(delay, RETRY_AFTER);
        }
        assert_eq!(cache.entries.len(), 3);
        assert_eq!(cache.entries[&first].next_check, now + RETRY_AFTER);
        for index in 2..=MAX_CACHE_ENTRIES {
            cache.apply(
                &ctx,
                result(key(index, 96), ticket),
                Demand {
                    visible: false,
                    rank: index as u64 + 2,
                },
                now,
            );
        }
        assert_eq!(cache.entries.len(), MAX_CACHE_ENTRIES);
        assert!(!cache.entries.contains_key(&old));
        // Exercise the byte cap independently of the entry cap without allocating 64 MiB.
        cache = Cache::default();
        for (rank, key) in [(1, Arc::clone(&first)), (3, Arc::clone(&resized)), (2, old)] {
            cache.insert(
                key,
                CacheEntry {
                    texture: Err(String::new()),
                    stamp: None,
                    next_check: now,
                    rank,
                    bytes: MAX_TEXTURE_BYTES / 2,
                },
            );
        }
        assert_eq!(cache.bytes, MAX_TEXTURE_BYTES);
        assert!(!cache.entries.contains_key(&first));
        assert!(cache.entries.contains_key(&resized));
    }

    #[test]
    fn navigation_10k_synthetic() {
        // Deterministic worker-time simulation; scheduler, upload and cache paths are real.
        // The source list has 10k entries, but only the current viewport and overscan are
        // requested. Slow work (3 frames) and failures are selected by page index.
        const TOTAL: usize = 10_000;
        const VISIBLE: usize = 20;
        const OVERSCAN: usize = 10;
        let keys: Vec<_> = (0..TOTAL).map(|index| key(index, 96)).collect();
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let stamp = source_stamp(&PageSource::File(fixture.path().to_owned())).unwrap();
        let image = Arc::new(egui::ColorImage::filled([8, 8], egui::Color32::WHITE));
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let mut schedule = Schedule::default();
        let mut pending = VecDeque::new();
        let mut wanted = HashMap::new();
        let mut busy: [Option<(Job, Ticket, usize)>; 2] = [None, None];
        let mut times = Vec::new();
        let mut decoded = 0;
        let mut hits = 0;
        let mut cancelled = 0;
        let mut failures = 0;
        let mut peak_queue = 0;
        let mut peak_results = 0;
        let mut peak_workers = 0;
        let mut last_top = 0;
        let mut rank = 0;
        let now = Instant::now();
        let cold = std::iter::repeat_n(0, 40)
            .chain((0..50).map(|step| step * 5))
            .chain(
                [9000, 200, 5000, 9980, 5000, 9000]
                    .into_iter()
                    .cycle()
                    .take(50),
            );
        let warm = std::iter::repeat_n(0, 20);
        let mut warm_decodes = 0;
        for (frame, top) in cold.chain(warm).enumerate() {
            let start = Instant::now();
            let visible = top..(top + VISIBLE).min(TOTAL);
            let retained = top.saturating_sub(OVERSCAN)..(visible.end + OVERSCAN).min(TOTAL);
            if frame == 100 {
                schedule.reset();
            }
            rank += 2 * OVERSCAN as u64 + VISIBLE as u64;
            for (offset, (index, visible)) in
                priority(visible, retained, top >= last_top).enumerate()
            {
                let key = Arc::clone(&keys[index]);
                let demand = Demand {
                    visible,
                    rank: rank - offset as u64,
                };
                wanted.insert(Arc::clone(&key), demand);
                if let Some(entry) = cache.entries.get_mut(&key) {
                    entry.rank = demand.rank;
                    hits += 1;
                    continue;
                }
                pending.push_back(job(key, visible));
            }
            last_top = top;
            schedule.replace(&mut wanted, &mut pending);
            peak_queue = peak_queue.max(schedule.pending.len());

            for (worker, slot) in busy.iter_mut().enumerate() {
                if let Some((job, ticket, remaining)) = slot.take() {
                    if !schedule.current(&job.key, ticket) {
                        // A stale worker still consumed a slot until the next boundary.
                        cancelled += 1;
                    } else if remaining > 1 {
                        *slot = Some((job, ticket, remaining - 1));
                    } else {
                        let index = index_of(&job.key);
                        let result = if index.is_multiple_of(97) {
                            failures += 1;
                            Decoded::Error("synthetic decode failure".into())
                        } else {
                            Decoded::Image(stamp.clone(), Arc::clone(&image))
                        };
                        schedule.publish(Completed {
                            key: job.key,
                            ticket,
                            result,
                        });
                    }
                }
                if slot.is_none()
                    && let Some((job, ticket)) = schedule.take(worker == 0)
                {
                    let index = index_of(&job.key);
                    let remaining = if index.is_multiple_of(13) { 3 } else { 1 };
                    *slot = Some((job, ticket, remaining));
                    decoded += 1;
                    if frame >= 140 {
                        warm_decodes += 1;
                    }
                }
            }
            peak_workers = peak_workers.max(busy.iter().filter(|slot| slot.is_some()).count());
            peak_results = peak_results.max(schedule.ready.len());
            for _ in 0..MAX_UPLOADS {
                let Some((item, demand)) = schedule.pop() else {
                    break;
                };
                cache.apply(&ctx, item, demand, now);
            }
            times.push(start.elapsed());
        }
        assert!(decoded < TOTAL / 20);
        assert!(hits > decoded);
        assert!(cancelled > 0);
        assert!(failures > 0);
        assert_eq!(warm_decodes, 0);
        assert!(peak_workers <= 2);
        assert!(peak_queue <= MAX_PENDING);
        assert!(peak_results <= MAX_READY);
        assert!(cache.bytes <= MAX_TEXTURE_BYTES);
        times.sort_unstable();
        eprintln!(
            "10k synthetic pages: frames={} frame-work p95={:?} p99={:?} decodes={decoded} memory-hits={hits} cancelled={cancelled} failures={failures} warm-decodes={warm_decodes} peak-queue={peak_queue} peak-results={peak_results} peak-workers={peak_workers} memory-bytes={}",
            times.len(),
            times[times.len() * 95 / 100],
            times[times.len() * 99 / 100],
            cache.bytes,
        );
    }

    fn index_of(key: &Key) -> usize {
        key.path
            .to_str()
            .unwrap()
            .strip_prefix("page-")
            .unwrap()
            .parse()
            .unwrap()
    }

    #[test]
    fn unchanged_source_revalidates_without_disk_or_texture_replacement() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let source = PageSource::File(fixture.path().to_owned());
        let stamp = source_stamp(&source).unwrap();
        let key = Arc::new(SourceKey::new(&source, 96));
        let work = Work::default();
        let (job, ticket) = {
            let mut schedule = work.schedule.lock().unwrap();
            demand(&mut schedule, &[(Arc::clone(&key), true)]);
            schedule.pending.front_mut().unwrap().previous = Some(stamp.clone());
            schedule.take(true).unwrap()
        };
        let (decoded, persist) = process(job, &work, ticket).unwrap();
        assert!(matches!(decoded, Decoded::Unchanged));
        assert!(persist.is_none());
        assert!(work.disk.get().is_none());

        let now = Instant::now();
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let demand = Demand {
            visible: true,
            rank: 1,
        };
        cache.apply(
            &ctx,
            Completed {
                key: Arc::clone(&key),
                ticket,
                result: Decoded::Image(
                    stamp,
                    Arc::new(egui::ColorImage::filled([8, 8], egui::Color32::WHITE)),
                ),
            },
            demand,
            now,
        );
        let texture = cache.entries[&key].texture.as_ref().unwrap().id();
        let later = now + REVALIDATE_AFTER;
        cache.apply(
            &ctx,
            Completed {
                key: Arc::clone(&key),
                ticket,
                result: decoded,
            },
            demand,
            later,
        );
        assert_eq!(cache.entries[&key].texture.as_ref().unwrap().id(), texture);
        assert_eq!(cache.entries[&key].next_check, later + REVALIDATE_AFTER);
    }

    #[test]
    fn navigation_10k_archive_cold_and_warm() -> anyhow::Result<()> {
        use std::io::Write;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pages.cbz");
        let cache_dir = dir.path().join("cache");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path)?);
        let rgb = vec![128; 128 * 128 * 3];
        for index in 0..10_000 {
            archive.start_file(
                format!("{index:05}.ppm"),
                zip::write::SimpleFileOptions::default(),
            )?;
            if index != 5000 {
                if index < 30 || (4990..5030).contains(&index) || index >= 9970 {
                    archive.write_all(b"P6\n128 128\n255\n")?;
                    archive.write_all(&rgb)?;
                } else {
                    archive.write_all(b"P6\n1 1\n255\n\x80\x80\x80")?;
                }
            }
        }
        drop(archive.finish()?);
        let album = Album::open(&path, false)?;
        assert_eq!(album.pages().len(), 10_000);
        let ctx = egui::Context::default();
        let mut timings = Vec::new();
        for phase in ["cold", "warm"] {
            let work = Arc::new(Work::default());
            assert!(
                work.disk
                    .set(Mutex::new(DiskCache::open(
                        Some(cache_dir.clone()),
                        32 * 1024 * 1024,
                        256,
                    )))
                    .is_ok()
            );
            let mut loader = ThumbnailLoader::with_work(ctx.clone(), Arc::clone(&work))?;
            let started = Instant::now();
            for top in [0usize, 5000, 9980] {
                let visible = top..top + 20;
                let retained = top.saturating_sub(10)..(top + 30).min(10_000);
                let timeout = Instant::now() + Duration::from_secs(10);
                loop {
                    let frame = Instant::now();
                    loader.update_range(&ctx, &album, visible.clone(), retained.clone(), 96);
                    timings.push(frame.elapsed());
                    if visible
                        .clone()
                        .all(|index| loader.get(album.pages()[index].id).is_some())
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < timeout,
                        "thumbnail loading timed out at {top}"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(
                    loader.get(album.pages()[top].id).unwrap().is_err(),
                    top == 5000
                );
                // Wait for visible results to reach disk before simulating a restart.
                loop {
                    let mut disk = work.disk().lock().unwrap();
                    let ready = visible.clone().filter(|index| *index != 5000).all(|index| {
                        let source = album.source(&album.pages()[index]);
                        let stamp = source_stamp(&source).unwrap();
                        disk.get(&stamp, loader.side).is_some()
                    });
                    drop(disk);
                    if ready {
                        break;
                    }
                    assert!(
                        Instant::now() < timeout,
                        "disk persistence timed out at {top}"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
            }
            eprintln!(
                "10k archive {phase}: visible completion={:?}, memory={} bytes",
                started.elapsed(),
                loader.cache.bytes
            );
            drop(loader);
            let timeout = Instant::now() + Duration::from_secs(10);
            while Arc::strong_count(&work) > 1 {
                assert!(Instant::now() < timeout);
                thread::sleep(Duration::from_millis(1));
            }
        }
        let files = std::fs::read_dir(&cache_dir)?.collect::<Result<Vec<_>, _>>()?;
        let bytes: u64 = files
            .iter()
            .map(|file| file.metadata().unwrap().len())
            .sum();
        assert!(files.len() < 120);
        assert!(bytes <= 32 * 1024 * 1024);
        timings.sort_unstable();
        eprintln!(
            "10k archive: frame updates p95={:?} p99={:?}, disk entries={} bytes={bytes}",
            timings[timings.len() * 95 / 100],
            timings[timings.len() * 99 / 100],
            files.len()
        );
        Ok(())
    }

    #[test]
    fn large_viewport_loads_every_visible_thumbnail() -> anyhow::Result<()> {
        use std::io::Write;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pages.cbz");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path)?);
        let count = 322;
        for index in 0..count {
            archive.start_file(
                format!("{index:05}.ppm"),
                zip::write::SimpleFileOptions::default(),
            )?;
            archive.write_all(b"P6\n1 1\n255\n\x80\x80\x80")?;
        }
        drop(archive.finish()?);
        let album = Album::open(&path, false)?;
        let ctx = egui::Context::default();
        let work = Arc::new(Work::default());
        assert!(
            work.disk
                .set(Mutex::new(DiskCache::open(None, 0, 0)))
                .is_ok()
        );
        let mut loader = ThumbnailLoader::with_work(ctx.clone(), Arc::clone(&work))?;
        let timeout = Instant::now() + Duration::from_secs(10);
        loop {
            loader.update_range(&ctx, &album, 0..count, 0..count, 320);
            assert!(4 * (loader.side as usize).pow(2) * count <= MAX_TEXTURE_BYTES);
            if album
                .pages()
                .iter()
                .all(|page| matches!(loader.get(page.id), Some(Ok(_))))
            {
                break;
            }
            assert!(
                Instant::now() < timeout,
                "not all visible thumbnails loaded"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert!(loader.cache.bytes <= MAX_TEXTURE_BYTES);
        assert_eq!(work.counters.decodes.load(Relaxed), count as u64);
        Ok(())
    }

    #[test]
    fn full_result_queue_releases_waiter_on_reset() {
        let work = Arc::new(Work::default());
        let overflow = {
            let mut schedule = work.schedule.lock().unwrap();
            let items: Vec<_> = (0..=MAX_READY)
                .map(|index| (key(index, 96), true))
                .collect();
            demand(&mut schedule, &items);
            for _ in 0..MAX_READY {
                let (job, ticket) = schedule.take(false).unwrap();
                schedule.publish(result(job.key, ticket));
            }
            assert_eq!(schedule.ready.len(), MAX_READY);
            let (job, ticket) = schedule.take(false).unwrap();
            result(job.key, ticket)
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Arc::clone(&work);
        let waiter = thread::spawn(move || tx.send(shared.publish(overflow)).unwrap());
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(20)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        work.reset(false);
        assert!(!rx.recv_timeout(Duration::from_secs(2)).unwrap());
        waiter.join().unwrap();
        assert!(work.schedule.lock().unwrap().ready.is_empty());
    }
}
