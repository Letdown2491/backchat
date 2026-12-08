# Changelog

## Unreleased

## v0.3.1 (2026-12-08)

Backchat now comes as a deb, rpm, AppImage and Alpine apk, and release builds get back two chat log fixes they were missing.

- **New ways to install.** Every release now carries a deb for Debian and Ubuntu, an rpm for Fedora, an AppImage, and an apk for Alpine, all for x86_64, beside the Flatpak. They need glibc 2.39 or newer (Debian 13, Ubuntu 24.04, Fedora 40), except the apk, which is built for musl.
- **The chat log scrolls properly in release builds.** Our fixes to gpui's list, which keep long messages from drawing over each other and let a long log scroll to the end, were only applied to local builds. The Flatpaks built for 0.2.0 and 0.3.0 shipped without them; every release build now includes them.

## v0.3.0 (2026-12-07)

Catches Backchat up with bitchat 2.2.0 on the wire, fixing several long-standing interop bugs along the way.

- **Compressed packets now work with phones.** bitchat compresses with raw DEFLATE, but Backchat compressed with a zlib header and could only decode zlib-wrapped streams. We could never read a compressed packet from a phone, and iPhones could not read ours. Backchat now sends raw DEFLATE, decodes either form, and decides when to compress with upstream's rule (100-byte threshold plus an entropy check) instead of a flat 256 bytes.
- **Signatures survive verification and relay.** A received packet keeps its payload bytes exactly as they arrived, so checking its signature or relaying it never recompresses with a different encoder. Before, any signed packet a phone had compressed could fail to verify here, and our relayed copy could fail to verify on the next phone.
- **Signatures from every current client verify.** Backchat accepts both the classic signing form and the one iOS 2.0.0 and 2.1.0 used, as upstream does.
- **Duplicates are no longer flooded.** The mesh relay checked for duplicates only after relaying, so every extra copy of a packet arriving from another neighbour went out again. It now drops duplicates before relaying, and no longer relays packet types it does not know, matching bitchat 2.2.
- **Private message lengths are hidden on the air.** Noise handshakes and encrypted DMs are padded to 256-byte buckets like the phones pad theirs, so a listener can no longer read a DM's length from its frame. Long DMs that pad past one Bluetooth write now go out as directed fragments, and gossip-sync replies fragment long stored messages instead of failing to write them.
- **Far fewer Bluetooth connect and disconnect pops.** Phones change their Bluetooth address every minute or two, and Backchat treated each new address as a new peer, retrying a connection the phone refused for about 20 seconds each time. Desktop Bluetooth applets announced every attempt. While a link is up, a new address now gets one attempt, and a failure pauses chasing new addresses for five minutes; losing the link lifts the pause at once.
- **Remote channels are marked as teleported.** Messages in a channel outside your estimated location now carry bitchat's teleport tag, so phones show that you are not physically there. Before, every message claimed to be local. Without a location estimate, messages count as teleported.
- **Find channels by place.** Type a city in the channel browser or after `/join` (`/join tokyo`, `/join paris region`) to join the cell around it. Every row and the channel header show the place a geohash covers, from a place table bundled with the app, so nothing is looked up online.
- **Saved channels.** Star a channel in the browser to keep it in a Saved section at the top, busiest first.
- **A friendlier browser.** Typing a geohash shows its level, size and place before you join. The arrow keys pick a row and Enter joins it. People counts follow bitchat's rule (a heartbeat or message in the last 5 minutes, or a message in the last hour), and are drawn from each listed channel's own relays, so they match the phone's. The misleading message count is gone. The bundled relay directory is refreshed.
- **A tidier, more consistent interface.** Times and day separators now show your local time instead of UTC. Message bubbles group consecutive messages from the same person, show the time on both sides, and drop the redundant "you" label and the sender name in private chats. Browser rows put the place beside the channel and the people count on the right, and the star appears on hover. The rail lists who is in the open channel, separate from Bluetooth peers nearby, and every count appears in one place. "Not verified" in a private chat opens the fingerprint comparison, and clicking your name at the foot of the rail starts a rename. Relay lists moved out of the chat log into debug output, and the app's name is spelled Backchat everywhere.
- **The composer stays on screen.** A long channel list no longer pushes the message box out of the window, and in the browser the box acts as a search field with a Join button.
- **The relay count stays accurate.** Relays dropped when you switch channels are now subtracted, so the count no longer climbs with every switch.
- **A composer that wraps.** Long messages wrap and the field grows to six lines, then scrolls with the cursor. Up and Down move between lines, Ctrl+Left and Ctrl+Right jump by word, Ctrl+Backspace deletes a word, and a counter in the field shows the message length against its limit: 255 bytes for a mesh DM, 4096 for public chats. Past the limit it turns red and Send stays disabled until the message fits.
- **An over-long DM keeps its text.** A DM over the 255-byte limit used to vanish from the composer with the notice shown in the mesh tab instead of the conversation. It now stays in the composer to be shortened, and the conversation says why it was not sent.
- **Relays no longer echo packets back to their sender.** Every packet a phone sent was relayed straight back to it, doubling airtime for long messages. A relayed packet now skips the link it arrived on, as upstream does.
- **Tighter limits on decompression.** File and encrypted frames may expand at most 32x when decompressed, closing a small-packet decompression bomb.
- **Upstream's shared wire vectors are now our conformance suite.** `fixtures/wire-format-test-vectors.json` is the same file iOS and Android test against; every frame, padding rule, TLV and fragment layout in it is replayed in the test suite.

