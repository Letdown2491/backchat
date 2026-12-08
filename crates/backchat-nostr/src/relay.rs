//! Minimal relay client: websocket sessions to a set of relays, NIP-01
//! REQ/EVENT/CLOSE handling, reconnect with backoff. The seam the GPUI app
//! talks to. Port of the transport-relevant half of
//! `NostrRelayManager.swift` (subscription shape and lookback windows).

use crate::event::NostrEvent;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// Relay frames are tiny (events bounded well under this): a per-message
/// cap so a hostile relay cannot drive allocation.
const MAX_RELAY_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// Subscription id (per-relay; we generate globally unique ones).
    pub id: String,
    /// NIP-01 filter as JSON (already shaped by the caller).
    pub filter: serde_json::Value,
}

impl Subscription {
    pub fn new(filter: serde_json::Value) -> Self {
        Self { id: unique_sub_id(), filter }
    }

    /// Override the generated id (used for stable discovery subs).
    pub fn with_id(mut self, id: &str) -> Self {
        self.id = id.to_string();
        self
    }
}

#[derive(Debug, Clone)]
pub enum RelayCommand {
    /// Replace the subscription set on all relays.
    Subscribe(Vec<Subscription>),
    /// Toggle the channel-discovery scan: a relay-wide subscription to
    /// recent geohash traffic (no #g filter), merged with the channel subs
    /// by the manager and re-sent on reconnects. Managed at the manager
    /// level so joining/leaving a channel never kills the scan and vice
    /// versa.
    Discover(bool),
    /// Cells the channel browser lists (location, saved, recent): while
    /// discovery is on, each is sampled by `#g` so its count does not
    /// depend on what the relay-wide scan happens to return. Empty stops.
    Sample(Vec<String>),
    /// Publish a signed event to every connected relay.
    Publish(NostrEvent),
    /// Tear down current sessions and connect to a new relay set (used
    /// when the joined channel's nearest relays change).
    SetRelays(Vec<String>),
    /// Internal: close this session (the manager aborts on SetRelays too;
    /// this is the cooperative path).
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum RelayEvent {
    /// An EVENT received (relay url, event).
    Received { relay: String, event: NostrEvent },
    /// Connectivity changes (a session connected or dropped); delta-summed
    /// for the status banner.
    Status { delta: i32 },
}

static SUB_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Failed connects in a row before a relay is treated as down and its
/// retries slow to `DEAD_RELAY_WAIT`. The geo directory is a living CSV:
/// dead hosts land in the closest-5 set, and a 502ing relay used to pump
/// a connect attempt and a log line every few seconds for the life of
/// the process.
const DEAD_RELAY_FAILURES: u32 = 5;
const DEAD_RELAY_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

/// Wait before the next connect attempt: short doubling backoff while
/// the relay looks alive, then the slow probe once it looks dead.
fn next_wait(failures: u32, backoff: std::time::Duration) -> std::time::Duration {
    if failures >= DEAD_RELAY_FAILURES {
        return DEAD_RELAY_WAIT;
    }
    (backoff * 2).min(std::time::Duration::from_secs(60))
}

fn unique_sub_id() -> String {
    format!("backchat-{}", SUB_COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Relay-wide recent geohash traffic for the channel browser: public
/// posts (20000) from the last hour and presence heartbeats (20001) from
/// the last 5 minutes, the windows the people count uses (upstream's
/// GeohashActivityMonitor asks the same). An explicit limit, because a
/// relay otherwise applies its own small default.
pub fn discovery_subscriptions() -> Vec<Subscription> {
    vec![
        Subscription::new(serde_json::json!({
            "kinds": [20000],
            "since": now_secs() - 3600,
            "limit": 500,
        }))
        .with_id("backchat-discover-chat"),
        Subscription::new(serde_json::json!({
            "kinds": [20001],
            "since": now_secs() - 300,
            "limit": 500,
        }))
        .with_id("backchat-discover-presence"),
    ]
}

/// The listed cells' traffic over exactly the windows the people count
/// uses: heartbeats from the last 5 minutes and posts from the last hour.
/// Relays answer at most a few hundred events per query (500 observed),
/// and one busy cell's hour of heartbeats fills that, so asking for the
/// hour of everything starved the other cells and kept mostly heartbeats
/// too old to count.
pub fn sample_subscriptions(cells: &[String]) -> Vec<Subscription> {
    vec![
        Subscription::new(serde_json::json!({
            "kinds": [20001],
            "#g": cells,
            "since": now_secs() - 300,
            "limit": 500,
        }))
        .with_id("backchat-sample-presence"),
        Subscription::new(serde_json::json!({
            "kinds": [20000],
            "#g": cells,
            "since": now_secs() - 3600,
            "limit": 500,
        }))
        .with_id("backchat-sample-chat"),
    ]
}

/// NIP-01 filter builder for geohash channels: ephemeral messages + presence
/// tagged `#g`, with a lookback window.
pub fn geohash_filter(geohash: &str, since_secs_ago: i64) -> serde_json::Value {
    let since = now_secs() - since_secs_ago;
    serde_json::json!({
        "kinds": [20000, 20001],
        "#g": [geohash],
        "since": since,
    })
}

pub fn bridge_filter(cell: &str, since_secs_ago: i64) -> serde_json::Value {
    let since = now_secs() - since_secs_ago;
    serde_json::json!({
        "kinds": [20000, 20001],
        "#r": [cell],
        "since": since,
    })
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Spawn the relay session task. Returns the command channel (what the app
/// sends) and the event channel (what the app receives). The task runs for
/// the lifetime of the process; drop the handles to shut it down.
pub fn spawn_relay_manager(
    relays: Vec<String>,
) -> (mpsc::UnboundedSender<RelayCommand>, mpsc::UnboundedReceiver<RelayEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<RelayCommand>();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<RelayEvent>();
    tokio::spawn(async move {
        run_manager(relays, cmd_rx, evt_tx).await;
    });
    (cmd_tx, evt_rx)
}

async fn run_manager(
    relays: Vec<String>,
    mut cmd_rx: mpsc::UnboundedReceiver<RelayCommand>,
    evt_tx: mpsc::UnboundedSender<RelayEvent>,
) {
    // One command channel per relay session; the loop below fans commands
    // out to all of them.
    let mut sessions: Vec<Session> = Vec::new();
    // The last relay set handed to SetRelays, to skip no-op rebuilds
    // (seeded with the startup set so the first identical request is a
    // no-op too).
    let mut last_urls: Vec<String> = relays.clone();
    for relay in relays {
        spawn_session(&mut sessions, relay, evt_tx.clone());
    }

    // Channel subscriptions plus the optional discovery scan; the union is
    // what every session actually subscribes to (and resumes after a
    // reconnect).
    let mut channel_subs: Vec<Subscription> = Vec::new();
    let mut discovery = false;
    let mut samples: Vec<String> = Vec::new();
    let merged = |channel_subs: &Vec<Subscription>, discovery: bool, samples: &Vec<String>| -> Vec<Subscription> {
        let mut all = channel_subs.clone();
        if discovery {
            all.extend(discovery_subscriptions());
            if !samples.is_empty() {
                all.extend(sample_subscriptions(samples));
            }
        }
        all
    };

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            RelayCommand::SetRelays(urls) => {
                // Skip the rebuild when nothing changed.
                if urls == last_urls {
                    continue;
                }
                last_urls = urls.clone();
                // Only relays that left the set close and only new ones
                // connect: the rest keep their live sessions (and the
                // joined channel's traffic) through the change.
                sessions.retain(|session| {
                    let keep = urls.contains(&session.url);
                    if !keep {
                        let _ = session.tx.send(RelayCommand::Shutdown);
                        session.handle.abort();
                        // An aborted session never reports its own drop.
                        if session.live.swap(false, Ordering::SeqCst) {
                            let _ = evt_tx.send(RelayEvent::Status { delta: -1 });
                        }
                    }
                    keep
                });
                let subs = merged(&channel_subs, discovery, &samples);
                for url in urls {
                    if sessions.iter().any(|session| session.url == url) {
                        continue;
                    }
                    spawn_session(&mut sessions, url, evt_tx.clone());
                    // A fresh session starts with no subscriptions.
                    if let Some(session) = sessions.last() {
                        let _ = session.tx.send(RelayCommand::Subscribe(subs.clone()));
                    }
                }
            }
            RelayCommand::Subscribe(subs) => {
                channel_subs = subs;
                let subs = merged(&channel_subs, discovery, &samples);
                for session in &sessions {
                    let _ = session.tx.send(RelayCommand::Subscribe(subs.clone()));
                }
            }
            RelayCommand::Discover(on) => {
                discovery = on;
                let subs = merged(&channel_subs, discovery, &samples);
                for session in &sessions {
                    let _ = session.tx.send(RelayCommand::Subscribe(subs.clone()));
                }
            }
            RelayCommand::Sample(cells) => {
                if cells == samples {
                    continue;
                }
                samples = cells;
                let subs = merged(&channel_subs, discovery, &samples);
                for session in &sessions {
                    let _ = session.tx.send(RelayCommand::Subscribe(subs.clone()));
                }
            }
            other => {
                for session in &sessions {
                    let _ = session.tx.send(other.clone());
                }
            }
        }
    }
}

/// One relay's session task and its command channel.
struct Session {
    url: String,
    /// Connected right now. Whoever ends the connection (the session, or
    /// the manager aborting it) clears it and reports the -1, exactly once.
    live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tx: mpsc::UnboundedSender<RelayCommand>,
    handle: tokio::task::JoinHandle<()>,
}

fn spawn_session(
    sessions: &mut Vec<Session>,
    relay: String,
    evt_tx: mpsc::UnboundedSender<RelayEvent>,
) {
    let (relay_cmd_tx, relay_cmd_rx) = mpsc::unbounded_channel::<RelayCommand>();
    let url = relay.clone();
    let live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let session_live = live.clone();
    let handle = tokio::spawn(async move {
        relay_session(relay, relay_cmd_rx, evt_tx, session_live).await;
    });
    sessions.push(Session { url, live, tx: relay_cmd_tx, handle });
}

async fn relay_session(
    url: String,
    mut cmd_rx: mpsc::UnboundedReceiver<RelayCommand>,
    evt_tx: mpsc::UnboundedSender<RelayEvent>,
    live: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut backoff = std::time::Duration::from_secs(1);
    // Snapshot of the current subscription set, re-sent on every
    // (re)connect so a dropped session resumes its REQs.
    let mut current_subs: Vec<Subscription> = Vec::new();
    // Only a session that connected has a connection to lose: a failed
    // connect must not drag the status banner down (the -1 delta pairs
    // with a +1 that was never sent).
    let mut was_connected = false;
    // Consecutive failed connects. Past a few, the relay is almost
    // certainly down (or junk): slow the retries to one per
    // DEAD_RELAY_WAIT and say so once instead of every attempt.
    let mut failures = 0u32;
    'session: loop {
        // Relay frames are small (a NIP-01 event is far under 1 MiB): cap
        // tungstenite's 64 MiB default so a hostile relay cannot force
        // large allocations per frame.
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(MAX_RELAY_MESSAGE_BYTES);
        config.max_frame_size = Some(MAX_RELAY_MESSAGE_BYTES);
        match tokio_tungstenite::connect_async_with_config(&url, Some(config), false).await {
            Ok((ws, _)) => {
                eprintln!("[relay] connected: {url}");
                was_connected = true;
                failures = 0;
                live.store(true, Ordering::SeqCst);
                let _ = evt_tx.send(RelayEvent::Status { delta: 1 });
                backoff = std::time::Duration::from_secs(1);
                let (mut write, mut read) = ws.split();

                // Adopt the current subscription set.
                for sub in &current_subs {
                    let req = serde_json::json!(["REQ", sub.id, sub.filter]);
                    if write.send(WsMessage::Text(req.to_string().into())).await.is_err() {
                        break;
                    }
                }

                loop {
                    tokio::select! {
                        msg = read.next() => {
                            match msg {
                                Some(Ok(WsMessage::Text(text))) => {
                                    if let Some(event) = parse_event_message(&text) {
                                        let _ = evt_tx.send(RelayEvent::Received {
                                            relay: url.clone(),
                                            event,
                                        });
                                    } else if let Some(note) = relay_notice(&text) {
                                        eprintln!("[relay] {url}: {note}");
                                    }
                                }
                                // Keepalive pings (tungstenite answers them
                                // itself) and pongs are not a reason to drop
                                // the session: relays ping idle clients, and
                                // breaking here reconnected us every time.
                                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_))) => {}
                                Some(Ok(WsMessage::Binary(_))) => {}
                                Some(Ok(WsMessage::Close(frame))) => {
                                    eprintln!("[relay] closed by {url}: {frame:?}");
                                    break;
                                }
                                Some(Err(e)) => {
                                    eprintln!("[relay] read error from {url}: {e}");
                                    break;
                                }
                                None => {
                                    eprintln!("[relay] stream ended: {url}");
                                    break;
                                }
                            }
                        }
                        cmd = cmd_rx.recv() => {
                            match cmd {
                                Some(RelayCommand::Shutdown) => return,
                                Some(RelayCommand::Subscribe(subs)) => {
                                    // Close what the new set dropped (a
                                    // REQ with a kept id replaces itself).
                                    for old in &current_subs {
                                        if !subs.iter().any(|sub| sub.id == old.id) {
                                            let close = serde_json::json!(["CLOSE", old.id]);
                                            if write.send(WsMessage::Text(close.to_string().into())).await.is_err() {
                                                break 'session;
                                            }
                                        }
                                    }
                                    current_subs = subs;
                                    for sub in &current_subs {
                                        let req = serde_json::json!(["REQ", sub.id, sub.filter]);
                                        if write.send(WsMessage::Text(req.to_string().into())).await.is_err() {
                                            break 'session;
                                        }
                                    }
                                }
                                Some(RelayCommand::SetRelays(_))
                                | Some(RelayCommand::Discover(_))
                                | Some(RelayCommand::Sample(_)) => {
                                    // Managed by the manager, not sessions
                                    // (Discover is forwarded as Subscribe).
                                }
                                Some(RelayCommand::Publish(event)) => {
                                    let msg = serde_json::json!(["EVENT", event]);
                                    if write.send(WsMessage::Text(msg.to_string().into())).await.is_err() {
                                        break 'session;
                                    }
                                }
                                None => return, // manager gone: shut down
                            }
                        }
                    }
                }
            }
            Err(e) => eprintln!("[relay] connect failed: {url}: {e}"),
        }
        if was_connected {
            if live.swap(false, Ordering::SeqCst) {
                let _ = evt_tx.send(RelayEvent::Status { delta: -1 });
            }
            was_connected = false;
        }
        failures += 1;
        if failures == DEAD_RELAY_FAILURES {
            eprintln!(
                "[relay] {url}: {failures} connect failures in a row, retrying every {} s",
                DEAD_RELAY_WAIT.as_secs()
            );
        }
        backoff = next_wait(failures, backoff);
        tokio::time::sleep(backoff).await;
    }
}

