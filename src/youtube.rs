use anyhow::{Result, bail, ensure};
use eframe::egui;
use url::Url;

use crate::input::Action;

pub(crate) struct YouTubeLink {
    browser: Url,
    embed: Url,
}

impl YouTubeLink {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        fn id(value: &str) -> bool {
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }

        let mut browser = Url::parse(input.trim())?;
        ensure!(
            matches!(browser.scheme(), "http" | "https")
                && browser.username().is_empty()
                && browser.password().is_none()
                && browser.port().is_none(),
            "Enter a YouTube video or playlist URL"
        );
        let _ = browser.set_scheme("https");
        let mut list = None;
        let mut video_query = None;
        for (name, value) in browser.query_pairs() {
            match name.as_ref() {
                "list" if list.is_none() => list = Some(value),
                "v" if video_query.is_none() => video_query = Some(value),
                _ => {}
            }
        }
        let parts = browser.path().trim_end_matches('/');
        let video = match browser.host_str() {
            Some("youtu.be") => parts.strip_prefix('/'),
            Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com") => {
                match parts {
                    "/playlist" if list.is_some() => None,
                    "/watch" if video_query.is_some() => video_query.as_deref(),
                    _ => ["/shorts/", "/live/", "/embed/"]
                        .into_iter()
                        .find_map(|prefix| parts.strip_prefix(prefix)),
                }
            }
            _ => bail!("Only YouTube video and playlist URLs are supported"),
        };
        let playlist_only = parts == "/playlist" && browser.host_str() != Some("youtu.be");
        ensure!(
            if playlist_only {
                list.is_some()
            } else {
                video.is_some_and(|v| v.len() == 11 && id(v))
            },
            "Enter a YouTube video or playlist URL"
        );
        let mut embed = Url::parse("https://www.youtube.com/embed")?;
        if let Some(video) = video {
            embed.path_segments_mut().unwrap().push(video);
        }
        if let Some(list) = list {
            ensure!(!list.is_empty() && id(&list), "Invalid YouTube playlist ID");
            embed
                .query_pairs_mut()
                .append_pair("listType", "playlist")
                .append_pair("list", &list);
        }
        Ok(Self { browser, embed })
    }
}

pub(crate) struct YouTube {
    input: String,
    focus_input: bool,
    link: Option<YouTubeLink>,
    open_pending: bool,
    error: Option<String>,
    player: Option<native::Player>,
}

impl YouTube {
    pub(crate) fn new(link: Option<YouTubeLink>) -> Self {
        Self {
            input: link
                .as_ref()
                .map_or_else(String::new, |link| link.browser.to_string()),
            focus_input: link.is_none(),
            open_pending: link.is_some(),
            link,
            error: None,
            player: None,
        }
    }

    pub(crate) fn has_player(&self) -> bool {
        self.player.is_some()
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        frame: &eframe::Frame,
        on_top: &mut bool,
    ) -> bool {
        let mut open = false;
        let mut editing = false;
        ui.add_space(6.);
        ui.horizontal(|ui| {
            let field = ui.add_sized(
                [ui.available_width() - 62., 22.],
                egui::TextEdit::singleline(&mut self.input).hint_text("Paste a YouTube URL"),
            );
            if std::mem::take(&mut self.focus_input) {
                field.request_focus();
            }
            editing = field.has_focus() || field.lost_focus();
            open = ui.button("Open").clicked()
                || field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        });
        if open {
            match YouTubeLink::parse(&self.input) {
                Ok(link) => {
                    self.player = None;
                    self.link = Some(link);
                    self.open_pending = true;
                    self.error = None;
                }
                Err(error) => self.error = Some(format!("Cannot open URL: {error}")),
            }
        }
        let mut close = ui.input(|input| input.key_pressed(egui::Key::Escape));
        if !editing
            && ui.input(|input| {
                input
                    .events
                    .iter()
                    .any(|event| matches!(Action::from_event(event), Some((Action::Top, false))))
            })
        {
            *on_top = !*on_top;
        }
        ui.horizontal_wrapped(|ui| {
            close |= ui.button("Back to viewer").clicked();
            if let Some(link) = &self.link {
                ui.hyperlink_to("Open in browser", link.browser.as_str());
            }
            ui.checkbox(on_top, "Always on top").on_hover_text("t");
        });
        if close {
            return true;
        }
        if let Some(error) = &self.error {
            ui.label(error);
        }
        let area = ui.available_rect_before_wrap();
        let visible = area.width() >= 200. && area.height() >= 200.;
        if !visible && self.link.is_some() {
            ui.label("Enlarge the window to display the YouTube player.");
        }
        let pixels = ui.ctx().pixels_per_point();
        if self.open_pending && visible {
            self.open_pending = false;
            let link = self.link.as_ref().unwrap();
            match native::Player::open(frame, link.embed.as_str(), area, pixels) {
                Ok(player) => self.player = Some(player),
                Err(error) => {
                    self.error = Some(format!("Cannot load the YouTube player: {error}"));
                    ui.ctx().request_repaint();
                }
            }
        }
        if let Some(player) = &mut self.player
            && let Err(error) = player.show(ui.ctx(), visible.then_some((area, pixels)))
        {
            self.player = None;
            self.error = Some(format!("Cannot display the YouTube player: {error}"));
            ui.ctx().request_repaint();
        }
        false
    }
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", feature = "linux-webview")
))]
mod native {
    use std::{net::Ipv4Addr, sync::Arc, thread};

