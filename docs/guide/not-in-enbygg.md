---
title: What enbygg leaves out
---

# What enbygg leaves out

You may have come here from a help link in the web interface. enbygg uses Home Assistant's web
interface, and some of its pages and links are about features enbygg doesn't have. Here is what
enbygg leaves out, and what to use instead.

## Left out on purpose

| Home Assistant has | Instead, in enbygg |
|---|---|
| YAML automations, the automation editor, scripts, scenes, blueprints | [Rules and PLC programs](automations.md): one place, two languages, live values |
| Jinja templates and template entities | Rules compare values directly; a computed value is a variable in a PLC program |
| Add-ons, the supervisor, HACS | Plugins built in, or [WebAssembly plugins](plugins/wasm.md) |
| Home Assistant Cloud (Nabu Casa) | A VPN or your own proxy, see [Reaching enbygg from outside](phone-app.md#reaching-enbygg-from-outside); [ntfy](plugins/ntfy.md) for notifications |
| My Home Assistant links (`my.home-assistant.io`) | Links go straight to the page in your own enbygg |
| The recorder database and its purge settings | [History](history.md) with a size budget, nothing to purge |
| Restarting to apply YAML | Changes apply live, see [The configuration file](configuration.md) |
| Integrations set up from the interface | A `[[plugin]]` section in `enbygg.toml`, see [Devices and plugins](plugins/index.md) |

## Not there yet

These are wanted, and missing for now:

- **More users**, and guest accounts with fewer rights.
- **Long-lived access tokens**, for scripts and wall tablets.
- **The phone app's own notifications and phone sensors.** Use [ntfy](plugins/ntfy.md) for
  notifications meanwhile.
- **Several dashboards**, and custom cards.
- **Opening the interface without a connection.** enbygg keeps no offline copy in the browser,
  so you always get the files of the version that runs.
- **Backups from the interface.** See [Backups and upgrades](backups.md) for doing it from the
  command line.
- **Covers, locks, thermostats and colour** for lights, in the plugins that have them.
- **Matter, Thread, Bluetooth** and most of Home Assistant's integrations. Z-Wave is
  [supported](plugins/zwave.md), without security (S0, S2) for now.

## Not planned

- **Voice assistants** (Assist, wake words, speech).
- **The Home Assistant community store and analytics.** enbygg sends nothing anywhere.

Something on these lists that you need? Say so: see [Getting help](help.md).
