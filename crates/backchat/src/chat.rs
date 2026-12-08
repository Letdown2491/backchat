//! The window: a people rail (spaces + everyone in range), the active
//! space's conversation, and a composer that routes by space.
//!
//! Design model: two public spaces with one hue each, mesh (BLE,
//! mint) and channel (geohash over relays, sky), plus private
//! conversations (violet). The rail is the navigation: no back buttons,
//! no hidden panes; people, presence, and unread are always visible.

use crate::input::{Down, Submit, TextInput, Up};
use crate::places;
use backchat_nostr::geohash;
use crate::store::{ChatLine, ChatStore, PersonRow, MAX_DM_BYTES};
use backchat_ble::engine::MeshEvent;
use backchat_nostr::relay::RelayEvent;
use std::rc::Rc;

use gpui::{
    div, list, prelude::*, px, rgb, AnyElement, App, ClickEvent, Context, Entity, Focusable,
    FontWeight, LineFragment, ListAlignment, ListState, ParentElement, Pixels, Render,
    ScrollHandle, SharedString, Styled, TextStyle, Window,
};

use crate::niri;
use crate::titlebar;

// ---- palette: dark surfaces + one hue per transport ----------------------
const BG: u32 = 0x0b0e12; // window
const SURFACE: u32 = 0x12161c; // rail, composer field
const RAISED: u32 = 0x1a2330; // my-message bubble, hover
const TEXT: u32 = 0xe2e8f0;
const DIM: u32 = 0x77828f;
const MESH: u32 = 0x63d69c; // mesh space / BLE
const RELAY: u32 = 0x6ea8fe; // channel / relays
const PRIVATE: u32 = 0xb8a1f5; // DMs
const OVER_LIMIT: u32 = 0xf87171; // a message past its space's limit

/// Commands the slash menu completes while typing.
const COMMANDS: [&str; 10] = [
    "/join", "/nick", "/msg", "/dm", "/back", "/peers", "/fingerprint", "/verify", "/unverify",
    "/help",
];

/// Which conversation fills the main area, and where the composer sends.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Space {
    /// BLE mesh: everyone in radio range (mint).
    Mesh,
    /// Geohash channel over relays (sky).
    Channel,
    /// Private conversation (violet).
    Person([u8; 8], String),
}

/// Longest public message (mesh or geohash channel), in bytes: about a
/// screenful, and nine BLE fragments at most.
const MAX_PUBLIC_BYTES: usize = 4096;

impl Space {
    /// The longest message this space can send, in bytes. A mesh DM's
    /// content field has a one-byte length (Android and iOS cap it too).
    fn message_limit(&self) -> usize {
        match self {
            Space::Person(..) => MAX_DM_BYTES,
            Space::Mesh | Space::Channel => MAX_PUBLIC_BYTES,
        }
    }

    fn hue(&self) -> u32 {
        match self {
            Space::Mesh => MESH,
            Space::Channel => RELAY,
            Space::Person(..) => PRIVATE,
        }
    }
}

pub struct ChatView {
    store: Entity<ChatStore>,
    input: Entity<TextInput>,
    /// Virtualized log (gpui `list`): only visible rows are built and
    /// text-shaped, so a thousand-line history costs the same per frame as
    /// a screenful.
    log_list: ListState,
    /// The channel browser is a handful of rows; a plain scroller is fine.
    browse_scroll: ScrollHandle,
    space: Space,
    last_count: usize,
    /// Key of the first line last frame: a changed key with an unchanged
    /// count means the log was trimmed from the front (the 1000-line cap).
    last_first: Option<String>,
    /// Snapshot of the active space's lines, valid while `lines_epoch` and
    /// `lines_space` still match: renders with no new lines reuse this
    /// instead of cloning up to a thousand rows per frame.
    lines_cache: Rc<Vec<ChatLine>>,
    lines_epoch: u64,
    lines_space: Option<Space>,
    /// DM snapshot cache, keyed by the open peer (same epoch gate).
    dm_cache: Option<([u8; 8], Rc<Vec<ChatLine>>)>,
    /// Last frame's measured content height for the log list: growing
    /// heights mean rows are still being measured, not that the reader
    /// scrolled.
    last_max_offset: Pixels,
    /// Last frame's scroll offset: a frame-over-frame move upward means the
    /// reader wheeled, even while new rows keep arriving.
    last_offset: Pixels,
    /// Keep the log pinned to its last row (see the render tail-follow).
    pin_bottom: bool,
    last_space: Space,
    /// Channel browser open (the `#` space's discovery view).
    browsing: bool,
    last_browsing: bool,
    /// The browser's joinable rows in display order (last render), the
    /// scroller child index of each, the row picked with the arrow keys,
    /// the row Enter joins when none was picked, and the filter they were
    /// computed for (a new filter drops the pick).
    browse_targets: Vec<String>,
    browse_target_kids: Vec<usize>,
    browse_selected: Option<usize>,
    /// Saved channels in their last shown order, kept while a row is
    /// picked with the arrow keys so rows don't move under the pick.
    browse_saved_order: Vec<String>,
    browse_default: Option<usize>,
    browse_filter: String,
    /// niri says the window is tiled (its xdg tiled states are a CSD
    /// hint only, so the IPC is the only voice that answers). The
    /// titlebar folds away while this or the compositor's own states
    /// read tiled.
    niri_tiled: bool,
    /// Handle to the radio runtime; notification portal calls spawn here.
    tokio: tokio::runtime::Handle,
}