    #[cfg(windows)]
    use anyhow::Context as _;
    use anyhow::{Result, anyhow};
    use eframe::egui;
    use tiny_http::{Header, Method, Response, Server};
    use wry::{
        WebContext, WebView, WebViewBuilder,
        dpi::{PhysicalPosition, PhysicalSize},
    };

    pub(super) struct Player {
        view: WebView,
        #[cfg(windows)]
        host: windows_host::HostWindow,
        _context: WebContext,
        _page: PlayerPage,
        placement: Option<(egui::Rect, f32)>,
    }

    impl Player {
        pub(super) fn open(
            frame: &eframe::Frame,
            url: &str,
            area: egui::Rect,
            pixels: f32,
        ) -> Result<Self> {
            #[cfg(target_os = "linux")]
            {
                use gtk::prelude::Cast as _;
                use wry::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

                anyhow::ensure!(
                    matches!(
                        frame.window_handle()?.as_raw(),
                        RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
                    ),
                    "In-window playback on Linux requires X11"
                );
                gtk::init().map_err(|error| anyhow!("Initializing GTK: {error}"))?;
                anyhow::ensure!(
                    gtk::gdk::Display::default()
                        .is_some_and(|display| display.is::<gdkx11::X11Display>()),
                    "In-window playback requires GTK to use X11 as well as the viewer"
                );
            }
            #[cfg(windows)]
            let directory = Some(
                dirs::data_local_dir()
                    .context("No local data directory for WebView2")?
                    .join("mihari")
                    .join("webview"),
            );
            #[cfg(not(windows))]
            let directory = None;
            let mut context = WebContext::new(directory);
            let page = PlayerPage::serve(url)?;
            let home = page.url.clone();
            let embed = url.to_owned();
            let builder = WebViewBuilder::new_with_web_context(&mut context)
                .with_focused(false)
                .with_autoplay(false)
                .with_general_autofill_enabled(false)
                .with_navigation_handler(move |url| {
                    url == home || url == embed || url == "about:blank"
                })
                .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
                .with_download_started_handler(|_, _| false)
                .with_url(&page.url);
            #[cfg(windows)]
            let (view, host) = {
                use wry::WebViewBuilderExtWindows as _;

                // Wry can leave its HWND behind if WebView2 fails to initialize.
                // A private parent owns that HWND even before Wry returns a WebView.
                let host = windows_host::HostWindow::new(frame, bounds(area, pixels))?;
                let view = builder
                    .with_browser_accelerator_keys(false)
                    .with_default_context_menus(false)
                    .build(&host)
                    .map_err(|error| anyhow!("{error}"))?;
                host.set_visible(true);
                (view, host)
            };
            #[cfg(not(windows))]
            let view = builder
                .with_bounds(bounds(area, pixels))
                .build_as_child(frame)
                .map_err(|error| anyhow!("{error}"))?;
            Ok(Self {
                view,
                #[cfg(windows)]
                host,
                _context: context,
                _page: page,
                placement: Some((area, pixels)),
            })
        }

