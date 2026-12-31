use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Seek as _},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use alhazen_core::{
    FfmpegConfig, Player, PlayerConfig, PlayerEvent, PlayerState, VideoFrame,
    audio::AudioOutputConfig,
    backend::{Backend, NativeBackend},
    demux::{self, ContainerFormat, Demuxer, Metadata, Packet, StreamInfo, StreamKind},
    source::MediaSource,
};
use eframe::{
    egui::{self, TextureId},
    glow::{self, HasContext as _},
};

#[cfg(target_os = "linux")]
use crate::linux_audio::{LinuxAudio, RunningAudio};

use crate::video_rotation::{Rotation, read_rotations};

impl Rotation {
    fn swaps_axes(self) -> bool {
        matches!(self, Self::Clockwise | Self::CounterClockwise)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VideoStatus {
    Idle,
    Loading,
    Playing,
    Paused,
    Ended,
    Error(String),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Generation {
    media: u64,
    seek: u64,
}

enum Selection {
    Open(PathBuf),
    Close,
}

#[derive(Clone, Copy)]
enum Seek {
    To(f64),
    By(f64),
}

impl Seek {
    fn followed_by(self, next: Self) -> Self {
        match (self, next) {
            (_, Self::To(seconds)) => Self::To(seconds),
            (Self::To(start), Self::By(delta)) => Self::To(start + delta),
            (Self::By(start), Self::By(delta)) => Self::By(start + delta),
        }
    }

    fn target(self, position: Duration, duration: Option<Duration>) -> Duration {
        let seconds = match self {
            Self::To(seconds) => seconds,
            Self::By(delta) => position.as_secs_f64() + delta,
        };
        let target = Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::MAX);
        duration.map_or(target, |duration| target.min(duration))
    }
}

#[derive(Default)]
struct Control {
    playing: Option<bool>,
    seek: Option<Seek>,
}

#[derive(Clone, Copy, PartialEq)]
struct Settings {
    bounds: (u32, u32),
    volume: f32,
    muted: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bounds: (1, 1),
            volume: 1.0,
            muted: false,
        }
    }
}

#[derive(Clone, Copy)]
struct Picture {
    size: [u32; 2],
    rotation: Rotation,
    first_pts: Option<Duration>,
}

impl Picture {
    fn covers_lead_in(self, target: Duration) -> bool {
        self.first_pts.is_some_and(|pts| target < pts)
    }
}

struct Pixels {
    size: [u32; 2],
    picture: Picture,
    bgra: Arc<[u8]>,
}

#[derive(Default)]
struct Output {
    status: Option<VideoStatus>,
    pause_input: bool,
    position: Duration,
    duration: Option<Duration>,
    frame: Option<Pixels>,
    warning: Option<String>,
}

struct HeldFile {
    media: u64,
    path: Arc<Path>,
}

/// One pending selection and one frame. File leases can outlive the active player if
/// alhazen detaches a demuxer stuck in an OS read.
#[derive(Default)]
struct Exchange {
    generation: Generation,
    selection: Option<Selection>,
    opened: Option<(u64, Result<Session, String>)>,
    reopen: Option<(LocalVideoSource, bool)>,
    control: Control,
    settings: Settings,
    output: Output,
    read_deadline: Option<Instant>,
    playing: bool,
    pause_input: bool,
    held_files: Vec<HeldFile>,
    dirty: bool,
    shutdown: bool,
}

#[derive(Default)]
struct Mailbox {
    state: Mutex<Exchange>,
    wake: Condvar,
    input: Condvar,
}

impl Mailbox {
    fn notify(&self, state: &mut Exchange) {
        state.dirty = true;
        self.wake.notify_one();
        self.input.notify_all();
    }
}

impl Exchange {
    fn select(&mut self, selection: Selection, playing: bool) {
        self.generation = Generation {
            media: self.generation.media + 1,
            seek: 0,
        };
        self.selection = Some(selection);
        self.reopen = None;
        self.control = Control {
            playing: Some(playing),
            seek: None,
        };
        self.output = Output::default();
        self.read_deadline = None;
        self.playing = playing;
        self.pause_input = false;
    }

    fn seek(&mut self, seek: Seek, play: bool, keep_preview: bool) {
        self.generation.seek += 1;
        self.control.seek = Some(self.control.seek.map_or(seek, |old| old.followed_by(seek)));
        self.control.playing = Some(play);
        self.playing = play;
        self.pause_input = false;
        self.output.status = None;
        if !keep_preview {
            self.output.frame = None;
        }
    }

    fn reopen_at(&mut self, source: LocalVideoSource, position: Duration, silent: bool) {
        let duration = self.output.duration;
        let frame = self.output.frame.take();
        self.select(Selection::Open(source.path.to_path_buf()), self.playing);
        self.reopen = Some((source, silent));
        self.control.seek = Some(Seek::To(position.as_secs_f64()));
        self.output = Output {
            status: Some(VideoStatus::Loading),
            position,
            duration,
            frame,
            ..Default::default()
        };
    }

    /// Returns whether consumers need a repaint, not just whether the clock has advanced.
    fn publish(&mut self, generation: Generation, sample: Output) -> bool {
        if self.generation != generation || self.shutdown {
            return false;
        }
        let repaint = sample.status.is_some() || sample.frame.is_some() || sample.warning.is_some();
        self.output.position = sample.position;
        self.output.duration = sample.duration;
        if matches!(&sample.status, Some(VideoStatus::Error(_))) {
            self.output.frame = None;
        } else if let Some(frame) = sample.frame {
            self.output.frame = Some(frame);
        }
        if let Some(status) = sample.status {
            self.output.status = Some(status);
        }
        if let Some(warning) = sample.warning {
            self.output.warning = Some(warning);
        }
        repaint
    }
}

const LOAD_TIMEOUT: Duration = Duration::from_secs(10);

struct LoadDeadline {
    until: Instant,
    error: &'static str,
}

impl LoadDeadline {
    fn new(error: &'static str) -> Self {
        Self {
            until: Instant::now() + LOAD_TIMEOUT,
            error,
        }
    }
}

pub(crate) struct Playback {
    ctx: egui::Context,
    mailbox: Arc<Mailbox>,
    selected: bool,
    load_deadline: Option<LoadDeadline>,
    status: VideoStatus,
    position: Duration,
    duration: Option<Duration>,
    warning: Option<String>,
    texture: Option<GlowTexture>,
    visible: Option<Picture>,
}

impl Playback {
    pub(crate) fn new(ctx: egui::Context) -> io::Result<Self> {
        Self::spawn(ctx, Session::open)
    }

    fn spawn(
        ctx: egui::Context,
        open: impl Fn(FileLease, (u32, u32)) -> Result<Session, String> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let mailbox = Arc::new(Mailbox::default());
        thread::Builder::new().name("mihari-video".into()).spawn({
            let ctx = ctx.clone();
            let mailbox = Arc::clone(&mailbox);
            move || run(&mailbox, &ctx, open)
        })?;
        Ok(Self {
            ctx,
            mailbox,
            selected: false,
            load_deadline: None,
            status: VideoStatus::Idle,
            position: Duration::ZERO,
            duration: None,
            warning: None,
            texture: None,
            visible: None,
        })
    }

    pub(crate) fn open(&mut self, path: &Path, playing: bool) {
        self.select(
            Selection::Open(path.to_path_buf()),
            playing,
            VideoStatus::Loading,
        );
    }

    pub(crate) fn close(&mut self) {
        if self.selected {
            self.select(Selection::Close, false, VideoStatus::Idle);
        }
    }

    fn select(&mut self, selection: Selection, playing: bool, status: VideoStatus) {
        self.selected = matches!(&selection, Selection::Open(_));
        self.load_deadline = self
            .selected
            .then(|| LoadDeadline::new("Video startup timed out"));
        let mut state = self.mailbox.state.lock().unwrap();
        state.select(selection, playing);
        self.mailbox.notify(&mut state);
        self.status = status;
        self.position = Duration::ZERO;
        self.duration = None;
        self.warning = None;
        self.visible = None;
    }

    /// Includes an open still probing or a demuxer whose underlying read has not returned.
    #[cfg(test)]
    fn holds_file(&self, path: &Path) -> bool {
        self.mailbox
            .state
            .lock()
            .unwrap()
            .held_files
            .iter()
            .any(|file| file.path.as_ref() == path)
    }

    pub(crate) fn set_playing(&mut self, playing: bool) {
        if playing && self.status == VideoStatus::Ended {
            self.restart();
        } else if self.selected && !matches!(self.status, VideoStatus::Error(_)) {
            let mut state = self.mailbox.state.lock().unwrap();
            state.control.playing = Some(playing);
            state.playing = playing;
            if playing {
                state.pause_input = false;
            }
            self.mailbox.notify(&mut state);
        }
    }

    pub(crate) fn restart(&mut self) {
        self.seek(Seek::To(0.0), true);
    }

    pub(crate) fn seek_relative(&mut self, seconds: f64, play: bool) {
        if seconds.is_finite() && seconds != 0.0 {
            self.seek(Seek::By(seconds), play);
        }
    }