impl ChatView {
    /// Build the shell and start the pumps that forward relay/mesh events
    /// into the store.
    pub fn new(
        store: Entity<ChatStore>,
        mut relay_rx: tokio::sync::mpsc::UnboundedReceiver<RelayEvent>,
        mesh_rx: Option<tokio::sync::mpsc::Receiver<MeshEvent>>,
        tokio: tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Load the place names off the UI thread before the browser or the
        // header first asks for one.
        std::thread::spawn(|| places::warm());
        let mut geo_rx = store.update(cx, |s, _| s.take_geo_rx());
        let mut geo_done = geo_rx.is_none();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                tokio::select! {
                    event = relay_rx.recv() => {
                        let Some(event) = event else {
                            return; // manager gone
                        };
                        // Coalesce the burst: a flood delivers dozens of
                        // events per second (each one echoed by every
                        // relay), and one store update plus one render per
                        // event would drown the UI. Drain whatever is
                        // already queued and apply it in a single update.
                        let mut batch = vec![event];
                        while let Ok(more) = relay_rx.try_recv() {
                            batch.push(more);
                        }
                        let _ = this.update_in(cx, |view, window, cx| {
                            view.store.update(cx, |store, _| {
                                store.window_active = window.is_window_active();
                                for event in batch {
                                    match event {
                                        RelayEvent::Received { event, .. } => {
                                            store.on_relay_event(event);
                                        }
                                        RelayEvent::Status { delta } => {
                                            store.on_status(delta);
                                        }
                                    }
                                }
                                for ping in store.pending_notifications.drain(..) {
                                    crate::notify::send(&view.tokio, ping);
                                }
                            });
                            cx.notify();
                        });
                    }
                    fix = geo_rx.as_mut().expect("geo_rx present unless done").recv(), if !geo_done => {
                        match fix {
                            Some(fix) => {
                                let _ = this.update(cx, |view, cx| {
                                    view.store.update(cx, |store, _| store.set_geo_fix(fix));
                                    cx.notify();
                                });
                            }
                            None => {} // fetch failed; retry on next browse
                        }
                        geo_done = true; // one-shot either way
                    }
                }
            }
        })
        .detach();

        // BLE mesh pump.
        if let Some(mut mesh_rx) = mesh_rx {
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    let Some(event) = mesh_rx.recv().await else {
                        return; // node gone
                    };
                    // Coalesce bursts of mesh events into one store update
                    // and one render (same rationale as the relay pump).
                    let mut batch = vec![event];
                    while let Ok(more) = mesh_rx.try_recv() {
                        batch.push(more);
                    }
                    // A DM for the conversation that's currently open is
                    // read on arrival; don't leave an unread badge up.
                    let senders: Vec<[u8; 8]> = batch.iter().filter_map(|e| match e {
                        MeshEvent::PrivateMessage { sender_id, .. } => Some(*sender_id),
                        _ => None,
                    }).collect();
                    let _ = this.update_in(cx, |view, window, cx| {
                        view.store.update(cx, |store, _| {
                            store.window_active = window.is_window_active();
                            for event in batch {
                                store.on_mesh_event(event);
                            }
                            for ping in store.pending_notifications.drain(..) {
                                crate::notify::send(&view.tokio, ping);
                            }
                            // A DM for the conversation that's currently
                            // open is read on arrival; don't leave an
                            // unread badge up.
                            for sender in senders {
                                if matches!(&view.space, Space::Person(peer, _) if *peer == sender) {
                                    store.mark_dm_read(&sender);
                                }
                            }
                        });
                        cx.notify();
                    });
                }
            })
            .detach();
        }

        // Presence heartbeat: announce us every 60 s while a channel is open.
        {
            let heartbeat_store = store.downgrade();
            cx.spawn(async move |_, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(60))
                        .await;
                    let _ = heartbeat_store.update(cx, |store, _| store.heartbeat());
                }
            })
            .detach();
        }

        // The titlebar fold's niri half. Seeded before the first paint:
        // niri tiles a window at birth and the window is not in niri's
        // list until it maps, so the best pre-paint answer is "tiled
        // while niri is there"; a rule-floated birth corrects within one
        // tick. No niri (any other desktop) never answers, and the bar
        // stays. The tick then re-asks on an idle beat: render cannot
        // tick (an idle window draws no frames), and tiling changes land
        // without input. The windows are matched by pid or app_id: the
        // dev run lives in a container, whose pid namespace numbers
        // processes differently from the host pids niri sees, and the
        // app_id crosses that boundary.
        let app_id = std::env::var("FLATPAK_ID").unwrap_or_else(|_| "backchat".to_string());
        let niri_tiled = niri::own_app_windows(&app_id).is_ok();
        {
            let niri_view = cx.weak_entity();
            cx.spawn(async move |_, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(2))
                        .await;
                    // a failed ask (no niri, restart) keeps the last answer
                    let own = cx
                        .background_spawn({
                            let app_id = app_id.clone();
                            async move { niri::own_app_windows(&app_id) }
                        })
                        .await;
                    if let Ok(own) = own {
                        let tiled = own.iter().any(|w| w.is_floating == Some(false));
                        let _ = niri_view.update(cx, |view, cx| {
                            if view.niri_tiled != tiled {
                                view.niri_tiled = tiled;
                                cx.notify();
                            }
                        });
                    }
                }
            })
            .detach();
        }

        let input = cx.new(|cx| TextInput::focused("", "", cx));
        // List-debug: replace the log with rows of known lengths at the top
        // of the view so measured heights can be correlated with content
        // without waiting for real traffic.
        if std::env::var("BACKCHAT_LIST_DEBUG").is_ok() {
            store.update(cx, |store, _| {
                store.mesh.clear();
                store.channel.clear();
                store.system_line("tiny");
                store.system_line("word ".repeat(12).trim_end()); // 60 chars
                store.system_line("word ".repeat(30).trim_end()); // 150
                store.system_line("word ".repeat(60).trim_end()); // 300
            });
        }
        Self {
            store,
            input,
            log_list: ListState::new(0, ListAlignment::Top, px(256.)),
            browse_scroll: ScrollHandle::new(),
            space: Space::Mesh,
            last_count: 0,
            last_first: None,
            lines_cache: Rc::new(Vec::new()),
            lines_epoch: 0,
            lines_space: None,
            dm_cache: None,
            last_max_offset: px(0.),
            last_offset: px(0.),
            pin_bottom: false,
            last_space: Space::Mesh,
            browsing: false,
            last_browsing: false,
            browse_targets: Vec::new(),
            browse_target_kids: Vec::new(),
            browse_selected: None,
            browse_saved_order: Vec::new(),
            browse_default: None,
            browse_filter: String::new(),
            niri_tiled,
            tokio,
        }
    }

    /// Enter (or the send button): interpret the input as a command or a
    /// message routed to the current space.
    fn handle_input(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).content.to_string();
        // Over the space's limit the counter is red and Send is disabled:
        // Enter does nothing until the text is shortened.
        if !text.starts_with('/') && text.len() > self.space.message_limit() {
            return;
        }
        // A DM is sent before the composer clears: one refused for length
        // keeps its text so it can be shortened, not retyped.
        if !text.starts_with('/')
            && let Space::Person(peer, _) = &self.space
        {
            let peer = *peer;
            if self.store.update(cx, |store, _| store.send_dm_to(peer, &text)) {
                self.input.update(cx, |input, _| input.reset());
            }
            cx.notify();
            return;
        }
        // In the channel browser, the composer is the search box: Enter
        // joins the picked row (or the best match for what was typed).
        if self.browsing
            && matches!(self.space, Space::Channel)
            && (!text.starts_with('/') || text.starts_with("/join"))
        {
            let pick = self.browse_selected.or(self.browse_default);
            if let Some(target) = pick.and_then(|i| self.browse_targets.get(i)).cloned() {
                self.input.update(cx, |input, _| input.reset());
                self.join_channel(&target, cx);
                return;
            }
            let query = text.strip_prefix("/join").unwrap_or(&text).trim().to_string();
            if query.is_empty() {
                return;
            }
            self.input.update(cx, |input, _| input.reset());
            self.join_query(&query, cx);
            return;
        }
        self.input.update(cx, |input, _| input.reset());
        if text.trim().is_empty() {
            return;
        }
        if let Some(arg) = text.strip_prefix("/join ").map(str::trim).filter(|a| !a.is_empty()) {
            self.join_query(&arg.to_string(), cx);
            return;
        }

        if let Some(rest) = text.strip_prefix('/') {
            self.store.update(cx, |store, _| {
                let mut parts = rest.splitn(2, ' ');
                match (parts.next(), parts.next()) {
                    (Some("join"), Some(arg)) if arg.trim().is_empty() => {
                        store.begin_browse();
                        self.browsing = true;
                        self.space = Space::Channel;
                    }
                    (Some("nick"), Some(arg)) => store.set_nickname(arg),
                    (Some("msg"), Some(rest)) => {
                        let mut parts = rest.splitn(2, ' ');
                        match (parts.next(), parts.next()) {
                            (Some(nick), Some(dm)) => store.send_mesh_dm(nick, dm),
                            _ => store.log_mesh("usage: /msg <nick> <text>"),
                        }
                    }
                    (Some("dm"), Some(nick)) => {
                        let nick = nick.trim();
                        match store.open_dm(nick) {
                            Some(peer) => self.space = Space::Person(peer.0, peer.1),
                            None => store.log_mesh(format!("no mesh peer named {nick}")),
                        }
                    }
                    (Some("back"), _) => self.space = Space::Mesh,
                    (Some("peers"), _) => {
                        let names = store.people(crate::store::now_secs())
                            .into_iter()
                            .filter(|p| p.online)
                            .map(|p| p.nickname)
                            .collect::<Vec<_>>();
                        if names.is_empty() {
                            store.log_mesh("nobody in range right now");
                        } else {
                            store.log_mesh(format!("in range: {}", names.join(", ")));
                        }
                    }
                    (Some("fingerprint"), _) => {
                        // Upstream's layout: uppercase hex, groups of four,
                        // one line per 16 chars, so two humans can diff the
                        // blocks by eye. In a DM everything lands in that
                        // conversation's log; elsewhere just ours.
                        match &self.space {
                            Space::Person(peer, nick) => {
                                let (peer, nick) = (*peer, nick.clone());
                                match store.peer_fingerprint(&peer) {
                                    Some(fp) => {
                                        store.log_dm(&peer, format!("{nick}'s fingerprint:"));
                                        store.log_dm(&peer, format_fingerprint(&fp));
                                        store.log_dm(&peer, if store.is_verified_fingerprint(&fp) {
                                            "verified"
                                        } else {
                                            "not verified: compare the blocks with them in person or over a call, then /verify"
                                        });
                                    }
                                    None => store.log_dm(
                                        &peer,
                                        "no handshake yet: their fingerprint shows up after the first message",
                                    ),
                                }
                                match store.my_fingerprint() {
                                    Some(fp) => {
                                        store.log_dm(&peer, "your fingerprint:");
                                        store.log_dm(&peer, format_fingerprint(&fp));
                                    }
                                    None => store.log_dm(
                                        &peer,
                                        "your fingerprint shows up once the mesh radio is up",
                                    ),
                                }
                            }
                            _ => match store.my_fingerprint() {
                                Some(fp) => {
                                    store.log_mesh("your fingerprint:");
                                    store.log_mesh(format_fingerprint(&fp));
                                }
                                None => store
                                    .log_mesh("your fingerprint shows up once the mesh radio is up"),
                            },
                        }
                    }
                    (Some("verify"), _) => match &self.space {
                        Space::Person(peer, nick) => {
                            let (peer, nick) = (*peer, nick.clone());
                            match store.peer_fingerprint(&peer) {
                                Some(fp) => {
                                    store.set_verified(&fp, true);
                                    store.log_dm(&peer, format!(
                                        "{nick} verified: you compared fingerprints out of band"
                                    ));
                                }
                                None => store
                                    .log_dm(&peer, "no handshake yet: nothing to verify"),
                            }
                        }
                        _ => store.log_mesh("/verify works in a private chat (/dm <nick>)"),
                    },
                    (Some("unverify"), _) => match &self.space {
                        Space::Person(peer, nick) => {
                            let (peer, nick) = (*peer, nick.clone());
                            match store.peer_fingerprint(&peer) {
                                Some(fp) => {
                                    store.set_verified(&fp, false);
                                    store.log_dm(&peer, format!("{nick}: verification removed"));
                                }
                                None => store.log_dm(&peer, "no handshake yet: nothing to unverify"),
                            }
                        }
                        _ => store.log_mesh("/unverify works in a private chat (/dm <nick>)"),
                    },
                    (Some("help"), _) => store.system_line(
                        "commands: /join <geohash> · /nick <name> · /dm <nick> · /msg <nick> <text> · /peers · /fingerprint · /verify · /unverify · /back",
                    ),
                    (Some("join"), None) => {
                        store.begin_browse();
                        self.browsing = true;
                        self.space = Space::Channel;
                    }
                    (Some("nick"), None) => store.log_mesh("usage: /nick <name>"),
                    (Some("msg"), None) => store.log_mesh("usage: /msg <nick> <text>"),
                    (Some("dm"), None) => store.log_mesh("usage: /dm <nick>"),
                    (Some(other), _) => {
                        store.log_mesh(format!("unknown command /{other}"))
                    }
                    (None, _) => {}
                }
            });
        } else {
            match &self.space {
                Space::Mesh => self.store.update(cx, |store, _| store.send_mesh(&text)),
                Space::Channel => self.store.update(cx, |store, _| store.send_channel(&text)),
                // Handled above, before the composer cleared.
                Space::Person(..) => {}
            }
        }
        cx.notify();
    }

    /// Join a channel picked in the browser.
    fn join_channel(&mut self, cell: &str, cx: &mut Context<Self>) {
        self.store.update(cx, |store, _| store.join(cell));
        self.browsing = false;
        self.space = Space::Channel;
        self.browse_selected = None;
        cx.notify();
    }

    /// `/join <text>`: a geohash joins as typed; otherwise the text is a
    /// place name with an optional level word ("paris", "paris region",
    /// "paris, texas city"), joined at the best match's cell.
    fn join_query(&mut self, query: &str, cx: &mut Context<Self>) {
        let query = query.trim();
        if geohash::is_valid(query) {
            self.join_channel(&query.to_lowercase(), cx);
            return;
        }
        let (name, len) = places::split_level(query);
        match places::search(name, 1).first() {
            Some(city) => {
                let cell = city.cell(len);
                self.join_channel(&cell, cx);
                let label = city.label();
                self.store.update(cx, |store, _| {
                    store.log_channel(format!("#{cell} is the {} cell around {label}", geohash::level_name(len)))
                });
            }
            // Not a geohash or a known place: join reports why.
            None => self.join_channel(query, cx),
        }
    }

    /// Arrow keys in the channel browser move the row pick.
    fn browse_step(&mut self, step: isize, cx: &mut Context<Self>) {
        if !self.browsing || self.browse_targets.is_empty() {
            return;
        }
        let last = self.browse_targets.len() as isize - 1;
        let from = self.browse_selected.or(self.browse_default).map(|i| i as isize);
        let to = match from {
            Some(i) => (i + step).clamp(0, last),
            None if step > 0 => 0,
            None => last,
        } as usize;
        self.browse_selected = Some(to);
        if let Some(&kid) = self.browse_target_kids.get(to) {
            self.browse_scroll.scroll_to_item(kid);
        }
        cx.notify();
    }
}