## v0.2.0 (2026-10-22)

- **The app pings you when it is not looking.** Mentions and private
  messages arriving while the window is unfocused raise desktop
  notifications through the xdg-desktop-portal (the path that works
  inside the flatpak sandbox), and the people rail tracks unread
  badges per conversation, cleared the moment you open the chat. A
  missing portal service means notifications off, not a crash.
- **Mesh peers can be verified.** `/fingerprint` in a private chat
  shows both sides' fingerprint blocks (uppercase hex, groups of
  four, one line per 16 chars) so two humans can compare them out of
  band or over a call; `/verify` records the match in a persisted
  verified set and the verification output lands in that
  conversation's log instead of the mesh log.
- **Channel discovery shows what is alive.** The `#` browser counts
  participants the same way the phone does (a 300-second window
  including you), remembers your recently visited cells for the
  "your channels" section, and the discovery scan subscription is
  toggled off the moment you leave the browser.
- **The chat log stopped overlapping and became actually scrollable.**
  Rows now reserve their true wrapped height (gpui sized them from
  the unwrapped text and never propagated the wrapped measure, so
  multi-line messages drew over each other), and a long log scrolls
  to the end: appended rows land in one splice, the pin-to-bottom
  follow releases the moment you wheel upward, and the 1000-line cap
  no longer resets your scroll position.
- **Relay connections heal without thrashing.** A relay that fails
  five connects in a row drops to one quiet probe every ten minutes
  instead of a retry storm, the status banner counts only relays
  that actually connected, and swapping the relay set (moving to a
  new geohash, a geo fix mid-session) rebuilds sessions once and
  replays the subscription set so no traffic is lost.
- **Considerably leaner under load.** Bursts of relay or mesh events
  land in one store update and one render instead of one per event
  (duplicates from multiple relays included), the active log is
  snapshotted once per change instead of cloned every frame, and all
  in-memory tables are bounded (presence, DM conversations, pending
  handshakes, seen events). An idle window sits at zero CPU.
- **A security pass over every untrusted surface.** The device seed
  and settings now live in owner-only files (0600, directory 0700;
  existing installs are repaired on load), oversized pastes cannot
  hang the composer, over-limit mesh DMs are refused with an honest
  log line instead of panicking the radio, inbound nicknames are
  stripped of control characters and the RTL override, and relay
  websocket frames are capped at 1 MiB against a hostile relay.

## v0.1.1 (2026-10-22)

- **First aarch64 release.** Linux phones and ARM laptops install the
  same listing as x86_64. Mesh vocabulary unified across the client,
  radio logging calmed.

## v0.1.0 (2026-10-16)

- **First packaging.** BLE mesh dual-role radio, geohash channels,
  private messages, and the people-rail client.