    fn seek(&mut self, mut seek: Seek, play: bool) {
        if self.selected && !matches!(self.status, VideoStatus::Error(_)) {
            let mut state = self.mailbox.state.lock().unwrap();
            self.position = seek.target(state.output.position, self.duration);
            let mut keep_pending = false;
            if !play {
                // During the audio lead-in, the paused clock cannot make a new picture due.
                // An existing first picture is still a valid preview, but only before its PTS.
                // If keeping it, issue the exact target used for this decision, even if the
                // worker's clock has advanced since the last published position.
                let absolute = Seek::To(self.position.as_secs_f64());
                let target = absolute.target(Duration::ZERO, self.duration);
                let keep_visible = self
                    .visible
                    .is_some_and(|picture| picture.covers_lead_in(target));
                keep_pending = state
                    .output
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.picture.covers_lead_in(target));
                if keep_visible || keep_pending {
                    seek = absolute;
                    self.position = target;
                }
                if !keep_visible {
                    self.visible = None;
                }
            }
            state.seek(seek, play, keep_pending);
            state.output.position = self.position;
            self.mailbox.notify(&mut state);
            self.load_deadline = Some(LoadDeadline::new("Video seek timed out"));
            self.status = VideoStatus::Loading;
        }
    }

    pub(crate) fn set_audio(&mut self, volume: f32, muted: bool) {
        let mut state = self.mailbox.state.lock().unwrap();
        let volume = volume.clamp(0.0, 1.0);
        if (state.settings.volume, state.settings.muted) != (volume, muted) {
            state.settings.volume = volume;
            state.settings.muted = muted;
            self.mailbox.notify(&mut state);
        }
    }

    pub(crate) fn set_bounds(&mut self, size_in_points: egui::Vec2, pixels_per_point: f32) {
        let limit = self.ctx.input(|input| input.max_texture_side) as u32;
        let bounds = physical_bounds(size_in_points, pixels_per_point, limit);
        let mut state = self.mailbox.state.lock().unwrap();
        if state.settings.bounds != bounds {
            state.settings.bounds = bounds;
            self.mailbox.notify(&mut state);
        }
    }

    /// Drain the latest state in `App::logic`, including when the viewport is not painting.
    pub(crate) fn poll(&mut self) {
        let mut state = self.mailbox.state.lock().unwrap();
        match state.output.status.take() {
            Some(status @ VideoStatus::Error(_)) => {
                drop(state);
                self.select(Selection::Close, false, status);
                return;
            }
            Some(status) => {
                if status == VideoStatus::Loading {
                    self.load_deadline
                        .get_or_insert_with(|| LoadDeadline::new("Video buffering timed out"));
                } else {
                    self.load_deadline = None;
                }
                self.status = status;
            }
            None => {}
        }
        self.position = state.output.position;
        self.duration = state.output.duration;
        if let Some(warning) = state.output.warning.take() {
            self.warning = Some(warning);
        }
        drop(state);
        if let Some(deadline) = &self.load_deadline {
            let remaining = deadline.until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.select(
                    Selection::Close,
                    false,
                    VideoStatus::Error(deadline.error.into()),
                );
            } else {
                self.ctx.request_repaint_after(remaining);
            }
        }
    }

    pub(crate) fn has_pending_frame(&self) -> bool {
        self.mailbox.state.lock().unwrap().output.frame.is_some()
    }

    /// Only call from the root UI pass, where eframe's Glow context is current.
    pub(crate) fn present(&mut self, frame: &mut eframe::Frame) {
        let Some(pixels) = self.mailbox.state.lock().unwrap().output.frame.take() else {
            return;
        };
        match GlowTexture::upload(&mut self.texture, frame, &pixels) {
            Ok(()) => {
                self.visible = Some(pixels.picture);
                if self.status == VideoStatus::Ended {
                    self.ctx.request_repaint();
                }
            }
            Err(error) => {
                self.close();
                self.status = VideoStatus::Error(error);
            }
        }
    }

    pub(crate) fn status(&self) -> &VideoStatus {
        &self.status
    }

    pub(crate) fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    pub(crate) fn position(&self) -> f64 {
        self.position.as_secs_f64()
    }

    pub(crate) fn duration(&self) -> Option<f64> {
        self.duration.map(|duration| duration.as_secs_f64())
    }

    pub(crate) fn texture(&self) -> Option<(TextureId, [u32; 2], Rotation)> {
        let picture = self.visible?;
        Some((self.texture.as_ref()?.id, picture.size, picture.rotation))
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let mut state = self.mailbox.state.lock().unwrap();
        state.shutdown = true;
        self.mailbox.notify(&mut state);
    }
}

fn physical_bounds(size_in_points: egui::Vec2, pixels_per_point: f32, limit: u32) -> (u32, u32) {
    let physical = |points: f32| ((points * pixels_per_point).ceil() as u32).clamp(1, limit.max(1));
    (physical(size_in_points.x), physical(size_in_points.y))
}

fn run(
    mailbox: &Arc<Mailbox>,
    ctx: &egui::Context,
    open: impl Fn(FileLease, (u32, u32)) -> Result<Session, String> + Send + Sync + 'static,
) {
    let open = Arc::new(open);
    let mut active: Option<(u64, Result<Session, String>)> = None;
    let mut again = None;
    loop {
        let (selection, opened) = {
            let state = mailbox.state.lock().unwrap();
            let mut state = if let Some(delay) = again.take() {
                mailbox
                    .wake
                    .wait_timeout_while(state, delay, |state| !state.dirty)
                    .unwrap()
                    .0
            } else {
                mailbox
                    .wake
                    .wait_while(state, |state| !state.dirty)
                    .unwrap()
            };
            let opened = state.opened.take();
            if state.shutdown {
                drop(state);
                drop(opened);
                break;
            }
            state.dirty = false;
            let selection = state
                .selection
                .take()
                .map(|selection| (state.generation.media, selection));
            (selection, opened)
        };
        if let Some((media, selection)) = selection {
            drop(active.take());
            if let Selection::Open(path) = selection
                && let Err(error) = start_open(mailbox, media, path, Arc::clone(&open))
            {
                active = Some((media, Err(error)));
            }
        }
        if let Some((media, session)) = opened
            && mailbox.state.lock().unwrap().generation.media == media
        {
            active = Some((media, session));
        }

        let Some((media, session)) = &mut active else {
            continue;
        };
        let (generation, settings, control, read_timed_out) = {
            let mut state = mailbox.state.lock().unwrap();
            if state.shutdown || state.generation.media != *media {
                continue;
            }
            (
                state.generation,
                state.settings,
                std::mem::take(&mut state.control),
                state
                    .read_deadline
                    .is_some_and(|until| until <= Instant::now()),
            )
        };
        if !read_timed_out
            && let Ok(session) = session
            && let Some((source, position, silent)) = session.recovery(generation, &control)
        {
            let mut state = mailbox.state.lock().unwrap();
            if !state.shutdown && state.generation == generation && state.control.playing.is_none()
            {
                state.reopen_at(source, position, silent);
                mailbox.notify(&mut state);
                ctx.request_repaint();
                continue;
            }
        }
        let (sample, delay) = match session {
            Ok(session) if !read_timed_out => session.tick(generation, settings, control),
            terminal => (
                Output {
                    status: Some(VideoStatus::Error(match terminal {
                        Ok(_) => "Video file read timed out".into(),
                        Err(error) => error.clone(),
                    })),
                    ..Default::default()
                },
                None,
            ),
        };
        let mut state = mailbox.state.lock().unwrap();
        if state.generation == generation
            && !state.playing
            && state.control.seek.is_none()
            && sample.pause_input
        {
            state.pause_input = true;
        }
        if state.publish(generation, sample) {
            ctx.request_repaint();
        }
        again = delay;
    }
}

const MAX_OPEN_FILES: usize = 4;

fn start_open(
    mailbox: &Arc<Mailbox>,
    media: u64,
    path: PathBuf,
    open: Arc<impl Fn(FileLease, (u32, u32)) -> Result<Session, String> + Send + Sync + 'static>,
) -> Result<(), String> {
    let mut state = mailbox.state.lock().unwrap();
    if state.shutdown || state.generation.media != media {
        return Ok(());
    }
    // Reuse the single pending selection until this path's old lease releases.
    // The new selection's startup deadline also bounds this wait.
    if state.held_files.iter().any(|file| *file.path == *path) {
        state.selection = Some(Selection::Open(path));
        return Ok(());
    }
    // Bound both concurrent probes and demuxers detached while blocked in OS reads.
    if state.held_files.len() >= MAX_OPEN_FILES {
        return Err("Previous video files are still waiting for disk reads".to_owned());
    }
    let bounds = state.settings.bounds;
    let path = Arc::<Path>::from(path);
    state.held_files.push(HeldFile {
        media,
        path: Arc::clone(&path),
    });
    drop(state);
    let lease = FileLease {
        mailbox: Arc::clone(mailbox),
        media,
        path,
    };
    let mailbox = Arc::clone(mailbox);
    thread::Builder::new()
        .name("mihari-video-open".into())
        .spawn(move || {
            if !lease.is_current() {
                return;
            }
            let session = open(lease, bounds);
            let mut state = mailbox.state.lock().unwrap();
            if !state.shutdown && state.generation.media == media {
                state.opened = Some((media, session));
                mailbox.notify(&mut state);
            }
        })
        .map_err(|error| format!("Could not start video open: {error}"))?;
    Ok(())
}

