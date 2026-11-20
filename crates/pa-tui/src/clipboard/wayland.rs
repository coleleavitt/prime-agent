//! A rich Markdown copy on Wayland: one clipboard selection offering the Markdown as
//! plain text and the rendered HTML as `text/html`, through the data-control protocol
//! (`ext_data_control_v1`, else `zwlr_data_control_v1`).
//!
//! `wl-copy` offers one MIME type per run, so a second run would replace the first.
//! Here the TUI owns the selection itself: a dedicated thread connects to the
//! compositor, publishes one data source with every type, and answers `send`
//! requests until another client takes the selection (`cancelled`). The copying
//! thread waits only for the setup's round trip (bounded); serving never touches the
//! UI thread, and each `send` writes from its own thread so a reader that never
//! drains its pipe cannot stall the owner. The selection lives as long as this
//! process: after the TUI exits, a paste finds nothing unless a clipboard manager
//! took a copy. Any failure returns `false` and the caller keeps today's `wl-copy`
//! path.

use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self,
    ExtDataControlDeviceV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::ExtDataControlOfferV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{
    self,
    ExtDataControlSourceV1,
};
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_device_v1::{
    self,
    ZwlrDataControlDeviceV1,
};
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_offer_v1::ZwlrDataControlOfferV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_source_v1::{
    self,
    ZwlrDataControlSourceV1,
};

const EXT_MANAGER: &str = "ext_data_control_manager_v1";
const WLR_MANAGER: &str = "zwlr_data_control_manager_v1";

/// The HTML flavor's MIME type.
const HTML_MIME: &str = "text/html";

