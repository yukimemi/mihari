use std::{
    borrow::Cow,
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

use eframe::egui::Context;

use crate::{album::PageSource, input::ImageAction, loader::decode_original};

pub(crate) struct Desktop {
    clipboard: Worker,
    folder: Worker,
}

impl Desktop {
    pub(crate) fn new(ctx: Context) -> io::Result<Self> {
        Ok(Self {
            clipboard: Worker::new(ctx.clone(), "clipboard-actions")?,
            folder: Worker::new(ctx, "file-manager-actions")?,
        })
    }

    pub(crate) fn submit(
        &mut self,
        action: ImageAction,
        source: PageSource,
        jpeg_xl: bool,
    ) -> String {
        let worker = match action {
            ImageAction::RevealFolder => &mut self.folder,
            _ => &mut self.clipboard,
        };
        worker.submit(action, source, jpeg_xl)
    }

    pub(crate) fn poll(&mut self) -> Option<String> {
        self.clipboard.poll().or_else(|| self.folder.poll())
    }
}

struct Worker {
    jobs: Sender<(ImageAction, PageSource, bool)>,
    results: Receiver<String>,
    busy: bool,
}

impl Worker {
    fn new(ctx: Context, name: &str) -> io::Result<Self> {
        let (jobs, requests) = mpsc::channel();
        let (finished, results) = mpsc::channel();
        thread::Builder::new().name(name.into()).spawn(move || {
            let mut clipboard = None;
            while let Ok((action, source, jpeg_xl)) = requests.recv() {
                let message = match perform(action, source, jpeg_xl, &mut clipboard) {
                    Ok(message) => message.to_owned(),
                    Err(error) => format!("Image action failed: {error}"),
                };
                if finished.send(message).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        })?;
        Ok(Self {
            jobs,
            results,
            busy: false,
        })
    }

    fn submit(&mut self, action: ImageAction, source: PageSource, jpeg_xl: bool) -> String {
        if self.busy {
            return "Image action still in progress".into();
        }
        if self.jobs.send((action, source, jpeg_xl)).is_err() {
            return "Image action worker stopped".into();
        }
        self.busy = true;
        "Working…".into()
    }

    fn poll(&mut self) -> Option<String> {
        if !self.busy {
            return None;
        }
        let message = match self.results.try_recv() {
            Ok(message) => message,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => "Image action worker stopped".into(),
        };
        self.busy = false;
        Some(message)
    }
}

fn clipboard(slot: &mut Option<arboard::Clipboard>) -> anyhow::Result<&mut arboard::Clipboard> {
    if slot.is_none() {
        *slot = Some(arboard::Clipboard::new()?);
    }
    Ok(slot.as_mut().unwrap())
}

fn local_path(source: PageSource) -> anyhow::Result<PathBuf> {
    match source {
        PageSource::File(path) => Ok(path),
        PageSource::Archive { .. } => anyhow::bail!("Archive images have no local file path"),
    }
}

fn desktop_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return Cow::Owned(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(drive) = text.strip_prefix(r"\\?\")
            && drive.as_bytes().get(1..3) == Some(b":\\")
        {
            return Cow::Borrowed(Path::new(drive));
        }
    }
    Cow::Borrowed(path)
}

fn perform(
    action: ImageAction,
    source: PageSource,
    jpeg_xl: bool,
    slot: &mut Option<arboard::Clipboard>,
) -> anyhow::Result<&'static str> {
    match action {
        ImageAction::CopyImage => {
            let image = decode_original(source, jpeg_xl)?;
            clipboard(slot)?.set_image(arboard::ImageData {
                width: image.width() as usize,
                height: image.height() as usize,
                bytes: Cow::Owned(image.into_raw()),
            })?;
            Ok("Copied image")
        }
        ImageAction::CopyPath => {
            let path = local_path(source)?;
            let path = desktop_path(&path);
            let text = path
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("Path is not valid Unicode"))?;
            clipboard(slot)?.set_text(text.to_owned())?;
            Ok("Copied image path")
        }
        ImageAction::RevealFolder => {
            let path = local_path(source)?;
            let directory = path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("No containing directory"))?;
            open_folder(directory)?;
            Ok("Opened containing folder")
        }
    }
}

fn open_folder(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(path.is_dir(), "Containing directory no longer exists");
    #[cfg(windows)]
    let program = "explorer.exe";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(any(windows, target_os = "macos")))]
    let program = "xdg-open";
    let status = Command::new(program)
        .arg(desktop_path(path).as_os_str())
        .status()?;
    // Explorer returns 1 even when it successfully opens a directory.
    anyhow::ensure!(
        status.success() || cfg!(windows) && status.code() == Some(1),
        "File manager exited with {status}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_preserve_spaces_and_unicode() {
        let path = Path::new("folder with spaces/画像.png");
        assert_eq!(desktop_path(path), path);
        #[cfg(windows)]
        {
            assert_eq!(
                desktop_path(Path::new(r"\\?\C:\folder with spaces\画像.png")),
                Path::new(r"C:\folder with spaces\画像.png")
            );
            assert_eq!(
                desktop_path(Path::new(r"\\?\UNC\server\share\画像.png")),
                Path::new(r"\\server\share\画像.png")
            );
        }
    }

    #[test]
    fn pending_folder_does_not_block_clipboard() {
        let (jobs, requests) = mpsc::channel();
        let (finished, results) = mpsc::channel();
        let mut desktop = Desktop {
            clipboard: Worker::new(Context::default(), "test-clipboard").unwrap(),
            folder: Worker {
                jobs,
                results,
                busy: false,
            },
        };
        let directory = tempfile::tempdir().unwrap();
        let source = PageSource::File(directory.path().join("missing.png"));
        assert_eq!(
            desktop.submit(ImageAction::RevealFolder, source.clone(), false),
            "Working…"
        );
        let (action, _, _) = requests.try_recv().unwrap();
        assert!(matches!(action, ImageAction::RevealFolder));
        assert_eq!(
            desktop.submit(ImageAction::CopyImage, source.clone(), false),
            "Working…"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let message = loop {
            if let Some(message) = desktop.poll() {
                break message;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Clipboard worker timed out"
            );
            thread::sleep(std::time::Duration::from_millis(1));
        };
        assert!(message.starts_with("Image action failed:"));
        assert_eq!(
            desktop.submit(ImageAction::RevealFolder, source, false),
            "Image action still in progress"
        );
        finished.send("Opened containing folder".into()).unwrap();
        assert_eq!(desktop.poll().as_deref(), Some("Opened containing folder"));
    }

    #[test]
    fn archive_images_decode_but_have_no_local_path() -> anyhow::Result<()> {
        use std::{fs::File, io::Write};
        use zip::{ZipWriter, write::SimpleFileOptions};

        let folder = tempfile::tempdir()?;
        let path = folder.path().join("archive.cbz");
        let mut zip = ZipWriter::new(File::create(&path)?);
        zip.start_file("画像.ppm", SimpleFileOptions::default())?;
        zip.write_all(b"P6\n1 1\n255\n\x11\x22\x33")?;
        drop(zip.finish()?);
        let album = crate::album::Album::open(&path, false)?;
        let source = album.source(&album.pages()[0]);
        let rgba = decode_original(source.clone(), false)?;
        assert_eq!(rgba.into_raw(), [17, 34, 51, 255]);
        for action in [ImageAction::CopyPath, ImageAction::RevealFolder] {
            let error = perform(action, source.clone(), false, &mut None).unwrap_err();
            assert!(error.to_string().contains("no local file path"));
        }
        assert!(open_folder(&folder.path().join("missing")).is_err());
        Ok(())
    }
}