struct FileLease {
    mailbox: Arc<Mailbox>,
    media: u64,
    path: Arc<Path>,
}

impl FileLease {
    fn is_current(&self) -> bool {
        let state = self.mailbox.state.lock().unwrap();
        !state.shutdown && state.generation.media == self.media
    }

    fn wait_for_input(&self, pace: bool) -> alhazen_core::Result<()> {
        let mailbox = &self.mailbox;
        let current = |state: &Exchange| !state.shutdown && state.generation.media == self.media;
        let state = mailbox.state.lock().unwrap();
        // Give the playback worker opportunities to observe a decoded preview before the
        // muxer feeds the backend's unbounded audio queue. This wait is not a disk read.
        let state = if pace {
            mailbox
                .input
                .wait_timeout_while(state, Duration::from_millis(16), |state| {
                    current(state) && !state.playing && state.control.seek.is_none()
                })
                .unwrap()
                .0
        } else {
            state
        };
        let state = mailbox
            .input
            .wait_while(state, |state| current(state) && state.pause_input)
            .unwrap();
        if current(&state) {
            Ok(())
        } else {
            Err(alhazen_core::Error::Decode(
                "Video selection changed".into(),
            ))
        }
    }

    fn set_read_deadline(&self, deadline: Option<Instant>) {
        let mut state = self.mailbox.state.lock().unwrap();
        if state.generation.media == self.media {
            state.read_deadline = deadline;
        }
    }
}

impl Drop for FileLease {
    fn drop(&mut self) {
        let mut state = self.mailbox.state.lock().unwrap();
        if let Some(index) = state
            .held_files
            .iter()
            .position(|file| file.media == self.media)
        {
            state.held_files.swap_remove(index);
        }
        if matches!(state.selection, Some(Selection::Open(_))) {
            self.mailbox.notify(&mut state);
        }
    }
}

struct Session {
    #[cfg(target_os = "linux")]
    audio: Option<RunningAudio>,
    audio_warning: Option<String>,
    player: Player,
    source: Option<LocalVideoSource>,
    silent_recovery: bool,
    clock_progress: Option<(Duration, Instant)>,
    settings: Settings,
    duration: Option<Duration>,
    display_size: Option<[u32; 2]>,
    rotation: Rotation,
    last_frame: Option<Arc<[u8]>>,
    last_status: Option<(Generation, VideoStatus)>,
}

impl Session {
    fn open(lease: FileLease, bounds: (u32, u32)) -> Result<Self, String> {
        let retained = {
            let mut state = lease.mailbox.state.lock().unwrap();
            if state.shutdown || state.generation.media != lease.media {
                return Err("Video selection changed".into());
            }
            state.reopen.take()
        };
        let (source, silent) = match retained {
            Some((mut source, silent)) => {
                source.rewind().map_err(|error| error.to_string())?;
                (source, silent)
            }
            None => (
                LocalVideoSource::open(Arc::clone(&lease.path))
                    .map_err(|error| error.to_string())?,
                false,
            ),
        };
        let (demuxer, rotation) = demux_video(source.clone(), lease)?;
        let mut session = Self::with_demuxer(demuxer, bounds, rotation, silent)?;
        session.source = Some(source);
        Ok(session)
    }

    fn with_demuxer<F>(
        demuxer: TrackedDemuxer<F>,
        bounds: (u32, u32),
        rotation: Rotation,
        silent: bool,
    ) -> Result<Self, String>
    where
        F: Fn() -> alhazen_core::Result<Box<dyn Demuxer>> + Send + 'static,
    {
        #[cfg(target_os = "linux")]
        let (audio, mut audio_warning) = if !silent
            && demuxer
                .streams()
                .iter()
                .any(|stream| stream.kind == StreamKind::Audio)
        {
            match LinuxAudio::open() {
                Ok(audio) => (Some(audio), None),
                Err(error) => (
                    None,
                    Some(format!("No audio output ({error}); playing without sound")),
                ),
            }
        } else {
            (None, None)
        };
        #[cfg(target_os = "linux")]
        let silent_output = audio.is_none();
        #[cfg(not(target_os = "linux"))]
        let silent_output = silent;
        let demuxer = if silent_output {
            demuxer.without_audio_preroll()
        } else {
            demuxer
        };
        let player = Player::open_with_demuxer(
            Box::new(demuxer),
            true,
            PlayerConfig {
                #[cfg(all(windows, target_env = "msvc"))]
                registry: (!crate::media_foundation::available())
                    .then(|| Arc::new(alhazen_core::backend::Registry::empty_with_native())),
                #[cfg(target_os = "linux")]
                audio_output: audio
                    .as_ref()
                    .map_or(AudioOutputConfig::Disabled, LinuxAudio::output),
                #[cfg(not(target_os = "linux"))]
                audio_output: if silent {
                    AudioOutputConfig::Disabled
                } else {
                    AudioOutputConfig::default()
                },
                max_output_size: Some(decode_bounds(bounds, rotation)),
                ffmpeg: FfmpegConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .map_err(|error| error.to_string())?;
        #[cfg(target_os = "linux")]
        let audio = audio
            .filter(|_| player.has_audio())
            .and_then(|audio| match audio.start() {
                Ok(audio) => Some(audio),
                Err(error) => {
                    audio_warning =
                        Some(format!("No audio output ({error}); playing without sound"));
                    None
                }
            });
        #[cfg(not(target_os = "linux"))]
        let mut audio_warning = None;
        if silent {
            audio_warning = Some("Audio clock stopped; continuing without sound".into());
        }
        Ok(Self {
            #[cfg(target_os = "linux")]
            audio,
            audio_warning,
            source: None,
            silent_recovery: silent,
            clock_progress: None,
            duration: player.duration(),
            display_size: player.video_size().map(|(width, height)| [width, height]),
            rotation,
            player,
            settings: Settings {
                bounds,
                ..Default::default()
            },
            last_frame: None,
            last_status: None,
        })
    }

    fn recovery(
        &mut self,
        generation: Generation,
        control: &Control,
    ) -> Option<(LocalVideoSource, Duration, bool)> {
        let source = self.source.as_ref()?;
        let position = self.player.position();
        if let Some(seek) = control.seek {
            self.clock_progress = None;
            if self.silent_recovery && generation.seek != 0 {
                // An explicit seek or replay begins a new attempt with the original audio.
                return Some((source.clone(), seek.target(position, self.duration), false));
            }
            return None;
        }
        if control.playing.is_some()
            || self.player.state() != PlayerState::Playing
            || !self.player.has_audio()
        {
            self.clock_progress = None;
            return None;
        }
        // The backend fills gaps in the track, but silence cannot advance a device
        // clock if the output callbacks themselves stop.
        let now = Instant::now();
        let (last, since) = self.clock_progress.get_or_insert((position, now));
        const CLOCK_STALL_TIMEOUT: Duration = Duration::from_secs(2);
        if position != *last {
            (*last, *since) = (position, now);
        } else if now.duration_since(*since) >= CLOCK_STALL_TIMEOUT
            && self.duration.is_none_or(|duration| position < duration)
        {
            return Some((source.clone(), position, true));
        }
        None
    }

    fn decoded_video(&self) -> bool {
        // The backend also records a conversion when it produced a frame the viewer never sampled.
        self.last_frame.is_some() || self.player.stats().conversion != "none"
    }

    fn tick(
        &mut self,
        generation: Generation,
        settings: Settings,
        control: Control,
    ) -> (Output, Option<Duration>) {
        #[cfg(target_os = "linux")]
        if let Some(audio) = &self.audio {
            audio.check_progress();
        }
        if self.settings.bounds != settings.bounds {
            self.player
                .set_max_output_size(Some(decode_bounds(settings.bounds, self.rotation)));
        }
        if self.settings.volume != settings.volume {
            self.player.set_volume(settings.volume);
        }
        if self.settings.muted != settings.muted {
            self.player.set_muted(settings.muted);
        }
        self.settings = settings;

        let seek = control.seek.or_else(|| {
            (control.playing == Some(true)
                && self.player.state() == PlayerState::Ended
                && self.decoded_video())
            .then_some(Seek::To(0.0))
        });
        if let Some(seek) = seek {
            // The backend intentionally retains its last presented picture across a seek. This
            // snapshot is the only buffer it can return until the post-seek queue has data.
            self.last_frame = match self.player.current_frame() {
                Some(VideoFrame::Bgra { bgra, .. }) => Some(bgra),
                _ => None,
            };
            self.player
                .seek(seek.target(self.player.position(), self.duration));
        }
        if let Some(playing) = control.playing {
            if !playing {
                self.player.pause();
            } else if self.player.state() != PlayerState::Ended || self.decoded_video() {
                self.player.play();
            }
        }

        let frame = match self.player.current_frame() {
            Some(VideoFrame::Bgra {
                width,
                height,
                bgra,
                pts,
            }) if self
                .last_frame
                .as_ref()
                .is_none_or(|last| !Arc::ptr_eq(last, &bgra)) =>
            {
                // The first sampled picture is not necessarily the earliest decoded picture:
                // the backend may discard late pictures when the clock has already passed them.
                let first_pts = (generation.seek == 0
                    && self.last_frame.is_none()
                    && !pts.is_zero()
                    && self.player.stats().frames_dropped == 0)
                    .then_some(pts);
                self.last_frame = Some(Arc::clone(&bgra));
                let size = [width, height];
                let mut display_size = self.display_size.unwrap_or(size);
                if self.rotation.swaps_axes() {
                    display_size.swap(0, 1);
                }
                Some(Pixels {
                    size,
                    picture: Picture {
                        size: display_size,
                        rotation: self.rotation,
                        first_pts,
                    },
                    bgra,
                })
            }
            _ => None,
        };
        let mut warning = self.audio_warning.take();
        for event in self.player.events().try_iter() {
            if let PlayerEvent::Warning(message) = event {
                warning = Some(message);
            }
        }
        let status = match self.player.state() {
            PlayerState::Loading | PlayerState::Buffering => VideoStatus::Loading,
            PlayerState::Playing => VideoStatus::Playing,
            // A seek while paused can leave the first new picture ahead of the frozen audio
            // clock. Watch actual file I/O, rather than requiring the picture to be presented.
            PlayerState::Paused if generation.seek != 0 || self.decoded_video() => {
                VideoStatus::Paused
            }
            PlayerState::Paused => VideoStatus::Loading,
            PlayerState::Ended if self.decoded_video() => VideoStatus::Ended,
            PlayerState::Ended => VideoStatus::Error("No video frames could be decoded".into()),
            PlayerState::Error(error) => VideoStatus::Error(error.to_string()),
        };
        let again = match &status {
            VideoStatus::Playing | VideoStatus::Loading => Some(Duration::from_millis(8)),
            VideoStatus::Paused => Some(Duration::from_millis(100)),
            _ => None,
        };
        let pause_input =
            status == VideoStatus::Paused && (generation.seek == 0 || frame.is_some());
        let status = if self
            .last_status
            .as_ref()
            .is_some_and(|(sent_gen, sent_status)| {
                *sent_gen == generation && *sent_status == status
            }) {
            None
        } else {
            self.last_status = Some((generation, status.clone()));
            Some(status)
        };
        (
            Output {
                status,
                pause_input,
                position: self.player.position(),
                duration: self.duration,
                frame,
                warning,
            },
            again,
        )
    }
}

fn decode_bounds((width, height): (u32, u32), rotation: Rotation) -> (u32, u32) {
    if rotation.swaps_axes() {
        (height, width)
    } else {
        (width, height)
    }
}

// The demuxer and its factory share one open file and cursor. The demux thread
// replaces demuxers sequentially, never reading the old one after a rewind.
#[derive(Clone)]
struct LocalVideoSource {
    file: Arc<File>,
    len: u64,
    path: Arc<Path>,
}

impl LocalVideoSource {
    fn open(path: Arc<Path>) -> io::Result<Self> {
        let file = File::open(&*path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file: Arc::new(file),
            len,
            path,
        })
    }
}

impl io::Read for LocalVideoSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.as_ref().read(buf)
    }
}