impl Focusable for ChatView {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = crate::store::now_secs();
        let (people, mesh_peers, mesh_up, restarting, relays, here, geohash, channel_people, active_channels) =
            self.store.update(cx, |store, _| {
                (
                    store.people(now),
                    store.mesh_peer_count(now),
                    store.mesh_is_up(),
                    store.mesh_is_restarting(),
                    store.connected_relays,
                    store.peers_here(now),
                    store.geohash.clone(),
                    store.channel_people(now),
                    store.scan_rows().len(),
                )
            });
        let space = self.space.clone();
        // Verified state for the open DM (drives the header suffix).
        let dm_verified = match &space {
            Space::Person(peer, _) => self.store.update(cx, |store, _| {
                store
                    .peer_fingerprint(peer)
                    .map(|fp| store.is_verified_fingerprint(&fp))
                    .unwrap_or(false)
            }),
            _ => false,
        };

        // The channel browser replaces the log when open.
        let browsing = self.browsing && matches!(space, Space::Channel);

        // Logs for the active space (unused while browsing). Cached per
        // (space, log epoch): a frame with no new lines reuses the
        // snapshot instead of cloning up to a thousand rows every frame.
        let epoch = self.store.read(cx).log_epoch;
        let lines: Rc<Vec<ChatLine>> = if browsing {
            Rc::new(Vec::new())
        } else {
            match &space {
                Space::Mesh | Space::Channel => {
                    if self.lines_epoch == epoch && self.lines_space.as_ref() == Some(&space) {
                        self.lines_cache.clone()
                    } else {
                        let snapshot = match &space {
                            Space::Mesh => self.store.update(cx, |store, _| store.mesh.clone()),
                            Space::Channel => {
                                self.store.update(cx, |store, _| store.channel.clone())
                            }
                            _ => unreachable!(),
                        };
                        let snapshot = Rc::new(snapshot);
                        self.lines_cache = snapshot.clone();
                        self.lines_epoch = epoch;
                        snapshot
                    }
                }
                Space::Person(peer, _) => {
                    if let Some((cached_peer, cached)) = &self.dm_cache
                        && *cached_peer == *peer
                        && self.lines_epoch == epoch
                    {
                        cached.clone()
                    } else {
                        let snapshot: Rc<Vec<ChatLine>> = Rc::new(self.store.update(cx, |store, _| {
                            store
                                .dm_history(peer)
                                .iter()
                                .map(|dm| {
                                    if dm.notice {
                                        ChatLine::System { text: dm.content.clone() }
                                    } else {
                                        ChatLine::Message {
                                            sender: dm.sender.clone(),
                                            content: dm.content.clone(),
                                            ours: dm.ours,
                                            timestamp: dm.timestamp,
                                        }
                                    }
                                })
                                .collect()
                        }));
                        self.dm_cache = Some((*peer, snapshot.clone()));
                        self.lines_epoch = epoch;
                        snapshot
                    }
                }
            }
        };
        if !browsing {
            self.lines_space = match &space {
                Space::Mesh | Space::Channel => Some(space.clone()),
                _ => None,
            };
        }

