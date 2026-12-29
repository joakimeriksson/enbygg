---
title: Ngenic Tune and Track
---

# Ngenic Tune and Track

[Ngenic Tune](https://ngenic.se) smart thermostats and Ngenic Track meters, through Ngenic's cloud
API. Unlike the other plugins this one doesn't talk to a device on your network: it reads your
Ngenic account, at `app.ngenic.se`, and nowhere else.

Create a personal access token at [developer.ngenic.se](https://developer.ngenic.se), then:

```toml
[[plugin]]
use = "ngenic"
token = "…"          # personal access token
# tunes = ["…"]      # Tune systems to use; default: every one on the account
# nodes = ["…"]      # nodes to read; default: every node of those Tune systems
# interval = 300     # seconds between polls; nodes report every 5 minutes
```

| Setting | |
|---|---|
| `token` | Your personal access token. Required. Keep it in `enbygg.toml` only |
| `tunes` | The Tune systems to use, by UUID or its first 8 characters (default: all of them) |
| `nodes` | The nodes to read, by UUID or its first 8 characters (default: every node of those Tune systems) |
| `interval` | Seconds between polls (default 300, at least 60) |

A refused token stops the plugin and says so in the log.

## Choosing Tune systems and nodes

An account can reach any number of Tune systems. To see what the token can reach:

```text
$ enbygg list ngenic
Ngenic account: 2 Tune systems, 2 used ([x])
[x] Villa Rosebud  f453152b-98d9-e611-80c3-0123456789ab  online
    [x] Ngenic gateway  f253152b-…  no measurements
        [x] Ngenic controller  c253152b-…  temperature_C, control_value_C
        [x] Vardagsrum sensor  78668e1c-…  temperature_C, humidity_relative_percent  (room Vardagsrum, setpoint 21.5 °C)
[x] Sommarstuga  a453152b-98d9-e611-80c3-0123456789ab  offline
    …
To choose, put these in the [[plugin]] section with use = "ngenic" in enbygg.toml …
tunes = ["f453152b-…", "a453152b-…"]
nodes = ["c253152b-…", "78668e1c-…", …]
```

It uses the token in `enbygg.toml`; give it the same `--config DIR` as the server when that
isn't `./config`. Copy the `tunes` and `nodes` lines into the `[[plugin]]` section, remove what
you don't want, and save. `[x]` marks what the current settings use, so running the command
again checks your choice. The running plugin logs the same tree when it starts, and every 6
hours.

## What you get

- **Rooms:** temperature, humidity and target temperature, in their Ngenic room.
- **The controller:** the outdoor temperature and its control values.
- **Ngenic Track** on electricity (optical or HAN): power, and current and voltage per phase
  where the meter has them.
- **Ngenic Track** on district heating: power, flow, and supply and return temperature.
- **Every chosen node:** battery, radio signal and whether it is connected; and whether each
  Tune's gateway is online.

Only measurements that have values become sensors: a Track lists all 13 types whatever it is
connected to, so each type is tried once and only those with data are kept. Tracks are named
"Ngenic Track electricity" or "Ngenic Track heat", with the first 8 characters of the UUID added
when two would share a name. With more than one Tune system, names start with the Tune's name.

## Energy

Each Track also gets an energy counter in kWh, and a "produced energy" one where the meter
reports any. They count upwards, so they can be chosen on the [Energy page](../energy.md): an
electricity Track as grid consumption (and return to grid), a heat Track as gas, which is where
the Energy page puts district heating.

Ngenic has no meter reading, only energy per hour, so a counter starts at 0 when the plugin first
sees it and adds every hour from then on. It is saved, and carries on after a restart, including
the hours enbygg was down (up to a week). An hour counts once it is 3 hours old: what a Track
delivers later than that, after being offline, is left out.

## Good to know

- **Read-only for now:** a room's target temperature can't be set from enbygg yet.
- **Ngenic allows 40 requests a minute**, shared with the Ngenic app, so the plugin sends at most
  one every 2 seconds and pauses a minute if Ngenic says the limit is reached. A poll of three
  Tune systems with 22 nodes takes about two minutes; choosing fewer nodes makes it quicker.
- A measurement Ngenic stops answering for shows *unavailable* until it answers again.
- Entities of a Tune system or node you stop using stay, *unavailable*: delete them under
  **Settings → Entities**.
