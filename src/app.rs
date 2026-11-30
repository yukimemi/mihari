use std::{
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
    album::{ARCHIVE_EXTENSIONS, Album, EXTENSIONS, Page},
    config::{Config, Direction},
    gallery::{Gallery, GalleryAction, Layout},
    input::Action,
    loader::Loader,
    thumbnail::ThumbnailLoader,
};

const BACKGROUND: Color32 = Color32::from_gray(18);
const TEXT: Color32 = Color32::from_gray(216);

struct Slideshow {
    deadline: Option<Instant>,
    on_top: bool,
}

struct NextArchivePrompt {
    path: PathBuf,
    shown_at: Option<u64>,
}

pub(crate) struct Viewer {
    album: Album,
    loader: Loader,
    thumbs: ThumbnailLoader,
    config: Config,
    spread: bool,
    direction: Direction,
    fullscreen: bool,
    manual_top: bool,
    slideshow: Option<Slideshow>,
    g_pending: bool,
    gallery: Option<Gallery>,
    saved_gallery: Option<(usize, Gallery)>,
    thumbnail_size: usize,
    help: bool,
    next_archive: Option<NextArchivePrompt>,
    sort_help: String,
    jump_help: [String; 2],
    notice: Option<String>,
    status: String,
}

impl Viewer {
    pub(crate) fn new(ctx: Context, album: Album, config: Config) -> io::Result<Self> {
        let sort_help = if config.move_keys.is_empty() {
            "No sort keys configured  /  u  undo".to_owned()
        } else {
            let keys: Vec<_> = config.move_keys.keys().map(char::to_string).collect();
            format!("{}  move selected  /  u  undo", keys.join(", "))
        };
        let jump_help = [
            format!(
                "Ctrl-f / Ctrl-b  forward / back {} pages",
                config.full_page_jump
            ),
            format!(
                "Ctrl-d / Ctrl-u  forward / back {} pages",
                config.half_page_jump
            ),
        ];
        let thumbnail_size = crate::config::saved_size(config.thumbnail_size);
        let mut viewer = Self {
            album,
            loader: Loader::new(ctx.clone())?,
            thumbs: ThumbnailLoader::new(ctx.clone())?,
            spread: config.spread,
            direction: config.direction,
            config,
            fullscreen: false,
            manual_top: false,
            slideshow: None,
            g_pending: false,
            help: false,
            gallery: None,
            saved_gallery: None,
            thumbnail_size,
            next_archive: None,
            sort_help,
            jump_help,
            notice: None,
            status: String::new(),
        };
        viewer.refresh_status(&ctx);
        Ok(viewer)
    }

    fn visible(&self) -> Range<usize> {
        self.album.visible(self.spread, self.config.cover)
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
        if self.slideshow.is_some() {
            self.status.push_str("  ·  Slideshow");
        }
        if self.on_top() {
            self.status.push_str("  ·  On top");
        }
        self.status.push_str("  ·  ? help");
    }

    fn open(&mut self, ctx: &Context, frame: &eframe::Frame, folder: bool) -> io::Result<()> {
        self.stop_slideshow(ctx);
        let mut dialog = rfd::FileDialog::new().set_parent(frame);
        if let Some(dir) = self.album.current_directory() {
            dialog = dialog.set_directory(dir);
        }
        let path = if folder {
            dialog.set_title("Open image folder").pick_folder()
        } else {
            let extensions: Vec<_> = EXTENSIONS
                .iter()
                .chain(ARCHIVE_EXTENSIONS)
                .copied()
                .collect();
            dialog
                .set_title("Open image or comic archive")
                .add_filter("Images and ZIP/CBZ archives", &extensions)
                .pick_file()
        };
        if let Some(path) = path {
            self.open_path(&path)?;
        }
        Ok(())
    }

    fn open_path(&mut self, path: &Path) -> io::Result<()> {
        self.album = Album::open(path, self.config.recurse)?;
        self.saved_gallery = None;
        self.loader.clear();
        self.thumbs.clear();
        Ok(())
    }