        if browsing {
            // Empty the list for real: leaving the browser splices the
            // fresh log in at 0, and any stale items would linger past the
            // end as zero-height phantom rows.
            if self.last_count != 0 {
                self.log_list.splice(0..self.last_count, 0);
                self.last_count = 0;
            }
            self.last_first = None;
            self.last_space = space.clone();
            self.last_browsing = true;
        } else {
            // Pin-to-bottom follow: while new rows arrive (or measured row
            // heights are still settling), keep the last row revealed every
            // frame. gpui's list counts never-rendered rows as zero height
            // and clamps wheel scrolling to the measured total, so a burst
            // of messages otherwise strands the reader above the bottom.
            // Stop following on the first quiet frame away from the bottom:
            // nothing new, no height corrections, not at the end. That is a
            // reader scrolling up, and we must not yank them back.
            let count = lines.len();
            // Scroll offsets run negative going down; max_offset is the
            // positive content-minus-viewport distance.
            let max_offset = self.log_list.max_offset_for_scrollbar().height;
            let offset = -self.log_list.scroll_px_offset_for_scrollbar().y;
            let at_bottom = offset >= max_offset - px(2.0);
            let switched = self.last_space != space || self.last_browsing != browsing;
            let grew = count != self.last_count;
            let heights_settled = max_offset != self.last_max_offset;
            // An upward move since last frame is the reader wheeling: the
            // wheel lands after this frame's follow, so we only see it
            // here. This must win over grew/heights_settled, which are
            // both permanently true in a busy channel and would otherwise
            // keep yanking the reader back to the bottom.
            let moved_up = offset < self.last_offset - px(1.0);
            if switched || (grew && at_bottom) {
                self.pin_bottom = true;
            } else if moved_up || (!grew && !heights_settled && !at_bottom) {
                self.pin_bottom = false;
            }
            self.last_offset = offset;
            // Splice only when the content actually changed: an every-frame
            // splice churns the item tree and (before the vendor fix) reset
            // the scroll offset into the spliced range every frame, making
            // the log unscrollable.
            // A pure append inserts just the new tail, so measured heights
            // and the scroll offset survive. A shift (the 1000-line cap
            // draining from the front) changes the count by zero, so it is
            // detected via the first line and respliced wholesale.
            let first_key = lines.first().map(|l| match l {
                ChatLine::System { text } => format!("s{text}"),
                ChatLine::Message { sender, content, timestamp, .. } => {
                    format!("m{sender}{}{content}", timestamp)
                }
            });
            let shifted = count == self.last_count && first_key != self.last_first;
            if count != self.last_count || shifted {
                if count > self.last_count {
                    self.log_list
                        .splice(self.last_count..self.last_count, count - self.last_count);
                } else {
                    self.log_list.splice(0..self.last_count, count);
                }
            }
            self.last_first = first_key;
            if count > 0 && self.pin_bottom {
                self.log_list.scroll_to_reveal_item(count - 1);
            }
            self.last_count = count;
            self.last_max_offset = max_offset;
            self.last_space = space.clone();
            self.last_browsing = false;
        }

        // The browser's rows (also records which rows Enter and the arrow
        // keys can pick), built before the tree borrows self.
        let browse_kids = if browsing { self.render_browse(cx) } else { Vec::new() };

        // Contextual composer hint.
        let placeholder: SharedString = match &space {
            Space::Mesh => "message everyone nearby \u{b7} /help lists commands".into(),
            Space::Channel if browsing => {
                "type a place or a geohash, then Enter (\u{2191}\u{2193} pick a row)".into()
            }
            Space::Channel => match &geohash {
                Some(g) => format!("message #{g}").into(),
                None => "/join <geohash> to start chatting".into(),
            },
            Space::Person(_, nick) => format!("message {nick}").into(),
        };
        let accent = space.hue();
        self.input.update(cx, |input, _| {
            input.set_placeholder(placeholder);
            input.pass_vertical = browsing;
            input.accent = accent;
        });
        let input_text = self.input.read(cx).content.to_string();
        let message_limit = self.space.message_limit();
        let over_limit = !input_text.starts_with('/') && input_text.len() > message_limit;

        // Header: space identity + one status line of meta.
        let (title, meta, _meta_hue) = match &space {
            Space::Mesh => (
                "mesh".to_string(),
                if restarting {
                    "radio restarting\u{2026}".to_string()
                } else if !mesh_up {
                    "radio off".to_string()
                } else {
                    format!("{mesh_peers} in range")
                },
                MESH,
            ),
            Space::Channel if browsing => (
                "channels".to_string(),
                if relays == 0 {
                    "connecting\u{2026}".to_string()
                } else if active_channels == 0 {
                    "finding active channels\u{2026}".to_string()
                } else {
                    format!("{active_channels} active channels")
                },
                RELAY,
            ),
            Space::Channel => match &geohash {
                Some(g) => (
                    format!("#{g}"),
                    {
                        let teleported = self.store.read(cx).is_teleported(g);
                        let mut meta = places::describe(g).map(|p| format!("{p} \u{b7} ")).unwrap_or_default();
                        if teleported {
                            meta.push_str("teleported \u{b7} ");
                        }
                        meta.push_str(&if relays == 0 {
                            "connecting\u{2026}".to_string()
                        } else {
                            format!("{here} here")
                        });
                        meta
                    },
                    RELAY,
                ),
                None => ("channel".to_string(), "not joined".to_string(), RELAY),
            },
            Space::Person(_, nick) => (
                nick.clone(),
                "private \u{b7} end-to-end encrypted".to_string(),
                PRIVATE,
            ),
        };

