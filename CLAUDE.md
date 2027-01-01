# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A home garden irrigation system: one Raspberry Pi 5 (main unit) and about 6-7 identical ESP32-C6 nodes, one per zone, talking over MQTT.

- `esp32/`: node firmware (Rust on ESP-IDF)
- `Backend/`: Django project and MQTT worker on the Pi (Python 3.15, uv)
- `Website/`: static HTML mockup, not connected to the backend

## Where to work

Run `git status -sb` before any work. Only the user commits: don't commit, push, pull or sync code between checkouts unless asked.

- **`esp32/`**: edit here, on branch `esp32_dev`. That branch is for ESP32 changes only.
- **`Backend/` and `Website/`**: edit and run on the Pi over SSH, `garden@garden.local`, in `~/gardenProject` (branch `master`). The `Backend/` in this checkout is an older copy; don't edit or rely on it. Login details are in `CLAUDE.local.md`.

The Pi is headless. Show changes in the reply (`git diff` over SSH), and tell the user when they need to open a terminal themselves (long-running servers, viewing a page: `ssh -L 8000:localhost:8000 garden@garden.local`).

## Commands

Firmware, from `esp32/` (the toolchain and target config live there):

```sh
cargo check
cargo build --release
cargo run          # flash and monitor with espflash
cargo clippy
```

`build.rs` panics without `esp32/.env`, which supplies `SSID`, `PASSWORD`, `MQTT_BROKER` (IP or mDNS name), `MQTT_PORT`, `MQTT_USERNAME` and `MQTT_PASSWORD` as compile-time `env!` values. The nightly toolchain is pinned on purpose (see `rust-toolchain.toml`).

Backend, on the Pi, from `~/gardenProject/Backend/src` (`uv` is not on the non-interactive SSH `PATH`; `-B` avoids rewriting tracked `.pyc` files):

```sh
~/.local/bin/uv run --frozen python -B manage.py check
~/.local/bin/uv run --frozen python -B manage.py migrate
~/.local/bin/uv run --frozen python -B manage.py runserver     # admin only, no API or views yet
~/.local/bin/uv run --frozen python -B manage.py mqtt_worker   # separate process from runserver
~/.local/bin/uv run --frozen python -B manage.py test irrigation.tests.ClassName.test_method
```

The worker reads `Backend/.env`: `MQTT_USERNAME`, `MQTT_PASSWORD`, and optionally `MQTT_HOST`, `MQTT_PORT`.

There are no tests yet: `irrigation/tests.py` is empty, and the firmware sets `harness = false`.

- `cargo fmt --check` currently fails (several files are tab-indented). Don't reformat whole files as a side effect of another change.
- CI is not in use; ignore it for now.

### Testing MQTT

The broker (mosquitto) is always running on the Pi, so verify messaging there:

```sh
get() { grep "^$1=" ~/gardenProject/Backend/.env | cut -d= -f2- | tr -d "\r\"'"; }   # don't source .env: `&` breaks it
timeout 20 mosquitto_sub -u "$(get MQTT_USERNAME)" -P "$(get MQTT_PASSWORD)" -t '/#' -v
```

- Publish (`mosquitto_pub`) with a made-up device ID, not a real node's. The worker creates a `Zone` row for any ID it sees and settings are retained, so clean up both.
- Check for a running `mqtt_worker` before starting one: the client ID is fixed (`pi-backend`), so two disconnect each other.

## Architecture

The Pi decides when each zone waters, so that only one runs at a time and water pressure holds. A node wakes from deep sleep, connects, says what it is waiting for, does what the Pi replies, and sleeps again.

**Identity and topics.** The node ID is a 9-digit hash of its MAC-derived hostname, used in topics (`/esp32/<id>/...`, `/pi/<id>/...`, `/new/<id>`) and as `Zone.device_id`. A `/new/<id>` message creates the zone. Settings are retained, versioned, re-sent on every `/new/<id>` and acknowledged by the node. Commands are not retained.

**Backend.** `irrigation/services.py` holds all database access and decisions, with no MQTT. `management/commands/mqtt_worker.py` is transport, plus a 5 s housekeeping loop that expires runs. Publishing settings from that loop is commented out, so admin edits reach a node only when it next publishes `/new/<id>`.

**Firmware.** `main.rs` does boot, Wi-Fi, time and NVS; `handler.rs` is the awake-time state machine; `mqtt.rs` is the transport; `protocol.rs` defines the wire format; `watering.rs` holds schedules and the valve.

- Every deep-sleep wake restarts `main`, and every path must end in deep sleep.
- Only `.rtc.data` statics (through deep sleep) and NVS (also through power loss) keep state.
- Dropping `ActiveRun` closes the valve. Drop the old run *before* starting a new one.
- Struct field order matters for drop order (`link` before `wifi`, `client` before `rx`).
- Without the Pi, a node waters on its own at `start_time + waiting_time`, the delay the Pi last imposed.
- The timezone is set separately in `sys_time.rs` (`TZ`) and `settings.py` (`TIME_ZONE`); keep them matching.

## Firmware and backend do not interoperate yet

The firmware protocol (`esp32/src/protocol.rs`) is newer than the backend. Delete this section once they are reconciled.

| | Firmware | Backend |
|---|---|---|
| Commands | `{"run": {...}}`, `{"wait": {...}}`, `"stop"`, `"sleep"` | sends `{"cmd": ..., "duration_s": ...}` |
| Status topic | `/pi/<id>/status` | only acts on `/pi/<id>/state` |
| Status payload | `{"wait": ...}` or bare string `"done"` | `{"status": "WAIT" \| "done" \| "in-progress" \| "sleeping"}`; `{"wait": ...}` is ignored silently, `"done"` raises |
| Run tracking | never sends `in-progress`, `sleeping` or a run ID | run lifecycle and the "busy" check depend on them |
| Schedule `start` | integer seconds after midnight | `"HH:MM"` string |
| `days` bitmask | Sun=1 ... Sat=64 | Mon=1 ... Sun=64 |

So a node currently gets no reply: with a stored schedule, a connected node waits an hour (`MAX_PI_WAIT_S`), then waters without the one-zone-at-a-time check.

Two of these stay silent once the message shapes are fixed. The `days` difference would water on the wrong days. Without `in-progress`, a run stays `PENDING`: the one-zone-at-a-time check lapses after 30 s, and the same run is re-sent after every `"done"` until it expires (3 h).

## Stale docs and unfinished parts

- `README.md` describes PostgreSQL and Bluetooth first; the code uses SQLite and Wi-Fi/MQTT.
- `design_decision.txt` proposes a time topic published by the Pi; the firmware uses SNTP and no such topic exists.
- `watering::_start` and `_stop` are empty stubs, so no valve is driven yet.
- `Backend/src/db.sqlite3` and `__pycache__/` files are tracked in git, so running the backend can dirty the tree.