        pub(super) fn show(
            &mut self,
            _ctx: &egui::Context,
            placement: Option<(egui::Rect, f32)>,
        ) -> Result<()> {
            #[cfg(target_os = "linux")]
            {
                for _ in 0..32 {
                    if !gtk::events_pending() {
                        break;
                    }
                    gtk::main_iteration_do(false);
                }
                _ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }
            if self.placement != placement {
                if let Some((area, pixels)) = placement {
                    let bounds = bounds(area, pixels);
                    #[cfg(windows)]
                    self.host.set_bounds(bounds)?;
                    #[cfg(not(windows))]
                    self.view
                        .set_bounds(bounds)
                        .map_err(|error| anyhow!("{error}"))?;
                }
                if self.placement.is_some() != placement.is_some() {
                    self.view
                        .set_visible(placement.is_some())
                        .map_err(|error| anyhow!("{error}"))?;
                    #[cfg(windows)]
                    self.host.set_visible(placement.is_some());
                }
                self.placement = placement;
            }
            Ok(())
        }
    }

    #[cfg(windows)]
    mod windows_host {
        use std::{io, num::NonZeroIsize, ptr::null_mut};

        use anyhow::{Context as _, Result, bail};
        use windows_sys::Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
                SWP_NOZORDER, SetWindowPos, ShowWindow, WS_CHILD, WS_CLIPCHILDREN,
            },
        };
        use wry::raw_window_handle::{
            HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
        };

        pub(super) struct HostWindow(NonZeroIsize);

        impl HostWindow {
            pub(super) fn new(parent: &impl HasWindowHandle, bounds: wry::Rect) -> Result<Self> {
                let RawWindowHandle::Win32(parent) = parent.window_handle()?.as_raw() else {
                    bail!("In-window playback requires a Win32 window");
                };
                let (x, y) = bounds.position.to_physical::<i32>(1.).into();
                let (width, height) = bounds.size.to_physical::<i32>(1.).into();
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        windows_sys::core::w!("STATIC"),
                        std::ptr::null(),
                        WS_CHILD | WS_CLIPCHILDREN,
                        x,
                        y,
                        width,
                        height,
                        parent.hwnd.get() as HWND,
                        null_mut(),
                        null_mut(),
                        std::ptr::null(),
                    )
                };
                NonZeroIsize::new(hwnd as isize)
                    .map(Self)
                    .ok_or_else(io::Error::last_os_error)
                    .context("Creating the WebView host window")
            }

            pub(super) fn set_bounds(&self, bounds: wry::Rect) -> Result<()> {
                let (x, y) = bounds.position.to_physical::<i32>(1.).into();
                let (width, height) = bounds.size.to_physical::<i32>(1.).into();
                let ok = unsafe {
                    SetWindowPos(
                        self.0.get() as HWND,
                        null_mut(),
                        x,
                        y,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error())
                        .context("Resizing the WebView host window");
                }
                Ok(())
            }

            pub(super) fn set_visible(&self, visible: bool) {
                unsafe {
                    ShowWindow(
                        self.0.get() as HWND,
                        if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                    );
                }
            }
        }

        impl HasWindowHandle for HostWindow {
            fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
                // The returned handle is borrowed from the host that destroys it on drop.
                Ok(unsafe { WindowHandle::borrow_raw(Win32WindowHandle::new(self.0).into()) })
            }
        }

        impl Drop for HostWindow {
            fn drop(&mut self) {
                unsafe { DestroyWindow(self.0.get() as HWND) };
            }
        }
    }

    struct PlayerPage {
        server: Arc<Server>,
        url: String,
    }

    impl PlayerPage {
        fn serve(embed: &str) -> Result<Self> {
            // A parent page gives the IFrame a real document referrer. WebView2
            // drops a manually supplied Referer on direct embed navigation.
            let server =
                Arc::new(Server::http((Ipv4Addr::LOCALHOST, 0)).map_err(anyhow::Error::msg)?);
            let host = server.server_addr().to_string();
            let url = format!("http://{host}/");
            let embed = embed.replace('&', "&amp;");
            let html = format!(
                r#"<!doctype html><html><head><meta charset="utf-8">
<title>Mihari — YouTube</title>
<style>html,body,iframe{{width:100%;height:100%;margin:0;border:0;display:block;background:#000}}</style>
</head><body><iframe title="YouTube player" src="{embed}" referrerpolicy="strict-origin-when-cross-origin"
allow="autoplay; encrypted-media; picture-in-picture; fullscreen" allowfullscreen></iframe></body></html>"#
            );
            let worker = Arc::clone(&server);
            thread::Builder::new().name("youtube-player-page".into()).spawn(move || {
                while let Ok(request) = worker.recv() {
                    if request.method() != &Method::Get
                        || request.url() != "/"
                        || !request.headers().iter().any(|header| header.field.equiv("Host") && header.value.as_str() == host)
                    {
                        let _ = request.respond(Response::empty(404));
                        continue;
                    }
                    let mut response = Response::from_data(html.as_bytes());
                    for (name, value) in [
                        ("Content-Type", "text/html; charset=utf-8"),
                        ("Cache-Control", "no-store"),
                        ("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; frame-src https://www.youtube.com; frame-ancestors 'none'"),
                    ] {
                        response.add_header(Header::from_bytes(name, value).unwrap());
                    }
                    let _ = request.respond(response);
                }
            })?;
            Ok(Self { server, url })
        }
    }

    impl Drop for PlayerPage {
        fn drop(&mut self) {
            self.server.unblock();
        }
    }

    fn bounds(area: egui::Rect, pixels: f32) -> wry::Rect {
        let min = (area.min.to_vec2() * pixels).round();
        let max = (area.max.to_vec2() * pixels).round();
        wry::Rect {
            position: PhysicalPosition::new(min.x as i32, min.y as i32).into(),
            size: PhysicalSize::new((max.x - min.x) as u32, (max.y - min.y) as u32).into(),
        }
    }
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", feature = "linux-webview")
)))]
mod native {
    use anyhow::{Result, bail};
    use eframe::egui;