        let row = div()
            .flex()
            .flex_row()
            .flex_1()
            // Without this a tall browser list sizes the row to its content
            // and pushes the composer off the bottom of the window.
            .min_h_0()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(|this, _: &Submit, _window, cx| this.handle_input(cx)))
            .on_action(cx.listener(|this, _: &Up, _window, cx| this.browse_step(-1, cx)))
            .on_action(cx.listener(|this, _: &Down, _window, cx| this.browse_step(1, cx)))
            // ---- Rail -----------------------------------------------------
            .child(
                div()
                    .w(px(216.))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .bg(rgb(SURFACE))
                    .border_r_1()
                    .border_color(rgb(0x1d232c))
                    .py_3()
                    // wordmark
                    .child(
                        div()
                            .px_4()
                            .pb_3()
                            .text_size(px(13.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child("Backchat"),
                    )
                    // spaces
                    .child(space_row(
                        "mesh",
                        "\u{25c7} mesh",
                        MESH,
                        space == Space::Mesh,
                        // The count lives in the header and the rail's
                        // people heading; here only trouble shows.
                        if restarting {
                            Some("restarting\u{2026}".to_string())
                        } else if !mesh_up {
                            Some("off".to_string())
                        } else {
                            None
                        },
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.space = Space::Mesh;
                            this.store.update(cx, |store, _| store.end_browse());
                            this.browsing = false;
                            cx.notify();
                        }),
                    ))
                    .children({
                        // Up to five channel rows: the current one first,
                        // then recently visited cells from history.
                        let mut chans: Vec<String> = Vec::new();
                        if let Some(g) = &geohash {
                            chans.push(g.clone());
                        }
                        let history: Vec<String> = self
                            .store
                            .read(cx)
                            .channel_history()
                            .iter()
                            .map(|m| m.geohash.clone())
                            .collect();
                        for gh in history {
                            if chans.len() >= 5 {
                                break;
                            }
                            if !chans.contains(&gh) {
                                chans.push(gh);
                            }
                        }
                        let rows: Vec<gpui::AnyElement> = chans
                            .iter()
                            .map(|gh| {
                                let current = Some(gh.as_str()) == geohash.as_deref();
                                let selected = current && !browsing && matches!(space, Space::Channel);
                                space_row(
                                    &format!("ch-{gh}"),
                                    &format!("#{gh}"),
                                    RELAY,
                                    selected,
                                    None,
                                    {
                                        let gh = gh.clone();
                                        cx.listener(move |this, _: &ClickEvent, _, cx| {
                                            this.space = Space::Channel;
                                            // Always open the channel's chat;
                                            // "+ join a channel" opens the browser.
                                            this.store.update(cx, |store, _| {
                                                store.end_browse();
                                                if !current {
                                                    store.join(&gh);
                                                }
                                            });
                                            this.browsing = false;
                                            cx.notify();
                                        })
                                    },
                                )
                                .into_any_element()
                            })
                            .collect();
                        // Keep the browser reachable when there's room.
                        if chans.len() < 5 {
                            let mut rows = rows;
                            rows.push(space_row(
                                    "discover",
                                    "+ join a channel",
                                    RELAY,
                                    browsing,
                                    None,
                                    cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.space = Space::Channel;
                                        this.store.update(cx, |store, _| store.begin_browse());
                                        this.browsing = true;
                                        cx.notify();
                                    }),
                            )
                            .into_any_element());
                            rows
                        } else {
                            rows
                        }
                    })
                    // who's in the open channel, then who's nearby
                    .when(matches!(space, Space::Channel) && !browsing && geohash.is_some(), |rail| {
                        const SHOWN: usize = 12;
                        let more = channel_people.len().saturating_sub(SHOWN);
                        rail.child(rail_label(format!(
                            "IN #{} \u{b7} {}",
                            geohash.clone().unwrap_or_default(),
                            here
                        )))
                        .children(channel_people.iter().take(SHOWN).map(|name| {
                            div()
                                .mx_2()
                                .px_3()
                                .py_1()
                                .text_size(px(13.))
                                .text_color(rgb(TEXT))
                                .text_ellipsis()
                                .child(name.clone())
                        }))
                        .when(more > 0, |rail| {
                            rail.child(
                                div()
                                    .px_5()
                                    .py_1()
                                    .text_size(px(12.))
                                    .text_color(rgb(DIM))
                                    .child(format!("and {more} more")),
                            )
                        })
                    })
                    .child(rail_label(if mesh_peers == 0 {
                        "NEARBY \u{b7} none in range".to_string()
                    } else {
                        format!("NEARBY \u{b7} {mesh_peers} in range")
                    }))
                    .children(people.iter().map(|row| person_row(row, &space, cx)))
                    .child(div().flex_1())
                    // own identity at the rail's foot: click to rename
                    .child(
                        div()
                            .id("own-nick")
                            .mx_2()
                            .px_3()
                            .py_1()
                            .rounded(px(6.))
                            .flex()
                            .flex_row()
                            .gap_1()
                            .text_size(px(12.))
                            .text_color(rgb(DIM))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x161c24)).text_color(rgb(TEXT)))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.input.update(cx, |input, _| input.set_text("/nick "));
                                window.focus(&this.input.focus_handle(cx));
                                cx.notify();
                            }))
                            .child(self.store.read(cx).nickname_or_id())
                            .child(div().text_color(rgb(0x4a535f)).child("\u{b7} change name")),
                    ),
            )
            // ---- Main area -------------------------------------------------
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    // space header
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .gap_3()
                            .px_5()
                            .py_3()
                            .border_b_1()
                            .border_color(rgb(0x1d232c))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(space.hue()))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(DIM))
                                    .child(meta),
                            )
                            // In a DM, the verification state is a button:
                            // it shows the fingerprints to compare.
                            .when(matches!(space, Space::Person(..)), |header| {
                                header.child(
                                    div()
                                        .id("verify")
                                        .text_size(px(11.))
                                        .text_color(rgb(if dm_verified { 0x4ade80 } else { PRIVATE }))
                                        .cursor_pointer()
                                        .hover(|s| s.underline())
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.input.update(cx, |input, _| input.set_text("/fingerprint"));
                                            this.handle_input(cx);
                                        }))
                                        .child(if dm_verified {
                                            "\u{2713} verified"
                                        } else {
                                            "not verified \u{b7} compare fingerprints"
                                        }),
                                )
                            }),
                    )
                    // conversation (or channel browser): the log is a
                    // virtualized list; the browser is a plain scroller
                    .child(if browsing {
                        div()
                            .id("log")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.browse_scroll)
                            .flex()
                            .flex_col()
                            .py_3()
                            .children(browse_kids)
                            .into_any_element()
                    } else {
                        match self.empty_panel(&space, &lines, cx) {
                            Some(panel) => div()
                                .flex_1()
                                .min_h_0()
                                .flex()
                                .flex_col()
                                .py_3()
                                .children(panel)
                                .into_any_element(),
                            None => {
                                let hue = space.hue();
                                // The list must size itself: it draws its
                                // items in prepaint, so it contributes no
                                // layout height of its own. As a flex child
                                // with flex_1 it fills the log area.
                                let show_names = !matches!(space, Space::Person(..));
                                list(self.log_list.clone(), move |ix, window, _cx| {
                                    if std::env::var("BACKCHAT_LIST_DEBUG").is_ok() {
                                        eprintln!("[row] ix {} of {}", ix, lines.len());
                                    }
                                    chat_row(&lines, ix, hue, show_names, window)
                                        .unwrap_or_else(|| div().into_any_element())
                                })
                                .flex_1()
                                .min_h_0()
                                .py_3()
                                .into_any_element()
                            }
                        }
                    })
                    // slash menu
                    .when(input_text.starts_with('/') && !input_text.contains(' '), |root| {
                        let typed = input_text.to_lowercase();
                        let matches: Vec<&str> = COMMANDS
                            .iter()
                            .copied()
                            .filter(|c| c.starts_with(&typed))
                            .collect();
                        if matches.is_empty() {
                            root
                        } else {
                            root.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap_1()
                                    .px_4()
                                    .pb_1()
                                    .children(matches.into_iter().map(|cmd| {
                                        div()
                                            .id(SharedString::from(format!("cmd-{cmd}")))
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(6.))
                                            .bg(rgb(SURFACE))
                                            .text_size(px(12.))
                                            .text_color(rgb(space.hue()))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(RAISED)))
                                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                                let fill = format!("{cmd} ");
                                                this.input
                                                    .update(cx, |input, _| input.set_text(&fill));
                                                cx.notify();
                                            }))
                                            .child(cmd)
                                    })),
                            )
                        }
                    })
                    // composer
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_end()
                            .gap_2()
                            .px_3()
                            .py_3()
                            .bg(rgb(SURFACE))
                            .child(
                                div()
                                    .flex_1()
                                    .px_2()
                                    .py_1p5()
                                    .rounded(px(8.))
                                    .bg(rgb(BG))
                                    .border_1()
                                    .border_color(rgb(0x1d232c))
                                    .flex()
                                    .flex_row()
                                    .items_end()
                                    .gap_2()
                                    .child(self.input.clone())
                                    // Length against this space's limit
                                    // (bytes: one per plain character, up
                                    // to four for an emoji); red past it.
                                    // (In the browser the box is a search
                                    // field: no counter.)
                                    .when(
                                        !browsing && !input_text.is_empty() && !input_text.starts_with('/'),
                                        |field| {
                                            field.child(
                                                div()
                                                    .flex_none()
                                                    .mb(px(5.))
                                                    .text_size(px(11.))
                                                    .text_color(rgb(if over_limit { OVER_LIMIT } else { DIM }))
                                                    .child(format!("{}/{message_limit}", input_text.len())),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .id("send")
                                    .mb(px(4.))
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(8.))
                                    .bg(rgb(space.hue()))
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(BG))
                                    .when(over_limit, |button| button.opacity(0.35))
                                    .when(!over_limit, |button| {
                                        button
                                            .cursor_pointer()
                                            .hover(|s| s.opacity(0.85))
                                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                                this.handle_input(cx);
                                            }))
                                    })
                                    .child(if browsing { "Join" } else { "\u{25b8}" }),
                            ),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .size_full()
            // the titlebar folds away while the window is edge-tiled
            // or maximized: the tile frames the window already. niri
            // answers through the IPC (its xdg tiled states are a CSD
            // hint only); other compositors answer through the states
            // where they send them
            .children(
                (!(titlebar::window_is_tiled(window) || self.niri_tiled)).then(|| {
                    titlebar::bar(
                        "Backchat".into(),
                        window.window_controls(),
                        titlebar::TitlebarIcons {
                            minimize: "icons/titlebar_minimize.svg".into(),
                            maximize: "icons/titlebar_maximize.svg".into(),
                            close: "icons/titlebar_close.svg".into(),
                        },
                        titlebar::TitlebarColors {
                            background: rgb(SURFACE),
                            border: rgb(0x1d232c),
                            title: rgb(DIM),
                            ink: rgb(DIM),
                            hover: rgb(RAISED),
                        },
                    )
                }),
            )
            .child(row)
    }
}

