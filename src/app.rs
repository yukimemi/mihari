use std::{
    borrow::Cow,
    collections::HashSet,
    io,
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, Context, FontId, Painter, Rect, TextureHandle, ViewportCommand,
    WindowLevel, pos2, vec2,
};

use crate::{
    album::{
        ARCHIVE_EXTENSIONS, Album, ArchiveDirection, EPUB_EXTENSION, EPUB_READ_ONLY, EXTENSIONS,
        Page, PageKind, VIDEO_EXTENSIONS,
    },
    config::{Config, Direction},
    desktop::Desktop,
    dimensions::DimensionLoader,
    gallery::{Gallery, GalleryAction, Layout, SearchKey, paint_video_badge},
    input::{Action, ImageAction, VideoAction, has_copy_key},
    loader::Loader,
    thumbnail::ThumbnailLoader,
    video::{Playback, VideoStatus},
    video_rotation::Rotation,
    youtube::{YouTube, YouTubeLink},
};

const BACKGROUND: Color32 = Color32::from_gray(18);
const TEXT: Color32 = Color32::from_gray(216);
const LABEL_LINE: f32 = 16.;

fn label_height(name: bool, resolution: bool) -> f32 {
    LABEL_LINE * (usize::from(name) + usize::from(resolution)) as f32
}

fn resolution_text(dims: &DimensionLoader, id: usize) -> String {
    match dims.get(id) {
        Some(Some([width, height])) => format!("{width}×{height}"),
        Some(None) => "?".to_owned(),
        None => "…".to_owned(),
    }
}