    fn show_next_archive_prompt(&mut self, ctx: &Context) {
        let Some(prompt) = &mut self.next_archive else {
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
        let name = prompt.path.file_name().unwrap_or(prompt.path.as_os_str());
        let modal = egui::Modal::new(egui::Id::new("next_archive")).show(ctx, |ui| {
            ui.set_max_width(320.);
            ui.heading("End of archive");
            ui.label("Open the next file?");
            ui.label(name.to_string_lossy());
            ui.horizontal(|ui| {
                let open = ui.button("Open next file");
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
            self.next_archive = None;
        } else if modal.inner
            && let Some(prompt) = self.next_archive.take()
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

    fn key(&mut self, action: Action, repeat: bool, ctx: &Context, frame: &eframe::Frame) -> bool {
        let g_pending = std::mem::take(&mut self.g_pending);
        match action {
            Action::Quit => {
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
        if let Some(slide) = &mut self.slideshow {
            slide.deadline = None;
        }
        let visible = self.visible();
        match action {
            Action::Previous if visible.start > 0 => {
                self.album.select(visible.start - 1);
                self.album.select(self.visible().start);
            }
            Action::Next if visible.end < self.album.pages().len() => {
                self.album.select(visible.end)
            }
            Action::Next if !repeat => {
                match self.album.next_archive() {
                    Ok(path) => {
                        self.next_archive = path.map(|path| NextArchivePrompt {
                            path,
                            shown_at: None,
                        });
                    }
                    Err(error) => {
                        self.notice = Some(format!("Finding next archive failed: {error}"))
                    }
                }
                return false;
            }
            Action::ShiftSpreadBackward | Action::ShiftSpreadForward if self.spread => {
                return self.album.shift_spread(
                    self.config.cover,
                    matches!(action, Action::ShiftSpreadForward),
                );
            }
            Action::FirstPrefix => {
                self.album.jump_to(0, self.spread, self.config.cover);
            }
            Action::Last => {
                self.album.jump_to(
                    self.album.pages().len().saturating_sub(1),
                    self.spread,
                    self.config.cover,
                );
            }
            Action::PageJump { forward, full } => {
                let count = if full {
                    self.config.full_page_jump
                } else {
                    self.config.half_page_jump
                };
                self.album
                    .jump_pages(count, forward, self.spread, self.config.cover);
            }
            Action::JumpHistory { forward } => {
                self.album
                    .traverse_jumps(forward, self.spread, self.config.cover);
            }
            Action::OpenFile | Action::OpenFolder => {
                if let Err(error) = self.open(ctx, frame, matches!(action, Action::OpenFolder)) {
                    self.notice = Some(format!("Open failed: {error}"));
                }
            }
            Action::Gallery => {
                self.enter_gallery(ctx);
            }
            Action::Spread => self.spread = !self.spread,
            Action::Direction => {
                self.direction = match self.direction {
                    Direction::Rtl => Direction::Ltr,
                    Direction::Ltr => Direction::Rtl,
                };
            }
            Action::SelectOther if visible.len() == 2 => {
                self.album.select(if self.album.active() == visible.start {
                    visible.start + 1
                } else {
                    visible.start
                });
            }
            Action::Move(key) => {
                self.stop_slideshow(ctx);
                if let Some(page) = self.album.pages().get(self.album.active()) {
                    let id = page.id;
                    match self.album.move_active(&self.config.move_keys[&key]) {
                        Ok(()) => {
                            self.loader.invalidate(id);
                            self.notice = Some("Moved  ·  u to undo".to_owned());
                        }
                        Err(error) => self.notice = Some(format!("Move failed: {error}")),
                    }
                }
            }
            Action::Undo => {
                self.stop_slideshow(ctx);
                match self.album.undo() {
                    Ok(()) => {
                        self.loader
                            .invalidate(self.album.pages()[self.album.active()].id);
                        self.notice = Some("Move undone".to_owned());
                    }
                    Err(error) => self.notice = Some(format!("Undo: {error}")),
                }
            }
            Action::Slideshow if self.slideshow.is_some() => self.stop_slideshow(ctx),
            Action::Slideshow if !visible.is_empty() => {
                self.slideshow = Some(Slideshow {
                    deadline: None,
                    on_top: self.manual_top || self.config.slideshow_always_on_top,
                });
                self.apply_top(ctx);
            }
            Action::Top => {
                if let Some(slide) = &mut self.slideshow {
                    slide.on_top = !slide.on_top;
                } else {
                    self.manual_top = !self.manual_top;
                }
                self.apply_top(ctx);
            }
            Action::Fullscreen => self.set_fullscreen(ctx, !self.fullscreen),
            Action::Help => self.help = true,
            Action::Escape if self.fullscreen => self.set_fullscreen(ctx, false),
            Action::Escape => self.stop_slideshow(ctx),
            _ => return false,
        }
        true
    }

    fn enter_gallery(&mut self, ctx: &Context) {
        self.stop_slideshow(ctx);
        self.gallery = Some(if let Some((id, mut gallery)) = self.saved_gallery.take() {
            let pages = self.album.pages();
            let active = self.album.active();
            match pages.iter().position(|page| page.id == id) {
                Some(selected) if selected != active => Gallery::new(active, gallery.size),
                selected => {
                    let selected = selected
                        .unwrap_or_else(|| gallery.selected.min(pages.len().saturating_sub(1)));
                    gallery.restore(selected);
                    gallery
                }
            }
        } else {
            Gallery::new(self.album.active(), self.thumbnail_size)
        });
    }

    fn gallery_key(&mut self, action: GalleryAction, ctx: &Context) {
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
        if action == GalleryAction::Back && gallery.preview {
            gallery.preview = false;
            return;
        }
        if matches!(action, GalleryAction::Open | GalleryAction::Back) {
            let mut gallery = self.gallery.take().unwrap();
            if action == GalleryAction::Open
                && let Some(id) = self.album.pages().get(gallery.selected).map(|page| page.id)
            {
                self.album.select(gallery.selected);
                gallery.restore(gallery.selected);
                self.saved_gallery = Some((id, gallery));
            }
            self.g_pending = false;
            self.thumbs.clear();
            self.refresh_status(ctx);
            return;
        }
        let rect = ctx.content_rect();
        let layout = Layout::new(
            rect.width(),
            (rect.height() - 26.).max(0.),
            gallery.size,
            self.album.pages().len(),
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

    fn update_preview(&mut self, ctx: &Context) {
        let gallery = self.gallery.as_ref().unwrap();
        if gallery.preview {
            self.loader.update_single(ctx, &self.album, gallery.selected);
        } else {
            self.loader.update(ctx, &self.album, 0..0, 0);
        }
    }

    fn paint_gallery(&mut self, ui: &egui::Ui, canvas: Rect, footer: Rect) {
        let gallery = self.gallery.as_mut().unwrap();
        let pages = self.album.pages();
        let layout = Layout::new(canvas.width(), canvas.height(), gallery.size, pages.len());
        gallery.sync(&layout);
        if !self.help && !gallery.preview {
            gallery.scroll_by(-ui.input(|input| input.smooth_scroll_delta.y), &layout);
        }
        let visible = layout.visible(gallery.top);
        let retained = layout.overscan(gallery.top);
        self.thumbs.update_range(
            ui.ctx(),
            &self.album,
            visible,
            retained.clone(),
            gallery.size,
        );
        let painter = ui.painter_at(canvas);
        painter.rect_filled(canvas, 0., BACKGROUND);
        if pages.is_empty() {
            centered(&painter, canvas, "No images  ·  Esc to return");
        }
        let left = canvas.center().x
            - (layout.columns as f32 * layout.pitch - (layout.pitch - layout.cell)) / 2.;
        for index in retained {
            let row = index / layout.columns;
            let column = index % layout.columns;
            let cell = Rect::from_min_size(
                pos2(
                    left + column as f32 * layout.pitch,
                    canvas.top() + (row as f32 - gallery.top as f32) * layout.pitch,
                ),
                vec2(layout.cell, layout.cell),
            );
            painter.rect_filled(cell, 3., Color32::from_gray(36));
            Self::paint_page(
                &painter,
                cell.shrink(3_f32.min(layout.cell / 4.)),
                self.thumbs.get(pages[index].id),
            );
            if index == gallery.selected {
                painter.rect_stroke(
                    cell,
                    3.,
                    egui::Stroke::new(3_f32, Color32::LIGHT_BLUE),
                    egui::StrokeKind::Inside,
                );
            }
        }
        if gallery.preview
            && let Some(page) = pages.get(gallery.selected)
        {
            painter.rect_filled(canvas, 0., Color32::from_black_alpha(210));
            let popup = Rect::from_center_size(canvas.center(), canvas.size() * 0.9);
            painter.rect_filled(popup, 4., BACKGROUND);
            let label_height = 28_f32.min(popup.height() / 4.);
            let bounds = Rect::from_min_max(
                popup.min,
                pos2(popup.right(), popup.bottom() - label_height),
            );
            let image = self
                .loader
                .get(page.id)
                .or_else(|| self.thumbs.get(page.id).filter(|result| result.is_ok()));
            Self::paint_page(&painter, bounds, image);
            painter.with_clip_rect(popup).text(
                pos2(popup.center().x, popup.bottom() - label_height / 2.),
                Align2::CENTER_CENTER,
                format!(
                    "{}  ·  {} / {}",
                    page.path
                        .file_name()
                        .unwrap_or(page.path.as_os_str())
                        .to_string_lossy(),
                    gallery.selected + 1,
                    pages.len()
                ),
                FontId::proportional(14.),
                TEXT,
            );
        }
        let painter = ui.painter_at(footer);
        painter.rect_filled(footer, 0., Color32::from_gray(29));
        let status = format!(
            "Gallery  ·  {} / {}  ·  {} px  ·  p preview / Enter open / Esc back / ? help",
            if pages.is_empty() {
                0
            } else {
                gallery.selected + 1
            },
            pages.len(),
            gallery.size
        );
        painter.text(
            pos2(footer.left() + 9., footer.center().y),
            Align2::LEFT_CENTER,
            self.notice.as_deref().unwrap_or(&status),
            FontId::proportional(13.),
            TEXT,
        );
        if self.help {
            let painter = ui.painter_at(canvas);
            painter.rect_filled(canvas, 0., BACKGROUND);
            self.paint_help(&painter, canvas);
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
        let pages = self.album.pages();
        if self.help
            || self.next_archive.is_some()
            || visible.len() == pages.len()
            || pages[visible.clone()]
                .iter()
                .any(|page| self.loader.get(page.id).is_none())
        {
            return false;
        }
        let now = Instant::now();
        let deadline = *slide
            .deadline
            .get_or_insert_with(|| now + Duration::from_secs(self.config.slideshow_seconds));
        if deadline > now {
            ctx.request_repaint_after(deadline - now);
            return false;
        }
        slide.deadline = None;
        self.album.select(if visible.end < pages.len() {
            visible.end
        } else {
            0
        });
        ctx.request_repaint();
        true
    }

    fn paint_canvas(&self, painter: &Painter, canvas: Rect, pages: &[Page]) {
        painter.rect_filled(canvas, 0., BACKGROUND);
        if self.help {
            self.paint_help(painter, canvas);
            return;
        }
        match pages {
            [] => centered(
                painter,
                canvas,
                "No images  ·  o to open a file  ·  O to open a folder",
            ),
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
                let size = texture.size_vec2();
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

    fn paint_help(&self, painter: &Painter, canvas: Rect) {
        let gallery_lines = [
            "j / k  down / up    l / m  right / left    gg / G  first / last",
            "Ctrl+d / Ctrl+u  half page    + / -  thumbnail size",
            "p  toggle preview    Enter  open selected    Esc  close preview / return",
            "Mouse wheel  scroll (gallery only)",
            "? / F1 / Esc  close help",
        ];
        let viewer_lines = [
            "h / k  previous    j / l  next    gg / G  first / last",
            &self.jump_help[0],
            &self.jump_help[1],
            "Ctrl-o / Ctrl-i  older / newer jump",
            "o  open image / archive    O  open folder",
            "v  spread    r  reading direction    Tab  select page",
            "[ / ]  shift spread back / forward by one page",
            "Enter  gallery",
            &self.sort_help,
            "s  slideshow    t  always on top    f  fullscreen",
            "? / F1 / Esc  close help    q  quit",
        ];
        let lines: &[&str] = if self.gallery.is_some() {
            &gallery_lines
        } else {
            &viewer_lines
        };
        let height = 21.;
        let start = canvas.center().y - height * (lines.len() - 1) as f32 / 2.;
        for (index, &line) in lines.iter().enumerate() {
            painter.text(
                pos2(canvas.center().x, start + index as f32 * height),
                Align2::CENTER_CENTER,
                line,
                FontId::proportional(14.),
                TEXT,
            );
        }
    }
}

impl eframe::App for Viewer {
    fn logic(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        let mut changed = false;
        if self.next_archive.is_none() {
            let events = ctx.input(|input| input.events.clone());
            for event in &events {
                if self.gallery.is_some() {
                    if let Some(action) = GalleryAction::from_event(event) {
                        self.gallery_key(action, ctx);
                    }
                } else if let Some((action, repeat)) = Action::from_event(event) {
                    changed |= self.key(action, repeat, ctx, frame);
                }
                if self.next_archive.is_some() {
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
        if changed {
            self.refresh_status(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show_next_archive_prompt(ui.ctx());
        let rect = ui.max_rect();
        let bottom = (rect.bottom() - 26.).max(rect.top());
        let canvas = Rect::from_min_max(rect.min, pos2(rect.right(), bottom));
        let footer = Rect::from_min_max(pos2(rect.left(), bottom), rect.max);
        if self.gallery.is_some() {
            self.paint_gallery(ui, canvas, footer);
            return;
        }
        let visible = self.visible();
        self.paint_canvas(
            &ui.painter_at(canvas),
            canvas,
            &self.album.pages()[visible.start..visible.end],
        );
        let painter = ui.painter_at(footer);
        painter.rect_filled(footer, 0., Color32::from_gray(29));
        let font = FontId::proportional(13.);
        let center_y = footer.center().y;
        let status = painter.layout_no_wrap(
            self.notice.as_deref().unwrap_or(&self.status).to_owned(),
            font.clone(),
            TEXT,
        );
        let mut status_clip = footer;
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
                .anchor_size(pos2(footer.right() - 9., center_y), selection.size());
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
        let left_size = left.size_vec2();
        let right_size = right.size_vec2();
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
        assert_eq!(viewer.gallery.as_ref().unwrap().selected, 2);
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
        assert_eq!(
            (gallery.selected, gallery.top, gallery.size),
            (12, top, 224)
        );
        assert!(!gallery.preview);
        viewer.gallery_key(GalleryAction::Open, &ctx);
        let sorted = tempfile::tempdir()?;
        viewer.album.move_active(sorted.path())?;
        viewer.enter_gallery(&ctx);
        let gallery = viewer.gallery.as_mut().unwrap();
        let layout = Layout::new(456., 448., 224, 19);
        gallery.sync(&layout);
        assert_eq!(gallery.selected, 12);
        assert!(layout.visible(gallery.top).contains(&12));

        viewer.gallery_key(GalleryAction::Open, &ctx);
        viewer.album.select(0);
        viewer.enter_gallery(&ctx);
        let gallery = viewer.gallery.as_mut().unwrap();
        gallery.sync(&layout);
        assert_eq!((gallery.selected, gallery.top, gallery.size), (0, 0, 224));
        assert!(!gallery.preview);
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
                assert_eq!(result.unwrap().size(), [33, 7]);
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
}