impl io::Seek for LocalVideoSource {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.file.as_ref().seek(pos)
    }
}

impl MediaSource for LocalVideoSource {
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
    fn is_seekable(&self) -> bool {
        true
    }
    fn is_live(&self) -> bool {
        false
    }
    fn is_local(&self) -> bool {
        true
    }
    fn description(&self) -> String {
        self.path.display().to_string()
    }
}

type OpenedVideo<F> = (TrackedDemuxer<F>, Rotation);

#[cfg(test)]
fn open_video(
    lease: FileLease,
) -> Result<OpenedVideo<impl Fn() -> alhazen_core::Result<Box<dyn Demuxer>> + Send>, String> {
    let source =
        LocalVideoSource::open(Arc::clone(&lease.path)).map_err(|error| error.to_string())?;
    demux_video(source, lease)
}

fn demux_video(
    mut source: LocalVideoSource,
    lease: FileLease,
) -> Result<OpenedVideo<impl Fn() -> alhazen_core::Result<Box<dyn Demuxer>> + Send>, String> {
    let format = demux::probe(&mut source)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Unsupported video container".to_owned())?;
    let rotations = if matches!(format, ContainerFormat::Mp4) {
        read_rotations(&mut source).unwrap_or_default()
    } else {
        Vec::new()
    };
    let reopen = move || {
        let mut source = source.clone();
        source.rewind()?;
        NativeBackend.open_demuxer(format, Box::new(source))
    };
    let demuxer = reopen().map_err(|error| error.to_string())?;
    if !lease.is_current() {
        return Err("Video selection changed".into());
    }
    let rotation = demuxer
        .streams()
        .iter()
        .find(|stream| stream.kind == StreamKind::Video)
        .and_then(|stream| rotations.into_iter().find(|&(id, _)| id == stream.id))
        .map_or(Rotation::None, |(_, rotation)| rotation);
    Ok((TrackedDemuxer::new(demuxer, reopen, lease)?, rotation))
}

struct TrackedDemuxer<F> {
    demuxer: Box<dyn Demuxer>,
    reopen: F,
    preroll_tracks: Option<(u32, u32)>,
    checking_start: bool,
    prefix: VecDeque<(Packet, Option<StreamInfo>)>,
    replay_skip: Option<(u32, usize)>,
    audio_bytes: usize,
    seek_target: Option<Duration>,
    update: Option<StreamInfo>,
    // Drop after the demuxer closes the source, even if Player::drop detached its thread.
    lease: FileLease,
}

impl<F: Fn() -> alhazen_core::Result<Box<dyn Demuxer>>> TrackedDemuxer<F> {
    fn new(demuxer: Box<dyn Demuxer>, reopen: F, lease: FileLease) -> Result<Self, String> {
        let streams = demuxer.streams();
        let video = streams
            .iter()
            .find(|stream| stream.kind == StreamKind::Video)
            .ok_or_else(|| "No video track".to_owned())?;
        // Match alhazen's audio selection: preferred default track, otherwise the first.
        let mut audio = streams
            .iter()
            .filter(|stream| stream.kind == StreamKind::Audio);
        let preroll_tracks = audio.next().map(|first| {
            (
                video.id,
                if first.default {
                    first
                } else {
                    audio.find(|s| s.default).unwrap_or(first)
                }
                .id,
            )
        });
        Ok(Self {
            demuxer,
            reopen,
            preroll_tracks,
            checking_start: preroll_tracks.is_some(),
            prefix: VecDeque::new(),
            replay_skip: None,
            audio_bytes: 0,
            seek_target: None,
            update: None,
            lease,
        })
    }

    fn without_audio_preroll(mut self) -> Self {
        self.preroll_tracks = None;
        self.checking_start = false;
        self
    }

    fn verify_start(&mut self, video: u32, audio: u32) -> alhazen_core::Result<()> {
        // Keep ordinary interleaving intact. If one stream has a long lead-in, feed
        // a bounded prefix of the lagging stream, rewind, and skip just that prefix
        // on replay. The audio decoder can then pad its original timestamps with
        // silence before the bounded video queue would make the demuxer wait.
        const PACKET_LIMIT: usize = 16;
        const BYTE_LIMIT: usize = 1024 * 1024;
        let mut found_video = false;
        let mut found_audio = false;
        let mut bytes = 0usize;
        let mut prefeed = None;
        while self.lease.is_current() {
            let Some(packet) = self.demuxer.next_packet()? else {
                if !found_video {
                    return Err(alhazen_core::Error::Decode(
                        "No video frames could be decoded".into(),
                    ));
                }
                return if let Some(stream) = prefeed {
                    self.replay_lead_in(stream)
                } else {
                    Ok(())
                };
            };
            let update = self.demuxer.take_stream_update();
            if packet.stream != video && packet.stream != audio {
                continue;
            }
            found_video |= packet.stream == video;
            found_audio |= packet.stream == audio;
            if let Some(stream) = prefeed {
                if packet.stream == stream {
                    bytes = bytes.saturating_add(packet.data.len());
                    self.prefix.push_back((packet, update));
                    if self.prefix.len() == PACKET_LIMIT || bytes >= BYTE_LIMIT {
                        return self.replay_lead_in(stream);
                    }
                }
            } else {
                bytes = bytes.saturating_add(packet.data.len());
                if found_video && found_audio {
                    self.prefix.push_back((packet, update));
                    return Ok(());
                }
                if self.prefix.len() == PACKET_LIMIT || bytes > BYTE_LIMIT {
                    prefeed = Some(if found_video { audio } else { video });
                    self.prefix.clear();
                    bytes = 0;
                } else {
                    self.prefix.push_back((packet, update));
                }
            }
        }
        Err(alhazen_core::Error::Decode(
            "Video selection changed".into(),
        ))
    }