fn file_name(page: &Page) -> String {
    page.path
        .file_name()
        .unwrap_or(page.path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DisplayUnit {
    lead_index: usize,
    lead_id: usize,
    tail_id: usize,
}

impl DisplayUnit {
    fn from_range(pages: &[Page], range: Range<usize>) -> Self {
        Self {
            lead_index: range.start,
            lead_id: pages[range.start].id,
            tail_id: pages[range.end - 1].id,
        }
    }
}

struct ShuffleDeck {
    rng: fastrand::Rng,
    layout: Vec<DisplayUnit>,
    remaining: Vec<DisplayUnit>,
    last_shown: Option<DisplayUnit>,
}

impl ShuffleDeck {
    fn new(units: &[DisplayUnit], current: Option<DisplayUnit>) -> Self {
        Self::with_rng(fastrand::Rng::new(), units, current)
    }

    fn with_rng(rng: fastrand::Rng, units: &[DisplayUnit], current: Option<DisplayUnit>) -> Self {
        let mut deck = Self {
            rng,
            layout: Vec::new(),
            remaining: Vec::new(),
            last_shown: None,
        };
        deck.rebuild(units, current);
        deck
    }

    fn rebuild(&mut self, units: &[DisplayUnit], current: Option<DisplayUnit>) {
        self.layout.clear();
        self.layout.extend_from_slice(units);
        self.remaining.clear();
        self.remaining
            .extend(units.iter().copied().filter(|&unit| Some(unit) != current));
        self.rng.shuffle(&mut self.remaining);
        self.last_shown = current.filter(|unit| units.contains(unit));
    }

    fn sync(&mut self, units: &[DisplayUnit], current: Option<DisplayUnit>) {
        if self.layout.as_slice() != units {
            self.rebuild(units, current);
            return;
        }
        if let Some(unit) = current {
            self.remaining.retain(|&candidate| candidate != unit);
            self.last_shown = Some(unit);
        }
    }

    fn next(&mut self) -> Option<DisplayUnit> {
        if self.layout.len() <= 1 {
            return None;
        }
        if self.remaining.is_empty() {
            self.remaining.extend_from_slice(&self.layout);
            self.rng.shuffle(&mut self.remaining);
            if self.remaining.last().copied() == self.last_shown {
                let last = self.remaining.len() - 1;
                let swap = self.rng.usize(..last);
                self.remaining.swap(swap, last);
            }
        }
        let next = self.remaining.pop()?;
        self.last_shown = Some(next);
        Some(next)
    }
}

struct Slideshow {
    deadline: Option<Instant>,
    on_top: bool,
    held: bool,
    deck: Option<ShuffleDeck>,
}

enum SlideContent {
    Waiting,
    Timed,
    Ended,
}

impl SlideContent {
    fn video(status: &VideoStatus, has_pending_frame: impl FnOnce() -> bool) -> Self {
        match status {
            VideoStatus::Ended if !has_pending_frame() => Self::Ended,
            VideoStatus::Error(_) => Self::Timed,
            _ => Self::Waiting,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SlideStep {
    Wait,
    RepaintIn(Duration),
    Advance,
    Replay,
}

impl Slideshow {
    fn step(
        &mut self,
        now: Instant,
        delay: Duration,
        content: SlideContent,
        single: bool,
    ) -> SlideStep {
        if self.held {
            return SlideStep::Wait;
        }
        match content {
            SlideContent::Waiting => SlideStep::Wait,
            SlideContent::Ended if single => SlideStep::Replay,
            SlideContent::Ended => SlideStep::Advance,
            SlideContent::Timed if single => SlideStep::Wait,
            SlideContent::Timed => {
                let deadline = *self.deadline.get_or_insert(now + delay);
                if now >= deadline {
                    self.deadline = None;
                    SlideStep::Advance
                } else {
                    SlideStep::RepaintIn(deadline - now)
                }
            }
        }
    }
}

struct ArchivePrompt {
    direction: ArchiveDirection,
    path: PathBuf,
    shown_at: Option<u64>,
}

struct MovePrompt {
    destination: PathBuf,
    ids: HashSet<usize>,
    hidden: usize,
    skipped_videos: usize,
    shown_at: Option<u64>,
}

#[derive(Default)]
struct HelpScroll {
    edge: Option<egui::Align>,
    lines: f32,
    ignore_wheel: bool,
}

impl HelpScroll {
    fn handle(&mut self, event: &egui::Event) -> bool {
        match event {
            egui::Event::MouseWheel { source, .. }
                if *source != egui::MouseWheelSource::Momentum =>
            {
                self.ignore_wheel = false;
            }
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } if !modifiers.ctrl && !modifiers.alt && !modifiers.mac_cmd => {
                match (key, modifiers.shift) {
                    (egui::Key::J, false) => self.lines -= 1.,
                    (egui::Key::K, false) => self.lines += 1.,
                    (egui::Key::G, shift) => {
                        self.edge = Some(if shift {
                            egui::Align::Max
                        } else {
                            egui::Align::Min
                        });
                        self.lines = 0.;
                        // Do not let the tail of an earlier wheel gesture undo the jump.
                        self.ignore_wheel = true;
                    }
                    _ => return false,
                }
                return true;
            }
            _ => {}
        }
        false
    }
}

pub(crate) struct Viewer {
    album: Album,
    loader: Loader,
    thumbs: ThumbnailLoader,
    dims: DimensionLoader,
    desktop: Desktop,
    video: Playback,
    youtube: Option<YouTube>,
    video_id: Option<usize>,
    video_playing: bool,
    volume: u8,
    show_name: bool,
    show_resolution: bool,
    config: Config,
    spread: bool,
    direction: Direction,
    fullscreen: bool,
    manual_top: bool,
    slideshow: Option<Slideshow>,
    slideshow_shuffle: bool,
    g_pending: bool,
    gallery: Option<Gallery>,
    saved_gallery: Option<(usize, Gallery)>,
    thumbnail_size: usize,
    help: bool,
    help_scroll: HelpScroll,
    archive_prompt: Option<ArchivePrompt>,
    move_prompt: Option<MovePrompt>,
    notice: Option<String>,
    status: String,
}

impl Viewer {
    pub(crate) fn new(ctx: Context, album: Album, config: Config) -> io::Result<Self> {
        let thumbnail_size = crate::config::saved_size(config.thumbnail_size);
        let mut viewer = Self {
            album,
            loader: Loader::new(ctx.clone())?,
            thumbs: ThumbnailLoader::new(ctx.clone())?,
            dims: DimensionLoader::new(ctx.clone())?,
            desktop: Desktop::new(ctx.clone())?,
            video: Playback::new(ctx.clone())?,
            youtube: None,
            video_id: None,
            video_playing: false,
            volume: 100,
            show_name: false,
            show_resolution: false,
            spread: config.spread,
            direction: config.direction,
            slideshow_shuffle: config.slideshow_shuffle,
            config,
            fullscreen: false,
            manual_top: false,
            slideshow: None,
            g_pending: false,
            help: false,
            help_scroll: HelpScroll::default(),
            gallery: None,
            saved_gallery: None,
            thumbnail_size,
            archive_prompt: None,
            move_prompt: None,
            notice: None,
            status: String::new(),
        };
        viewer.refresh_status(&ctx);
        Ok(viewer)
    }

    fn visible(&self) -> Range<usize> {
        self.album.visible(self.spread, self.config.cover)
    }

    fn display_units(&self) -> Vec<DisplayUnit> {
        let pages = self.album.pages();
        self.album
            .display_units(self.spread, self.config.cover)
            .into_iter()
            .map(|range| DisplayUnit::from_range(pages, range))
            .collect()
    }

    fn current_display_unit(&self) -> Option<DisplayUnit> {
        let visible = self.visible();
        (!visible.is_empty()).then(|| DisplayUnit::from_range(self.album.pages(), visible))
    }

    fn sync_shuffle_deck(&mut self) {
        if self.slideshow.is_none() {
            return;
        }
        if !self.slideshow_shuffle {
            if let Some(slide) = &mut self.slideshow {
                slide.deck = None;
            }
            return;
        }
        let units = self.display_units();
        let current = self.current_display_unit();
        if let Some(slide) = &mut self.slideshow {
            match &mut slide.deck {
                Some(deck) => deck.sync(&units, current),
                None => slide.deck = Some(ShuffleDeck::new(&units, current)),
            }
        }
    }

    fn advance_slideshow(&mut self) -> bool {
        if !self.slideshow_shuffle {
            return self
                .album
                .step_display(true, true, self.spread, self.config.cover);
        }
        let Some(next) = self
            .slideshow
            .as_mut()
            .and_then(|slide| slide.deck.as_mut())
            .and_then(ShuffleDeck::next)
        else {
            return false;
        };
        self.album.select(next.lead_index);
        true
    }

    fn on_top(&self) -> bool {
        self.slideshow
            .as_ref()
            .map_or(self.manual_top, |slide| slide.on_top)
    }

    fn apply_top(&self, ctx: &Context) {
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if self.on_top() {
            WindowLevel::AlwaysOnTop
        } else {
            WindowLevel::Normal
        }));
    }

    fn stop_slideshow(&mut self, ctx: &Context) {
        if self.slideshow.take().is_some() {
            if self.video_id.is_some() {
                self.play_video(false);
            }
            self.apply_top(ctx);
        }
    }

    fn refresh_status(&mut self, ctx: &Context) {
        use std::fmt::Write as _;

        self.status.clear();
        let total = self.album.pages().len();
        let active = self.album.active();
        if let Some(page) = self.album.pages().get(active) {
            let name = page.path.file_name().unwrap_or(page.path.as_os_str());
            ctx.send_viewport_cmd(ViewportCommand::Title(format!(
                "Mihari — {}/{} — {}",
                active + 1,
                total,
                name.to_string_lossy()
            )));
            let _ = write!(&mut self.status, "{} / {}  ·  ", active + 1, total);
        } else {
            ctx.send_viewport_cmd(ViewportCommand::Title("Mihari".to_owned()));
        }
        self.status.push_str(match (self.spread, self.direction) {
            (false, _) => "Single",
            (true, Direction::Rtl) => "Spread RTL",
            (true, Direction::Ltr) => "Spread LTR",
        });
        match (self.slideshow.is_some(), self.slideshow_shuffle) {
            (true, true) => self.status.push_str("  ·  Slideshow (shuffle)"),
            (true, false) => self.status.push_str("  ·  Slideshow"),
            (false, true) => self.status.push_str("  ·  Shuffle"),
            (false, false) => {}
        }
        if self.on_top() {
            self.status.push_str("  ·  On top");
        }
        self.status.push_str("  ·  ? help");
    }

    pub(crate) fn open_youtube(&mut self, ctx: &Context, link: Option<YouTubeLink>) {
        self.stop_slideshow(ctx);
        if link.is_some() {
            self.close_video();
        } else if self.video_playing {
            self.play_video(false);
        }
        self.g_pending = false;
        self.youtube = Some(YouTube::new(link));
        ctx.send_viewport_cmd(ViewportCommand::Title("Mihari — YouTube".to_owned()));
    }

    fn open(&mut self, ctx: &Context, frame: &eframe::Frame, folder: bool) -> io::Result<()> {
        self.stop_slideshow(ctx);
        let mut dialog = rfd::FileDialog::new().set_parent(frame);
        if let Some(dir) = self.album.current_directory() {
            dialog = dialog.set_directory(dir);
        }
        let path = if folder {
            dialog.set_title("Open media folder").pick_folder()
        } else {
            let extensions: Vec<_> = EXTENSIONS
                .iter()
                .chain(VIDEO_EXTENSIONS)
                .chain(ARCHIVE_EXTENSIONS)
                .copied()
                .chain([EPUB_EXTENSION])
                .collect();
            dialog
                .set_title("Open image, video or comic archive")
                .add_filter("Images, videos, ZIP/CBZ and EPUB", &extensions)
                .pick_file()
        };
        if let Some(path) = path {
            self.open_path(&path)?;
        }
        Ok(())
    }

    fn open_path(&mut self, path: &Path) -> io::Result<()> {
        self.album = Album::open(path, self.config.recurse)?;
        self.close_video();
        if let Some(slide) = &mut self.slideshow {
            slide.deck = None;
        }
        self.saved_gallery = None;
        self.archive_prompt = None;
        self.move_prompt = None;
        self.loader.clear();
        self.thumbs.clear();
        self.dims.clear();
        Ok(())
    }

    fn prompt_adjacent_archive(&mut self, direction: ArchiveDirection) {
        match self.album.adjacent_archive(direction) {
            Ok(path) => {
                self.archive_prompt = path.map(|path| ArchivePrompt {
                    direction,
                    path,
                    shown_at: None,
                });
            }
            Err(error) => {
                let label = match direction {
                    ArchiveDirection::Previous => "previous",
                    ArchiveDirection::Next => "next",
                };
                self.notice = Some(format!("Finding {label} archive failed: {error}"));
            }
        }
    }

    fn show_archive_prompt(&mut self, ctx: &Context) {
        let Some(prompt) = &mut self.archive_prompt else {
            return;
        };
        let frame = ctx.cumulative_frame_nr();
        let ready = *prompt.shown_at.get_or_insert(frame) != frame;
        ctx.input_mut(|input| {
            // egui also uses these key presses to activate focused buttons.
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Enter | egui::Key::Space,
                        pressed: true,
                        repeat,
                        ..
                    } if !ready || *repeat
                )
            });
        });
        let (id, heading, question, confirm_label) = match prompt.direction {
            ArchiveDirection::Previous => (
                "previous_archive",
                "Start of archive",
                "Open the previous file?",
                "Open previous file",
            ),
            ArchiveDirection::Next => (
                "next_archive",
                "End of archive",
                "Open the next file?",
                "Open next file",
            ),
        };
        let name = prompt.path.file_name().unwrap_or(prompt.path.as_os_str());
        let modal = egui::Modal::new(egui::Id::unique(id)).show(ctx, |ui| {
            ui.set_max_width(320.);
            ui.heading(heading);
            ui.label(question);
            ui.label(name.to_string_lossy());
            ui.horizontal(|ui| {
                let open = ui.button(confirm_label);
                let cancel = ui.button("Cancel");
                if cancel.clicked() {
                    ui.close();
                }
                ready
                    && (open.clicked()
                        || (!open.has_focus()
                            && !cancel.has_focus()
                            && ui.input_mut(|input| {
                                input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            })))
            })
            .inner
        });
        if modal.should_close() {
            self.archive_prompt = None;
        } else if modal.inner
            && let Some(prompt) = self.archive_prompt.take()
        {
            self.stop_slideshow(ctx);
            if let Err(error) = self.open_path(&prompt.path) {
                self.notice = Some(format!("Open failed: {error}"));
            }
            self.refresh_status(ctx);
        } else {
            return;
        }
        ctx.request_repaint();
    }

    fn show_move_prompt(&mut self, ctx: &Context) {
        let Some(prompt) = &mut self.move_prompt else {
            return;
        };
        let frame = ctx.cumulative_frame_nr();
        let ready = *prompt.shown_at.get_or_insert(frame) != frame;
        ctx.input_mut(|input| {
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Enter | egui::Key::Space,
                        pressed: true,
                        repeat,
                        ..
                    } if !ready || *repeat
                )
            });
        });
        let modal = egui::Modal::new(egui::Id::unique("move_selection")).show(ctx, |ui| {
            ui.heading("Move selected images?");
            ui.label(format!(
                "{} selected ({} hidden by filter)",
                prompt.ids.len() + prompt.skipped_videos,
                prompt.hidden
            ));
            if prompt.skipped_videos != 0 {
                ui.label(format!(
                    "{} video(s) will be skipped",
                    prompt.skipped_videos
                ));
            }
            ui.label(prompt.destination.display().to_string());
            ui.horizontal(|ui| {
                let cancel = ui.button("Cancel");
                if !ready {
                    cancel.request_focus();
                }
                if cancel.clicked() {
                    ui.close();
                }
                let confirm = ui.button("Move files");
                ready && confirm.clicked()
            })
            .inner
        });
        if modal.should_close() {
            self.move_prompt = None;
        } else if modal.inner {
            let prompt = self.move_prompt.take().unwrap();
            self.move_selection(prompt, ctx);
        } else {
            return;
        }
        ctx.request_repaint();
    }

    fn gallery_focus(&self) -> Option<(usize, usize)> {
        let index = self.gallery.as_ref()?.current(self.album.pages().len())?;
        Some((index, self.album.pages()[index].id))
    }

    fn refresh_after_move(&mut self, ids: &[usize], focus: Option<(usize, usize)>, ctx: &Context) {
        if ids.is_empty() {
            return;
        }
        for &id in ids {
            self.loader.invalidate(id);
            self.thumbs.invalidate(id);
        }
        self.dims.invalidate(ids);
        let pages = self.album.pages();
        if let Some(gallery) = &mut self.gallery {
            let index = focus.map_or(self.album.active(), |(index, id)| {
                pages.iter().position(|page| page.id == id).unwrap_or(index)
            });
            gallery.rebase(pages, index.min(pages.len().saturating_sub(1)));
        }
        if let Some((_, gallery)) = &mut self.saved_gallery {
            gallery.rebase(pages, self.album.active());
        }
        self.refresh_status(ctx);
    }

    fn move_selection(&mut self, prompt: MovePrompt, ctx: &Context) {
        use std::fmt::Write as _;
        let mut focus = self.gallery_focus();
        let leading = focus.map_or(&[][..], |(index, _)| &self.album.pages()[..index]);
        let leading_ids: HashSet<_> = leading.iter().map(|page| page.id).collect();
        let result = self.album.move_selected(&prompt.ids, &prompt.destination);
        if let Some((index, _)) = &mut focus {
            *index -= result
                .ids
                .iter()
                .filter(|id| leading_ids.contains(id))
                .count();
        }
        self.refresh_after_move(&result.ids, focus, ctx);
        let mut notice = if let Some(error) = result.error {
            format!("Moved {}/{}: {error}", result.ids.len(), prompt.ids.len())
        } else {
            format!("Moved {}  ·  u to undo", result.ids.len())
        };
        if prompt.skipped_videos != 0 {
            let _ = write!(notice, "  ·  Skipped {} video(s)", prompt.skipped_videos);
        }
        self.notice = Some(notice);
    }

    fn undo_move(&mut self, ctx: &Context) {
        if self.album.is_epub() {
            self.notice = Some(EPUB_READ_ONLY.into());
            return;
        }
        let focus = self.gallery_focus();
        let result = self.album.undo_batch();
        self.refresh_after_move(&result.ids, focus, ctx);
        self.notice = Some(if let Some(error) = result.error {
            format!("Undo restored {}: {error}", result.ids.len())
        } else {
            format!("Restored {}", result.ids.len())
        });
    }

    fn close_video(&mut self) {
        if self.video_id.take().is_some() {
            self.video.close();
            self.video_playing = false;
        }
    }

    fn sync_video(&mut self) {
        let page = if self.gallery.is_none() {
            self.album
                .pages()
                .get(self.album.active())
                .filter(|page| page.kind == PageKind::Video)
        } else {
            None
        };
        if page.map(|page| page.id) == self.video_id {
            return;
        }
        if let Some(slide) = &mut self.slideshow {
            slide.held = false;
            slide.deadline = None;
        }
        if let Some(page) = page {
            self.video_id = Some(page.id);
            self.video_playing = self.slideshow.is_some();
            self.video.open(&page.path, self.video_playing);
        } else {
            self.close_video();
        }
    }

    fn play_video(&mut self, playing: bool) {
        self.video_playing = playing;
        self.video.set_playing(playing);
    }

    fn video_key(&mut self, action: VideoAction) {
        self.g_pending = false;
        self.notice = None;
        match action {
            VideoAction::Toggle => {
                let playing =
                    matches!(self.video.status(), VideoStatus::Ended) || !self.video_playing;
                self.play_video(playing);
                if let Some(slide) = &mut self.slideshow {
                    slide.held = !playing;
                    slide.deadline = None;
                }
            }
            VideoAction::Seek(seconds) => {
                if matches!(self.video.status(), VideoStatus::Ended) {
                    self.video_playing = self.slideshow.as_ref().is_some_and(|slide| !slide.held);
                }
                // EOF can also arrive on the worker after this input was handled.
                self.video
                    .seek_relative(f64::from(seconds), self.video_playing);
            }
            VideoAction::Volume(step) => {
                self.volume = self.volume.saturating_add_signed(step * 5).min(100);
                self.video.set_audio(f32::from(self.volume) / 100., false);
            }
        }
    }

    fn key(
        &mut self,
        action: Action,
        repeat: bool,
        ctx: &Context,
        open_dialog: impl Fn(&mut Self, bool) -> io::Result<()>,
    ) -> bool {
        let g_pending = std::mem::take(&mut self.g_pending);
        match action {
            Action::Quit => {
                self.close_video();
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return false;
            }
            Action::Help | Action::Escape if self.help => {
                self.help = false;
                return false;
            }
            _ if self.help => return false,
            Action::FirstPrefix if !g_pending => {
                self.g_pending = true;
                return false;
            }
            Action::Move(key) if !self.config.move_keys.contains_key(&key) => return false,
            Action::Unbound => return false,
            _ => {}
        }
        self.notice = None;
        if !matches!(action, Action::SlideshowShuffle)
            && let Some(slide) = &mut self.slideshow
        {
            slide.deadline = None;
        }
        let visible = self.visible();
        let changed = match action {
            Action::Previous | Action::Next => {
                let forward = matches!(action, Action::Next);
                if self
                    .album
                    .step_display(forward, false, self.spread, self.config.cover)
                {
                    true
                } else {
                    if !repeat {
                        self.prompt_adjacent_archive(if forward {
                            ArchiveDirection::Next
                        } else {
                            ArchiveDirection::Previous
                        });
                    }
                    false
                }
            }
            Action::ShiftSpreadBackward | Action::ShiftSpreadForward if self.spread => {
                self.album.shift_spread(
                    self.config.cover,
                    matches!(action, Action::ShiftSpreadForward),
                )
            }
            Action::FirstPrefix => {
                self.album.jump_to(0, self.spread, self.config.cover);
                true
            }
            Action::Last => {
                self.album.jump_to(
                    self.album.pages().len().saturating_sub(1),
                    self.spread,
                    self.config.cover,
                );
                true
            }
            Action::PageJump { forward, full } => {
                let count = if full {
                    self.config.full_page_jump
                } else {
                    self.config.half_page_jump
                };
                self.album
                    .jump_pages(count, forward, self.spread, self.config.cover);
                true
            }
            Action::JumpHistory { forward } => {
                self.album
                    .traverse_jumps(forward, self.spread, self.config.cover);
                true
            }
            Action::OpenFile | Action::OpenFolder => {
                if let Err(error) = open_dialog(self, matches!(action, Action::OpenFolder)) {
                    self.notice = Some(format!("Open failed: {error}"));
                }
                true
            }
            Action::Gallery => {
                self.enter_gallery(ctx);
                true
            }
            Action::Spread => {
                self.spread = !self.spread;
                true
            }
            Action::Direction => {
                self.direction = match self.direction {
                    Direction::Rtl => Direction::Ltr,
                    Direction::Ltr => Direction::Rtl,
                };
                true
            }
            Action::SelectOther if visible.len() == 2 => {
                self.album.select(if self.album.active() == visible.start {
                    visible.start + 1
                } else {
                    visible.start
                });
                true
            }
            Action::Move(key) => {
                if let Some(page) = self.album.pages().get(self.album.active()) {
                    let id = page.id;
                    if self.album.is_epub() {
                        self.notice = Some(EPUB_READ_ONLY.into());
                    } else if page.kind == PageKind::Video {
                        self.notice = Some("Videos cannot be moved".into());
                    } else {
                        self.stop_slideshow(ctx);
                        match self.album.move_active(&self.config.move_keys[&key]) {
                            Ok(()) => {
                                self.refresh_after_move(&[id], None, ctx);
                                self.notice = Some("Moved  ·  u to undo".into());
                            }
                            Err(error) => self.notice = Some(format!("Move failed: {error}")),
                        }
                    }
                }
                true
            }
            Action::Undo => {
                self.stop_slideshow(ctx);
                self.undo_move(ctx);
                true
            }
            Action::Slideshow if self.slideshow.is_some() => {
                self.stop_slideshow(ctx);
                true
            }
            Action::Slideshow if !visible.is_empty() => {
                self.slideshow = Some(Slideshow {
                    deadline: None,
                    on_top: self.manual_top || self.config.slideshow_always_on_top,
                    held: false,
                    deck: None,
                });
                if self.video_id.is_some() {
                    self.play_video(true);
                }
                self.apply_top(ctx);
                true
            }
            Action::SlideshowShuffle => {
                self.slideshow_shuffle = !self.slideshow_shuffle;
                true
            }
            Action::Top => {
                if let Some(slide) = &mut self.slideshow {
                    slide.on_top = !slide.on_top;
                } else {
                    self.manual_top = !self.manual_top;
                }
                self.apply_top(ctx);
                true
            }
            Action::Fullscreen => {
                self.set_fullscreen(ctx, !self.fullscreen);
                true
            }
            Action::Help => {
                self.help = true;
                true
            }
            Action::Escape if self.fullscreen => {
                self.set_fullscreen(ctx, false);
                true
            }
            Action::Escape => {
                self.stop_slideshow(ctx);
                true
            }
            _ => false,
        };
        if changed {
            self.sync_shuffle_deck();
        }
        changed
    }

    fn enter_gallery(&mut self, ctx: &Context) {
        self.stop_slideshow(ctx);
        self.close_video();
        let active = self.album.active();
        let (mut gallery, target) = if let Some((id, mut gallery)) = self.saved_gallery.take() {
            match self.album.pages().iter().position(|page| page.id == id) {
                Some(selected) if selected != active => {
                    gallery.restore(active);
                    gallery.reset_viewport();
                    (gallery, active)
                }
                selected => {
                    let selected = selected.unwrap_or(active);
                    gallery.restore(selected);
                    (gallery, selected)
                }
            }
        } else {
            (Gallery::new(active, self.thumbnail_size), active)
        };
        // Pages may have moved while the gallery was closed: never reuse old indices.
        gallery.rebase(self.album.pages(), target);
        self.gallery = Some(gallery);
    }

    fn label_height(&self) -> f32 {
        label_height(self.show_name, self.show_resolution)
    }

    fn gallery_key(&mut self, action: GalleryAction, ctx: &Context) {
        let label = self.label_height();
        let Some(gallery) = &mut self.gallery else {
            return;
        };
        if self.help {
            if matches!(action, GalleryAction::Help | GalleryAction::Back) {
                self.help = false;
            }
            return;
        }
        if action == GalleryAction::Help {
            self.help = true;
            return;
        }
        self.notice = None;
        let pages = self.album.pages();
        let total = pages.len();
        match action {
            GalleryAction::Back if gallery.preview => {
                gallery.preview = false;
                return;
            }
            GalleryAction::Back if !gallery.view.query.is_empty() => {
                gallery.view.query.clear();
                gallery.refresh(pages);
                return;
            }
            GalleryAction::Back if !gallery.selected_ids().is_empty() => {
                gallery.clear_selection();
                return;
            }
            GalleryAction::ToggleSelection
            | GalleryAction::RangeSelection
            | GalleryAction::SelectAll
            | GalleryAction::ClearSelection => {
                gallery.selection(action, pages);
                return;
            }
            GalleryAction::Move(key) => {
                if gallery.selected_ids().is_empty() {
                    self.notice = Some("No files selected  ·  Space to select".to_owned());
                } else if self.album.is_epub() {
                    self.notice = Some(EPUB_READ_ONLY.into());
                } else if self.album.is_archive() {
                    self.notice = Some("ZIP archives are read-only".into());
                } else if let Some(destination) = self.config.move_keys.get(&key) {
                    let mut ids = gallery.selected_ids().clone();
                    for page in self.album.video_pages() {
                        ids.remove(&page.id);
                    }
                    let skipped_videos = gallery.selected_ids().len() - ids.len();
                    if ids.is_empty() {
                        self.notice = Some(format!(
                            "No images selected  ·  Skipped {skipped_videos} video(s)"
                        ));
                    } else {
                        self.move_prompt = Some(MovePrompt {
                            destination: destination.clone(),
                            ids,
                            hidden: gallery.hidden_count(),
                            skipped_videos,
                            shown_at: None,
                        });
                    }
                } else {
                    self.notice = Some(format!("No move destination configured for Alt+{key}"));
                }
                return;
            }
            GalleryAction::Undo => {
                self.undo_move(ctx);
                return;
            }
            GalleryAction::Open if gallery.current(total).is_none() => return,
            GalleryAction::Open | GalleryAction::Back => {
                let mut gallery = self.gallery.take().unwrap();
                if action == GalleryAction::Open
                    && let Some(index) = gallery.current(total)
                {
                    let id = pages[index].id;
                    self.album.select(index);
                    gallery.restore(gallery.focused);
                    self.saved_gallery = Some((id, gallery));
                }
                self.g_pending = false;
                self.thumbs.clear();
                self.dims.clear();
                self.refresh_status(ctx);
                return;
            }
            GalleryAction::ToggleName => {
                self.show_name = !self.show_name;
                return;
            }
            GalleryAction::ToggleResolution => {
                self.show_resolution = !self.show_resolution;
                return;
            }
            GalleryAction::CycleSort => {
                gallery.view.sort = gallery.view.sort.next();
                gallery.refresh(pages);
                return;
            }
            GalleryAction::Search => {
                gallery.begin_search();
                // Remove only the text event generated by the search shortcut.
                ctx.input_mut(|input| {
                    if let Some(index) = input
                        .events
                        .iter()
                        .position(|event| matches!(event, egui::Event::Text(text) if text == "/"))
                    {
                        input.events.remove(index);
                    }
                });
                return;
            }
            _ => {}
        }
        let rect = ctx.content_rect();
        let layout = Layout::with_label(
            rect.width(),
            (rect.height() - 26.).max(0.),
            gallery.size,
            gallery.view.len(total),
            label,
        );
        gallery.apply(action, &layout);
        if gallery.size != self.thumbnail_size {
            self.thumbnail_size = gallery.size;
            self.thumbs.clear();
            if let Err(error) = crate::config::save_size(gallery.size) {
                self.notice = Some(format!("Saving thumbnail size failed: {error}"));
            }
        }
    }

    fn search_key(&mut self, key: SearchKey) {
        let Some(gallery) = &mut self.gallery else {
            return;
        };
        match key {
            SearchKey::Commit => gallery.commit_search(),
            SearchKey::Cancel => gallery.cancel_search(self.album.pages()),
        }
    }

    fn update_preview(&mut self, ctx: &Context) {
        let gallery = self.gallery.as_ref().unwrap();
        if gallery.preview
            && let Some(index) = gallery.current(self.album.pages().len())
        {
            self.loader.update_single(ctx, &self.album, index);
        } else {
            self.loader.update(ctx, &self.album, 0..0, 0);
        }
    }

    fn paint_gallery(&mut self, ui: &mut egui::Ui, canvas: Rect, footer: Rect) {
        let label = self.label_height();
        let gallery = self.gallery.as_mut().unwrap();
        let pages = self.album.pages();
        let total = pages.len();
        let len = gallery.view.len(total);
        let layout = Layout::with_label(canvas.width(), canvas.height(), gallery.size, len, label);
        gallery.sync(&layout);
        if !self.help && !gallery.preview && self.move_prompt.is_none() {
            gallery.scroll_by(-ui.input(|input| input.smooth_scroll_delta.y), &layout);
        }
        let visible = layout.visible(gallery.top);
        let retained = layout.overscan(gallery.top);
        self.thumbs.update_order(
            ui.ctx(),
            &self.album,
            gallery.view.order(),
            visible.clone(),
            retained.clone(),
            gallery.size,
        );
        let album_index = |index: usize| gallery.view.album_index(index, total).unwrap();
        if self.show_resolution {
            self.dims.request(
                &self.album,
                visible
                    .clone()
                    .chain(retained.clone().filter(|index| !visible.contains(index)))
                    .map(album_index),
            );
        }
        let painter = ui.painter_at(canvas);
        painter.rect_filled(canvas, 0., BACKGROUND);
        if total == 0 {
            centered(&painter, canvas, "No files  ·  Esc to return");
        } else if len == 0 {
            centered(
                &painter,
                canvas,
                &format!(
                    "No matches for \"{}\"  ·  Esc to clear filter",
                    gallery.view.query.trim()
                ),
            );
        }
        let left = canvas.center().x
            - (layout.columns as f32 * layout.pitch - (layout.pitch - layout.cell)) / 2.;
        for index in retained {
            let row = index / layout.columns;
            let column = index % layout.columns;
            let page = &pages[album_index(index)];
            let cell = Rect::from_min_size(
                pos2(
                    left + column as f32 * layout.pitch,
                    canvas.top() + (row as f32 - gallery.top as f32) * layout.row_pitch,
                ),
                vec2(layout.cell, layout.cell),
            );
            painter.rect_filled(cell, 3., Color32::from_gray(36));
            let bounds = cell.shrink(3_f32.min(layout.cell / 4.));
            if page.kind == PageKind::Video {
                paint_video_badge(&painter, bounds);
            } else {
                Self::paint_page(&painter, bounds, self.thumbs.get(page.id));
            }
            if gallery.selected_ids().contains(&page.id) {
                painter.rect_filled(cell, 3., Color32::from_rgba_unmultiplied(40, 160, 90, 55));
                let badge = cell.left_top() + vec2(13., 13.);
                painter.circle_filled(badge, 10., Color32::from_rgb(30, 130, 75));
                let stroke = egui::Stroke::new(2_f32, Color32::WHITE);
                let middle = badge + vec2(-1., 4.);
                painter.line_segment([badge + vec2(-5., 0.), middle], stroke);
                painter.line_segment([middle, badge + vec2(5., -4.)], stroke);
            }
            if index == gallery.focused {
                painter.rect_stroke(
                    cell,
                    3.,
                    egui::Stroke::new(3_f32, Color32::LIGHT_BLUE),
                    egui::StrokeKind::Inside,
                );
            }
            let mut lines = Vec::new();
            if self.show_name {
                lines.push(file_name(page));
            }
            if self.show_resolution && page.kind == PageKind::Image {
                lines.push(resolution_text(&self.dims, page.id));
            }
            for (line, text) in lines.into_iter().enumerate() {
                let rect = Rect::from_min_size(
                    pos2(cell.left(), cell.bottom() + LABEL_LINE * line as f32),
                    vec2(layout.cell, LABEL_LINE),
                );
                painter.with_clip_rect(rect).text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    text,
                    FontId::proportional(12.),
                    TEXT,
                );
            }
        }
        if gallery.preview
            && let Some(page) = gallery.current(total).map(|index| &pages[index])
        {
            painter.rect_filled(canvas, 0., Color32::from_black_alpha(210));
            let popup = Rect::from_center_size(canvas.center(), canvas.size() * 0.9);
            painter.rect_filled(popup, 4., BACKGROUND);
            let label_height = 28_f32.min(popup.height() / 4.);
            let bounds = Rect::from_min_max(
                popup.min,
                pos2(popup.right(), popup.bottom() - label_height),
            );
            if page.kind == PageKind::Video {
                paint_video_badge(&painter, bounds);
            } else {
                let image = self
                    .loader
                    .get(page.id)
                    .or_else(|| self.thumbs.get(page.id).filter(|result| result.is_ok()));
                Self::paint_page(&painter, bounds, image);
            }
            let mut text = format!("{}  ·  {} / {}", file_name(page), gallery.focused + 1, len);
            if self.show_resolution && page.kind == PageKind::Image {
                text.push_str("  ·  ");
                text.push_str(&resolution_text(&self.dims, page.id));
            }
            painter.with_clip_rect(popup).text(
                pos2(popup.center().x, popup.bottom() - label_height / 2.),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(14.),
                TEXT,
            );
        }
        let painter = ui.painter_at(footer);
        painter.rect_filled(footer, 0., Color32::from_gray(29));
        if gallery.is_searching() {
            let prefix = painter.text(
                pos2(footer.left() + 9., footer.center().y),
                Align2::LEFT_CENTER,
                "/",
                FontId::proportional(13.),
                TEXT,
            );
            let field =
                Rect::from_min_max(pos2(prefix.right() + 6., footer.top() + 2.), footer.max);
            let id = egui::Id::unique("mihari-gallery-search");
            let key = ui.input(|input| input.events.iter().find_map(SearchKey::from_event));
            ui.memory_mut(|memory| memory.request_focus(id));
            let response = ui.put(
                field,
                egui::TextEdit::singleline(&mut gallery.view.query)
                    .id(id)
                    .hint_text("filename  ·  Enter keep / Esc cancel")
                    .frame(egui::Frame::NONE),
            );
            if response.changed() {
                gallery.refresh(pages);
            }
            if let Some(key) = key {
                response.surrender_focus();
                self.search_key(key);
                ui.ctx().request_repaint();
            }
        } else {
            let mut status = String::new();
            if !gallery.selected_ids().is_empty() {
                status.push_str(&format!("Selected: {}", gallery.selected_ids().len()));
                if gallery.hidden_count() > 0 {
                    status.push_str(&format!(" ({} hidden)", gallery.hidden_count()));
                }
                status.push_str("  ·  ");
            }
            status.push_str(&format!(
                "Gallery  ·  {} / {}",
                if len == 0 { 0 } else { gallery.focused + 1 },
                len,
            ));
            if len != total {
                status.push_str(&format!(" of {total}"));
            }
            if let Some(notice) = &self.notice {
                status.push_str("  ·  ");
                status.push_str(notice);
            }
            status.push_str(&format!(
                "  ·  {} px  ·  sort: {}",
                gallery.size,
                gallery.view.sort.label()
            ));
            if !gallery.view.query.is_empty() {
                status.push_str(&format!("  ·  filter: \"{}\"", gallery.view.query.trim()));
            }
            status.push_str("  ·  Space select / Enter open / ? help");
            painter.text(
                pos2(footer.left() + 9., footer.center().y),
                Align2::LEFT_CENTER,
                status,
                FontId::proportional(13.),
                TEXT,
            );
        }
        if self.help {
            let painter = ui.painter_at(canvas);
            painter.rect_filled(canvas, 0., BACKGROUND);
            self.paint_help(ui, canvas);
        }
    }

    fn set_fullscreen(&mut self, ctx: &Context, fullscreen: bool) {
        self.fullscreen = fullscreen;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(fullscreen));
    }

    fn tick(&mut self, ctx: &Context, visible: Range<usize>) -> bool {
        let Some(slide) = &mut self.slideshow else {
            return false;
        };
        if self.help || self.archive_prompt.is_some() {
            return false;
        }
        let pages = self.album.pages();
        let content = if self.video_id.is_some() {
            SlideContent::video(self.video.status(), || self.video.has_pending_frame())
        } else if pages[visible.clone()]
            .iter()
            .all(|page| page.kind == PageKind::Video || self.loader.get(page.id).is_some())
        {
            SlideContent::Timed
        } else {
            SlideContent::Waiting
        };
        match slide.step(
            Instant::now(),
            Duration::from_secs(self.config.slideshow_seconds),
            content,
            visible.len() == pages.len(),
        ) {
            SlideStep::Wait => false,
            SlideStep::RepaintIn(delay) => {
                ctx.request_repaint_after(delay);
                false
            }
            SlideStep::Advance => {
                let changed = self.advance_slideshow();
                if changed {
                    ctx.request_repaint();
                }
                changed
            }
            SlideStep::Replay => {
                self.video.restart();
                self.video_playing = true;
                false
            }
        }
    }

    fn paint_video(&self, painter: &Painter, canvas: Rect) {
        if let VideoStatus::Error(error) = self.video.status() {
            let text = painter.layout(
                format!("Video could not be played\n{error}"),
                FontId::proportional(14.),
                TEXT,
                (canvas.width() - 24.).max(1.),
            );
            painter.galley(
                Rect::from_center_size(canvas.center(), text.size()).min,
                text,
                TEXT,
            );
        } else if let Some((id, [width, height], rotation)) = self.video.texture() {
            let size = vec2(width as f32, height as f32);
            let scale = (canvas.width() / size.x).min(canvas.height() / size.y);
            let rect = Rect::from_center_size(canvas.center(), size * scale);
            let uv = [pos2(0., 0.), pos2(1., 0.), pos2(1., 1.), pos2(0., 1.)];
            let indices = match rotation {
                Rotation::None => {
                    painter.image(id, rect, Rect::from_min_max(uv[0], uv[2]), Color32::WHITE);
                    return;
                }
                Rotation::Clockwise => [3, 0, 1, 2],
                Rotation::HalfTurn => [2, 3, 0, 1],
                Rotation::CounterClockwise => [1, 2, 3, 0],
            };
            let mut mesh = egui::Mesh::with_texture(id);
            let positions = [
                rect.left_top(),
                rect.right_top(),
                rect.right_bottom(),
                rect.left_bottom(),
            ];
            mesh.vertices
                .extend(
                    positions
                        .into_iter()
                        .zip(indices)
                        .map(|(pos, i)| egui::epaint::Vertex {
                            pos,
                            uv: uv[i],
                            color: Color32::WHITE,
                        }),
                );
            mesh.indices.extend([0, 1, 2, 0, 2, 3]);
            painter.add(egui::Shape::mesh(mesh));
        } else {
            let message = match self.video.status() {
                VideoStatus::Paused => "Paused · Space to play",
                VideoStatus::Playing => "Playing · waiting for picture…",
                _ => "Loading video…",
            };
            centered(painter, canvas, message);
        }
    }

    fn video_status_text(&self) -> String {
        let state = match self.video.status() {
            VideoStatus::Idle | VideoStatus::Loading => "Loading video",
            VideoStatus::Paused => "Paused",
            VideoStatus::Playing => "Playing",
            VideoStatus::Ended => "Ended · Space to replay",
            VideoStatus::Error(_) => "Video error",
        };
        let mut text = format!("{}  ·  {state}", self.status);
        if matches!(
            self.video.status(),
            VideoStatus::Paused | VideoStatus::Playing | VideoStatus::Ended
        ) {
            use std::fmt::Write as _;

            let time = self.video.position() as u64;
            let _ = write!(text, "  ·  {}:{:02}", time / 60, time % 60);
            if let Some(duration) = self.video.duration() {
                let time = duration as u64;
                let _ = write!(text, " / {}:{:02}", time / 60, time % 60);
            }
            let _ = write!(text, "  ·  {}%", self.volume);
        }
        text
    }

    fn paint_canvas(&self, painter: &Painter, canvas: Rect, pages: &[Page]) {
        painter.rect_filled(canvas, 0., BACKGROUND);
        match pages {
            [] => centered(
                painter,
                canvas,
                "No files  ·  o to open a file  ·  O to open a folder",
            ),
            [page] if page.kind == PageKind::Video => self.paint_video(painter, canvas),
            [page] => Self::paint_page(painter, canvas, self.loader.get(page.id)),
            [first, second] => {
                let (left, right) = match self.direction {
                    Direction::Rtl => (second, first),
                    Direction::Ltr => (first, second),
                };
                let left_image = self.loader.get(left.id);
                let right_image = self.loader.get(right.id);
                let (left_rect, right_rect) = spread_rects(canvas, left_image, right_image);
                Self::paint_page(painter, left_rect, left_image);
                Self::paint_page(painter, right_rect, right_image);
            }
            _ => unreachable!("a spread has at most two pages"),
        }
    }

    fn paint_page(painter: &Painter, bounds: Rect, image: CachedImage<'_>) {
        match image {
            Some(Ok(texture)) => {
                let size = texture.resolution_vec2();
                let scale = (bounds.width() / size.x).min(bounds.height() / size.y);
                let rect = Rect::from_center_size(bounds.center(), size * scale);
                painter.image(
                    texture.id(),
                    rect,
                    Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                    Color32::WHITE,
                );
            }
            Some(Err(error)) => {
                let clipped = painter.with_clip_rect(bounds);
                centered(&clipped, bounds, error);
            }
            None => centered(painter, bounds, "Loading…"),
        }
    }

    fn displayed_page(&self) -> Option<&Page> {
        let index = match &self.gallery {
            Some(gallery) if gallery.preview => gallery.current(self.album.pages().len())?,
            Some(_) => return None,
            None => self.album.active(),
        };
        self.album.pages().get(index)
    }

    fn image_action(&mut self, action: ImageAction) {
        if self
            .gallery
            .as_ref()
            .is_some_and(|gallery| !gallery.preview)
        {
            return;
        }
        self.g_pending = false;
        self.notice = Some(match self.displayed_page() {
            Some(page) if page.kind == PageKind::Video && action == ImageAction::CopyImage => {
                "Copy image is not available for videos".into()
            }
            Some(page) => {
                let source = self.album.source(page);
                let jpeg_xl = page
                    .path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jxl"));
                self.desktop.submit(action, source, jpeg_xl)
            }
            None => "No image displayed".into(),
        });
    }

    fn help_sections(&self) -> Vec<HelpSection> {
        let gallery = self.gallery.as_ref();
        let preview = gallery.is_some_and(|gallery| gallery.preview);
        let mut sections = Vec::new();
        if gallery.is_some() {
            let mut navigation = HelpSection::new(
                "Navigation",
                &[
                    ("h / l", "Move focus left / right"),
                    ("j / k", "Move focus down / up"),
                    ("gg / G", "First / last file"),
                    ("Ctrl+D / Ctrl+U", "Move half a screen down / up"),
                    ("Enter", "Open focused file in viewer"),
                    (
                        "p",
                        if preview {
                            "Close preview"
                        } else {
                            "Open preview"
                        },
                    ),
                ],
            );
            if !preview {
                navigation
                    .rows
                    .push(("Mouse wheel".into(), "Scroll thumbnails".into()));
            }
            sections.push(navigation);
            sections.push(HelpSection::new("Display and filter", &[
                ("+ / -", "Increase / decrease thumbnail size"),
                ("n", "Toggle thumbnail file names"),
                ("r", "Toggle image resolutions"),
                ("s", "Cycle album order / name ascending / name descending"),
                ("/", "Filter by file name (live, case-insensitive); Enter keeps, Esc restores previous filter"),
            ]));
            let mut selection = HelpSection::new(
                "Selection",
                &[
                    ("Space", "Toggle focused file and set range anchor"),
                    (
                        "Shift+Space",
                        "Add range from anchor to focus in display order; if anchor is absent or hidden, select focus",
                    ),
                    ("Ctrl+A", "Add all shown files"),
                    (
                        "Ctrl+Shift+A",
                        "Clear all selections (including hidden files) and range anchor",
                    ),
                ],
            );
            selection.note = Some("Selection survives sorting, filtering and opening the viewer.");
            sections.push(selection);
        } else {
            let mut navigation = HelpSection::new(
                "Navigation",
                &[
                    ("h / k", "Previous page or spread"),
                    ("j / l", "Next page or spread"),
                    ("gg / G", "First / last file"),
                    ("Ctrl+O / Ctrl+I", "Older / newer jump"),
                    ("Enter", "Open thumbnail gallery"),
                ],
            );
            navigation.rows.insert(
                3,
                (
                    "Ctrl+F / Ctrl+B".into(),
                    format!("Forward / back {} pages", self.config.full_page_jump).into(),
                ),
            );
            navigation.rows.insert(
                4,
                (
                    "Ctrl+D / Ctrl+U".into(),
                    format!("Forward / back {} pages", self.config.half_page_jump).into(),
                ),
            );
            sections.push(navigation);
            sections.push(HelpSection::new(
                "Open and display",
                &[
                    ("o / O", "Open image, video or archive / open folder"),
                    ("v", "Toggle spread"),
                    ("r", "Reverse reading direction"),
                    ("Tab", "Select the other page in a spread"),
                    ("[ / ]", "Shift spread back / forward one page"),
                    ("s", "Toggle slideshow"),
                    ("Ctrl+S", "Toggle slideshow shuffle"),
                    ("t", "Toggle always on top"),
                    ("f", "Toggle fullscreen"),
                ],
            ));
        }
        if gallery.is_none() {
            sections.push(HelpSection::new(
                "Video playback",
                &[
                    ("Space", "Play / pause, or replay at the end"),
                    ("Left / Right", "Seek back / forward 5 seconds"),
                    ("Shift+Left / Right", "Seek back / forward 30 seconds"),
                    ("Up / Down", "Raise / lower volume"),
                    ("s", "Start slideshow with autoplay / stop and pause"),
                ],
            ));
        }
        if gallery.is_none() || preview {
            let modifier = if cfg!(target_os = "macos") {
                "Cmd"
            } else {
                "Ctrl"
            };
            let mut actions = HelpSection::new("File actions", &[]);
            actions.rows.extend([
                (
                    format!("{modifier}+C").into(),
                    "Copy original-resolution image".into(),
                ),
                (
                    format!("{modifier}+P").into(),
                    "Copy local file path".into(),
                ),
                (
                    format!("{modifier}+E").into(),
                    "Open containing folder".into(),
                ),
            ]);
            actions.note = Some("Archive images support image copy only.");
            sections.push(actions);
        }
        let keys = self
            .config
            .move_keys
            .keys()
            .map(|&key| {
                if gallery.is_some() {
                    if key.is_ascii_uppercase() {
                        format!("Alt+Shift+{key}")
                    } else {
                        format!("Alt+{key}")
                    }
                } else {
                    key.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut moves = HelpSection::new("Move and undo", &[("u", "Undo last move or batch")]);
        if self.album.is_archive() {
            moves.rows.clear();
            moves.note = Some(if self.album.is_epub() {
                "EPUB books are read-only."
            } else {
                "Archives are read-only."
            });
        } else if keys.is_empty() {
            moves.note = Some("No move destinations configured.");
        } else {
            moves.rows.insert(
                0,
                (
                    keys.into(),
                    if gallery.is_some() {
                        "Move selected images, including hidden ones; videos are skipped"
                    } else {
                        "Move the active image"
                    }
                    .into(),
                ),
            );
        }
        sections.push(moves);
        if gallery.is_some() {
            sections.push(HelpSection::new(
                "Return",
                &[(
                    "Esc",
                    "Close preview, clear filter, clear selection, then return to viewer",
                )],
            ));
        } else {
            sections.push(HelpSection::new(
                "Exit",
                &[("Esc", "Exit fullscreen or stop slideshow"), ("q", "Quit")],
            ));
        }
        sections
    }

    fn paint_help(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        let edge = self.help_scroll.edge.take();
        let lines = std::mem::take(&mut self.help_scroll.lines);
        let gallery = self.gallery.as_ref();
        let preview = gallery.is_some_and(|gallery| gallery.preview);
        let margin = 16_f32.min(canvas.width() / 8.).min(canvas.height() / 8.);
        let width = (canvas.width() - 2. * margin).min(680.);
        let bounds = Rect::from_min_size(
            pos2(canvas.center().x - width / 2., canvas.top() + margin),
            vec2(width, (canvas.height() - 2. * margin).max(0.)),
        );
        let padding = margin.min(12.);
        ui.scope_builder(egui::UiBuilder::new().max_rect(bounds), |ui| {
            ui.set_clip_rect(bounds);
            *ui.visuals_mut() = egui::Visuals::dark();
            egui::Frame::new()
                .fill(Color32::from_gray(28))
                .corner_radius(6.)
                .inner_margin(padding)
                .show(ui, |ui| {
                    ui.set_width((width - 2. * padding).max(0.));
                    ui.heading(match (gallery.is_some(), preview) {
                        (_, true) => "Preview shortcuts",
                        (true, false) => "Gallery shortcuts",
                        _ => "Viewer shortcuts",
                    });
                    ui.weak(concat!("Mihari ", env!("CARGO_PKG_VERSION")));
                    ui.label("Scroll: j / k   ·   Top / bottom: g / G");
                    ui.label("Close help: ? / F1 / Esc");
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("shortcut_panel")
                        .auto_shrink([false, false])
                        .animated(false)
                        .scroll_source(egui::scroll_area::ScrollSource {
                            mouse_wheel: !self.help_scroll.ignore_wheel,
                            ..Default::default()
                        })
                        .show(ui, |ui| {
                            for section in self.help_sections() {
                                shortcut_section(ui, &section);
                            }
                            if let Some(edge) = edge {
                                ui.scroll_to_rect(ui.min_rect(), Some(edge));
                            }
                            if lines != 0. {
                                ui.scroll_with_delta(vec2(
                                    0.,
                                    lines * ui.spacing().interact_size.y,
                                ));
                            }
                        });
                });
        });
    }

    fn step_logic(
        &mut self,
        ctx: &Context,
        open_dialog: impl Fn(&mut Self, bool) -> io::Result<()>,
    ) {
        if ctx.input(|input| input.viewport().close_requested()) {
            self.close_video();
            return;
        }
        let size = ctx.content_rect().size();
        self.video
            .set_bounds(vec2(size.x, (size.y - 26.).max(0.)), ctx.pixels_per_point());
        self.sync_video();
        if self.video_id.is_some() {
            self.video.poll();
            if let Some(warning) = self.video.take_warning() {
                self.notice = Some(warning);
            }
        }

        let mut changed = false;
        while let Some(message) = self.desktop.poll() {
            self.notice = Some(message);
        }
        if self.archive_prompt.is_none() && self.move_prompt.is_none() {
            let events = ctx.input(|input| input.events.clone());
            let copy_key = has_copy_key(&events);
            let mut copied = false;
            for event in &events {
                // Let TextEdit process this frame's input before committing or cancelling.
                if self.gallery.as_ref().is_some_and(Gallery::is_searching) {
                    break;
                }
                if self.help && self.help_scroll.handle(event) {
                    continue;
                }
                if let Some(action) = ImageAction::from_event(event) {
                    if !self.help
                        && !(matches!(event, egui::Event::Copy) && copy_key)
                        && !(action == ImageAction::CopyImage && copied)
                    {
                        self.image_action(action);
                        copied |= action == ImageAction::CopyImage;
                    }
                } else if self.gallery.is_some() {
                    if let Some(action) = GalleryAction::from_event(event) {
                        self.gallery_key(action, ctx);
                    }
                } else if let Some(action) =
                    VideoAction::from_event(event, !self.help && self.video_id.is_some())
                {
                    self.video_key(action);
                } else if let Some((action, repeat)) = Action::from_event(event) {
                    let changed_action = self.key(action, repeat, ctx, &open_dialog);
                    if matches!(action, Action::Quit) {
                        return;
                    }
                    changed |= changed_action;
                    self.sync_video();
                }
                if !self.help {
                    self.help_scroll = HelpScroll::default();
                }
                if self.archive_prompt.is_some() || self.move_prompt.is_some() {
                    break;
                }
            }
        }
        if self.gallery.is_some() {
            self.update_preview(ctx);
            return;
        }
        let visible = self.visible();
        self.loader
            .update(ctx, &self.album, visible.clone(), self.config.preload);
        changed |= self.tick(ctx, visible);
        self.sync_video();
        if changed {
            self.refresh_status(ctx);
        }
    }
}

struct HelpSection {
    heading: &'static str,
    rows: Vec<(Cow<'static, str>, Cow<'static, str>)>,
    note: Option<&'static str>,
}

impl HelpSection {
    fn new(heading: &'static str, rows: &[(&'static str, &'static str)]) -> Self {
        Self {
            heading,
            rows: rows
                .iter()
                .map(|&(key, description)| (key.into(), description.into()))
                .collect(),
            note: None,
        }
    }
}

fn shortcut_section(ui: &mut egui::Ui, section: &HelpSection) {
    ui.add_space(10.);
    ui.label(
        egui::RichText::new(section.heading)
            .strong()
            .color(Color32::LIGHT_BLUE),
    );
    ui.add_space(3.);
    let width = ui.available_width();
    let key_width = (width * 0.38).min(200.);
    egui::Grid::new(section.heading)
        .num_columns(2)
        .spacing(vec2(12., 5.))
        .show(ui, |ui| {
            for (key, description) in &section.rows {
                ui.allocate_ui_with_layout(
                    vec2(key_width, 0.),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(key_width);
                        ui.add(
                            egui::Label::new(egui::RichText::new(key.as_ref()).monospace()).wrap(),
                        );
                    },
                );
                let description_width = (width - key_width - 12.).max(1.);
                ui.allocate_ui_with_layout(
                    vec2(description_width, 0.),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(description_width);
                        ui.add(egui::Label::new(description.as_ref()).wrap());
                    },
                );
                ui.end_row();
            }
        });
    if let Some(note) = section.note {
        ui.label(note);
    }
}