/// A rail section heading.
fn rail_label(text: String) -> AnyElement {
    div()
        .px_5()
        .pt_4()
        .pb_1()
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(DIM))
        .child(text)
        .into_any_element()
}

/// A small text tooltip.
struct TextTooltip(SharedString);

impl Render for TextTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded(px(6.))
            .bg(rgb(RAISED))
            .border_1()
            .border_color(rgb(0x2a3340))
            .text_size(px(11.))
            .text_color(rgb(TEXT))
            .child(self.0.clone())
    }
}

fn tooltip(text: &'static str) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    move |_window, cx| cx.new(|_| TextTooltip(text.into())).into()
}

/// One rail row: a transport space with a live count.
fn space_row(
    id: &str,
    label: &str,
    hue: u32,
    selected: bool,
    badge: Option<String>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("space-{id}")))
        .mx_2()
        .px_3()
        .py_1p5()
        .rounded(px(8.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .when(selected, |row| row.bg(rgb(RAISED)))
        .when(!selected, |row| row.hover(|s| s.bg(rgb(0x161c24))))
        .on_click(on_click)
        .child(
            div()
                .text_size(px(13.))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if selected { rgb(hue) } else { rgb(TEXT) })
                .child(label.to_string()),
        )
        .when_some(badge, |row, badge| {
            row.child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(DIM))
                    .child(badge),
            )
        })
}

/// One rail row: a person with presence dot and unread badge.
fn person_row(
    row: &PersonRow,
    active: &Space,
    cx: &mut Context<ChatView>,
) -> AnyElement {
    let selected = matches!(active, Space::Person(peer, _) if *peer == row.peer_id);
    let hue = if selected { PRIVATE } else { TEXT };
    div()
        .id(SharedString::from(format!("person-{}", hex::encode(row.peer_id))))
        .mx_2()
        .px_3()
        .py_1p5()
        .rounded(px(8.))
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .when(selected, |r| r.bg(rgb(RAISED)))
        .when(!selected, |r| r.hover(|s| s.bg(rgb(0x161c24))))
        .on_click({
            let peer = (row.peer_id, row.nickname.clone());
            cx.listener(move |this, _: &ClickEvent, _, cx| {
                let (peer_id, name) = peer.clone();
                this.store
                    .update(cx, |store, _| store.mark_dm_read(&peer_id));
                this.space = Space::Person(peer_id, name);
                cx.notify();
            })
        })
        .tooltip(tooltip(if row.online {
            "in Bluetooth range \u{b7} click to message"
        } else {
            "out of range \u{b7} click to see your messages"
        }))
        // presence dot
        .child(
            div()
                .text_size(px(9.))
                .text_color(if row.online { rgb(MESH) } else { rgb(DIM) })
                .child(if row.online { "\u{25cf}" } else { "\u{25cb}" }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.))
                .text_color(if row.online { rgb(hue) } else { rgb(DIM) })
                .text_ellipsis()
                .child(row.nickname.clone()),
        )
        .when(row.verified, |r| {
            r.child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(0x4ade80))
                    .child("\u{2713}"),
            )
        })
        .when(row.unread > 0, |r| {
            r.child(
                div()
                    .px_1p5()
                    .rounded_full()
                    .bg(rgb(PRIVATE))
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(BG))
                    .child(format!("{}", row.unread)),
            )
        })
        .into_any_element()
}

/// A dim uppercase browser section label.
fn section_label(text: &str) -> AnyElement {
    div()
        .px_5()
        .mt_1()
        .pt_4()
        .pb_1()
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(DIM))
        .child(text.to_string())
        .into_any_element()
}

/// A quiet centered browser status line.
fn status_line(text: impl Into<String>) -> AnyElement {
    div()
        .px_5()
        .py_1()
        .text_size(px(12.))
        .italic()
        .text_color(rgb(DIM))
        .child(text.into())
        .into_any_element()
}

/// What one browser row shows: the place on the left by the name, a
/// short detail after it, and the people count on the right.
struct BrowseRow {
    place: Option<String>,
    detail: String,
    /// None: not counted (a place nobody is sampling); Some(0) is shown.
    people: Option<usize>,
}

/// One click-to-join row of the channel browser. `key` scopes the element
/// id: a geohash can appear in more than one section (ladder, history,
/// scan), and duplicate ids corrupt gpui's element state, dead clicks.
fn browse_row(
    key: &str,
    gh: &str,
    info: BrowseRow,
    selected: bool,
    saved: bool,
    cx: &mut Context<ChatView>,
) -> AnyElement {
    let group = SharedString::from(format!("row-{key}-{gh}"));
    let left_meta = match (&info.place, info.detail.is_empty()) {
        (Some(place), false) => format!("{place} \u{b7} {}", info.detail),
        (Some(place), true) => place.clone(),
        (None, _) => info.detail.clone(),
    };
    div()
        .id(SharedString::from(format!("join-{key}-{gh}")))
        .group(group.clone())
        .mx_2()
        .px_3()
        .py_1p5()
        .rounded(px(8.))
        .flex()
        .flex_row()
        .items_baseline()
        .gap_2()
        .cursor_pointer()
        .when(selected, |r| r.bg(rgb(RAISED)))
        .hover(|r| r.bg(rgb(RAISED)))
        .on_click({
            let gh = gh.to_string();
            cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.join_channel(&gh, cx);
            })
        })
        .child(
            div()
                .flex_none()
                .text_color(rgb(RELAY))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(format!("#{gh}")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.))
                .text_color(rgb(DIM))
                .text_ellipsis()
                .child(left_meta),
        )
        .children(info.people.map(|n| {
            div()
                .flex_none()
                .text_size(px(12.))
                .text_color(rgb(if n > 0 { TEXT } else { 0x4a535f }))
                .child(people_label(n))
        }))
        .child(
            div()
                .id(SharedString::from(format!("save-{key}-{gh}")))
                .flex_none()
                .px_1()
                .text_size(px(13.))
                .text_color(rgb(if saved { RELAY } else { DIM }))
                // Unsaved stars appear with the row's hover or pick.
                .when(!saved && !selected, |star| {
                    star.opacity(0.).group_hover(group.clone(), |s| s.opacity(1.))
                })
                .hover(|s| s.text_color(rgb(TEXT)))
                .on_click({
                    let gh = gh.to_string();
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.store.update(cx, |store, _| store.toggle_saved(&gh));
                        cx.notify();
                    })
                })
                .child(if saved { "\u{2605}" } else { "\u{2606}" }),
        )
        .into_any_element()
}