    pub(super) enum Player {}

    impl Player {
        pub(super) fn open(_: &eframe::Frame, _: &str, _: egui::Rect, _: f32) -> Result<Self> {
            bail!(
                "This build has no WebView. On Linux, enable the linux-webview Cargo feature and use X11, or open the link in your browser."
            );
        }

        pub(super) fn show(
            &mut self,
            _: &egui::Context,
            _: Option<(egui::Rect, f32)>,
        ) -> Result<()> {
            match *self {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::YouTubeLink;

    #[test]
    fn youtube_preserves_the_video_and_playlist() {
        let playlist = "https://www.youtube.com/embed?listType=playlist&list=PL_123-456";
        for (input, expected) in [
            ("https://www.youtube.com/playlist?list=PL_123-456", playlist),
            (
                "https://www.youtube.com/watch?v=M7lc1UVf-VE&list=PL_123-456",
                "https://www.youtube.com/embed/M7lc1UVf-VE?listType=playlist&list=PL_123-456",
            ),
            (
                " http://youtu.be/M7lc1UVf-VE?t=10 ",
                "https://www.youtube.com/embed/M7lc1UVf-VE",
            ),
            (
                "https://m.youtube.com/shorts/M7lc1UVf-VE",
                "https://www.youtube.com/embed/M7lc1UVf-VE",
            ),
        ] {
            let link = YouTubeLink::parse(input).unwrap();
            assert_eq!(link.embed.as_str(), expected);
            assert_eq!(link.browser.scheme(), "https");
        }
    }

    #[test]
    fn youtube_rejects_non_player_urls() {
        for input in [
            "https://youtube.com.example/playlist?list=PL123",
            "https://www.youtube.com@evil.example/watch?v=M7lc1UVf-VE",
            "https://example@www.youtube.com/watch?v=M7lc1UVf-VE",
            "https://www.youtube.com/redirect?list=PL123",
            "https://www.youtube.com/playlist",
            "https://www.youtube.com/playlist?list=",
            "https://www.youtube.com/watch?v=%2fM7lc1UVf-VE",
            "https://youtu.be/M7lc1UVf-VE/invalid",
            "file:///watch?v=M7lc1UVf-VE",
        ] {
            assert!(YouTubeLink::parse(input).is_err(), "{input}");
        }
    }
}
