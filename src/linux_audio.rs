//! Playback on Linux without a link-time dependency on ALSA.

use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::io;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use alhazen_core::audio::{AudioOutputConfig, NullOutput};
use libloading::Library;

const RATE: c_uint = 48_000;
const CHANNELS: u16 = 2;
const LATENCY_US: c_uint = 40_000;
// ALSA negotiates the nearest buffer size. Reject unusually large ones so that
// already-submitted samples don't keep playing long after a pause or seek.
const MAX_BUFFER_FRAMES: c_ulong = (RATE / 10) as c_ulong;
const WAIT_MS: c_int = 20;
const RETRY_DELAY: Duration = Duration::from_millis(2);
const RESUME_TIMEOUT: Duration = Duration::from_millis(100);
const STALL_TIMEOUT: Duration = Duration::from_secs(1);
const OPEN_TIMEOUT: Duration = Duration::from_millis(750);
static OPEN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

// Constants from ALSA's public pcm.h ABI.
const PLAYBACK: c_int = 0;
const NONBLOCK: c_int = 1;
const RW_INTERLEAVED: c_int = 3;
#[cfg(target_endian = "little")]
const FLOAT_NATIVE: c_int = 14;
#[cfg(target_endian = "big")]
const FLOAT_NATIVE: c_int = 15;

type Handle = *mut c_void;

struct Alsa {
    open: unsafe extern "C" fn(*mut Handle, *const c_char, c_int, c_int) -> c_int,
    close: unsafe extern "C" fn(Handle) -> c_int,
    set_params: unsafe extern "C" fn(Handle, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int,
    get_params: unsafe extern "C" fn(Handle, *mut c_ulong, *mut c_ulong) -> c_int,
    wait: unsafe extern "C" fn(Handle, c_int) -> c_int,
    delay: unsafe extern "C" fn(Handle, *mut c_long) -> c_int,
    write: unsafe extern "C" fn(Handle, *const c_void, c_ulong) -> c_long,
    prepare: unsafe extern "C" fn(Handle) -> c_int,
    resume: unsafe extern "C" fn(Handle) -> c_int,
    _library: Library,
}

impl Alsa {
    fn load() -> Result<Self, libloading::Error> {
        // SAFETY: This is the system ALSA SONAME. All symbols below have the
        // declared signatures in libasound's public ABI (frames are C longs).
        // The Library is retained until after the last call through a symbol.
        unsafe {
            let library = Library::new("libasound.so.2")?;
            Ok(Self {
                open: *library.get(b"snd_pcm_open\0")?,
                close: *library.get(b"snd_pcm_close\0")?,
                set_params: *library.get(b"snd_pcm_set_params\0")?,
                get_params: *library.get(b"snd_pcm_get_params\0")?,
                wait: *library.get(b"snd_pcm_wait\0")?,
                delay: *library.get(b"snd_pcm_delay\0")?,
                write: *library.get(b"snd_pcm_writei\0")?,
                prepare: *library.get(b"snd_pcm_prepare\0")?,
                resume: *library.get(b"snd_pcm_resume\0")?,
                _library: library,
            })
        }
    }
}

struct Pcm {
    handle: NonNull<c_void>,
    alsa: Alsa,
}

// SAFETY: ALSA PCM handles can move between threads. This handle has one
// owner, is never accessed concurrently, and is closed before libasound unloads.
unsafe impl Send for Pcm {}

impl Pcm {
    fn open(device: &CStr) -> Result<(Self, usize), String> {
        let alsa = Alsa::load().map_err(|error| format!("loading libasound.so.2: {error}"))?;
        let mut handle = ptr::null_mut();
        // SAFETY: `device` is nul-terminated and `handle` is writable for one pointer.
        status(unsafe { (alsa.open)(&mut handle, device.as_ptr(), PLAYBACK, NONBLOCK) })
            .map_err(|error| format!("opening ALSA PCM {device:?}: {error}"))?;
        let pcm = Self {
            handle: NonNull::new(handle).expect("snd_pcm_open succeeded without a handle"),
            alsa,
        };
        let mut buffer = 0;
        let mut period = 0;
        // SAFETY: The PCM is open and owned by `pcm`; the size outputs are writable.
        unsafe {
            status((pcm.alsa.set_params)(
                pcm.handle.as_ptr(),
                FLOAT_NATIVE,
                RW_INTERLEAVED,
                c_uint::from(CHANNELS),
                RATE,
                1, // Allow the default PCM's software resampling.
                LATENCY_US,
            ))
            .map_err(|error| format!("configuring ALSA PCM {device:?}: {error}"))?;
            status((pcm.alsa.get_params)(
                pcm.handle.as_ptr(),
                &mut buffer,
                &mut period,
            ))
            .map_err(|error| format!("reading ALSA PCM {device:?} buffer size: {error}"))?;
        }
        if buffer > MAX_BUFFER_FRAMES {
            return Err(format!(
                "ALSA PCM {device:?} negotiated a {buffer}-frame buffer (maximum {MAX_BUFFER_FRAMES})"
            ));
        }
        Ok((pcm, period as usize))
    }

