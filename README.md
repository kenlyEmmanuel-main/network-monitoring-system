# Picket

**Keeps watch on your connection.**

Picket is a small Linux app that records how your internet behaves over time: speed, response times and outages. It helps answer one question: *is my internet slow because of my Wi-Fi, my router or my provider?*

![Picket's Overview tab](docs/picket-overview.png)

- **Light:** about 4-7 MiB of memory for the recorder and 19 MiB for the window while it is open.
- **Private:** no account, and it opens no network port. Results stay on your PC.
- **Honest records:** the app never edits raw measurements. Verdicts are worked out from them each time.

## Contents

- [Install](#install)
- [Everyday use](#everyday-use)
- [What it tests](#what-it-tests)
- [How it judges speed](#how-it-judges-speed)
- [Reading the results](#reading-the-results)
- [Settings and data](#settings-and-data)
- [Update, go back or uninstall](#update-go-back-or-uninstall)
- [For developers](#for-developers)
- [Roadmap](#roadmap)
- [Credits and license](#credits-and-license)

## Install

You need Linux with systemd, [Rust](https://rustup.rs) 1.95 or newer, a C compiler, Fontconfig, FreeType and `iw` (for Wi-Fi details). The window looks best with the [Departure Mono](https://departuremono.com) font.

```bash
git clone https://github.com/kenlyEmmanuel-main/network-monitoring-system.git
cd network-monitoring-system

cargo build --release
install -Dm755 -t ~/.local/bin target/release/picket target/release/picket-window
install -Dm644 packaging/picket.service ~/.config/systemd/user/picket.service
install -Dm644 packaging/picket-window.desktop ~/.local/share/applications/picket-window.desktop
install -Dm644 packaging/picket-window.svg ~/.local/share/icons/hicolor/scalable/apps/picket-window.svg
systemctl --user daemon-reload
systemctl --user enable --now picket
```

`~/.local/bin` must be on your `PATH`. No administrator password is needed for these steps.

Then open **Picket** from the app menu and enter your provider and plan speed in **Settings**.

## Everyday use

Picket has two parts. The **recorder** runs in the background from login. The **window** shows the results and can be closed at any time.

| Tab | What it shows |
|---|---|
| Overview | Speed, ping, time online, speed chart, **Test now**, **Export CSV**, recorder on/off |
| History | Every speed test and its result |
| Connection | Router, internet and DNS response, Wi-Fi network and signal, recent faults |
| Settings | Provider, plan speed, slow limit, test schedule |

The same information is available in a terminal:

| Command | What it does |
|---|---|
| `picket status` | Shows the current connection and latest tests |
| `picket test` | Runs a speed test now |
| `picket report --days 7` | Summarizes results by hour, connection and upstream network |
| `picket export --dir ~/Downloads` | Saves `picket-tests.csv` and `picket-checks.csv` |

Nothing is recorded while the PC sleeps. That time is a gap, not an outage.

## What it tests

| Test | How often | How |
|---|---|---|
| Router | Every 30 seconds | Times a connection to your router |
| Internet | Every 30 seconds | Times connections to Cloudflare and Google |
| DNS | Every 30 seconds | Times looking up a website's address |
| Speed | Every hour | Downloads for 5 seconds over 4 connections and counts the bytes |
| Repeat | 1 minute after a slow result | Runs the speed test again on the other server |

- Speed tests alternate between Cloudflare and kernel.org. The first second is ignored because downloads start slowly.
- Each test also records the Wi-Fi network, band, signal and link rate, other traffic on this PC, and broken connections.
- Test downloads are thrown away. Automatic tests stop for the day at 5 GB.
- To identify the network carrying your traffic, your public IP address is sent to [ipinfo.io](https://ipinfo.io) after each Cloudflare test.

## How it judges speed

**Expected speed** is your plan speed, or less if your link cannot carry it: half the link rate on Wi-Fi, 90% on cable. The link rate is the speed your PC and router have agreed on; real downloads are always slower.

| Result | Meaning |
|---|---|
| Normal | At least half the expected speed |
| Slow | Below half the expected speed on both servers |
| Inconclusive | The test failed, connections broke, Wi-Fi was weak, the PC was busy, or only one server was slow |

After at least 24 usable tests over 3 days, Picket also looks for a pattern. **Suspected throttling** means the connection was slow at the same hours on at least 3 days and mostly fine otherwise.

## Reading the results

| You see | Likely cause |
|---|---|
| Router and internet both respond slowly | Wi-Fi or router |
| Router is fine, internet fails | Provider or beyond |
| Slow at the same hours every day | Throttling or evening congestion |
| Slow all the time | Wi-Fi, a line fault, or a lower plan than expected |
| Slow on Wi-Fi, normal on cable | Wi-Fi |
| Slow on cable with nothing else using the line | Strong case to take to your provider |

**Limits:** Picket cannot prove that a slowdown is deliberate, because congestion can look the same. It cannot see other devices using your internet. It measures downloads only, not uploads.

## Settings and data

| What | Where |
|---|---|
| Settings | `~/.config/picket/config.toml` |
| Measurements | `~/.local/share/picket/picket.db` (SQLite) |

Change settings in the window or in the file; the recorder uses them from its next check. Changing the plan speed judges past tests again without altering the measurements.

To back up everything, stop the recorder first so the copy is complete:

```bash
systemctl --user stop picket
cp -r ~/.local/share/picket ~/picket-backup
cp ~/.config/picket/config.toml ~/picket-backup/
systemctl --user start picket
```

## Update, go back or uninstall

**Update:** run `git pull`, repeat the build and install commands above, then `systemctl --user restart picket`.

**Go back:** `v0.1.0` is the first documented version. Back up your data, then run `git checkout v0.1.0`, build, install and restart as above. `git checkout main` returns to the latest version.

**Uninstall:** your measurements and settings are kept unless you delete the two folders above.

```bash
systemctl --user disable --now picket
rm ~/.local/bin/picket ~/.local/bin/picket-window ~/.config/systemd/user/picket.service
rm ~/.local/share/applications/picket-window.desktop
rm ~/.local/share/icons/hicolor/scalable/apps/picket-window.svg
```

**Something wrong?** `journalctl --user -u picket -n 50` shows the recorder's latest messages.

## For developers

| Path | Contents |
|---|---|
| `crates/core` | Measurements, storage, settings and verdict rules |
| `crates/collector` | The `picket` command and recorder |
| `crates/window` | The `picket-window` app, built with [Slint](https://slint.dev) |
| `packaging` | Service, menu entry and icon |
| `docs` | Screenshots and the original project's guide |

Run the tests with `cargo test --workspace`. They use only this PC, not the internet.

## Roadmap

Planned, not built yet:

1. **Portable app:** one file with the font included, a "Start at login" switch, and results that can be compared between PCs.
2. **Alerts** for outages, recoveries and confirmed slowdowns.
3. **Better evidence:** upload tests and a one-page report for the provider.
4. **Separate histories** for each network. Until then, turn recording off when using another network.
5. **Whole-house traffic** from the router, if it provides it.
6. **Phone access** through a password-protected page.

## Credits and license

Picket began as a fork of the [PLDT H153-381 modem analytics system](https://github.com/ardzeyFTW/PLDT-H153-381-Modem-WAN-Traffic-Throttling-Analytics-System) by ardzeyFTW. The original Python app is still in this repository, with its [own guide](docs/python-version.md). Picket is a separate Rust app and does not use it.

The original project's README says it is under the MIT License, but the repository has no license file. Slint has its own [license terms](https://github.com/slint-ui/slint/blob/master/LICENSE.md).
