---
title: Install and first start
---

# Install and first start

enbygg is one program. It runs on Linux (a Raspberry Pi 4 or 5, a small PC, a Proxmox
container) and on macOS. It needs about 30 MB of memory, plus room for history (1 GB at most
unless you change it).

## What you need

- **Rust**, version 1.88 or newer, to build enbygg: install it from [rustup.rs](https://rustup.rs).
- **curl, python3 and unzip**, to download the web interface once.
- **git**, to get the source.

## Build it

```sh
git clone https://github.com/joakimeriksson/enbygg
cd enbygg
scripts/fetch-frontend.sh      # the web interface, about 100 MB, once per version
cargo build --release          # a few minutes; longer on a Raspberry Pi
```

The program is now `target/release/enbygg`. The web interface is in
`.cache/frontend/hass_frontend`. enbygg finds it there when you start it from the same folder;
elsewhere, say where it is with `--frontend` or the `ENBYGG_FRONTEND` environment variable.

## First start

```sh
target/release/enbygg
```

On the first start enbygg:

1. creates the folder `config/` with a configuration file, `config/enbygg.toml`;
2. creates the owner account `admin`, and prints its password in the log:

   ```text
   WARN created the owner account: username `admin`, password `9f3c…`; change it under Profile
   ```

   To choose the password yourself, start enbygg with `ENBYGG_ADMIN_PASSWORD=…` the first
   time;
3. starts the demo devices (a few lights, a switch and sensors), so there is something to see;
4. listens on port 8123.

Open `http://<this machine>:8123` and log in as `admin`. Change the password under **Profile**
(click your name at the bottom of the sidebar).

## Make it yours

Open `config/enbygg.toml` in an editor. Start with where you live, so sunrise and sunset are
right:

```toml
[core]
location_name = "Home"
latitude = 59.33
longitude = 18.07
time_zone = "Europe/Stockholm"
currency = "SEK"

[demo]
enabled = false        # once your own devices are in
```

`[core]` applies at the next start; most other changes apply at once. Then
[add your devices](plugins/index.md). Everything you can set is in
[The configuration file](configuration.md).

## Options

```text
enbygg [--config DIR] [--frontend DIR] [--port N] [--safe-mode] [--verbose]
enbygg plugins          list the built-in plugins and their settings
enbygg list PLUGIN      what a plugin can reach, to choose from (Ngenic: the account's Tune systems)
enbygg plc-key ID       print the key for the PLC node ID
```

| Option | What it does |
|---|---|
| `--config DIR` | The configuration folder (default `./config`) |
| `--frontend DIR` | Where the web interface is (default `$ENBYGG_FRONTEND`, then `./.cache/frontend/hass_frontend`) |
| `--port N` | The web port, instead of `[http] port` |
| `--safe-mode` | Start with only the web interface and history: no plugins, rules, PLC nodes, MQTT broker or demo. For when something keeps going wrong |
| `--verbose` | More detail in the log |
| `--version` | Print enbygg's version and the Home Assistant API version it speaks |

## Keep it running

On Linux, let systemd start enbygg at boot and restart it if it stops. Make a user for it and
put the program and the web interface in one place, for example `/opt/enbygg`:

```ini
# /etc/systemd/system/enbygg.service
[Unit]
Description=enbygg
After=network-online.target
Wants=network-online.target

[Service]
User=enbygg
WorkingDirectory=/opt/enbygg
ExecStart=/opt/enbygg/enbygg --config /opt/enbygg/config --frontend /opt/enbygg/hass_frontend
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now enbygg
journalctl -u enbygg -f        # the log
```

enbygg saves everything when it is stopped (`systemctl stop`, Ctrl-C).

**On Proxmox**, a Debian container is enough: give it 1 CPU, 512 MB of memory and a few GB of
disk, and follow the steps above inside it. Give the container a fixed address on your network,
so your devices and phone always find it.

## Ports

| Port | What uses it | When |
|---|---|---|
| 8123 | The web interface, the phone app and the API | Always |
| 1883 | The built-in MQTT broker | With `[mqtt] broker = true` |
| 8124 | Firmware updates for PLC nodes | With `[plc_nodes] enabled = true` |

If Home Assistant runs on the same machine, it uses 8123 too: give enbygg another port with
`[http] port` or `--port`.

## Next

- [Add your devices](plugins/index.md)
- [Rooms, devices and dashboards](dashboards.md)
- [Write a first automation](automations.md)