    fn replay_lead_in(&mut self, stream: u32) -> alhazen_core::Result<()> {
        let mut demuxer = (self.reopen)()?;
        if let Some(target) = self.seek_target {
            demuxer.seek(target)?;
        }
        self.demuxer = demuxer;
        self.replay_skip = Some((stream, self.prefix.len())).filter(|&(_, count)| count != 0);
        Ok(())
    }

    fn read_packet(&mut self) -> alhazen_core::Result<Option<Packet>> {
        if std::mem::take(&mut self.checking_start)
            && let Some((video, audio)) = self.preroll_tracks
        {
            self.verify_start(video, audio)?;
        }
        if let Some((packet, update)) = self.prefix.pop_front() {
            self.update = update;
            Ok(Some(packet))
        } else {
            loop {
                let packet = self.demuxer.next_packet()?;
                self.update = self.demuxer.take_stream_update();
                if let Some((stream, remaining)) = &mut self.replay_skip
                    && packet
                        .as_ref()
                        .is_some_and(|packet| packet.stream == *stream)
                {
                    *remaining -= 1;
                    if *remaining == 0 {
                        self.replay_skip = None;
                    }
                } else {
                    return Ok(packet);
                }
            }
        }
    }
}

impl<F: Fn() -> alhazen_core::Result<Box<dyn Demuxer>> + Send> Demuxer for TrackedDemuxer<F> {
    fn streams(&self) -> &[StreamInfo] {
        self.demuxer.streams()
    }

    fn next_packet(&mut self) -> alhazen_core::Result<Option<Packet>> {
        const PAUSED_AUDIO_BURST: usize = 64 * 1024;
        let pace = self.audio_bytes >= PAUSED_AUDIO_BURST;
        if pace {
            self.audio_bytes = 0;
        }
        self.lease.wait_for_input(pace)?;
        self.lease
            .set_read_deadline(Some(Instant::now() + LOAD_TIMEOUT));
        let result = self.read_packet();
        self.lease.set_read_deadline(None);
        if let Ok(Some(packet)) = &result
            && self
                .preroll_tracks
                .is_some_and(|(_, audio)| audio == packet.stream)
        {
            self.audio_bytes += packet.data.len();
        }
        result
    }

    fn seek(&mut self, target: Duration) -> alhazen_core::Result<Duration> {
        self.prefix.clear();
        self.replay_skip = None;
        self.audio_bytes = 0;
        self.seek_target = (!target.is_zero()).then_some(target);
        self.checking_start = self.preroll_tracks.is_some();
        self.lease
            .set_read_deadline(Some(Instant::now() + LOAD_TIMEOUT));
        let result = if target.is_zero() && self.checking_start {
            // Seeking to the first video keyframe can skip the audio that precedes it.
            (self.reopen)().map(|demuxer| {
                self.demuxer = demuxer;
                Duration::ZERO
            })
        } else {
            self.demuxer.seek(target)
        };
        self.lease.set_read_deadline(None);
        result
    }

    fn metadata(&self) -> Option<&Metadata> {
        self.demuxer.metadata()
    }

    fn take_stream_update(&mut self) -> Option<StreamInfo> {
        self.update.take()
    }
}

/// eframe's painter owns the registered object and deletes it with a current context at exit.
/// The app only borrows its handle to replace the pixel data, including across selection changes.
struct GlowTexture {
    native: glow::Texture,
    id: TextureId,
    storage: [u32; 2],
    internal: u32,
    format: u32,
}

impl GlowTexture {
    fn formats(gl: &glow::Context) -> Result<(u32, u32), String> {
        if !gl.version().is_embedded {
            Ok((glow::RGBA8, glow::BGRA))
        } else if gl.version().major >= 3 {
            Ok((glow::RGBA8, glow::RGBA))
        } else if gl
            .supported_extensions()
            .contains("GL_EXT_texture_format_BGRA8888")
        {
            Ok((glow::BGRA, glow::BGRA))
        } else if gl
            .supported_extensions()
            .contains("GL_APPLE_texture_format_BGRA8888")
        {
            Ok((glow::RGBA, glow::BGRA))
        } else {
            Err("Video requires BGRA textures or OpenGL ES 3".to_owned())
        }
    }