/// Compact relative age: "just now", "4m ago", "3h ago", "2d ago".
fn rel_time(secs: i64) -> String {
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

impl ChatView {
    /// The active space's conversation: day-separated rows with messenger
    /// alignment (mine right-aligned bubbles, theirs left) and designed
    /// empty states.
    /// The empty-state intro: a centered glyph with a small message under
    /// it. Returns None when the log has rows for the virtualized list.
    fn empty_panel(
        &self,
        space: &Space,
        lines: &[ChatLine],
        cx: &mut Context<Self>,
    ) -> Option<Vec<AnyElement>> {
        if lines.iter().any(|l| matches!(l, ChatLine::Message { .. })) {
            return None;
        }
        let (glyph, message, hint): (&str, String, String) = match space {
            Space::Mesh => {
                let nearby = self.store.read(cx).mesh_peer_count(crate::store::now_secs());
                if nearby == 0 {
                    (
                        "\u{25c7}",
                        "no one in range yet".into(),
                        "people show up here when their phone is nearby with bitchat open".into(),
                    )
                } else {
                    (
                        "\u{25c7}",
                        format!("{nearby} nearby \u{b7} no messages yet"),
                        "anything you send here reaches everyone in Bluetooth range".into(),
                    )
                }
            }
            Space::Channel => match &self.store.read(cx).geohash {
                Some(g) => (
                    "#",
                    format!("#{g} is quiet right now"),
                    "messages live for the last hour only".into(),
                ),
                None => (
                    "#",
                    "join a channel".into(),
                    "/join <geohash>, e.g. /join 9q8yy (San Francisco)".into(),
                ),
            },
            Space::Person(_, nick) => (
                "\u{25c7}",
                format!("private with {nick}"),
                "the first message opens the encrypted channel; it may take a second".into(),
            ),
        };
        Some(vec![
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .px_8()
                .child(
                    div()
                        .text_size(px(30.))
                        .text_color(rgb(space.hue()))
                        .child(glyph),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT))
                        .child(message),
                )
                .child(
                    div()
                        .max_w(px(380.))
                        .text_size(px(12.))
                        .text_center()
                        .text_color(rgb(DIM))
                        .child(hint),
                )
                .into_any_element(),
        ])
    }

    /// The channel browser: three sections (location ladder, your
    /// channels, live activity), every row click-to-join. Typing
    /// "/join dr5" live-filters the rows to cells starting with dr5.
    fn render_browse(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let now = crate::store::now_secs();
        let input = self.input.read(cx).content.to_string();
        // The composer is the search box: "/join x" or just "x".
        let query = input
            .strip_prefix("/join")
            .unwrap_or(if input.starts_with('/') { "" } else { &input })
            .trim()
            .to_string();
        if query != self.browse_filter {
            self.browse_filter = query.clone();
            self.browse_selected = None;
        }
        let filter = Some(query.to_lowercase()).filter(|q| !q.is_empty());
        let typed_cell = filter.clone().filter(|f| geohash::is_valid(f));
        let keep = |gh: &str| -> bool {
            filter.as_deref().is_none_or(|f| gh.starts_with(f))
        };

        let (geo_loading, scanning) = self
            .store
            .update(cx, |store, _| (store.geo_loading(), store.scanning()));
        let store = self.store.read(cx);
        let scan = store.scan_rows();
        // People counts by cell, for the ladder rows and the mask rule.
        let counts: std::collections::HashMap<String, usize> =
            scan.iter().map(|r| (r.geohash.clone(), r.people)).collect();
        let ladder = store.ladder();
        let history: Vec<(String, i64)> = store
            .channel_history()
            .iter()
            .map(|m| (m.geohash.clone(), m.last_seen))
            .collect();
        let saved_cells: Vec<String> = store.saved_channels().to_vec();

        let ladder: Vec<_> = ladder.into_iter().filter(|(gh, ..)| keep(gh)).collect();
        let history: Vec<_> = history.into_iter().filter(|(gh, _)| keep(gh)).collect();
        // Saved: most people first, ties in the order saved. Re-sorted as
        // counts arrive, but frozen while the arrow keys hold a pick.
        let mut saved: Vec<String> = saved_cells.iter().filter(|gh| keep(gh)).cloned().collect();
        let frozen = self.browse_selected.is_some()
            && saved.len() == self.browse_saved_order.len()
            && saved.iter().all(|gh| self.browse_saved_order.contains(gh));
        if frozen {
            saved = self.browse_saved_order.clone();
        } else {
            // A stable sort keeps the saved order among equal counts.
            saved.sort_by_key(|gh| std::cmp::Reverse(counts.get(gh).copied().unwrap_or(0)));
            self.browse_saved_order = saved.clone();
        }
        let scan: Vec<_> = scan.into_iter().filter(|r| keep(&r.geohash)).collect();
        // Places by name, with the level word if one was typed.
        let place_rows: Vec<(String, String, usize)> = match &filter {
            Some(f) => {
                let (name, len) = places::split_level(f);
                places::search(name, 6)
                    .into_iter()
                    .map(|city| (city.cell(len), city.label(), len))
                    .collect()
            }
            None => Vec::new(),
        };
        let nothing_matches = ladder.is_empty()
            && history.is_empty()
            && scan.is_empty()
            && saved.is_empty()
            && place_rows.is_empty()
            && typed_cell.is_none();

        // Rows are pushed through `row`, which records each one as a
        // target (for Enter and the arrow keys) and marks the picked one.
        let selected = self.browse_selected;
        let mut targets: Vec<String> = Vec::new();
        let mut target_kids: Vec<usize> = Vec::new();
        let mut kids: Vec<AnyElement> = Vec::new();
        let mut row = |kids: &mut Vec<AnyElement>, key: &str, gh: &str, info: BrowseRow, cx: &mut Context<Self>| {
            let ix = targets.len();
            let is_saved = saved_cells.iter().any(|s| s == gh);
            targets.push(gh.to_string());
            target_kids.push(kids.len());
            kids.push(browse_row(key, gh, info, selected == Some(ix), is_saved, cx));
        };
        // Sampled cells (location, saved, recent) count from zero once the
        // scan runs; other cells only show a count when traffic was seen.
        let sampled = |gh: &str| -> Option<usize> {
            counts.get(gh).copied().or(scanning.then_some(0))
        };

        if let Some(cell) = &typed_cell {
            kids.push(section_label("GEOHASH"));
            let info = BrowseRow {
                place: places::describe(cell),
                detail: format!(
                    "{} \u{b7} {}",
                    geohash::level_name(cell.len()),
                    geohash::cell_size_label(cell.len())
                ),
                people: counts.get(cell).copied(),
            };
            row(&mut kids, "typed", cell, info, cx);
        }

        if !place_rows.is_empty() {
            kids.push(section_label("PLACES"));
            for (gh, place, len) in &place_rows {
                let info = BrowseRow {
                    place: Some(place.clone()),
                    detail: geohash::level_name(*len).to_string(),
                    people: counts.get(gh).copied(),
                };
                row(&mut kids, "place", gh, info, cx);
            }
        }

        if !saved.is_empty() {
            kids.push(section_label("SAVED"));
            for gh in &saved {
                let info = BrowseRow {
                    place: places::describe(gh),
                    detail: geohash::level_name(gh.len()).to_string(),
                    people: sampled(gh),
                };
                row(&mut kids, "saved", gh, info, cx);
            }
        }

        if !ladder.is_empty() {
            kids.push(section_label("FROM YOUR LOCATION (EST.)"));
            for (gh, level, label) in &ladder {
                let place = if label.is_empty() { places::describe(gh) } else { Some(label.clone()) };
                let info = BrowseRow { place, detail: level.to_string(), people: sampled(gh) };
                row(&mut kids, "loc", gh, info, cx);
            }
        } else if geo_loading && filter.is_none() {
            kids.push(status_line("estimating your location\u{2026}"));
        }

        if !history.is_empty() {
            kids.push(section_label("YOUR CHANNELS"));
            for (gh, last) in &history {
                let info = BrowseRow {
                    place: places::describe(gh),
                    detail: format!("visited {}", rel_time(now - last)),
                    people: sampled(gh),
                };
                row(&mut kids, "hist", gh, info, cx);
            }
        }

        if !scan.is_empty() {
            kids.push(section_label("ACTIVE RIGHT NOW"));
            for r in &scan {
                // Everything here is active; only say when it went quiet.
                let age = now - r.last;
                let info = BrowseRow {
                    place: places::describe(&r.geohash),
                    detail: if age >= 60 { format!("active {}", rel_time(age)) } else { String::new() },
                    people: Some(r.people),
                };
                row(&mut kids, "scan", &r.geohash, info, cx);
            }
        } else if scanning && filter.is_none() {
            kids.push(status_line("listening for active channels\u{2026}"));
        }

        if nothing_matches {
            if let Some(f) = &filter {
                kids.push(status_line(format!(
                    "no place or geohash matches {f:?}. geohashes use 0-9 and b-z, without a, i, l, o"
                )));
            } else if !geo_loading {
                kids.push(status_line("nothing yet. type a place or a geohash to go anywhere"));
            }
        }

        // With something typed, Enter takes the first row unless the
        // arrow keys picked another.
        self.browse_default = (filter.is_some() && !targets.is_empty()).then_some(0);
        if let Some(i) = self.browse_selected.filter(|i| *i >= targets.len()) {
            self.browse_selected = targets.len().checked_sub(1).or(Some(i)).filter(|_| !targets.is_empty());
        }
        self.browse_targets = targets;
        self.browse_target_kids = target_kids;
        kids
    }
}