    fn delay(&self) -> Duration {
        let mut frames = 0;
        // SAFETY: The handle is configured and `frames` is writable for one C long.
        if unsafe { (self.alsa.delay)(self.handle.as_ptr(), &mut frames) } < 0 {
            return Duration::ZERO;
        }
        frame_duration(frames.max(0) as usize)
    }

    fn write(&self, samples: &[f32]) -> c_long {
        // SAFETY: ALSA reads only complete stereo f32 frames from `samples`
        // during this nonblocking call; it does not retain the pointer.
        unsafe {
            (self.alsa.write)(
                self.handle.as_ptr(),
                samples.as_ptr().cast(),
                (samples.len() / usize::from(CHANNELS)) as c_ulong,
            )
        }
    }

    fn recover(&self, error: c_int, stop: &AtomicBool) -> io::Result<()> {
        match error {
            err if err == 0 || err == -libc::EAGAIN => thread::sleep(RETRY_DELAY),
            err if err == -libc::EINTR => {}
            err if err == -libc::EPIPE || err == -libc::ESTRPIPE => {
                if err == -libc::ESTRPIPE {
                    // snd_pcm_recover can retry resume forever. Try briefly,
                    // checking for shutdown, then re-prepare the PCM instead.
                    let deadline = Instant::now() + RESUME_TIMEOUT;
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        // SAFETY: The configured handle is exclusively owned by this worker.
                        let resumed = unsafe { (self.alsa.resume)(self.handle.as_ptr()) };
                        if resumed == 0 {
                            return Ok(());
                        }
                        if resumed != -libc::EAGAIN || Instant::now() >= deadline {
                            break;
                        }
                        thread::sleep(RETRY_DELAY);
                    }
                }
                // SAFETY: Re-preparing an open PCM is valid after underrun or suspend.
                status(unsafe { (self.alsa.prepare)(self.handle.as_ptr()) })?;
            }
            err => return status(err),
        }
        Ok(())
    }

    fn play(&mut self, output: &NullOutput, period: usize, stop: &AtomicBool) -> io::Result<()> {
        let mut samples = Vec::new();
        let mut written = 0;
        let mut next_unclocked = Instant::now();
        let period_time = frame_duration(period);
        let mut stalled_since = None;

        while !stop.load(Ordering::Relaxed) {
            if written == samples.len() {
                // SAFETY: The handle is configured and `WAIT_MS` is a finite timeout.
                let ready = unsafe { (self.alsa.wait)(self.handle.as_ptr(), WAIT_MS) };
                if ready <= 0 {
                    if ready < 0 {
                        self.recover(ready, stop)?;
                    }
                    check_stall(&mut stalled_since)?;
                    continue;
                }
                let delay = self.delay();
                if delay.is_zero() {
                    // A PCM such as ALSA's null plugin can always accept data
                    // but has no playback clock. Don't consume media at CPU speed.
                    thread::sleep(next_unclocked.saturating_duration_since(Instant::now()));
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                next_unclocked = Instant::now() + period_time;
                samples = output.render_realtime(period, delay);
                written = 0;
            }

            let frames = self.write(&samples[written..]);
            if frames > 0 {
                written += frames as usize * usize::from(CHANNELS);
                stalled_since = None;
            } else {
                self.recover(frames as c_int, stop)?;
                check_stall(&mut stalled_since)?;
            }
        }
        Ok(())
    }
}

impl Drop for Pcm {
    fn drop(&mut self) {
        // SAFETY: This is the sole owner; the library is still loaded. ALSA's
        // close drops queued samples rather than draining them.
        unsafe { (self.alsa.close)(self.handle.as_ptr()) };
    }
}

fn status(code: c_int) -> io::Result<()> {
    if code < 0 {
        Err(io::Error::from_raw_os_error(-code))
    } else {
        Ok(())
    }
}

fn frame_duration(frames: usize) -> Duration {
    Duration::from_secs_f64(frames as f64 / f64::from(RATE))
}

fn check_stall(since: &mut Option<Instant>) -> io::Result<()> {
    if since.get_or_insert_with(Instant::now).elapsed() >= STALL_TIMEOUT {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "ALSA PCM stopped accepting frames",
        ))
    } else {
        Ok(())
    }
}

