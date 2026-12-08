# Backchat

Backchat is a Linux client for [bitchat](https://github.com/permissionlesstech/bitchat): Bluetooth mesh chat with IRC vibes. It talks to the bitchat iOS and Android apps directly, so you can chat with the phones around you with no account, no server and no phone number, and join location channels anywhere in the world over Nostr.

![Backchat in a location channel](self/packaging/screenshots/channel.png)

It is a reimplementation in Rust and GPUI, not a code fork. [PORTING.md](PORTING.md) explains how it tracks upstream and which upstream files define the wire format.

## What it does

- **Mesh chat over Bluetooth.** Everyone within Bluetooth range shares one room, and messages hop from device to device, so the mesh works with no internet at all. Backchat runs both Bluetooth roles at once, like the phones do, and relays other people's messages onward.
- **Private messages.** Click someone in the Nearby list for an end-to-end encrypted chat using the Noise protocol, like the phone apps. You can compare fingerprints with them and mark them verified.
- **Location channels.** Channels are named after geohash cells, from a whole region (`#dr`) down to a neighborhood, and travel over Nostr relays near that place. The channel browser lists channels around your estimated location, the busiest channels worldwide right now, and ones you have saved. You can also type a place name: `tokyo`, or `paris region`.
- **Desktop notifications** for mentions and private messages while the window is in the background.

![A private chat with a phone running bitchat](self/packaging/screenshots/private-chat.png)

## Install

Backchat is published as a Flatpak through [Orchard](https://github.com/Letdown2491/orchard), for x86_64 and aarch64, and updates itself from there. Each [release](https://github.com/Letdown2491/backchat/releases) also carries packages to download, for x86_64:

| Format | For | Install |
|---|---|---|
| Flatpak | any distro | `flatpak install --user backchat-<version>-linux-x86_64.flatpak` |
| deb | Debian 13, Ubuntu 24.04 and newer | `sudo apt install ./backchat_<version>-1_amd64.deb` |
| rpm | Fedora 40 and newer | `sudo dnf install ./backchat-<version>-1.x86_64.rpm` |
| AppImage | most distros with glibc 2.39 or newer | `chmod +x backchat-<version>-linux-x86_64.AppImage`, then run it |
| apk | Alpine | `sudo cp backchat@letdown2491.rsa.pub /etc/apk/keys/` once, then `sudo apk add ./backchat-<version>-r0-x86_64.apk` |

The downloaded packages do not update themselves: install the next release the same way.

The mesh needs BlueZ and a Bluetooth adapter that can advertise; channels need an internet connection. The deb and rpm recommend BlueZ, and the apk installs it.

## Using it

The sidebar holds the mesh, your recent channels and "+ join a channel", then the people in the open channel and the Bluetooth peers in range. Your name sits at the bottom; click it to change it.

Type in the box at the bottom to send. `/help` lists every command. The ones you are most likely to want:

- `/nick <name>` sets your display name.
- `/join <place or geohash>` joins a channel, for example `/join tokyo`, `/join lyon neighborhood` or `/join 9q8yy`.
- `/dm <nick>` opens a private chat with someone on the mesh.
- `/fingerprint` and `/verify` compare and confirm a private chat partner's identity.

Mesh messages and private messages can be up to 255 bytes, which is a limit of the bitchat wire format; channel messages can be longer. The counter in the message box turns red when you go over.

Backchat keeps its state in `~/.local/state/backchat/` (inside the Flatpak, under `~/.var/app/io.github.Letdown2491.backchat/`), readable only by you. You get a fresh identity in each channel, derived from a device seed, so people in one channel cannot link you to another, as in upstream bitchat. Set `BACKCHAT_DEBUG=1` to log radio and relay activity.

## Building from source

Builds run in a pinned Fedora 43 container, so the host needs only Podman:

```sh
podman build -t localhost/bitchat-dev-rust -f containers/bitchat-dev-rust.containerfile .
./scripts/run.sh                    # build and run
./scripts/build.sh test --workspace # run the tests
```

The tests run offline (129 at the moment); a live relay probe sits behind `--ignored`. Crate sources are vendored, and `scripts/vendor.sh` regenerates them after a dependency change. [self/packaging/README.md](self/packaging/README.md) covers building the Flatpak and publishing to Orchard.

The workspace has four crates:

- `crates/backchat-core`: the wire format and mesh rules (packets, TLVs, Noise sessions, flood control), with no I/O. It is checked against upstream's shared test vectors in `fixtures/`.
- `crates/backchat-nostr`: the Nostr side: geohash channels, the relay directory, presence and private envelopes.
- `crates/backchat-ble`: the Bluetooth mesh on BlueZ, in both the central and peripheral roles.
- `crates/backchat`: the GPUI app.

## License

Public domain under the Unlicense, matching upstream.

Place names in the channel browser come from [GeoNames](https://www.geonames.org/) (cities with over 15,000 people, regions and countries), licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). `scripts/build-places.py` rebuilds the bundled table, `crates/backchat/assets/places.tsv.z`, from the GeoNames dumps.