/// Calendar-day label from a unix day number (no date crate; civil-from-days).
fn day_label(day: i64) -> String {
    let z = day + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!("{} {} {}", MONTHS[(m - 1) as usize], d, era * 400 + yoe as i64 + if m <= 2 { 1 } else { 0 })
}

/// Seconds east of UTC at `unix_secs` in the local timezone (daylight
/// saving included), from the C library's tz database.
fn utc_offset(unix_secs: i64) -> i64 {
    let t = unix_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r only reads `t` and writes the caller-owned `tm`.
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if ok { tm.tm_gmtoff as i64 } else { 0 }
}

/// Local calendar day number of a timestamp (for day separators).
fn local_day(unix_secs: i64) -> i64 {
    (unix_secs + utc_offset(unix_secs)).div_euclid(86_400)
}

/// Local wall-clock time, "18:26".
fn format_time(unix_secs: i64) -> String {
    let secs = (unix_secs + utc_offset(unix_secs)).rem_euclid(86_400);
    format!("{:02}:{:02}", secs / 3600, (secs % 3600) / 60)
}

/// "1 person", "4 people".
fn people_label(n: usize) -> String {
    if n == 1 { "1 person".into() } else { format!("{n} people") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_labels_land_on_the_right_calendar_day() {
        assert_eq!(day_label(0), "Jan 1 1970");
        assert_eq!(day_label(19_723), "Jan 1 2024"); // 54y incl. leap days
        assert_eq!(day_label(20_741), "Oct 15 2026");
        assert_eq!(day_label(20_742), "Oct 16 2026");
    }
}

/// Upstream's fingerprint layout: uppercase hex, groups of four, a
/// newline every 16 chars (four lines for the 64-char string), so two
/// humans can diff the blocks by eye.
fn format_fingerprint(fp: &str) -> String {
    let upper = fp.to_uppercase();
    let mut out = String::new();
    for (i, ch) in upper.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push(if i % 16 == 0 { '\n' } else { ' ' });
        }
        out.push(ch);
    }
    out
}

/// One virtualized log row (and its day separator when the day changed): a
/// pure function of the line slice and the space hue, so gpui's list can
/// build rows lazily instead of every frame. `show_names` is off in a DM,
/// where the header already names the other person.
fn chat_row(
    lines: &[ChatLine],
    ix: usize,
    hue: u32,
    show_names: bool,
    window: &mut Window,
) -> Option<AnyElement> {
    let line = lines.get(ix)?;
    let message_day = |l: &ChatLine| match l {
        ChatLine::Message { timestamp, .. } if *timestamp > 0 => Some(local_day(*timestamp)),
        _ => None,
    };
    let separator = |day: i64| {
        div()
            .w_full()
            .flex()
            .justify_center()
            .pt_3()
            .pb_2()
            .child(div().text_size(px(10.)).text_color(rgb(DIM)).child(day_label(day)))
    };
    let mut row = div().w_full().flex().flex_col();
    // The log opens with the first message's day, above any notices; later
    // rows add a separator only when the day changes.
    if ix == 0 {
        if let Some(day) = lines.iter().find_map(message_day) {
            row = row.child(separator(day));
        }
    } else if let Some(day) = message_day(line) {
        let prev_day = lines[..ix].iter().rev().find_map(message_day);
        if prev_day.is_some_and(|prev| prev != day) {
            row = row.child(separator(day));
        }
    }
    match line {
        ChatLine::System { text } => Some(
            row.child(
                div().w_full().flex().justify_center().px_5().py_0p5().child(
                    // min_w_0 lets this flex item shrink below its
                    // unwrapped text width so long notices wrap instead of
                    // overflowing the pane.
                    div()
                        .min_w_0()
                        .max_w_full()
                        .text_size(px(11.))
                        .text_color(rgb(DIM))
                        .child(text.clone()),
                ),
            )
            .into_any_element(),
        ),
        ChatLine::Message { sender, content, ours, timestamp } => {
            // A message continues a group when the same person sent the
            // previous one within five minutes on the same day: it drops
            // the name and time line and sits closer.
            let grouped = ix > 0
                && matches!(
                    &lines[ix - 1],
                    ChatLine::Message { sender: s, ours: o, timestamp: t, .. }
                        if s == sender && o == ours && *timestamp > 0 && *t > 0
                            && (timestamp - t).abs() < 300
                            && local_day(*t) == local_day(*timestamp)
                );
            let mut body = div().text_size(px(14.)).child(content.clone());
            // Give multi-line bodies a definite height. gpui's taffy sizes
            // list rows from the text's max-content (unwrapped) height and
            // never propagates the wrapped height measured at the final
            // definite width, so rows painted wrapped text over one-line
            // heights. Count the wrap points here and pin the body height;
            // the definite child height propagates up correctly.
            if !content.trim().is_empty() {
                // 4px under the real 396px text width so rounding of shaped
                // advances can only over-count lines, never under-count.
                let wrap_width = px(392.);
                let font = window.text_style().font();
                let mut wrapper = window.text_system().line_wrapper(font, px(14.));
                let fragment = [LineFragment::text(content)];
                let lines_n = wrapper.wrap_line(&fragment, wrap_width).count() + 1;
                if lines_n > 1 {
                    let line_height = TextStyle::default()
                        .line_height
                        .to_pixels(px(14.).into(), window.rem_size());
                    body = body.h((lines_n as f32) * line_height);
                }
            }
            let time = (*timestamp > 0).then(|| {
                div().text_size(px(10.)).text_color(rgb(DIM)).child(format_time(*timestamp))
            });
            let header = (!grouped).then(|| {
                div()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap_2()
                    .when(*ours, |h| h.justify_end())
                    .when(show_names && !*ours, |h| {
                        h.child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(hue))
                                .child(sender.clone()),
                        )
                    })
                    .children(time)
            });
            let bubble = div()
                .flex()
                .flex_col()
                .gap_0p5()
                .max_w(px(420.))
                .min_w_0()
                .px_3()
                .py_1p5()
                .rounded(px(12.))
                .bg(rgb(if *ours { RAISED } else { SURFACE }))
                .children(header)
                .child(body);
            row = row.child(
                div()
                    .w_full()
                    .flex()
                    .when(*ours, |r| r.justify_end())
                    .when(!*ours, |r| r.justify_start())
                    .px_5()
                    .when(grouped, |r| r.pt(px(2.)))
                    .when(!grouped, |r| r.pt_1p5())
                    .child(bubble),
            );
            Some(row.into_any_element())
        }
    }
}