    fn upload(
        slot: &mut Option<Self>,
        frame: &mut eframe::Frame,
        pixels: &Pixels,
    ) -> Result<(), String> {
        let gl = frame
            .gl()
            .ok_or_else(|| "Video requires the Glow renderer".to_owned())?;
        // App::ui runs on the window thread with this context current.
        let texture = match slot {
            Some(texture) => texture,
            None => {
                let (internal, format) = Self::formats(gl)?;
                let native = unsafe { gl.create_texture() }?;
                let id = frame.register_native_glow_texture(native);
                slot.insert(Self {
                    native,
                    id,
                    storage: [0, 0],
                    internal,
                    format,
                })
            }
        };
        let gl = frame.gl().unwrap();
        let [width, height] = pixels.size.map(|size| size as i32);
        unsafe {
            let previous = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            // egui sets UNPACK_ALIGNMENT to 1 for its own uploads, otherwise GL defaults to 4;
            // our tightly packed BGRA rows satisfy both. Neither renderer uses unpack buffers,
            // row-length offsets or skip parameters.
            gl.bind_texture(glow::TEXTURE_2D, Some(texture.native));
            let data = glow::PixelUnpackData::Slice(Some(&pixels.bgra));
            if texture.storage == pixels.size {
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    width,
                    height,
                    texture.format,
                    glow::UNSIGNED_BYTE,
                    data,
                );
            } else {
                if texture.storage == [0, 0] {
                    for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::LINEAR as i32);
                    }
                    for param in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::CLAMP_TO_EDGE as i32);
                    }
                    if texture.format == glow::RGBA && texture.internal == glow::RGBA8 {
                        // GLES 3 can reinterpret BGRA bytes as RGBA and swizzle at sampling time.
                        gl.tex_parameter_i32(
                            glow::TEXTURE_2D,
                            glow::TEXTURE_SWIZZLE_R,
                            glow::BLUE as i32,
                        );
                        gl.tex_parameter_i32(
                            glow::TEXTURE_2D,
                            glow::TEXTURE_SWIZZLE_B,
                            glow::RED as i32,
                        );
                    }
                }
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    texture.internal as i32,
                    width,
                    height,
                    0,
                    texture.format,
                    glow::UNSIGNED_BYTE,
                    data,
                );
                texture.storage = pixels.size;
            }
            gl.bind_texture(glow::TEXTURE_2D, previous);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use alhazen_core::demux::Codec;

    use super::*;

    fn wait_for(check: impl FnMut() -> bool) {
        wait_for_within(Duration::from_secs(4), check);
    }

    fn wait_for_within(limit: Duration, mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + limit;
        while !check() {
            assert!(
                Instant::now() < deadline,
                "playback worker did not make progress"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    // A 32x32 red VP8 keyframe.
    const VP8_FRAME: &[u8] = b"\x10\x03\x00\x9d\x01\x2a\x20\x00\x20\x00\x00\x47\x08\x85\x85\x88\
        \x99\x84\x88\x02\x02\x02\x75\xaa\x03\xf8\x03\xfa\x02\x08\x59\x2e\x90\
        \x70\xfe\xfd\x6e\xf3\xff\xe4\x6f\xe3\xe7\x46\xff\xc8\xe3\xff\xfc\x4a\
        \x9e\xe3\x89\xe3\xff\xfc\x46\x80";

    type Gate = (mpsc::Sender<()>, mpsc::Receiver<()>);

    struct TestVideo {
        streams: [StreamInfo; 1],
        read_gate: Option<Gate>,
        seek_gate: Option<Gate>,
        block_after_first: bool,
        first: bool,
        first_pts: Duration,
        tail: Option<Duration>,
        tail_sent: bool,
    }

    impl Default for TestVideo {
        fn default() -> Self {
            let mut stream = StreamInfo::new(1, StreamKind::Video, Codec::Vp8);
            stream.width = 32;
            stream.height = 32;
            Self {
                streams: [stream],
                read_gate: None,
                seek_gate: None,
                block_after_first: false,
                first: true,
                first_pts: Duration::ZERO,
                tail: None,
                tail_sent: false,
            }
        }
    }

    fn block_at(gate: &mut Option<Gate>) {
        if let Some((started, resume)) = gate.take() {
            started.send(()).unwrap();
            let _ = resume.recv();
        }
    }

    impl Demuxer for TestVideo {
        fn streams(&self) -> &[StreamInfo] {
            &self.streams
        }

        fn next_packet(&mut self) -> alhazen_core::Result<Option<Packet>> {
            if !self.first || !self.block_after_first {
                block_at(&mut self.read_gate);
            }
            let pts = if std::mem::take(&mut self.first) {
                Some(self.first_pts)
            } else if !std::mem::replace(&mut self.tail_sent, true) {
                self.tail
            } else {
                None
            };
            Ok(pts.map(|pts| Packet {
                stream: 1,
                pts,
                keyframe: true,
                data: VP8_FRAME.to_vec(),
                generation: 0,
            }))
        }

        fn seek(&mut self, target: Duration) -> alhazen_core::Result<Duration> {
            self.read_gate = self.seek_gate.take();
            self.first = true;
            self.tail_sent = false;
            Ok(target)
        }
    }

    fn test_session(
        lease: FileLease,
        video: TestVideo,
        bounds: (u32, u32),
    ) -> Result<Session, String> {
        let demuxer =
            TrackedDemuxer::new(Box::new(video), || Ok(Box::<TestVideo>::default()), lease)?;
        Session::with_demuxer(demuxer, bounds, Rotation::None, false)
    }

    #[test]
    fn subsequent_video_decodes_while_old_demuxer_is_still_blocked() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some((started, stop_waiting)));
        let old = Path::new("stalled.webm");
        let new = Path::new("next.webm");
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            let read_gate = if &*lease.path == old {
                gate.lock().unwrap().take()
            } else {
                None
            };
            test_session(
                lease,
                TestVideo {
                    read_gate,
                    ..Default::default()
                },
                bounds,
            )
        })?;
        playback.open(old, false);
        blocked.recv_timeout(Duration::from_secs(4))?;
        playback.open(new, false);
        wait_for(|| {
            playback.poll();
            playback
                .mailbox
                .state
                .lock()
                .unwrap()
                .output
                .frame
                .is_some()
        });
        assert!(
            playback.holds_file(old),
            "stalled file must still be protected"
        );
        resume.send(())?;
        wait_for(|| !playback.holds_file(old));
        Ok(())
    }

    #[test]
    fn paused_input_resumes_for_seek_and_cancels_on_close() -> anyhow::Result<()> {
        for close in [false, true] {
            let mailbox = Arc::new(Mailbox::default());
            mailbox.state.lock().unwrap().pause_input = true;
            let lease = FileLease {
                mailbox: Arc::clone(&mailbox),
                media: 0,
                path: Arc::from(Path::new("paused.mkv")),
            };
            let (done, result) = mpsc::channel();
            thread::spawn(move || {
                let _ = done.send(lease.wait_for_input(false));
            });
            assert!(matches!(
                result.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            {
                let mut state = mailbox.state.lock().unwrap();
                if close {
                    state.select(Selection::Close, false);
                } else {
                    state.seek(Seek::By(5.), false, false);
                }
                mailbox.notify(&mut state);
            }
            assert_eq!(result.recv_timeout(Duration::from_secs(2))?.is_err(), close);
        }
        Ok(())
    }

    #[test]
    fn subsequent_video_decodes_while_old_probe_is_still_blocked() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some(stop_waiting));
        let old = Path::new("stalled.webm");
        let new = Path::new("next.webm");
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            if &*lease.path == old {
                let receiver = gate.lock().unwrap().take().unwrap();
                started.send(()).unwrap();
                let _ = receiver.recv();
                return Err("stale probe error".into());
            }
            test_session(lease, TestVideo::default(), bounds)
        })?;
        playback.open(old, false);
        blocked.recv_timeout(Duration::from_secs(4))?;
        for _ in 0..MAX_OPEN_FILES {
            playback.open(old, false);
            wait_for(|| {
                let state = playback.mailbox.state.lock().unwrap();
                !state.dirty && state.selection.is_some()
            });
        }
        playback.open(new, false);
        wait_for(|| {
            playback
                .mailbox
                .state
                .lock()
                .unwrap()
                .output
                .frame
                .is_some()
        });
        assert!(playback.holds_file(old));
        resume.send(())?;
        wait_for(|| !playback.holds_file(old));
        playback.poll();
        assert!(matches!(
            playback.status(),
            VideoStatus::Paused | VideoStatus::Ended
        ));
        Ok(())
    }

    #[test]
    fn reselecting_a_probing_video_reopens_it_after_the_old_read_returns() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some(stop_waiting));
        let path = Path::new("slow.webm");
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            if let Some(receiver) = gate.lock().unwrap().take() {
                started.send(()).unwrap();
                let _ = receiver.recv();
                return Err("old open was superseded".into());
            }
            test_session(lease, TestVideo::default(), bounds)
        })?;
        playback.open(path, false);
        blocked.recv_timeout(Duration::from_secs(4))?;
        playback.close();
        playback.open(path, false);
        wait_for(|| {
            let state = playback.mailbox.state.lock().unwrap();
            !state.dirty && state.selection.is_some()
        });
        resume.send(())?;
        wait_for(|| {
            playback.poll();
            matches!(playback.status(), VideoStatus::Paused | VideoStatus::Ended)
                && playback.has_pending_frame()
        });
        Ok(())
    }

    fn webm_with_audio_lead_in(with_video: bool) -> Vec<u8> {
        webm_with_track_times(0..512, 512..512 + i16::from(with_video))
    }

    fn webm_with_track_times(
        mut audio: std::ops::Range<i16>,
        mut video: std::ops::Range<i16>,
    ) -> Vec<u8> {
        fn element(id: &[u8], payload: &[u8], out: &mut Vec<u8>) {
            out.extend_from_slice(id);
            if payload.len() < 127 {
                out.push(0x80 | payload.len() as u8);
            } else {
                out.extend_from_slice(&(0x4000 | payload.len() as u16).to_be_bytes());
            }
            out.extend_from_slice(payload);
        }

        let mut webm = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm".to_vec();
        let mut segment = Vec::new();
        let tracks = b"\xae\x95\xd7\x81\x01\x83\x81\x01\x86\x85V_VP8\
            \xe0\x86\xb0\x81\x20\xba\x81\x20\
            \xae\xaf\xd7\x81\x02\x83\x81\x02\x86\x86A_OPUS\
            \x63\xa2\x93OpusHead\x01\x01\x00\x00\x80\xbb\x00\x00\x00\x00\x00\
            \xe1\x89\xb5\x84\x47\x3b\x80\x00\x9f\x81\x01";
        element(b"\x16\x54\xae\x6b", tracks, &mut segment);
        let mut cluster = b"\xe7\x81\x00".to_vec();
        while !audio.is_empty() || !video.is_empty() {
            if !audio.is_empty() && (video.is_empty() || audio.start <= video.start) {
                let [hi, lo] = (audio.next().unwrap() * 20).to_be_bytes();
                // Decodable 20 ms Opus silence.
                element(
                    b"\xa3",
                    &[0x82, hi, lo, 0x80, 0xf8, 0xff, 0xfe],
                    &mut cluster,
                );
            } else {
                let [hi, lo] = (video.next().unwrap() * 20).to_be_bytes();
                let mut block = vec![0x81, hi, lo, 0x80];
                block.extend_from_slice(VP8_FRAME);
                element(b"\xa3", &block, &mut cluster);
            }
        }
        element(b"\x1f\x43\xb6\x75", &cluster, &mut segment);
        element(b"\x18\x53\x80\x67", &segment, &mut webm);
        webm
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn silent_playback_reads_first_picture_without_scanning_for_delayed_audio() -> anyhow::Result<()>
    {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("silent.webm");
        std::fs::write(&path, webm_with_track_times(110..130, 0..130))?;
        let (tracked, _) = open_video(FileLease {
            mailbox: Arc::default(),
            media: 0,
            path: Arc::from(path.as_path()),
        })
        .map_err(anyhow::Error::msg)?;
        let first = tracked.without_audio_preroll().next_packet()?.unwrap();
        assert_eq!((first.stream, first.pts), (1, Duration::ZERO));
        assert_eq!(first.data, VP8_FRAME);
        Ok(())
    }

    #[test]
    fn silent_recovery_reopens_the_original_file_even_if_its_path_was_replaced()
    -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let path: Arc<Path> = Arc::from(folder.path().join("clip.webm").as_path());
        std::fs::write(&path, webm_with_track_times(0..0, 0..12))?;
        let source = LocalVideoSource::open(Arc::clone(&path))?;
        std::fs::rename(&path, folder.path().join("original.webm"))?;
        std::fs::write(&path, b"replacement")?;
        let mailbox = Arc::new(Mailbox::default());
        let media = {
            let mut state = mailbox.state.lock().unwrap();
            state.reopen_at(source, Duration::from_millis(100), true);
            state.generation.media
        };
        let session = Session::open(
            FileLease {
                mailbox,
                media,
                path,
            },
            (32, 32),
        )
        .map_err(anyhow::Error::msg)?;
        session.player.seek(Duration::from_millis(100));
        session.player.play();
        wait_for(|| {
            session
                .player
                .current_frame()
                .is_some_and(|frame| frame.pts() >= Duration::from_millis(100))
        });
        Ok(())
    }

    #[test]
    fn short_audio_reaches_video_eof_without_reopening() -> anyhow::Result<()> {
        playback_with_audio_track(0..50, true)
    }

    #[test]
    fn delayed_audio_advances_the_video_clock_and_preserves_the_track() -> anyhow::Result<()> {
        // 110 video packets precede audio, more than the video pipeline can queue.
        playback_with_audio_track(110..130, false)
    }

    fn playback_with_audio_track(
        audio: std::ops::Range<i16>,
        expect_eof: bool,
    ) -> anyhow::Result<()> {
        use alhazen_core::audio::{AudioOutputConfig, NullOutput};

        let folder = tempfile::tempdir()?;
        let path = folder.path().join("audio.webm");
        std::fs::write(&path, webm_with_track_times(audio, 0..130))?;
        let lease = FileLease {
            mailbox: Arc::new(Mailbox {
                state: Mutex::new(Exchange {
                    playing: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            media: 0,
            path: Arc::from(path.as_path()),
        };
        let (demuxer, _) = open_video(lease).map_err(anyhow::Error::msg)?;
        let device = NullOutput::new(48_000, 2);
        let player = Player::open_with_demuxer(
            Box::new(demuxer),
            true,
            PlayerConfig {
                audio_output: AudioOutputConfig::Null(Arc::clone(&device)),
                registry: Some(Arc::new(
                    alhazen_core::backend::Registry::empty_with_native(),
                )),
                ..Default::default()
            },
        )?;
        assert!(player.has_audio());
        player.play();
        // Loaded CI machines play this slower than real time, so limit the wait for each new
        // picture rather than for the whole clip.
        const STALL_TIMEOUT: Duration = Duration::from_secs(4);
        let mut last_frame = Duration::ZERO;
        let mut deadline = Instant::now() + STALL_TIMEOUT;
        loop {
            let _ = device.pull(960);
            if let Some(frame) = player.current_frame()
                && frame.pts() > last_frame
            {
                last_frame = frame.pts();
                deadline = Instant::now() + STALL_TIMEOUT;
            }
            let state = player.state();
            assert!(!matches!(state, PlayerState::Error(_)), "{state:?}");
            let position = player.position();
            if expect_eof {
                if state == PlayerState::Ended {
                    break;
                }
            } else if position >= Duration::from_millis(2400) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "playback stalled: {state:?} at {position:?}, last picture {last_frame:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        if expect_eof {
            assert!(last_frame >= Duration::from_millis(2400), "{last_frame:?}");
        }
        Ok(())
    }

    #[test]
    fn audio_only_packets_with_a_declared_video_track_are_a_playback_error() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("audio-with-empty-video.webm");
        std::fs::write(&path, webm_with_audio_lead_in(false))?;
        let mut player = Playback::new(egui::Context::default())?;
        player.open(&path, true);
        wait_for(|| {
            player.poll();
            if let VideoStatus::Error(message) = player.status() {
                assert!(
                    message.contains("No video frames could be decoded"),
                    "{message}"
                );
                true
            } else {
                assert_ne!(player.status(), &VideoStatus::Ended);
                false
            }
        });
        Ok(())
    }

    #[test]
    fn stalled_probe_expires_even_without_a_new_selection() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some(stop_waiting));
        let path = Path::new("stalled.webm");
        let mut playback = Playback::spawn(egui::Context::default(), move |_lease, _| {
            let receiver = gate.lock().unwrap().take().unwrap();
            started.send(()).unwrap();
            let _ = receiver.recv();
            Err("late probe result".into())
        })?;
        playback.open(path, true);
        blocked.recv_timeout(Duration::from_secs(4))?;
        playback.load_deadline.as_mut().unwrap().until = Instant::now();
        playback.poll();
        let expired = VideoStatus::Error("Video startup timed out".into());
        assert_eq!(playback.status(), &expired);
        assert!(playback.holds_file(path));
        resume.send(())?;
        wait_for(|| !playback.holds_file(path));
        playback.poll();
        assert_eq!(playback.status(), &expired);
        Ok(())
    }

    #[test]
    fn stalled_first_packet_expires_after_worker_reports_loading() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some((started, stop_waiting)));
        let path = Path::new("stalled-first-packet.webm");
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            test_session(
                lease,
                TestVideo {
                    read_gate: gate.lock().unwrap().take(),
                    ..Default::default()
                },
                bounds,
            )
        })?;
        playback.open(path, true);
        blocked.recv_timeout(Duration::from_secs(4))?;
        wait_for(|| {
            playback.mailbox.state.lock().unwrap().output.status == Some(VideoStatus::Loading)
        });

        playback.load_deadline.as_mut().unwrap().until = Instant::now();
        playback.poll();
        let expired = VideoStatus::Error("Video startup timed out".into());
        assert_eq!(playback.status(), &expired);
        assert!(playback.holds_file(path));

        resume.send(())?;
        wait_for(|| !playback.holds_file(path));
        playback.poll();
        assert_eq!(playback.status(), &expired);
        Ok(())
    }

    #[test]
    fn stalled_seek_times_out_and_does_not_block_the_next_video() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some((started, stop_waiting)));
        let path = Path::new("stalled-seek.webm");
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            let video = if &*lease.path == path {
                TestVideo {
                    seek_gate: gate.lock().unwrap().take(),
                    tail: Some(Duration::from_secs(60)),
                    ..Default::default()
                }
            } else {
                TestVideo::default()
            };
            test_session(lease, video, bounds)
        })?;
        playback.open(path, true);
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Playing
                && playback
                    .mailbox
                    .state
                    .lock()
                    .unwrap()
                    .output
                    .frame
                    .is_some()
        });

        playback.seek_relative(30.0, true);
        blocked.recv_timeout(Duration::from_secs(4))?;
        playback.load_deadline.as_mut().unwrap().until = Instant::now();
        playback.poll();
        assert_eq!(
            playback.status(),
            &VideoStatus::Error("Video seek timed out".into())
        );

        playback.open(Path::new("next.webm"), false);
        wait_for(|| {
            playback.poll();
            playback
                .mailbox
                .state
                .lock()
                .unwrap()
                .output
                .frame
                .is_some()
        });
        assert!(playback.holds_file(path));
        resume.send(())?;
        wait_for(|| !playback.holds_file(path));
        Ok(())
    }

    #[test]
    fn stalled_read_times_out_even_while_backend_reports_playing() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some((started, stop_waiting)));
        let path = Path::new("stalled-during-playback.webm");
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            test_session(
                lease,
                TestVideo {
                    read_gate: gate.lock().unwrap().take(),
                    block_after_first: true,
                    ..Default::default()
                },
                bounds,
            )
        })?;
        playback.open(path, true);
        blocked.recv_timeout(Duration::from_secs(4))?;
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Playing
                && playback
                    .mailbox
                    .state
                    .lock()
                    .unwrap()
                    .output
                    .frame
                    .is_some()
        });
        playback.mailbox.state.lock().unwrap().read_deadline = Some(Instant::now());
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Error("Video file read timed out".into())
        });
        assert!(playback.holds_file(path));
        resume.send(())?;
        wait_for(|| !playback.holds_file(path));
        Ok(())
    }

    #[test]
    fn paused_seek_can_wait_for_a_picture_ahead_of_the_clock() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some((started, stop_waiting)));
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            test_session(
                lease,
                TestVideo {
                    seek_gate: gate.lock().unwrap().take(),
                    tail: Some(Duration::from_secs(60)),
                    ..Default::default()
                },
                bounds,
            )
        })?;
        playback.open(Path::new("paused.webm"), false);
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Paused
        });

        playback.seek_relative(5.0, false);
        blocked.recv_timeout(Duration::from_secs(4))?;
        wait_for(|| {
            playback
                .mailbox
                .state
                .lock()
                .unwrap()
                .output
                .status
                .is_some()
        });
        playback.load_deadline.as_mut().unwrap().until = Instant::now();
        playback.poll();
        assert_eq!(playback.status(), &VideoStatus::Paused);
        resume.send(())?;
        playback.set_playing(true);
        wait_for(|| {
            playback.poll();
            matches!(playback.status(), VideoStatus::Playing | VideoStatus::Ended)
        });
        Ok(())
    }

    #[test]
    fn late_paused_seek_frame_stops_demux_without_a_second_status_update() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some((started, stop_waiting)));
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            test_session(
                lease,
                TestVideo {
                    seek_gate: gate.lock().unwrap().take(),
                    tail: Some(Duration::from_secs(60)),
                    ..Default::default()
                },
                bounds,
            )
        })?;
        playback.open(Path::new("paused.webm"), false);
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Paused && playback.has_pending_frame()
        });

        playback.seek(Seek::To(0.0), false);
        blocked.recv_timeout(Duration::from_secs(4))?;
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Paused
        });
        {
            let state = playback.mailbox.state.lock().unwrap();
            assert!(state.output.frame.is_none() && !state.pause_input);
        }
        resume.send(())?;
        wait_for(|| {
            let state = playback.mailbox.state.lock().unwrap();
            state.output.frame.is_some() && state.pause_input
        });
        assert!(
            playback
                .mailbox
                .state
                .lock()
                .unwrap()
                .output
                .status
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn paused_seek_into_lead_in_keeps_the_first_picture() -> anyhow::Result<()> {
        let (started, blocked) = mpsc::channel();
        let (resume, stop_waiting) = mpsc::channel();
        let gate = Mutex::new(Some((started, stop_waiting)));
        let mut playback = Playback::spawn(egui::Context::default(), move |lease, bounds| {
            test_session(
                lease,
                TestVideo {
                    seek_gate: gate.lock().unwrap().take(),
                    first_pts: Duration::from_millis(10_240),
                    tail: Some(Duration::from_secs(60)),
                    ..Default::default()
                },
                bounds,
            )
        })?;
        playback.open(Path::new("lead-in.webm"), false);
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Paused && playback.has_pending_frame()
        });

        playback.seek(Seek::To(5.0), false);
        blocked.recv_timeout(Duration::from_secs(4))?;
        wait_for(|| {
            playback.poll();
            playback.status() == &VideoStatus::Paused
        });
        assert_eq!(playback.position, Duration::from_secs(5));

        // No new frame can arrive until the demuxer is released. The preview must still
        // contain the decoded red pixels, rather than only reporting a paused status.
        let preview = playback.mailbox.state.lock().unwrap().output.frame.take();
        let preview = preview.expect("paused lead-in lost the first picture");
        let [blue, green, red, alpha] = <[u8; 4]>::try_from(&preview.bgra[..4])?;
        assert!(red > 220 && blue < 32 && green < 32 && alpha == 255);

        // Simulate the UI taking and uploading the picture; the next seek must preserve
        // the already visible preview, but a seek to its timestamp must clear it.
        playback.visible = Some(preview.picture);
        playback.seek_relative(-1.0, false);
        assert!(playback.visible.is_some());
        playback.seek(Seek::To(10.24), false);
        assert!(playback.visible.is_none());

        playback.visible = Some(preview.picture);
        playback.open(Path::new("next.webm"), false);
        assert!(playback.visible.is_none());
        resume.send(())?;
        Ok(())
    }

    #[test]
    fn video_prefeed_replays_every_lead_in_packet_in_order() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("long-lead-in.webm");
        let renamed = folder.path().join("renamed.webm");
        std::fs::write(&path, webm_with_audio_lead_in(true))?;
        let (mut tracked, _) = open_video(FileLease {
            mailbox: Arc::default(),
            media: 0,
            path: Arc::from(path.as_path()),
        })
        .map_err(anyhow::Error::msg)?;
        std::fs::rename(&path, &renamed)?;
        std::fs::write(&path, b"replacement")?;
        for rewind in [false, true] {
            if rewind {
                assert_eq!(tracked.seek(Duration::ZERO)?, Duration::ZERO);
            }
            let source = LocalVideoSource::open(Arc::from(renamed.as_path()))?;
            let mut original =
                NativeBackend.open_demuxer(ContainerFormat::Matroska, Box::new(source))?;
            let first_video = tracked.next_packet()?.expect("prefed video");
            assert_eq!(first_video.stream, 1);
            for i in 0..512 {
                let want = original.next_packet()?.expect("original audio packet");
                let got = tracked.next_packet()?.expect("replayed audio packet");
                assert_eq!(got.stream, 2);
                assert_eq!(got.pts, Duration::from_millis(i * 20));
                assert_eq!(got.pts, want.pts);
                assert_eq!(got.data, want.data);
            }
            let expected_video = original.next_packet()?.expect("original video packet");
            assert_eq!(first_video.pts, expected_video.pts);
            assert_eq!(first_video.data, expected_video.data);
            assert!(
                tracked.next_packet()?.is_none(),
                "prefed video must not be sent twice"
            );
        }
        Ok(())
    }

    #[test]
    fn large_audio_lead_in_does_not_prevent_decoding_the_first_video_frame() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("long-lead-in.webm");
        std::fs::write(&path, webm_with_audio_lead_in(true))?;
        let mut player = Playback::new(egui::Context::default())?;
        player.open(&path, true);
        // The first picture is timestamped after the 10.24s audio lead-in.
        wait_for_within(Duration::from_secs(14), || {
            player.poll();
            assert!(
                !matches!(player.status(), VideoStatus::Error(_)),
                "{:?}",
                player.status()
            );
            // Check that the clip actually presented a frame, not just left Loading.
            player.mailbox.state.lock().unwrap().output.frame.is_some()
        });
        Ok(())
    }

    #[test]
    fn an_open_and_seek_never_publish_a_superseded_frame_or_eof() {
        let mut exchange = Exchange::default();
        exchange.select(Selection::Open("first.webm".into()), true);
        let first = exchange.generation;
        exchange.select(Selection::Open("second.webm".into()), true);
        let before_seek = exchange.generation;
        exchange.seek(Seek::To(2.0), false, false);
        let current = exchange.generation;
        let sample = |byte| Output {
            status: Some(VideoStatus::Ended),
            frame: Some(Pixels {
                size: [1, 1],
                picture: Picture {
                    size: [1, 1],
                    rotation: Rotation::None,
                    first_pts: None,
                },
                bgra: Arc::new([byte, 0, 0, 255]),
            }),
            ..Default::default()
        };
        assert!(!exchange.publish(first, sample(10)));
        assert!(!exchange.publish(before_seek, sample(20)));
        assert!(exchange.output.status.is_none());
        assert!(exchange.output.frame.is_none());
        assert!(exchange.publish(current, sample(30)));
        assert_eq!(exchange.output.frame.unwrap().bgra[0], 30);
    }

    #[test]
    fn polling_eof_leaves_the_final_picture_for_presentation() -> anyhow::Result<()> {
        let mut playback = Playback::new(egui::Context::default())?;
        let mut state = playback.mailbox.state.lock().unwrap();
        let generation = state.generation;
        state.publish(
            generation,
            Output {
                status: Some(VideoStatus::Ended),
                frame: Some(Pixels {
                    size: [1, 1],
                    picture: Picture {
                        size: [1, 1],
                        rotation: Rotation::None,
                        first_pts: None,
                    },
                    bgra: Arc::new([0, 0, 255, 255]),
                }),
                ..Default::default()
            },
        );
        drop(state);

        playback.poll();
        assert_eq!(playback.status(), &VideoStatus::Ended);
        assert!(playback.has_pending_frame());
        let frame = playback.mailbox.state.lock().unwrap().output.frame.take();
        assert_eq!(&*frame.unwrap().bgra, &[0, 0, 255, 255]);
        assert!(!playback.has_pending_frame());
        Ok(())
    }

    #[test]
    fn close_replaces_an_open_that_the_worker_has_not_taken() {
        let mut exchange = Exchange::default();
        exchange.select(Selection::Open("first.webm".into()), true);
        exchange.select(Selection::Open("second.webm".into()), true);
        exchange.select(Selection::Close, false);
        assert!(matches!(exchange.selection.take(), Some(Selection::Close)));
        assert!(exchange.held_files.is_empty());
    }

    #[test]
    fn empty_video_track_reports_a_terminal_error_without_a_frame() -> anyhow::Result<()> {
        // EBML header, Segment, one VP9 TrackEntry (32x32), then a Cluster with only a Timestamp.
        const WEBM: &[u8] = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\
            \x18\x53\x80\x67\xa4\
            \x16\x54\xae\x6b\x97\xae\x95\xd7\x81\x01\x83\x81\x01\x86\x85V_VP9\
            \xe0\x86\xb0\x81\x20\xba\x81\x20\
            \x1f\x43\xb6\x75\x83\xe7\x81\x00";
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("empty.webm");
        std::fs::write(&path, WEBM)?;
        let mut playback = Playback::new(egui::Context::default())?;
        playback.open(&path, false);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            playback.poll();
            match playback.status() {
                VideoStatus::Error(error) => {
                    assert_eq!(error, "No video frames could be decoded");
                    assert!(playback.texture().is_none());
                    break;
                }
                VideoStatus::Ended => panic!("an empty track must not advance as normal EOF"),
                status => assert!(Instant::now() < deadline, "last status: {status:?}"),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn bounds_are_physical_pixels_and_limit_large_and_empty_views() {
        assert_eq!(
            physical_bounds(egui::vec2(201.25, 400.0), 1.5, 512),
            (302, 512)
        );
        assert_eq!(physical_bounds(egui::Vec2::ZERO, 2.0, 4096), (1, 1));
    }

    #[test]
    fn batched_seeks_compose_and_clamp_to_media() {
        let duration = Some(Duration::from_secs(20));
        let position = Duration::from_secs(7);
        assert_eq!(Seek::By(-8.0).target(position, duration), Duration::ZERO);
        assert_eq!(
            Seek::To(18.0)
                .followed_by(Seek::By(3.0))
                .target(position, duration),
            Duration::from_secs(20),
        );
        assert_eq!(
            Seek::By(8.0)
                .followed_by(Seek::To(3.0))
                .target(position, duration),
            Duration::from_secs(3),
        );
    }
}
