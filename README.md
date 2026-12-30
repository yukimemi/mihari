# Mihari

![Mihari](assets/logo.svg)

Mihari is a keyboard-driven image viewer and sorter with in-window video playback.

Prebuilt binaries for Windows (x86-64), macOS (Apple Silicon), and Linux (x86-64, glibc) are available on [GitHub Releases](https://github.com/yukimemi/mihari/releases/latest). No external player, FFmpeg executable, or NASM is needed at runtime.

To install from source, prepare the build dependencies before running `cargo install mihari --locked` or `cargo install --path . --locked` from a checkout. This also applies to manual self-updates of Cargo installs.

| Build target | Additional build prerequisites |
| --- | --- |
| Windows x86-64 | Put [NASM](https://www.nasm.us/) on `PATH` (for example, `scoop install nasm`). |
| Linux x86-64 | Install NASM. On Ubuntu/Debian: `sudo apt install nasm`. |
| macOS Apple Silicon | None. |

```powershell
cargo install mihari --locked
mihari 'D:\Pictures\Manga'
mihari 'D:\Pictures\Manga\Volume 1.cbz'
mihari 'D:\Pictures\Manga\Volume 1.epub'
mihari 'D:\Videos\Clip.mp4'
mihari --recurse 'D:\Pictures'
mihari
```

An explicit folder, image, video, or archive takes precedence over the startup folders in the configuration. Opening an image or video starts on that file and scans its containing folder. With no path, Mihari opens the configured `folders` as one album, in the order listed. With no configured folders, it opens an empty window; use `o` or `O` to open an album.

On Windows 11 24H2 (build 26100) or later, opening `mihari.exe` from Explorer or a shortcut does not allocate a console. Running it from a terminal still uses that terminal, including CLI exit codes and redirected streams. Older Windows versions ignore the console allocation policy and may open a console alongside the viewer.

Images and videos are sorted together in natural order within each directory (`page2` before `page10`). With recursion enabled, each directory's media come before its subdirectories, which are visited in natural order. Directory links are not followed, and overlapping roots do not repeat files. `--recurse` (`-r`) and `--no-recurse` override the configuration. The effective setting also applies to folders opened from the window.

Open a `.zip` or `.cbz` directly or with `o`. Each archive is a separate read-only, image-only album: images in nested directories are included and sorted naturally by their full path inside the archive. Pages are loaded on demand without extracting them to disk, and move shortcuts do not modify the archive. Stored and Deflate-compressed ZIP entries are supported; encrypted archives and RAR files are not. Folder scans include loose images and videos but do not open archives.

Press `j` or `l` again on the last page or spread to ask before opening the next ZIP/CBZ in the same folder, or press `h` or `k` again on the first page or spread to ask before opening the previous one, in natural filename order. Choose **Open next file** / **Open previous file** or press `Enter` after the prompt appears to start on page 1. Holding `Enter` does not confirm. Choose **Cancel** or press `Esc` to stay. No prompt is shown if there is no adjacent archive, and the slideshow still loops within the current archive.

Open a DRM-free, image-only `.epub` the same way. Each book is a separate read-only album, with pages in the book's spine order. Mihari supports direct raster images, simple XHTML pages containing raster images, and SVG wrappers (standalone or inline) that reference a single raster image. Multiple independent images on a page are shown separately in document order. Image files must have a supported extension. Pages load on demand without extraction and work with spreads, the gallery and the slideshow. Moving, sorting into folders and undo are unavailable, and EPUB books do not participate in adjacent ZIP/CBZ navigation.

Mihari accepts local stylesheets that only reset margins, padding, or font size to zero on `html`, `body`, or `svg`; it does not apply them. Transparent SVG links over page images are not clickable. Mihari does not render reflowable text, other CSS, scripted pages, or SVG drawings, crops, and composites. Books with unsupported page content, DRM, or missing page resources fail to open rather than showing only some pages. A damaged raster image is reported at its page when loaded.

| Keys | Action |
| --- | --- |
| `h` / `k`, `j` / `l` | Previous, next |
| `gg`, `G` | First, last |
| `Ctrl-f` / `Ctrl-b`, `Ctrl-d` / `Ctrl-u` | Forward / back by full or half page jump |
| `Ctrl-o` / `Ctrl-i` | Older / newer jump in the current album |
| `Enter` | Open thumbnail gallery |
| `o`, `O` | Open an image, video, ZIP/CBZ archive, or image EPUB; open a folder |
| `v`, `r` | Toggle spreads, reverse reading direction |
| `[`, `]` | Shift the current spread back or forward by one page |
| `Tab` | Select the other page in a spread (the footer shows the selected side) |
| `Ctrl+C`, `Ctrl+P`, `Ctrl+E` | Copy original-resolution image data, copy its local path, open its containing folder |
| A key from `[move]`, `u` | Move the selected image, undo the last move |
| `s`, `t` | Toggle slideshow, toggle always-on-top |
| `Ctrl+S` | Toggle slideshow shuffle |
| `f`, `Esc` | Toggle fullscreen; dismiss help, exit fullscreen, or stop the slideshow |
| `?` / `F1`, `q` | Help, quit |

These actions target the selected page in a spread or the focused file in the gallery preview. On macOS, Command also works in place of Ctrl for these three shortcuts. Archive pages can be copied as image data, but have no local image path or containing folder. Videos have a local path and containing folder, but cannot be copied as image data. Results and failures appear in the footer.

The gallery uses the same album, including archive pages. Videos have a badge instead of an image thumbnail. Use `h` / `l` to move left / right, `j` / `k` to move down / up, `gg` / `G` to jump to the first / last item, and `Ctrl+d` / `Ctrl+u` to move half a screen. Press `p` to toggle a larger preview, retaining the same navigation shortcuts. `Enter` opens the focused item (the blue outline) in the viewer. Moving focus does not change the multi-selection. Entering the gallery again restores the selected files and thumbnail size, and restores the scroll position when returning to the same item.

Gallery display, search and sort shortcuts:

| Key | Action |
| --- | --- |
| `n` | Toggle file names under thumbnails |
| `r` | Toggle image resolutions under thumbnails (EXIF rotation applied; read from headers in the background, `…` while loading, `?` if unreadable) |
| `s` | Cycle sort: album order, name ascending, name descending (natural, case-insensitive; ties keep album order) |
| `/` | Filter by file name (case-insensitive substring, live). `Enter` keeps the filter, `Esc` restores the previous one |
| `Space` | Toggle selection of the focused item; set the range anchor |
| `Shift+Space` | Add the inclusive range from the anchor to focus in display order (if the anchor is hidden or absent, select focus and set a new anchor) |
| `Ctrl+A` | Add all filtered items to the selection |
| `Ctrl+Shift+A` | Clear all selections, including hidden items, and the anchor |
| `Alt+` configured move key | Move selected images (including hidden ones) after confirmation; skip videos |
| `u` | Undo the last move or batch |
| `Esc` | Close preview, clear filter, clear selection, then return to the viewer |
| `Ctrl+C`, `Ctrl+P`, `Ctrl+E` | In preview: copy image data, copy local path, open containing folder |

Sorting and filtering only change the gallery's display; the album order is untouched. Focus stays on the same item while it is shown; if filtered out, the nearest following item (then the nearest preceding one) receives focus. With no matches, movement, `Enter` and `p` do nothing until the filter changes. Selected files retain their selection across sorts, filters, reflow and viewer round trips. The green check badge marks selected cells; the footer shows the total selected count and how many are hidden by the filter. Opening another album clears selection.

Gallery moves require an explicit selection, even for one image. The confirmation lists the destination, the total and hidden selection counts, and how many videos will be skipped. Cancel is the default. Tab to the move button and press Enter, or click it, to confirm. Videos and archives are read-only in Mihari. Skipped videos and images that fail to move stay selected. Successful moves are removed from the album and selection. One `u` restores the successful moves from the last batch in album order. Ordinary move keys in the viewer move only the active image.

Use `+` / `-` to change thumbnail size. The grid reflows with the window, keeps focus visible, and loads thumbnails in the background. The last size is saved separately from the configuration.

Press `?` or `F1` to see the installed Mihari version and shortcuts for the current viewer, gallery, or preview. Scroll down/up with `j`/`k`, jump to the top/bottom with `g`/`G`, or dismiss it with `?`, `F1`, or `Esc`. Gallery move keys use `Alt` with configured lowercase letters or digits, and `Alt+Shift` with uppercase letters; `m` remains available as a move destination, while `h` is reserved for navigation.

The gallery prioritizes visible thumbnails, then nearby rows. Only a bounded number of background jobs run at once; scrolling or leaving the gallery discards obsolete requests. Thumbnails are cached by source and effective pixel size, including across launches. The disk cache is stored under the platform's user cache directory (`mihari`). Source size and modification time are used to detect changes; edits that preserve both cannot be detected. Reopen an archive if it is replaced while open.

The memory thumbnail cache is limited to 64 MiB and normally 2,048 entries (or the number of visible cells, if greater). Very large viewports use smaller thumbnail textures when needed to fit all visible cells within the byte budget. The persistent cache targets 256 MiB and 4,096 entries. To reproduce the gallery's 10,000-item scheduling and cold/warm archive measurements, run `cargo test --locked --bin mihari navigation_10k -- --nocapture`. These headless checks measure frame-update work rather than GPU presentation latency.

Set `MIHARI_THUMBNAIL_STATS=1` to print cumulative decode attempts, disk and memory hits, cancelled active requests, failures, unchanged sources and peak queue length to stderr when leaving the gallery or exiting. Failed thumbnails are retried after 30 seconds. For a continuous-scroll measurement using 10,000 individual image files, run `cargo test --release --locked --bin mihari navigation_10k_files -- --ignored --nocapture`.

In spread mode, `[` and `]` change the page pairing. For example, `]` shifts pages 2–3 to 3–4, and `l` then advances to 5–6. The adjusted pairing stays in effect until you shift it again or open another album.

Page jumps count album entries from the selected page, regardless of reading direction. In spread mode they preserve the current pairing and move to the adjacent spread if the target would remain in the current spread. Jumps stop at album bounds without opening another archive. Page jumps and `gg` / `G` record the previous location when the visible page or spread changes; a new jump discards newer history. Opening another album resets jump history. Moved files are removed from history even if restored by undo.

Moves and undos never overwrite existing files. You can undo multiple moves until you open another album or quit. The slideshow loops and restores the pre-slideshow window level when stopped. Always-on-top is not supported on Wayland.

Local slideshow order is sequential by default. Press `Ctrl+S` (or set `slideshow_shuffle = true` in the configuration) to toggle shuffle, either before starting or while a slideshow is running. Shuffle visits each page, spread, or video in the current album once before reshuffling without immediately repeating the last displayed unit when more than one exists. Manual navigation keeps album order, and YouTube playlist playback is unchanged.

## Local video playback

Mihari opens local MP4 or QuickTime (`.mp4`, `.m4v`, `.mov`), Matroska or WebM (`.mkv`, `.webm`), and MPEG transport stream (`.m2ts`) videos. To open an MPEG `.ts` file, pass its path or pick it with `o`; folder scans skip `.ts` because TypeScript files share the extension. MP4 and QuickTime videos respect 90°, 180°, and 270° track display rotations. A video occupies one page even in spread mode. It plays with audio in the same viewer, starts paused in normal browsing, and stops when you navigate away or enter the gallery.

| Video key | Action |
| --- | --- |
| `Space` | Play or pause; replay from the start after the end |
| `Left` / `Right` | Seek back / forward 5 seconds |
| `Shift+Left` / `Shift+Right` | Seek back / forward 30 seconds |
| `Up` / `Down` | Raise / lower volume |

The slideshow starts videos automatically and waits for them to finish. `Space` pauses both the video and slideshow advance; press it again to resume. `s` stops the slideshow and pauses the current video. A single video loops during the slideshow. If a video cannot play, Mihari shows the error and waits the usual slide delay before advancing; a single failed video stays on its error without repeatedly reopening.

If the audio stops advancing playback, Mihari shows a warning and resumes from the same position without sound. Seeking or replaying tries the original audio again.

Container support does not guarantee codec support. Mihari uses its built-in decoders and platform decoders (Media Foundation on Windows and VideoToolbox on macOS). On Windows N without the Media Feature Pack, images and videos supported by the built-in decoders still work. Mihari decodes MP3 audio in supported video containers without external tools. On Linux, H.264 requires a compatible GPU and driver with VA-API or NVIDIA NVDEC decoding. If a codec or its decoder is unavailable, or the file is damaged, only that video is affected.

On Linux, Mihari loads ALSA (`libasound.so.2`, packaged as `libasound2t64` or `libasound2` on Ubuntu/Debian) only when opening a video with an audio track. Without ALSA or an available audio device, the video plays without sound and image viewing works normally.

## YouTube playback

Click **Open URL…** in the viewer, press `Ctrl+L` (`⌘L` on macOS), or pass a YouTube URL at startup:

```powershell
mihari 'https://www.youtube.com/playlist?list=PLAYLIST_ID'
```

You can open a single video, a playlist, or a video within a playlist. Use the controls in the official YouTube player to play, seek, or navigate the playlist. **Open in browser** opens the link in your browser if a video cannot be embedded. **Back to viewer** stops playback and returns to the same local album, if one was open.

Windows uses Microsoft Edge WebView2 Runtime and macOS uses the built-in WKWebView. The standard Linux binary does not require WebKitGTK. For in-window playback on Linux, install the WebKitGTK 4.1 development packages (for example, `libwebkit2gtk-4.1-dev` on Ubuntu/Debian), build with `cargo install mihari --locked --features linux-webview`, and run Mihari in an X11 session. On other Linux builds or on native Wayland, use **Open in browser**.

Press `t` when the viewer has keyboard focus, or use **Always on top** next to the player. The setting is shared with the local viewer.

## Updates

By default, opening the viewer checks for updates in the background. After a successful check, Mihari waits 24 hours before checking again. If a newer release has a matching prebuilt binary, Mihari installs it without prompting. The viewer stays open and uses the new version on the next launch. Set `auto_update = false` in your configuration to disable this behavior.

Closing the viewer cancels pending update requests without starting the 24-hour wait. If executable replacement has already started, the process waits for it to finish or roll back. Startup checks use `GH_TOKEN` or `GITHUB_TOKEN` when set and otherwise check anonymously; they do not launch `gh`.

Automatic updates use GitHub release archives for both Cargo and direct installs and never rebuild from source. On Linux, Mihari keeps the current executable if the downloaded binary cannot run on the host. Automatic updates skip Cargo build outputs, including explicit-target builds and custom `--target-dir` directories with Cargo's build metadata.

Linux builds with `linux-webview` skip automatic updates and refuse `--self-update`, because those updates would remove embedded YouTube playback. Use `mihari --check-update` to check for a newer release and `cargo install mihari --locked --features linux-webview` to install it without losing playback support.

To check or update a standard build on demand, run these commands from a terminal:

```powershell
mihari --check-update
mihari --self-update
```

`--check-update` compares the running version with the latest GitHub release without changing the installation. `--self-update` asks before installing a newer version. For unattended updates, use `mihari --self-update --yes`. Do not combine the update flags with each other or with image paths, `--config`, `--recurse`, or `--no-recurse`.

- **Cargo installs:** Mihari detects executables in the default `~/.cargo/bin` or in `$CARGO_HOME/bin`. For a manual `--self-update`, keep `cargo` on `PATH`: the updater builds the matching crates.io version with `cargo install` and replaces the running executable.
- **Direct installs:** The latest GitHub release must have an archive for your platform named `mihari-<target>.zip` on Windows or `mihari-<target>.tar.gz` on macOS and Linux. The archive contains `mihari.exe` or `mihari`, respectively. The updater replaces the running executable, so you need write access to its directory.
- **Development builds:** If a newer version is available, self-update refuses to replace binaries under `target/debug` or `target/release`. `--check-update` still works.

Both commands query GitHub Releases. Network errors or GitHub API rate limits can make either command fail. GitHub and crates.io publish separately, so a check can report a newer release before the matching Cargo package is available. If the Cargo update fails for that reason, retry after the package appears on crates.io.

## Configuration

The default configuration directory is `%APPDATA%\mihari` on Windows, `~/Library/Application Support/mihari` on macOS, and `$XDG_CONFIG_HOME/mihari` on Linux (falling back to `~/.config/mihari`). Mihari loads `config.toml` first, then `config.*.toml` alphabetically, and `config.local.toml` last. Scalars in later files override earlier values; `folders` arrays append. No base file is required. `--config <directory>` searches an alternate directory; `--config <file>` loads only that file and its includes.

```toml
folders = ['{{ home() }}/Pictures/Manga', '{{ home() }}/Pictures/Inbox']
recurse = false
spread = true                   # Default: false
direction = 'rtl'              # 'rtl' or 'ltr'
cover = true                    # Show the first page by itself in spread mode if it is an image
preload = 4                    # Pages ahead (0–8); when enabled, also keeps up to two behind
full_page_jump = 10            # Ctrl-f / Ctrl-b, positive source page count
half_page_jump = 5             # Ctrl-d / Ctrl-u, positive source page count
thumbnail_size = 160           # Initial gallery size (96, 128, 160, 224, 320)
slideshow_seconds = 5
slideshow_always_on_top = true
slideshow_shuffle = false       # Shuffle local slideshow order (toggle with Ctrl+S)
auto_update = true              # Set to false to skip automatic updates

[vars]
sorted = '{{ home() }}/Pictures/Mihari'

[move]
1 = '{{ vars.sorted }}/keep'
2 = '{{ vars.sorted }}/review'
```

[teravars](https://github.com/yukimemi/teravars) provides `[vars]`, `system.*`, and `include`. Relative folder and move paths resolve from the config directory (or the parent directory of an explicitly selected config file). `[move]` keys are single case-sensitive ASCII letters or digits that do not conflict with built-in shortcuts. Missing destinations are created on the first move. If you don't want sorted images picked up on the next recursive scan, put their destinations outside the startup folders.

Mihari supports JPEG, JPEG XL, HEIC/HEIF, PNG, WebP, GIF, BMP, TIFF, ICO, and PNM. HEIC decoding is built in and needs no system codec; HEIC colors, such as Display P3 from iPhones, are converted to sRGB. JPEG XL and HEIC pages use the orientation stored in the image itself, not the Exif orientation tag. Animated images are shown as stills. The current page takes priority, and decoding and preloading happen in the background.