struct OpenPermit(&'static AtomicBool);

impl Drop for OpenPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn open_pcm<T: Send + 'static>(
    in_progress: &'static AtomicBool,
    timeout: Duration,
    open: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    in_progress
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .map_err(|_| "ALSA PCM setup is already in progress".to_owned())?;
    let permit = OpenPermit(in_progress);
    // NONBLOCK does not bound plugin setup. Keep the permit with the worker
    // until a result is received or discarded, even if the caller times out.
    // A rendezvous channel ensures a late result is dropped by the worker,
    // not buffered where closing it could block the caller.
    let (sender, receiver) = mpsc::sync_channel(0);
    let worker = thread::Builder::new()
        .name("mihari-alsa-open".into())
        .spawn(move || drop(sender.send((open(), permit))))
        .map_err(|error| format!("starting ALSA PCM setup: {error}"))?;
    drop(worker);
    let (result, _permit) = receiver
        .recv_timeout(timeout)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => "ALSA PCM setup timed out".to_owned(),
            RecvTimeoutError::Disconnected => "ALSA PCM setup worker stopped".to_owned(),
        })?;
    result
}

pub(crate) struct LinuxAudio {
    pcm: Pcm,
    period: usize,
    output: Arc<NullOutput>,
}

impl LinuxAudio {
    pub(crate) fn open() -> Result<Self, String> {
        let (pcm, period) = open_pcm(&OPEN_IN_PROGRESS, OPEN_TIMEOUT, || Pcm::open(c"default"))?;
        Ok(Self {
            pcm,
            period,
            output: NullOutput::new(RATE, CHANNELS),
        })
    }

    pub(crate) fn output(&self) -> AudioOutputConfig {
        AudioOutputConfig::Null(self.output.clone())
    }

    /// Start after the player has attached its renderer to the output.
    pub(crate) fn start(self) -> io::Result<RunningAudio> {
        let Self {
            mut pcm,
            period,
            output,
        } = self;
        let on_spawn_failure = output.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name("mihari-alsa".into())
            .spawn(move || {
                if let Err(error) = pcm.play(&output, period, &stopping) {
                    output.simulate_device_loss();
                    eprintln!("Mihari audio output stopped: {error}");
                }
            })
            .inspect_err(|_| on_spawn_failure.simulate_device_loss())?;
        drop(worker); // Detach so closing a video never waits on ALSA.
        Ok(RunningAudio { stop })
    }
}

pub(crate) struct RunningAudio {
    stop: Arc<AtomicBool>,
}

impl Drop for RunningAudio {
    fn drop(&mut self) {
        // The worker owns the PCM and does the close off the GUI thread.
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_pcm_setup_times_out_and_holds_its_permit_until_cleanup() {
        static ATTEMPT: AtomicBool = AtomicBool::new(false);
        let wait = Duration::from_secs(2);
        let (started, starting) = mpsc::channel();
        let (release, stall) = mpsc::channel();
        let (closed, closing) = mpsc::channel();

        struct ReportClose(mpsc::Sender<thread::ThreadId>);

        impl Drop for ReportClose {
            fn drop(&mut self) {
                let _ = self.0.send(thread::current().id());
            }
        }

        let first = open_pcm(&ATTEMPT, Duration::from_millis(20), move || {
            started.send(thread::current().id()).unwrap();
            stall.recv().unwrap();
            Ok(ReportClose(closed))
        });
        assert_eq!(first.err().as_deref(), Some("ALSA PCM setup timed out"));
        let opener = starting.recv_timeout(wait).unwrap();

        let (second, competing) = mpsc::channel();
        let competitor = thread::spawn(move || {
            second
                .send(open_pcm(&ATTEMPT, wait * 2, || Ok(())))
                .unwrap();
        });
        assert_eq!(
            competing.recv_timeout(wait).unwrap().err().as_deref(),
            Some("ALSA PCM setup is already in progress")
        );
        competitor.join().unwrap();

        release.send(()).unwrap();
        assert_eq!(closing.recv_timeout(wait).unwrap(), opener);
        let deadline = Instant::now() + wait;
        while ATTEMPT.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "PCM setup permit was not released"
            );
            thread::sleep(RETRY_DELAY);
        }
        assert_eq!(open_pcm(&ATTEMPT, wait, || Ok(42)), Ok(42));
    }

    #[test]
    #[ignore = "requires libasound.so.2 and ALSA's null PCM"]
    fn alsa_null_accepts_a_stereo_period() {
        let (pcm, period) = Pcm::open(c"null").unwrap();
        assert!(period > 0);
        let samples = vec![0.25; period * usize::from(CHANNELS)];
        assert_eq!(pcm.write(&samples), period as c_long);
    }
}