impl eframe::App for Viewer {
    fn logic(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        if self.youtube.is_some() {
            return;
        }
        if self.archive_prompt.is_none()
            && self.move_prompt.is_none()
            && !self.gallery.as_ref().is_some_and(Gallery::is_searching)
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::L))
        {
            self.open_youtube(ctx, None);
            return;
        }
        self.step_logic(ctx, |viewer, folder| viewer.open(ctx, frame, folder));
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(youtube) = &mut self.youtube {
            let mut on_top = self.manual_top;
            let close = youtube.show(ui, frame, &mut on_top);
            let has_player = youtube.has_player();
            if on_top != self.manual_top {
                self.manual_top = on_top;
                self.apply_top(ui.ctx());
            }
            if close {
                self.youtube = None;
                self.refresh_status(ui.ctx());
                ui.ctx().request_repaint();
            } else if has_player {
                self.close_video();
            }
            return;
        }
        self.show_archive_prompt(ui.ctx());
        self.show_move_prompt(ui.ctx());
        if self.video_id.is_some() {
            self.video.present(frame);
        }
        let rect = ui.max_rect();
        let bottom = (rect.bottom() - 26.).max(rect.top());
        let canvas = Rect::from_min_max(rect.min, pos2(rect.right(), bottom));
        let footer = Rect::from_min_max(pos2(rect.left(), bottom), rect.max);
        if self.gallery.is_some() {
            self.paint_gallery(ui, canvas, footer);
            return;
        }
        let visible = self.visible();
        if self.help {
            ui.painter_at(canvas).rect_filled(canvas, 0., BACKGROUND);
            self.paint_help(ui, canvas);
        } else {
            self.paint_canvas(
                &ui.painter_at(canvas),
                canvas,
                &self.album.pages()[visible.start..visible.end],
            );
        }
        let painter = ui.painter_at(footer);
        painter.rect_filled(footer, 0., Color32::from_gray(29));
        let font = FontId::proportional(13.);
        let center_y = footer.center().y;
        let status_text = if self.video_id.is_some() {
            let mut text = self.video_status_text();
            if let Some(notice) = &self.notice {
                text.push_str("  ·  ");
                text.push_str(notice);
            }
            text
        } else {
            self.notice.as_ref().unwrap_or(&self.status).clone()
        };
        let status = painter.layout_no_wrap(status_text, font.clone(), TEXT);
        let mut status_clip = footer;
        if self.archive_prompt.is_none() && self.move_prompt.is_none() && !self.help {
            let button = Rect::from_min_max(
                pos2(footer.right() - 107., footer.top() + 3.),
                pos2(footer.right() - 7., footer.bottom() - 3.),
            );
            status_clip.max.x = button.left() - 5.;
            if ui
                .put(button, egui::Button::new("Open URL…"))
                .on_hover_text("Open a YouTube video or playlist (Ctrl+L / ⌘L)")
                .clicked()
            {
                self.open_youtube(ui.ctx(), None);
                ui.ctx().request_repaint();
            }
        }
        if !self.help && visible.len() == 2 {
            let right = match self.direction {
                Direction::Rtl => visible.start,
                Direction::Ltr => visible.start + 1,
            };
            let selection = painter.layout_no_wrap(
                if self.album.active() == right {
                    "Selected: right"
                } else {
                    "Selected: left"
                }
                .to_owned(),
                font,
                TEXT,
            );
            let label = Align2::RIGHT_CENTER
                .anchor_size(pos2(status_clip.right() - 9., center_y), selection.size());
            let status_right = label.left() - 9.;
            if self.notice.is_none() || footer.left() + 9. + status.size().x <= status_right {
                painter.galley(label.min, selection, TEXT);
                status_clip.max.x = status_right;
            }
        }
        let status_position = Align2::LEFT_CENTER
            .anchor_size(pos2(footer.left() + 9., center_y), status.size())
            .min;
        painter
            .with_clip_rect(status_clip)
            .galley(status_position, status, TEXT);
    }
}

