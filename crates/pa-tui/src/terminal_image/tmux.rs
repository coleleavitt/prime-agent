//! Images inside tmux: what terminal the tmux client is, and whether the
//! pane may pass escapes through to it.
//!
//! tmux draws the pane itself, so an image escape reaches the outer
//! terminal only through its passthrough (`DCS tmux; … ST`), which tmux
//! honours only while `allow-passthrough` is `on` or `all` (off by default
//! since 3.3). The pane's inherited environment cannot say what is outside:
//! tmux overwrites `TERM_PROGRAM`, and `KITTY_WINDOW_ID`/`ITERM_SESSION_ID`
//! are whatever the server's first client had. tmux itself knows its
//! client: `#{client_termname}` is the client's `TERM`, `#{client_termtype}`
//! its XTVERSION answer (`kitty(0.46.0)`, `iTerm2 3.5.0`, `ghostty 1.2.0`,
//! `WezTerm 2024…`), and `#{client_termfeatures}` what tmux negotiated
//! (`RGB` for true colour). One bounded `display-message` reads them all
//! with the pane's option and geometry (`crate::clipboard::tmux_output_within`,
//! the OSC 8 probe's 250 ms cap), once, off the paint path.

use super::{ImageProtocol, ImageTerminal, ImageTransport};

/// The one query: tab-separated so no value can split a field.
pub(crate) const TMUX_CLIENT_FORMAT: &str = "#{client_termname}\t#{client_termtype}\t\
#{client_termfeatures}\t#{allow-passthrough}\t#{pane_top}\t#{pane_left}\t#{status}\t\
#{status-position}";

/// The probe's bound (the OSC 8 tmux probe's): a slow or wedged server
/// means the text fallback, never a stalled frame.
pub(crate) const TMUX_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// What tmux reports about the client this pane renders to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TmuxClient {
    pub(crate) termname: String,
    pub(crate) termtype: String,
    pub(crate) features: String,
    pub(crate) passthrough: String,
    /// The pane's origin on the client's screen (a top status line pushes
    /// the window down).
    pub(crate) origin_row: u16,
    pub(crate) origin_column: u16,
}

/// Parse the [`TMUX_CLIENT_FORMAT`] answer.
pub(crate) fn parse_tmux_client(answer: &str) -> Option<TmuxClient> {
    let line = answer.lines().next()?;
    let fields: Vec<&str> = line.split('\t').collect();
    let [
        termname,
        termtype,
        features,
        passthrough,
        top,
        left,
        status,
        position,
    ] = fields.as_slice()
    else {
        return None;
    };
    let status_rows: u16 = match *status {
        "off" | "" => 0,
        "on" => 1,
        rows => rows.parse().ok()?,
    };
    let above = if *position == "top" { status_rows } else { 0 };
    Some(TmuxClient {
        termname: (*termname).to_string(),
        termtype: (*termtype).to_string(),
        features: (*features).to_string(),
        passthrough: (*passthrough).to_string(),
        origin_row: top.parse::<u16>().ok()?.saturating_add(above),
        origin_column: left.parse().ok()?,
    })
}

/// The outer terminal's image protocol, from tmux's view of its client:
/// the XTVERSION answer first (it names the emulator itself), then the
/// client's `TERM`. `WezTerm` takes the iTerm2 form here: its kitty graphics
/// have no unicode placeholders, which the tmux path needs.
fn client_protocol(client: &TmuxClient) -> Option<ImageProtocol> {
    let termtype = client.termtype.as_str();
    if termtype.starts_with("kitty(") || termtype.starts_with("ghostty ") {
        return Some(ImageProtocol::Kitty);
    }
    if termtype.starts_with("iTerm2 ") || termtype.starts_with("WezTerm ") {
        return Some(ImageProtocol::Iterm2);
    }
    if termtype.is_empty() {
        let termname = client.termname.to_ascii_lowercase();
        if termname.contains("kitty") || termname.contains("ghostty") {
            return Some(ImageProtocol::Kitty);
        }
        if termname.starts_with("wezterm") {
            return Some(ImageProtocol::Iterm2);
        }
    }
    None
}

/// Whether tmux sends this client 24-bit colour: the `RGB` feature
/// (`terminal-features`, or an XTVERSION tmux recognises), or the
/// emulator's own terminfo, whose `Tc` tmux honours without listing it
/// (kitty 0.46 answers XTVERSION as `kitty(…)`, which tmux does not map to
/// features: its `client_termfeatures` reads `bpaste,ccolour,clipboard,
/// cstyle,focus,title`, yet `xterm-kitty`'s `Tc` turns true colour on).
fn true_colour(client: &TmuxClient) -> bool {
    client
        .features
        .split(',')
        .any(|feature| feature.trim() == "RGB")
        || matches!(client.termname.as_str(), "xterm-kitty" | "xterm-ghostty")
}

/// The image terminal a tmux pane reaches, or `None` for the text
/// fallback: passthrough off (the default), an outer terminal without a
/// protocol, or — for kitty's placeholders, whose image id rides a 24-bit
/// foreground colour — a client tmux does not send true colour to.
pub(crate) fn tmux_image_terminal(client: &TmuxClient) -> Option<ImageTerminal> {
    if !matches!(client.passthrough.as_str(), "on" | "all") {
        return None;
    }
    let protocol = client_protocol(client)?;
    if protocol == ImageProtocol::Kitty && !true_colour(client) {
        return None;
    }
    Some(ImageTerminal {
        protocol,
        transport: ImageTransport::Tmux {
            origin_row: client.origin_row,
            origin_column: client.origin_column,
        },
    })
}

/// Ask the tmux server about this pane's client (bounded; `None` on any
/// failure).
pub(crate) fn probe_tmux_client() -> Option<TmuxClient> {
    let pane = std::env::var("TMUX_PANE").ok();
    let mut args = vec!["display-message", "-p"];
    if let Some(pane) = pane.as_deref() {
        args.extend(["-t", pane]);
    }
    args.push(TMUX_CLIENT_FORMAT);
    crate::clipboard::tmux_output_within(&args, TMUX_PROBE_TIMEOUT)
        .and_then(|answer| parse_tmux_client(&answer))
}