/// Parse a NIP-01 relay message; returns the event from ["EVENT", sub, ev].
/// A relay's NOTICE or CLOSED message, for the debug log.
fn relay_notice(text: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    let arr = parsed.as_array()?;
    match arr.first()?.as_str()? {
        "NOTICE" => Some(format!("notice: {}", arr.get(1)?.as_str()?)),
        "CLOSED" => Some(format!(
            "closed subscription {}: {}",
            arr.get(1)?.as_str()?,
            arr.get(2).and_then(|m| m.as_str()).unwrap_or("")
        )),
        _ => None,
    }
}

fn parse_event_message(text: &str) -> Option<NostrEvent> {
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    let arr = parsed.as_array()?;
    if arr.first()?.as_str()? != "EVENT" {
        return None;
    }
    serde_json::from_value(arr.get(2)?.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_event_messages() {
        let msg = serde_json::json!([
            "EVENT",
            "sub-1",
            {
                "id": "a".repeat(64),
                "pubkey": "b".repeat(64),
                "created_at": 1700000000i64,
                "kind": 20000,
                "tags": [["g", "dr5rs"]],
                "content": "hi",
                "sig": "c".repeat(128),
            }
        ])
        .to_string();
        let event = parse_event_message(&msg).expect("parses");
        assert_eq!(event.kind, 20000);
        assert_eq!(event.tags, [["g", "dr5rs"]]);

        // Non-EVENT messages (NOTICE, OK, EOSE) are ignored.
        assert!(parse_event_message(r#"["NOTICE","hi"]"#).is_none());
        assert!(parse_event_message(r#"["OK","id",true,""]"#).is_none());
    }

    #[test]
    fn geohash_filter_shape() {
        let filter = geohash_filter("dr5rs", 3600);
        assert_eq!(filter["kinds"], serde_json::json!([20000, 20001]));
        assert_eq!(filter["#g"], serde_json::json!(["dr5rs"]));
        assert!(filter["since"].is_i64());
    }

    #[test]
    fn subscription_ids_are_unique() {
        let a = Subscription::new(serde_json::json!({}));
        let b = Subscription::new(serde_json::json!({}));
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn dead_relays_slow_to_a_quiet_probe() {
        // The session compounds the backoff across attempts, like the
        // loop does.
        let mut backoff = std::time::Duration::from_secs(1);
        for failures in 1..DEAD_RELAY_FAILURES {
            backoff = next_wait(failures, backoff);
        }
        assert_eq!(backoff, std::time::Duration::from_secs(16));
        assert_eq!(next_wait(DEAD_RELAY_FAILURES, backoff), DEAD_RELAY_WAIT);
        assert_eq!(next_wait(99, backoff), DEAD_RELAY_WAIT);
    }
}

/// Publish helper usable from tests and the app: opens a short-lived
/// connection, sends the EVENT, waits for OK, closes.
pub async fn publish_once(relay_url: &str, event: &NostrEvent) -> Result<(), String> {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_RELAY_MESSAGE_BYTES);
    config.max_frame_size = Some(MAX_RELAY_MESSAGE_BYTES);
    let (ws, _) = tokio_tungstenite::connect_async_with_config(relay_url, Some(config), false)
        .await
        .map_err(|e| format!("connect {relay_url}: {e}"))?;
    let (mut write, mut read) = ws.split();
    let msg = serde_json::json!(["EVENT", event]);
    write
        .send(WsMessage::Text(msg.to_string().into()))
        .await
        .map_err(|e| format!("send: {e}"))?;
    // Wait for the OK frame (bounded).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let next = tokio::time::timeout_at(deadline, read.next()).await;
        match next {
            Err(_) => return Err(format!("{relay_url}: OK timeout")),
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                if let Some(arr) = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                {
                    if arr.first().and_then(|v| v.as_str()) == Some("OK") {
                        return match arr.get(2).and_then(|v| v.as_bool()) {
                            Some(true) => Ok(()),
                            _ => Err(format!("{relay_url}: rejected: {text}")),
                        };
                    }
                }
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(e))) => return Err(format!("{relay_url}: {e}")),
            Ok(None) => return Err(format!("{relay_url}: closed before OK")),
        }
    }
}

/// Distinct relays helper (input hygiene).
pub fn dedupe(relays: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    relays
        .iter()
        .filter(|r| seen.insert(r.as_str()))
        .cloned()
        .collect()
}