/// Every type the rich selection offers, in offer order: HTML first (a rich-text
/// target asks for it), then the plain-text names terminals and X11 bridges ask for
/// (`wl-copy`'s own text set).
pub(super) const OFFERED_MIME_TYPES: [&str; 6] = [
    HTML_MIME,
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

/// The two payloads one rich selection serves.
pub(super) struct RichPayload {
    text: Arc<[u8]>,
    html: Arc<[u8]>,
}

impl RichPayload {
    /// The Markdown `text` byte for byte, and `html` behind a UTF-8 charset
    /// declaration: a bare fragment pasted into Firefox or a mail client is read as
    /// Latin-1 otherwise (Chromium adds the same `<meta>` to its own HTML copies).
    pub(super) fn new(text: &str, html: &str) -> Self {
        let mut tagged = String::with_capacity(html.len() + 24);
        tagged.push_str("<meta charset=\"utf-8\">");
        tagged.push_str(html);
        Self {
            text: Arc::from(text.as_bytes()),
            html: Arc::from(tagged.into_bytes()),
        }
    }

    /// The bytes a `send` for `mime` writes, or `None` for a type the source never
    /// offered (the request is closed unanswered).
    pub(super) fn for_mime(&self, mime: &str) -> Option<Arc<[u8]>> {
        if mime == HTML_MIME {
            Some(Arc::clone(&self.html))
        } else if OFFERED_MIME_TYPES.contains(&mime) {
            Some(Arc::clone(&self.text))
        } else {
            None
        }
    }
}

/// The setup's deadline: a compositor that never answers the round trip loses the
/// copy to the `wl-copy` fallback instead of hanging the input loop.
const SETUP_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Publish `text` and `html` as one Wayland selection. `true` once the compositor
/// accepted the source; the owner thread then serves pastes until replaced.
pub(super) fn copy_rich(text: &str, html: &str) -> bool {
    let Some(path) = socket_path(
        std::env::var("WAYLAND_DISPLAY").ok(),
        std::env::var("XDG_RUNTIME_DIR").ok(),
    ) else {
        return false;
    };
    let payload = RichPayload::new(text, html);
    let abandoned = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    let thread_abandoned = Arc::clone(&abandoned);
    let spawned = std::thread::Builder::new()
        .name("pa-tui-clipboard".to_string())
        .spawn(move || {
            let Some(owner) = Owner::publish(&path, payload) else {
                let _ = ready_tx.send(false);
                return;
            };
            // A setup that finished after the caller gave up must not take the
            // selection from the fallback that ran meanwhile.
            if thread_abandoned.load(Ordering::Acquire) {
                owner.release();
                return;
            }
            let _ = ready_tx.send(true);
            owner.serve();
        });
    if spawned.is_err() {
        return false;
    }
    let ready = ready_rx.recv_timeout(SETUP_TIMEOUT).unwrap_or(false);
    if !ready {
        abandoned.store(true, Ordering::Release);
    }
    ready
}

/// The compositor socket from `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`.
fn socket_path(display: Option<String>, runtime: Option<String>) -> Option<PathBuf> {
    let display = display.filter(|display| !display.is_empty())?;
    if display.starts_with('/') {
        return Some(PathBuf::from(display));
    }
    let runtime = runtime.filter(|runtime| !runtime.is_empty())?;
    Some(PathBuf::from(runtime).join(display))
}

/// Dispatch state of the owner thread.
struct State {
    payload: RichPayload,
    /// Another client took the selection, or the seat went away.
    done: bool,
}

impl State {
    /// Answer one paste: write the type's bytes to `fd` from a thread of its own,
    /// so a reader that stops draining blocks only that writer.
    fn send(&self, mime: &str, fd: OwnedFd) {
        let Some(bytes) = self.payload.for_mime(mime) else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("pa-tui-clipboard-send".to_string())
            .spawn(move || {
                let mut pipe = std::fs::File::from(fd);
                let _ = pipe.write_all(&bytes);
            });
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ExtDataControlManagerV1);
delegate_noop!(State: ZwlrDataControlManagerV1);
delegate_noop!(State: ignore ExtDataControlOfferV1);
delegate_noop!(State: ignore ZwlrDataControlOfferV1);

impl Dispatch<ExtDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        _source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => state.send(&mime_type, fd),
            ext_data_control_source_v1::Event::Cancelled => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        _source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.send(&mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _device: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        // Every selection change announces an offer; the owner never reads one.
        match event {
            ext_data_control_device_v1::Event::Selection { id: Some(offer) }
            | ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => state.done = true,
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _device: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::Selection { id: Some(offer) }
            | zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            zwlr_data_control_device_v1::Event::Finished => state.done = true,
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

/// The bound data-control objects, whichever protocol the compositor offers.
enum Selection {
    Ext {
        source: ExtDataControlSourceV1,
        device: ExtDataControlDeviceV1,
    },
    Wlr {
        source: ZwlrDataControlSourceV1,
        device: ZwlrDataControlDeviceV1,
    },
}

/// One published selection and the connection that serves it.
struct Owner {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    selection: Selection,
}

impl Owner {
    /// Connect, publish one source with every offered type, and confirm with a round
    /// trip that the compositor accepted it. `None` when data-control is missing or
    /// anything fails.
    fn publish(path: &std::path::Path, payload: RichPayload) -> Option<Self> {
        let stream = UnixStream::connect(path).ok()?;
        // The setup is bounded by the caller's deadline; serving blocks in poll.
        let _ = stream.set_write_timeout(Some(SETUP_TIMEOUT));
        let connection = Connection::from_socket(stream).ok()?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
        let handle = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
        let selection = bind_selection(&globals, &handle, &seat)?;
        let mut state = State {
            payload,
            done: false,
        };
        queue.roundtrip(&mut state).ok()?;
        let owner = Self {
            connection,
            queue,
            state,
            selection,
        };
        if owner.state.done {
            owner.release();
            return None;
        }
        Some(owner)
    }

    /// Answer pastes until another client takes the selection or the connection
    /// ends.
    fn serve(mut self) {
        while !self.state.done {
            if self.queue.blocking_dispatch(&mut self.state).is_err() {
                return;
            }
        }
        self.release();
    }

    /// Destroy the source and device; the compositor clears a selection it still
    /// held.
    fn release(self) {
        match &self.selection {
            Selection::Ext { source, device } => {
                device.destroy();
                source.destroy();
            }
            Selection::Wlr { source, device } => {
                device.destroy();
                source.destroy();
            }
        }
        let _ = self.connection.flush();
    }
}

/// Create the data source (every offered type), the seat's device, and set the
/// selection: `ext_data_control_v1` when advertised, else `zwlr_data_control_v1`.
fn bind_selection(
    globals: &GlobalList,
    handle: &QueueHandle<State>,
    seat: &wl_seat::WlSeat,
) -> Option<Selection> {
    if advertised(globals, EXT_MANAGER) {
        let manager: ExtDataControlManagerV1 = globals.bind(handle, 1..=1, ()).ok()?;
        let source = manager.create_data_source(handle, ());
        for mime in OFFERED_MIME_TYPES {
            source.offer(mime.to_string());
        }
        let device = manager.get_data_device(seat, handle, ());
        device.set_selection(Some(&source));
        manager.destroy();
        return Some(Selection::Ext { source, device });
    }
    if advertised(globals, WLR_MANAGER) {
        let manager: ZwlrDataControlManagerV1 = globals.bind(handle, 1..=2, ()).ok()?;
        let source = manager.create_data_source(handle, ());
        for mime in OFFERED_MIME_TYPES {
            source.offer(mime.to_string());
        }
        let device = manager.get_data_device(seat, handle, ());
        device.set_selection(Some(&source));
        manager.destroy();
        return Some(Selection::Wlr { source, device });
    }
    None
}

fn advertised(globals: &GlobalList, interface: &str) -> bool {
    globals
        .contents()
        .with_list(|list| list.iter().any(|global| global.interface == interface))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offer_lists_html_and_every_plain_text_name() {
        assert_eq!(
            OFFERED_MIME_TYPES,
            [
                "text/html",
                "text/plain;charset=utf-8",
                "text/plain",
                "UTF8_STRING",
                "STRING",
                "TEXT",
            ]
        );
    }

    #[test]
    fn each_offered_type_serves_its_payload() {
        let payload = RichPayload::new("**b** \u{e9}\n", "<p><strong>b</strong> \u{e9}</p>\n");
        for mime in OFFERED_MIME_TYPES {
            let bytes = payload.for_mime(mime).expect("an offered type is served");
            let expected: &[u8] = if mime == "text/html" {
                "<meta charset=\"utf-8\"><p><strong>b</strong> \u{e9}</p>\n".as_bytes()
            } else {
                "**b** \u{e9}\n".as_bytes()
            };
            assert_eq!(&*bytes, expected, "{mime}");
        }
        assert_eq!(payload.for_mime("image/png"), None);
        assert_eq!(payload.for_mime("text/uri-list"), None);
    }

    #[test]
    fn the_socket_path_follows_the_wayland_rules() {
        assert_eq!(
            socket_path(Some("wayland-1".into()), Some("/run/user/1000".into())),
            Some(PathBuf::from("/run/user/1000/wayland-1"))
        );
        assert_eq!(
            socket_path(Some("/tmp/w".into()), None),
            Some(PathBuf::from("/tmp/w"))
        );
        assert_eq!(socket_path(None, Some("/run/user/1000".into())), None);
        assert_eq!(socket_path(Some(String::new()), Some("/r".into())), None);
        assert_eq!(socket_path(Some("wayland-1".into()), None), None);
    }

    #[test]
    fn a_missing_compositor_fails_the_rich_copy_so_the_caller_falls_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("no-compositor");
        assert!(
            Owner::publish(&path, RichPayload::new("a", "<p>a</p>")).is_none(),
            "no socket, no selection"
        );
    }

    /// Opt-in live check against the compositor `WAYLAND_DISPLAY` names (point it at a
    /// headless or nested compositor: this replaces that compositor's clipboard). Reads
    /// both flavors back with `wl-paste`.
    #[test]
    fn live_rich_copy_serves_html_and_plain_text() {
        if std::env::var("PRIME_TUI_WAYLAND_LIVE").as_deref() != Ok("1") {
            return;
        }
        let markdown = "# Title\n\n**bold** and `code`\n";
        let html = crate::markdown::markdown_to_html(markdown);
        assert!(
            copy_rich(markdown, &html),
            "the compositor accepted the source"
        );
        let paste = |mime: &str| {
            let output = std::process::Command::new("wl-paste")
                .args(["--no-newline", "--type", mime])
                .output()
                .expect("wl-paste runs");
            assert!(output.status.success(), "wl-paste --type {mime}");
            String::from_utf8(output.stdout).expect("utf8")
        };
        assert_eq!(paste("text/plain;charset=utf-8"), markdown);
        assert_eq!(
            paste("text/html"),
            format!("<meta charset=\"utf-8\">{html}")
        );
        let types = std::process::Command::new("wl-paste")
            .arg("--list-types")
            .output()
            .expect("wl-paste runs");
        let listed = String::from_utf8(types.stdout).expect("utf8");
        for mime in OFFERED_MIME_TYPES {
            assert!(
                listed.lines().any(|line| line == mime),
                "{mime} in {listed}"
            );
        }
    }
}