type CachedImage<'a> = Option<Result<&'a TextureHandle, &'a str>>;

fn spread_rects(canvas: Rect, left: CachedImage<'_>, right: CachedImage<'_>) -> (Rect, Rect) {
    let (bounds, split) = if let (Some(Ok(left)), Some(Ok(right))) = (left, right) {
        let left_size = left.resolution_vec2();
        let right_size = right.resolution_vec2();
        let left_ratio = left_size.x / left_size.y;
        let ratio = left_ratio + right_size.x / right_size.y;
        let height = canvas.height().min(canvas.width() / ratio);
        let bounds = Rect::from_center_size(canvas.center(), vec2(ratio * height, height));
        (bounds, bounds.left() + left_ratio * height)
    } else {
        (canvas, canvas.center().x)
    };
    (
        Rect::from_min_max(bounds.min, pos2(split, bounds.bottom())),
        Rect::from_min_max(pos2(split, bounds.top()), bounds.max),
    )
}

fn centered(painter: &Painter, rect: Rect, message: &str) {
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        message,
        FontId::proportional(14.),
        TEXT,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_keys_are_scoped_to_viewer_and_seek_has_two_steps() {
        use egui::{Event, Key, Modifiers};
        let event = |key, modifiers, repeat| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        };
        for (key, modifiers, expected) in [
            (Key::Space, Modifiers::NONE, Some(VideoAction::Toggle)),
            (Key::ArrowLeft, Modifiers::NONE, Some(VideoAction::Seek(-5))),
            (Key::ArrowRight, Modifiers::NONE, Some(VideoAction::Seek(5))),
            (
                Key::ArrowLeft,
                Modifiers::SHIFT,
                Some(VideoAction::Seek(-30)),
            ),
            (
                Key::ArrowRight,
                Modifiers::SHIFT,
                Some(VideoAction::Seek(30)),
            ),
            (Key::ArrowUp, Modifiers::NONE, Some(VideoAction::Volume(1))),
            (
                Key::ArrowDown,
                Modifiers::NONE,
                Some(VideoAction::Volume(-1)),
            ),
            (Key::ArrowUp, Modifiers::SHIFT, None),
            (Key::ArrowLeft, Modifiers::CTRL, None),
            (Key::H, Modifiers::NONE, None),
            (Key::S, Modifiers::NONE, None),
        ] {
            let key_press = event(key, modifiers, false);
            assert_eq!(VideoAction::from_event(&key_press, true), expected);
            assert_eq!(VideoAction::from_event(&key_press, false), None);
        }
        let held_space = event(Key::Space, Modifiers::NONE, true);
        assert_eq!(VideoAction::from_event(&held_space, true), None);
        let space = event(Key::Space, Modifiers::NONE, false);
        assert_eq!(
            GalleryAction::from_event(&space),
            Some(GalleryAction::ToggleSelection)
        );
    }

    #[test]
    fn slideshow_presents_a_short_clips_pending_frame_before_advance_or_replay() {
        let mut slide = Slideshow {
            deadline: None,
            on_top: false,
            held: false,
            deck: None,
        };
        let now = Instant::now();
        let delay = Duration::from_secs(3);
        for (single, next) in [(false, SlideStep::Advance), (true, SlideStep::Replay)] {
            let ended = &VideoStatus::Ended;
            assert_eq!(
                slide.step(now, delay, SlideContent::video(ended, || true), single),
                SlideStep::Wait
            );
            assert_eq!(
                slide.step(now, delay, SlideContent::video(ended, || false), single),
                next
            );
        }
    }

    #[test]
    fn slideshow_waits_for_eof_holds_and_delays_errors() {
        let mut slide = Slideshow {
            deadline: None,
            on_top: false,
            held: false,
            deck: None,
        };
        let now = Instant::now();
        let delay = Duration::from_secs(3);
        let late = now + delay * 2;
        assert_eq!(
            slide.step(late, delay, SlideContent::Waiting, false),
            SlideStep::Wait
        );
        assert_eq!(
            slide.step(late, delay, SlideContent::Ended, false),
            SlideStep::Advance
        );
        assert_eq!(
            slide.step(late, delay, SlideContent::Ended, true),
            SlideStep::Replay
        );
        slide.held = true;
        assert_eq!(
            slide.step(late, delay, SlideContent::Ended, false),
            SlideStep::Wait
        );
        assert_eq!(
            slide.step(late, delay, SlideContent::Timed, false),
            SlideStep::Wait
        );
        slide.held = false;
        assert_eq!(
            slide.step(now, delay, SlideContent::Timed, true),
            SlideStep::Wait
        );
        assert_eq!(
            slide.step(now, delay, SlideContent::Timed, false),
            SlideStep::RepaintIn(delay)
        );
        assert_eq!(
            slide.step(
                now + delay - Duration::from_millis(1),
                delay,
                SlideContent::Timed,
                false
            ),
            SlideStep::RepaintIn(Duration::from_millis(1))
        );
        assert_eq!(
            slide.step(now + delay, delay, SlideContent::Timed, false),
            SlideStep::Advance
        );
        assert_eq!(
            slide.step(late, delay, SlideContent::Timed, false),
            SlideStep::RepaintIn(delay)
        );
    }

    #[test]
    fn help_jump_blocks_momentum_until_fresh_scroll() {
        use egui::{Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, TouchPhase};

        for (modifiers, edge) in [
            (Modifiers::NONE, egui::Align::Min),
            (Modifiers::SHIFT, egui::Align::Max),
        ] {
            for source in [
                MouseWheelSource::Trackpad,
                MouseWheelSource::Wheel,
                MouseWheelSource::Unknown,
            ] {
                let mut scroll = HelpScroll::default();
                let wheel = |source| Event::MouseWheel {
                    unit: MouseWheelUnit::Point,
                    delta: vec2(0., if modifiers.shift { 40. } else { -40. }),
                    source,
                    phase: TouchPhase::Move,
                    modifiers: Modifiers::NONE,
                };

                scroll.handle(&wheel(MouseWheelSource::Trackpad));
                scroll.handle(&Event::Key {
                    key: Key::G,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                });

                let momentum = wheel(MouseWheelSource::Momentum);
                scroll.handle(&momentum);
                assert!(scroll.ignore_wheel, "momentum in the jump frame");
                assert_eq!(scroll.edge.take(), Some(edge));
                scroll.handle(&momentum);
                assert!(scroll.ignore_wheel, "momentum in the next frame");

                scroll.handle(&wheel(source));
                assert!(!scroll.ignore_wheel, "{source:?} should resume scrolling");
            }
        }
    }

    #[test]
    fn image_actions_target_selected_page_or_preview() -> anyhow::Result<()> {
        let ctx = Context::default();
        let mut viewer = Viewer::new(ctx.clone(), Album::default(), Config::default())?;
        viewer.image_action(ImageAction::CopyImage);
        assert_eq!(viewer.notice.as_deref(), Some("No image displayed"));
        let folder = tempfile::tempdir()?;
        for name in ["1.png", "2.png", "3.png"] {
            std::fs::write(folder.path().join(name), [])?;
        }
        viewer.album = Album::open(folder.path(), false)?;
        viewer.spread = true;
        viewer.album.select(1);
        assert_eq!(file_name(viewer.displayed_page().unwrap()), "2.png");
        viewer.enter_gallery(&ctx);
        assert!(viewer.displayed_page().is_none());
        viewer.gallery_key(GalleryAction::Preview, &ctx);
        viewer.gallery_key(GalleryAction::Right, &ctx);
        assert_eq!(file_name(viewer.displayed_page().unwrap()), "3.png");
        assert_eq!(viewer.album.active(), 1);
        Ok(())
    }

    #[test]
    fn gallery_return_commits_only_on_enter() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        for name in ["1.png", "2.png", "3.png"] {
            std::fs::write(folder.path().join(name), [])?;
        }
        let ctx = Context::default();
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(folder.path(), false)?,
            Config::default(),
        )?;
        viewer.album.select(1);
        viewer.gallery = Some(Gallery::new(2, 160));
        viewer.gallery_key(GalleryAction::Preview, &ctx);
        assert!(viewer.gallery.as_ref().unwrap().preview);
        viewer.gallery_key(GalleryAction::Help, &ctx);
        assert!(viewer.help);
        viewer.gallery_key(GalleryAction::Down, &ctx);
        assert_eq!(viewer.gallery.as_ref().unwrap().focused, 2);
        viewer.gallery_key(GalleryAction::Back, &ctx);
        assert!(!viewer.help);
        assert!(viewer.gallery.is_some());
        assert!(viewer.gallery.as_ref().unwrap().preview);
        viewer.gallery_key(GalleryAction::Back, &ctx);
        assert!(!viewer.gallery.as_ref().unwrap().preview);
        viewer.gallery_key(GalleryAction::Back, &ctx);
        assert_eq!(viewer.album.active(), 1);
        assert!(viewer.gallery.is_none());
        viewer.gallery = Some(Gallery::new(2, 160));
        viewer.gallery_key(GalleryAction::Open, &ctx);
        assert_eq!(viewer.album.active(), 2);
        assert!(viewer.gallery.is_none());
        Ok(())
    }

    #[test]
    fn gallery_round_trip_restores_identity_and_scroll() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for index in 0..20 {
            std::fs::write(folder.path().join(format!("{index}.png")), [])?;
        }
        let ctx = Context::default();
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(folder.path(), false)?,
            Config::default(),
        )?;
        let layout = Layout::new(456., 448., 224, 20);
        let mut gallery = Gallery::new(12, 224);
        gallery.sync(&layout);
        gallery.scroll_by(layout.pitch, &layout);
        let top = gallery.top;
        gallery.preview = true;
        viewer.gallery = Some(gallery);
        viewer.gallery_key(GalleryAction::Open, &ctx);
        viewer.enter_gallery(&ctx);
        let gallery = viewer.gallery.as_mut().unwrap();
        gallery.sync(&layout);
        assert_eq!((gallery.focused, gallery.top, gallery.size), (12, top, 224));
        assert!(!gallery.preview);
        viewer.gallery_key(GalleryAction::Open, &ctx);
        let sorted = tempfile::tempdir()?;
        viewer.album.move_active(sorted.path())?;
        viewer.album.select(5);
        viewer.enter_gallery(&ctx);
        let gallery = viewer.gallery.as_mut().unwrap();
        let layout = Layout::new(456., 448., 224, 19);
        gallery.sync(&layout);
        assert_eq!(gallery.focused, 5);
        assert!(layout.visible(gallery.top).contains(&5));

        viewer.gallery_key(GalleryAction::Open, &ctx);
        viewer.album.select(0);
        viewer.enter_gallery(&ctx);
        let gallery = viewer.gallery.as_mut().unwrap();
        gallery.sync(&layout);
        assert_eq!((gallery.focused, gallery.top, gallery.size), (0, 0, 224));
        assert!(!gallery.preview);
        Ok(())
    }

    #[test]
    fn gallery_preview_keyboard_navigation_and_dismissal() -> anyhow::Result<()> {
        use egui::Key;

        let folder = tempfile::tempdir()?;
        let image = image::RgbImage::new(13, 7);
        for index in 0..4 {
            image.save(folder.path().join(format!("{index}.png")))?;
        }
        let ctx = Context::default();
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(folder.path(), false)?,
            Config::default(),
        )?;
        viewer.thumbnail_size = 160;
        viewer.enter_gallery(&ctx);
        let tap = |viewer: &mut Viewer, key| {
            let input = egui::RawInput {
                // Two columns so both horizontal and vertical navigation can move.
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(400., 300.),
                )),
                events: [true, false]
                    .into_iter()
                    .map(|pressed| egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    })
                    .collect(),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                viewer.step_logic(ui.ctx(), |_, _| panic!("unexpected file dialog"));
            })
            .textures_delta
            .clear();
        };

        tap(&mut viewer, Key::P);
        assert!(viewer.gallery.as_ref().unwrap().preview);
        for (key, expected) in [(Key::L, 1), (Key::J, 3), (Key::H, 2), (Key::K, 0)] {
            tap(&mut viewer, key);
            let gallery = viewer.gallery.as_ref().unwrap();
            assert!(gallery.preview);
            assert_eq!(gallery.current(4), Some(expected), "{key:?}");
            assert_eq!(viewer.album.active(), 0);
        }

        tap(&mut viewer, Key::Escape);
        assert!(!viewer.gallery.as_ref().unwrap().preview);
        tap(&mut viewer, Key::P);
        tap(&mut viewer, Key::J);
        tap(&mut viewer, Key::Enter);
        assert!(viewer.gallery.is_none());
        assert_eq!(viewer.album.active(), 2);

        viewer.enter_gallery(&ctx);
        assert_eq!(viewer.gallery.as_ref().unwrap().current(4), Some(2));
        tap(&mut viewer, Key::Escape);
        assert!(viewer.gallery.is_none());
        Ok(())
    }

    #[test]
    fn gallery_preview_rapid_navigation_loads_final_selection() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for (index, width) in [13, 23, 33].into_iter().enumerate() {
            image::RgbImage::new(width, 7).save(folder.path().join(format!("{index}.png")))?;
        }
        let ctx = Context::default();
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(folder.path(), false)?,
            Config::default(),
        )?;
        viewer.enter_gallery(&ctx);
        viewer.gallery_key(GalleryAction::Preview, &ctx);
        viewer.update_preview(&ctx);
        for action in [
            GalleryAction::Right,
            GalleryAction::Left,
            GalleryAction::Right,
            GalleryAction::Right,
        ] {
            viewer.gallery_key(action, &ctx);
            viewer.update_preview(&ctx);
        }
        let pages = viewer.album.pages();
        let ids = [pages[0].id, pages[1].id, pages[2].id];
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            viewer.update_preview(&ctx);
            assert!(viewer.loader.get(ids[0]).is_none());
            assert!(viewer.loader.get(ids[1]).is_none());
            if let Some(result) = viewer.loader.get(ids[2]) {
                assert_eq!(result.unwrap().resolution(), [33, 7]);
                break;
            }
            assert!(Instant::now() < deadline, "preview did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        viewer.gallery_key(GalleryAction::Open, &ctx);
        assert_eq!(viewer.album.active(), 2);
        assert!(viewer.loader.get(ids[2]).unwrap().is_ok());
        Ok(())
    }

    #[test]
    fn open_selects_the_page_shown_under_sort_and_filter() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for name in ["1.png", "2.png", "3.png", "x10.png"] {
            std::fs::write(folder.path().join(name), [])?;
        }
        let ctx = Context::default();
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(folder.path(), false)?,
            Config::default(),
        )?;
        viewer.enter_gallery(&ctx);
        viewer.gallery_key(GalleryAction::CycleSort, &ctx);
        viewer.gallery_key(GalleryAction::CycleSort, &ctx);
        // Name descending: x10, 3, 2, 1. The selection stays on 1.png.
        assert_eq!(viewer.gallery.as_ref().unwrap().focused, 3);
        viewer.gallery_key(GalleryAction::Left, &ctx);
        viewer.gallery_key(GalleryAction::Open, &ctx);
        assert_eq!(viewer.album.active(), 1);
        viewer.enter_gallery(&ctx);
        assert_eq!(viewer.gallery.as_ref().unwrap().focused, 2);

        viewer.gallery_key(GalleryAction::Search, &ctx);
        viewer.gallery.as_mut().unwrap().view.query = "nothing".to_owned();
        viewer
            .gallery
            .as_mut()
            .unwrap()
            .refresh(viewer.album.pages());
        viewer.search_key(SearchKey::Commit);
        viewer.gallery_key(GalleryAction::Open, &ctx);
        assert!(viewer.gallery.is_some());
        assert_eq!(viewer.album.active(), 1);
        viewer.gallery_key(GalleryAction::Back, &ctx);
        let gallery = viewer.gallery.as_ref().unwrap();
        assert!(gallery.view.query.is_empty());
        assert_eq!(gallery.current(4), Some(1));
        Ok(())
    }

    #[test]
    fn video_move_shortcuts_never_move_a_video() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let sorted = tempfile::tempdir()?;
        let video = folder.path().join("1.mp4");
        std::fs::write(&video, b"video")?;
        let ctx = Context::default();
        let mut config = Config::default();
        config.move_keys.insert('1', sorted.path().to_owned());
        let mut viewer = Viewer::new(ctx.clone(), Album::open(folder.path(), false)?, config)?;
        viewer.key(Action::Move('1'), false, &ctx, |_, _| unreachable!());
        assert_eq!(viewer.notice.as_deref(), Some("Videos cannot be moved"));

        viewer.enter_gallery(&ctx);
        viewer.gallery_key(GalleryAction::SelectAll, &ctx);
        viewer.gallery_key(GalleryAction::Move('1'), &ctx);
        assert!(viewer.move_prompt.is_none());
        assert!(
            viewer
                .notice
                .as_deref()
                .unwrap()
                .contains("Skipped 1 video")
        );
        viewer.gallery_key(GalleryAction::Undo, &ctx);
        assert_eq!(std::fs::read(&video)?, b"video");
        assert!(!sorted.path().join("1.mp4").exists());
        Ok(())
    }

    #[test]
    fn gallery_mixed_batch_skips_videos_and_undo_restores_only_images() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let sorted = tempfile::tempdir()?;
        let video = folder.path().join("1.mp4");
        std::fs::write(&video, b"video")?;
        for name in ["2.png", "3.png"] {
            std::fs::write(folder.path().join(name), name.as_bytes())?;
        }
        let ctx = Context::default();
        let mut config = Config::default();
        config.move_keys.insert('1', sorted.path().to_owned());
        let mut viewer = Viewer::new(ctx.clone(), Album::open(folder.path(), false)?, config)?;
        let video_id = viewer.album.pages()[0].id;
        viewer.enter_gallery(&ctx);
        viewer.gallery_key(GalleryAction::SelectAll, &ctx);
        viewer.gallery_key(GalleryAction::Move('1'), &ctx);
        let prompt = viewer.move_prompt.take().unwrap();
        viewer.move_selection(prompt, &ctx);

        assert_eq!(
            viewer.gallery.as_ref().unwrap().selected_ids(),
            &HashSet::from([video_id])
        );
        assert!(
            viewer
                .notice
                .as_deref()
                .unwrap()
                .contains("Skipped 1 video")
        );
        assert_eq!(std::fs::read(&video)?, b"video");
        assert!(!sorted.path().join("1.mp4").exists());
        for name in ["2.png", "3.png"] {
            assert!(!folder.path().join(name).exists());
            assert_eq!(std::fs::read(sorted.path().join(name))?, name.as_bytes());
        }
        viewer.gallery_key(GalleryAction::Undo, &ctx);
        for name in ["2.png", "3.png"] {
            assert_eq!(std::fs::read(folder.path().join(name))?, name.as_bytes());
            assert!(!sorted.path().join(name).exists());
        }
        assert_eq!(std::fs::read(&video)?, b"video");
        Ok(())
    }

    #[test]
    fn gallery_selection_round_trip_and_batch_confirmation() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let sorted = tempfile::tempdir()?;
        for name in ["1.png", "2.png", "3.png", "4.png", "5.png"] {
            std::fs::write(folder.path().join(name), [])?;
        }
        let ctx = Context::default();
        let mut config = Config::default();
        config.move_keys.insert('1', sorted.path().to_owned());
        let mut viewer = Viewer::new(ctx.clone(), Album::open(folder.path(), false)?, config)?;
        viewer.enter_gallery(&ctx);
        viewer.gallery_key(GalleryAction::Move('1'), &ctx);
        assert!(viewer.move_prompt.is_none());
        assert!(viewer.notice.as_deref().unwrap().contains("Space"));
        viewer.gallery_key(GalleryAction::ToggleSelection, &ctx);
        viewer.gallery_key(GalleryAction::Open, &ctx);
        viewer.album.select(2);
        viewer.enter_gallery(&ctx);
        let gallery = viewer.gallery.as_ref().unwrap();
        assert_eq!(gallery.current(5), Some(2));
        assert!(gallery.selected_ids().contains(&viewer.album.pages()[0].id));
        viewer.gallery_key(GalleryAction::ToggleSelection, &ctx);
        viewer.gallery_key(GalleryAction::Move('1'), &ctx);
        assert!(viewer.move_prompt.is_some());
        assert_eq!(viewer.album.pages().len(), 5);
        // These headless input tests have no renderer to consume texture deltas.
        ctx.run_ui(egui::RawInput::default(), |ui| {
            viewer.show_move_prompt(ui.ctx());
        })
        .textures_delta
        .clear();
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        ctx.run_ui(input, |ui| viewer.show_move_prompt(ui.ctx()))
            .textures_delta
            .clear();
        assert!(viewer.move_prompt.is_none());
        assert_eq!(viewer.album.pages().len(), 5);
        assert_eq!(viewer.gallery.as_ref().unwrap().selected_ids().len(), 2);
        viewer.gallery_key(GalleryAction::Move('2'), &ctx);
        assert!(viewer.notice.as_deref().unwrap().contains("Alt+2"));
        viewer.gallery_key(GalleryAction::Move('1'), &ctx);
        let prompt = viewer.move_prompt.take().unwrap();
        viewer.gallery.as_mut().unwrap().clear_selection();
        viewer.move_selection(prompt, &ctx);
        assert_eq!(viewer.album.pages().len(), 3);
        assert_eq!(viewer.gallery.as_ref().unwrap().current(3), Some(1));
        assert!(viewer.gallery.as_ref().unwrap().selected_ids().is_empty());
        assert!(sorted.path().join("1.png").exists());
        assert!(sorted.path().join("3.png").exists());
        viewer.gallery_key(GalleryAction::Undo, &ctx);
        assert_eq!(viewer.album.pages().len(), 5);
        for name in ["1.png", "2.png", "3.png", "4.png", "5.png"] {
            assert!(folder.path().join(name).exists());
        }
        Ok(())
    }

    #[test]
    fn gallery_archive_move_checks_selection_before_read_only() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("book.cbz");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path)?);
        zip.start_file("page.png", zip::write::SimpleFileOptions::default())?;
        drop(zip.finish()?);

        let ctx = Context::default();
        let mut viewer = Viewer::new(ctx.clone(), Album::open(&path, false)?, Config::default())?;
        viewer.enter_gallery(&ctx);
        viewer.gallery_key(GalleryAction::Move('1'), &ctx);
        assert_eq!(
            viewer.notice.as_deref(),
            Some("No files selected  ·  Space to select")
        );
        viewer.gallery_key(GalleryAction::ToggleSelection, &ctx);
        viewer.gallery_key(GalleryAction::Move('1'), &ctx);
        assert_eq!(viewer.notice.as_deref(), Some("ZIP archives are read-only"));
        Ok(())
    }

    #[test]
    fn search_keeps_text_in_the_shortcut_and_confirmation_frame() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for name in ["alpha.png", "beta.png"] {
            std::fs::write(folder.path().join(name), [])?;
        }
        let ctx = Context::default();
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(folder.path(), false)?,
            Config::default(),
        )?;
        viewer.enter_gallery(&ctx);
        let input = egui::RawInput {
            events: vec![
                egui::Event::Text("/".into()),
                egui::Event::Text("beta".into()),
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            viewer.gallery_key(GalleryAction::Search, ui.ctx());
            let rect = ui.max_rect();
            let bottom = rect.bottom() - 26.;
            viewer.paint_gallery(
                ui,
                Rect::from_min_max(rect.min, pos2(rect.right(), bottom)),
                Rect::from_min_max(pos2(rect.left(), bottom), rect.max),
            );
        })
        .textures_delta
        .clear();
        let gallery = viewer.gallery.as_ref().unwrap();
        assert!(!gallery.is_searching());
        assert_eq!(gallery.view.query, "beta");
        assert_eq!(gallery.current(2), Some(1));
        Ok(())
    }

    #[test]
    fn archive_boundary_prompts_cover_previous_and_next_paths() -> anyhow::Result<()> {
        use std::{fs::File, io::Write as _};
        use zip::{ZipWriter, write::SimpleFileOptions};

        let dir = tempfile::tempdir()?;
        let write_archive = |name: &str, pages: &[&str]| -> anyhow::Result<PathBuf> {
            let path = dir.path().join(name);
            let mut zip = ZipWriter::new(File::create(&path)?);
            for page in pages {
                zip.start_file(*page, SimpleFileOptions::default())?;
                zip.write_all(b"P6\n1 1\n255\n\x11\x22\x33")?;
            }
            drop(zip.finish()?);
            Ok(path.canonicalize()?)
        };

        let vol1 = write_archive("vol1.zip", &["v1_1.ppm", "v1_2.ppm"])?;
        let vol2 = write_archive(
            "vol2.cbz",
            &["v2_1.ppm", "v2_2.ppm", "v2_3.ppm", "v2_4.ppm"],
        )?;
        let vol10 = write_archive("vol10.zip", &["v10_1.ppm", "v10_2.ppm"])?;

        let key_down = |key: egui::Key, repeat: bool| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: egui::Modifiers::NONE,
        };
        let key_up = |key: egui::Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let tap = |key: egui::Key| vec![key_down(key, false), key_up(key)];
        let step = |ctx: &Context, viewer: &mut Viewer, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                viewer.step_logic(ui.ctx(), |_, _| panic!("unexpected file dialog"));
                viewer.show_archive_prompt(ui.ctx());
            })
            .textures_delta
            .clear();
        };
        let current_archive = |viewer: &Viewer| match viewer.album.source(&viewer.album.pages()[0])
        {
            crate::album::PageSource::Archive { archive, .. } => archive.path().to_path_buf(),
            crate::album::PageSource::File(_) => panic!("expected an archive album"),
        };

        let ctx = Context::default();
        let config = Config {
            spread: true,
            cover: false,
            ..Config::default()
        };
        let mut viewer = Viewer::new(ctx.clone(), Album::open(&vol2, false)?, config)?;
        assert_eq!(current_archive(&viewer), vol2);

        // Move to second spread, then hold k back to the first spread: reaching start and
        // continuing to hold the key (repeat) must not open the prompt.
        step(&ctx, &mut viewer, tap(egui::Key::L));
        assert_eq!(viewer.visible(), 2..4);
        step(&ctx, &mut viewer, vec![key_down(egui::Key::K, false)]);
        assert_eq!(viewer.visible(), 0..2);
        assert_eq!(viewer.album.active(), 0);
        assert!(viewer.archive_prompt.is_none());
        step(&ctx, &mut viewer, vec![key_down(egui::Key::K, true)]);
        assert!(viewer.archive_prompt.is_none());
        step(&ctx, &mut viewer, vec![key_up(egui::Key::K)]);

        // Select the second page of the first spread and press h again: prompt opens without
        // changing the selected page, and Escape cancels while preserving both file and page.
        step(&ctx, &mut viewer, tap(egui::Key::Tab));
        assert_eq!(viewer.album.active(), 1);
        step(
            &ctx,
            &mut viewer,
            vec![
                key_down(egui::Key::H, false),
                key_up(egui::Key::H),
                key_down(egui::Key::Enter, false),
            ],
        );
        let prompt = viewer.archive_prompt.as_ref().expect("previous prompt");
        assert_eq!(prompt.direction, ArchiveDirection::Previous);
        assert_eq!(prompt.path, vol1);
        assert_eq!(viewer.album.active(), 1);

        // Repeated Enter or viewer navigation keys while modal is open must not confirm or move.
        step(
            &ctx,
            &mut viewer,
            vec![
                key_down(egui::Key::L, false),
                key_up(egui::Key::L),
                key_down(egui::Key::Enter, true),
            ],
        );
        assert!(viewer.archive_prompt.is_some());
        assert_eq!(current_archive(&viewer), vol2);
        assert_eq!(viewer.album.active(), 1);
        step(&ctx, &mut viewer, vec![key_up(egui::Key::Enter)]);

        // Cancel preserves current archive and selected second page of the first spread.
        step(&ctx, &mut viewer, tap(egui::Key::Escape));
        assert!(viewer.archive_prompt.is_none());
        assert_eq!(current_archive(&viewer), vol2);
        assert_eq!(viewer.album.active(), 1);

        // Open previous prompt again with k (and Enter in the same frame must be ignored).
        viewer.slideshow = Some(Slideshow {
            deadline: Some(Instant::now() - Duration::from_secs(1)),
            on_top: false,
            held: false,
            deck: None,
        });
        step(
            &ctx,
            &mut viewer,
            vec![
                key_down(egui::Key::K, false),
                key_up(egui::Key::K),
                key_down(egui::Key::Enter, false),
                key_up(egui::Key::Enter),
            ],
        );
        assert!(viewer.archive_prompt.is_some());
        assert_eq!(current_archive(&viewer), vol2);
        assert!(!viewer.tick(&ctx, viewer.visible()));
        assert_eq!(viewer.album.active(), 1);

        // Confirm on the next frame opens vol1 at its first page and stops slideshow.
        step(&ctx, &mut viewer, tap(egui::Key::Enter));
        assert!(viewer.archive_prompt.is_none());
        assert!(viewer.slideshow.is_none());
        assert_eq!(current_archive(&viewer), vol1);
        assert_eq!(viewer.album.active(), 0);

        // No previous archive on vol1: pressing h/k at start shows no prompt and keeps page.
        step(&ctx, &mut viewer, tap(egui::Key::Tab));
        assert_eq!(viewer.album.active(), 1);
        step(&ctx, &mut viewer, tap(egui::Key::H));
        assert!(viewer.archive_prompt.is_none());
        assert_eq!(current_archive(&viewer), vol1);
        assert_eq!(viewer.album.active(), 1);

        // Single-page mode: reaching page 0 from page 1 must not prompt, next press prompts.
        viewer.spread = false;
        viewer.open_path(&vol10)?;
        viewer.album.select(1);
        step(&ctx, &mut viewer, tap(egui::Key::H));
        assert_eq!(viewer.album.active(), 0);
        assert!(viewer.archive_prompt.is_none());
        step(&ctx, &mut viewer, tap(egui::Key::H));
        let prompt = viewer.archive_prompt.as_ref().expect("previous from vol10");
        assert_eq!(prompt.direction, ArchiveDirection::Previous);
        assert_eq!(prompt.path, vol2);
        step(&ctx, &mut viewer, tap(egui::Key::Enter));
        assert_eq!(current_archive(&viewer), vol2);
        assert_eq!(viewer.album.active(), 0);

        // End-of-archive regression: reaching last page does not prompt; repeat does not prompt;
        // non-repeat prompts next; cancel stays; confirm opens vol10 at page 0; none after vol10.
        viewer.album.select(2);
        step(&ctx, &mut viewer, vec![key_down(egui::Key::J, false)]);
        assert_eq!(viewer.album.active(), 3);
        assert!(viewer.archive_prompt.is_none());
        step(&ctx, &mut viewer, vec![key_down(egui::Key::J, true)]);
        assert!(viewer.archive_prompt.is_none());
        step(&ctx, &mut viewer, vec![key_up(egui::Key::J)]);
        step(&ctx, &mut viewer, tap(egui::Key::J));
        let prompt = viewer.archive_prompt.as_ref().expect("next prompt");
        assert_eq!(prompt.direction, ArchiveDirection::Next);
        assert_eq!(prompt.path, vol10);
        step(&ctx, &mut viewer, tap(egui::Key::Escape));
        assert!(viewer.archive_prompt.is_none());
        assert_eq!(current_archive(&viewer), vol2);
        assert_eq!(viewer.album.active(), 3);
        step(&ctx, &mut viewer, tap(egui::Key::L));
        assert!(viewer.archive_prompt.is_some());
        step(&ctx, &mut viewer, tap(egui::Key::Enter));
        assert!(viewer.archive_prompt.is_none());
        assert_eq!(current_archive(&viewer), vol10);
        assert_eq!(viewer.album.active(), 0);
        step(&ctx, &mut viewer, tap(egui::Key::J));
        assert_eq!(viewer.album.active(), 1);
        assert!(viewer.archive_prompt.is_none());
        step(&ctx, &mut viewer, tap(egui::Key::J));
        assert!(viewer.archive_prompt.is_none());
        assert_eq!(current_archive(&viewer), vol10);
        assert_eq!(viewer.album.active(), 1);

        Ok(())
    }

    #[test]
    fn shuffle_deck_cycles_without_repeats_or_boundary_duplicates() {
        let unit = |id| DisplayUnit {
            lead_index: id,
            lead_id: id,
            tail_id: id,
        };
        let mut empty = ShuffleDeck::with_rng(fastrand::Rng::with_seed(1), &[], None);
        assert_eq!(empty.next(), None);

        let single = [unit(0)];
        let mut one = ShuffleDeck::with_rng(fastrand::Rng::with_seed(1), &single, Some(unit(0)));
        assert_eq!(one.next(), None);

        for count in [2usize, 3, 5] {
            let units: Vec<_> = (0..count).map(unit).collect();
            for seed in 0..32u64 {
                let start = units[seed as usize % count];
                let mut deck =
                    ShuffleDeck::with_rng(fastrand::Rng::with_seed(seed), &units, Some(start));
                let mut current = start;
                let mut seen = vec![current];
                for _ in 1..count {
                    let next = deck.next().unwrap();
                    assert_ne!(next, current);
                    seen.push(next);
                    current = next;
                }
                assert_eq!(seen.len(), count);
                assert_eq!(seen.iter().copied().collect::<HashSet<_>>().len(), count);

                for _cycle in 0..4 {
                    let prev_end = current;
                    let mut cycle_seen = Vec::with_capacity(count);
                    for step in 0..count {
                        let next = deck.next().unwrap();
                        if step == 0 {
                            assert_ne!(
                                next, prev_end,
                                "boundary repeat for count={count}, seed={seed}"
                            );
                        }
                        cycle_seen.push(next);
                        current = next;
                    }
                    assert_eq!(
                        cycle_seen.iter().copied().collect::<HashSet<_>>().len(),
                        count
                    );
                }
            }
        }
    }

    #[test]
    fn shuffled_slideshow_rotates_mixed_media_preserves_spreads_covers_and_jump_history()
    -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for name in [
            "1.png", "2.png", "3.png", "4.mp4", "5.png", "6.png", "7.webm",
        ] {
            std::fs::write(folder.path().join(name), [])?;
        }
        let ctx = Context::default();
        for (cover, expected_units) in [
            (true, vec![0..1, 1..3, 3..4, 4..6, 6..7]),
            (false, vec![0..2, 2..3, 3..4, 4..6, 6..7]),
        ] {
            let config = Config {
                spread: true,
                cover,
                slideshow_shuffle: true,
                ..Config::default()
            };
            let mut viewer = Viewer::new(ctx.clone(), Album::open(folder.path(), false)?, config)?;
            assert!(viewer.key(Action::Slideshow, false, &ctx, |_, _| unreachable!()));
            let units = viewer.display_units();
            let current = viewer.current_display_unit();
            viewer.slideshow.as_mut().unwrap().deck = Some(ShuffleDeck::with_rng(
                fastrand::Rng::with_seed(42),
                &units,
                current,
            ));

            let mut visited = vec![viewer.visible()];
            for _ in 1..expected_units.len() {
                assert!(viewer.advance_slideshow());
                visited.push(viewer.visible());
            }
            for range in &visited {
                assert!(
                    expected_units.contains(range),
                    "unexpected range {range:?} for cover={cover}"
                );
            }
            assert_eq!(
                visited.iter().cloned().collect::<HashSet<_>>(),
                expected_units.iter().cloned().collect::<HashSet<_>>()
            );

            // Cycle boundary must not immediately repeat the last unit, and cycle 2 covers all units.
            let prev_end = visited.last().unwrap().clone();
            let mut cycle2 = Vec::new();
            for step in 0..expected_units.len() {
                assert!(viewer.advance_slideshow());
                let visible = viewer.visible();
                if step == 0 {
                    assert_ne!(visible, prev_end);
                }
                cycle2.push(visible);
            }
            assert_eq!(
                cycle2.iter().cloned().collect::<HashSet<_>>(),
                expected_units.iter().cloned().collect::<HashSet<_>>()
            );

            // Slideshow advances must not record jump history.
            assert!(!viewer.album.traverse_jumps(false, true, cover));
            assert!(!viewer.album.traverse_jumps(true, true, cover));
        }
        Ok(())
    }

    #[test]
    fn shuffled_slideshow_manual_navigation_tab_and_layout_changes() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for name in ["1.png", "2.png", "3.png", "4.png", "5.png", "6.png"] {
            std::fs::write(folder.path().join(name), [])?;
        }
        let ctx = Context::default();
        let config = Config {
            spread: true,
            cover: false,
            ..Config::default()
        };
        let mut viewer = Viewer::new(ctx.clone(), Album::open(folder.path(), false)?, config)?;

        // Default is sequential; help advertises Ctrl+S.
        assert!(!viewer.slideshow_shuffle);
        assert!(!viewer.status.contains("Shuffle"));
        assert!(viewer.help_sections().iter().any(|section| {
            section
                .rows
                .iter()
                .any(|(key, desc)| key == "Ctrl+S" && desc.contains("shuffle"))
        }));

        // Toggle shuffle on while stopped updates status.
        assert!(viewer.key(Action::SlideshowShuffle, false, &ctx, |_, _| unreachable!()));
        viewer.refresh_status(&ctx);
        assert!(viewer.slideshow_shuffle);
        assert!(viewer.status.contains("Shuffle"));

        // Start slideshow on spread 0..2; footer shows Slideshow (shuffle).
        assert!(viewer.key(Action::Slideshow, false, &ctx, |_, _| unreachable!()));
        viewer.refresh_status(&ctx);
        assert!(viewer.status.contains("Slideshow (shuffle)"));

        // Tab inside the same spread does not consume another unit or shrink remaining.
        let remaining_before_tab = viewer
            .slideshow
            .as_ref()
            .unwrap()
            .deck
            .as_ref()
            .unwrap()
            .remaining
            .len();
        assert_eq!(remaining_before_tab, 2);
        assert!(viewer.key(Action::SelectOther, false, &ctx, |_, _| unreachable!()));
        assert_eq!(viewer.album.active(), 1);
        assert_eq!(viewer.visible(), 0..2);
        assert_eq!(
            viewer
                .slideshow
                .as_ref()
                .unwrap()
                .deck
                .as_ref()
                .unwrap()
                .remaining
                .len(),
            2
        );

        // Manual Next follows album order (0..2 -> 2..4) and consumes 2..4 from the deck.
        assert!(viewer.key(Action::Next, false, &ctx, |_, _| unreachable!()));
        assert_eq!(viewer.visible(), 2..4);
        let remaining_after_manual = &viewer
            .slideshow
            .as_ref()
            .unwrap()
            .deck
            .as_ref()
            .unwrap()
            .remaining;
        assert_eq!(remaining_after_manual.len(), 1);
        assert!(viewer.advance_slideshow());
        assert_eq!(viewer.visible(), 4..6);

        // Shifting spread rebuilds the deck from the current visible unit with new pairings.
        assert!(!viewer.key(Action::FirstPrefix, false, &ctx, |_, _| unreachable!()));
        assert!(viewer.key(Action::FirstPrefix, false, &ctx, |_, _| unreachable!()));
        assert_eq!(viewer.visible(), 0..2);
        assert!(viewer.key(
            Action::ShiftSpreadForward,
            false,
            &ctx,
            |_, _| unreachable!()
        ));
        // Shifted spreads: [0..1, 1..3, 3..5, 5..6], currently on 1..3.
        assert_eq!(viewer.visible(), 1..3);
        let mut shifted_seen = vec![viewer.visible()];
        for _ in 0..3 {
            assert!(viewer.advance_slideshow());
            shifted_seen.push(viewer.visible());
        }
        assert_eq!(
            shifted_seen.into_iter().collect::<HashSet<_>>(),
            HashSet::from([0..1, 1..3, 3..5, 5..6])
        );

        // Toggling spread to single-page mode rebuilds deck with all 6 individual pages.
        assert!(viewer.key(Action::Spread, false, &ctx, |_, _| unreachable!()));
        assert!(!viewer.spread);
        let mut single_seen = vec![viewer.visible()];
        for _ in 0..5 {
            assert!(viewer.advance_slideshow());
            single_seen.push(viewer.visible());
        }
        assert_eq!(
            single_seen.into_iter().collect::<HashSet<_>>(),
            HashSet::from([0..1, 1..2, 2..3, 3..4, 4..5, 5..6])
        );

        // Toggling Ctrl+S off while running switches back to sequential without stopping slideshow.
        assert!(viewer.key(Action::SlideshowShuffle, false, &ctx, |_, _| unreachable!()));
        viewer.refresh_status(&ctx);
        assert!(viewer.slideshow.is_some());
        assert!(!viewer.slideshow_shuffle);
        assert!(viewer.slideshow.as_ref().unwrap().deck.is_none());
        assert!(viewer.status.contains("Slideshow"));
        assert!(!viewer.status.contains("shuffle"));
        let start = viewer.album.active();
        assert!(viewer.advance_slideshow());
        assert_eq!(viewer.album.active(), (start + 1) % 6);

        // Stopping slideshow discards deck; toggling shuffle back on stays sticky across restarts.
        assert!(viewer.key(Action::SlideshowShuffle, false, &ctx, |_, _| unreachable!()));
        assert!(viewer.slideshow.as_ref().unwrap().deck.is_some());
        assert!(viewer.key(Action::Slideshow, false, &ctx, |_, _| unreachable!()));
        assert!(viewer.slideshow.is_none());
        assert!(viewer.slideshow_shuffle);
        Ok(())
    }

    #[test]
    fn shuffled_slideshow_toggle_preserves_current_spread_and_deadline() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        for name in ["1.png", "2.png", "3.png", "4.png", "5.png"] {
            std::fs::write(folder.path().join(name), [])?;
        }
        let ctx = Context::default();
        let config = Config {
            spread: true,
            cover: true,
            ..Config::default()
        };
        let mut viewer = Viewer::new(ctx.clone(), Album::open(folder.path(), false)?, config)?;
        let press = |viewer: &mut Viewer, action| {
            assert!(viewer.key(action, false, &ctx, |_, _| unreachable!()));
        };
        press(&mut viewer, Action::Next);
        press(&mut viewer, Action::SelectOther);
        assert_eq!(viewer.album.active(), 2);
        assert_eq!(viewer.visible(), 1..3);
        press(&mut viewer, Action::Slideshow);

        let now = Instant::now();
        let interval = Duration::from_secs(5);
        let elapsed = Duration::from_secs(2);
        assert_eq!(
            viewer
                .slideshow
                .as_mut()
                .unwrap()
                .step(now, interval, SlideContent::Timed, false),
            SlideStep::RepaintIn(interval)
        );
        for _ in 0..3 {
            press(&mut viewer, Action::SlideshowShuffle);
            assert_eq!(viewer.album.active(), 2);
            assert_eq!(
                viewer.slideshow.as_mut().unwrap().step(
                    now + elapsed,
                    interval,
                    SlideContent::Timed,
                    false
                ),
                SlideStep::RepaintIn(interval - elapsed)
            );
        }
        assert_eq!(
            viewer.slideshow.as_mut().unwrap().step(
                now + interval,
                interval,
                SlideContent::Timed,
                false
            ),
            SlideStep::Advance
        );

        let mut remaining = HashSet::new();
        for _ in 0..2 {
            assert!(viewer.advance_slideshow());
            remaining.insert(viewer.visible());
        }
        assert_eq!(remaining, HashSet::from([0..1, 3..5]));
        Ok(())
    }

    #[test]
    fn shuffled_slideshow_handles_empty_and_single_display_unit_albums() -> anyhow::Result<()> {
        let ctx = Context::default();

        // Empty album: Ctrl+S toggles preference, s does not start slideshow.
        let mut empty = Viewer::new(ctx.clone(), Album::default(), Config::default())?;
        assert!(empty.key(Action::SlideshowShuffle, false, &ctx, |_, _| unreachable!()));
        assert!(empty.slideshow_shuffle);
        assert!(!empty.key(Action::Slideshow, false, &ctx, |_, _| unreachable!()));
        assert!(empty.slideshow.is_none());

        // Single image album: slideshow waits without advancing.
        let single_img = tempfile::tempdir()?;
        std::fs::write(single_img.path().join("only.png"), [])?;
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(single_img.path(), false)?,
            Config {
                slideshow_shuffle: true,
                ..Config::default()
            },
        )?;
        assert!(viewer.key(Action::Slideshow, false, &ctx, |_, _| unreachable!()));
        assert!(!viewer.advance_slideshow());
        assert_eq!(viewer.visible(), 0..1);

        // Single 2-page spread (spread=true, cover=false): single unit waits; toggling spread splits into 2.
        let two_img = tempfile::tempdir()?;
        std::fs::write(two_img.path().join("1.png"), [])?;
        std::fs::write(two_img.path().join("2.png"), [])?;
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(two_img.path(), false)?,
            Config {
                spread: true,
                cover: false,
                slideshow_shuffle: true,
                ..Config::default()
            },
        )?;
        assert!(viewer.key(Action::Slideshow, false, &ctx, |_, _| unreachable!()));
        assert_eq!(viewer.visible(), 0..2);
        assert!(!viewer.advance_slideshow());
        assert!(viewer.key(Action::Spread, false, &ctx, |_, _| unreachable!()));
        assert_eq!(viewer.visible(), 0..1);
        assert!(viewer.advance_slideshow());
        assert_eq!(viewer.visible(), 1..2);

        // Single video album: shuffle keeps single-video replay and error-hold semantics.
        let single_vid = tempfile::tempdir()?;
        std::fs::write(single_vid.path().join("clip.mp4"), [])?;
        let mut viewer = Viewer::new(
            ctx.clone(),
            Album::open(single_vid.path(), false)?,
            Config {
                slideshow_shuffle: true,
                ..Config::default()
            },
        )?;
        assert!(viewer.key(Action::Slideshow, false, &ctx, |_, _| unreachable!()));
        let now = Instant::now();
        let delay = Duration::from_secs(3);
        let single = viewer.visible().len() == viewer.album.pages().len();
        assert!(single);
        let slide = viewer.slideshow.as_mut().unwrap();
        assert_eq!(
            slide.step(
                now,
                delay,
                SlideContent::video(&VideoStatus::Ended, || true),
                single
            ),
            SlideStep::Wait
        );
        assert_eq!(
            slide.step(
                now,
                delay,
                SlideContent::video(&VideoStatus::Ended, || false),
                single
            ),
            SlideStep::Replay
        );
        assert_eq!(
            slide.step(
                now,
                delay,
                SlideContent::video(&VideoStatus::Error("decode failed".into()), || false),
                single
            ),
            SlideStep::Wait
        );
        Ok(())
    }
}
