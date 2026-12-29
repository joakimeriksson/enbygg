---
title: Devices and plugins
---

# Devices and plugins

Devices come in through plugins. A plugin knows one kind of hub, bridge or device. Add one
`[[plugin]]` section to `enbygg.toml` for each hub or device you have, save, and its devices
appear within a few seconds:

```toml
[[plugin]]
use = "hue"
host = "192.168.1.30"
```

## Which plugin for what

| You have | Plugin | Page |
|---|---|---|
| IKEA DIRIGERA hub (IKEA lights, plugs, sensors) | `dirigera` | [IKEA DIRIGERA](dirigera.md) |
| Philips Hue Bridge | `hue` | [Philips Hue](hue.md) |
| Zigbee devices on a USB stick | `zigbee2mqtt` | [Zigbee2MQTT](zigbee2mqtt.md) |
| Shelly plugs, relays, energy meters | `shelly` | [Shelly](shelly.md) |
| Tasmota, ESPHome over MQTT, MQTT bridges | `mqtt` | [MQTT devices](mqtt.md) |
| An electricity meter with a P1 or HAN port | `p1` | [P1 and HAN meters](p1.md) |
| Ventilation, heat pumps, inverters with Modbus | `modbus` | [Modbus](modbus.md) |
| Ngenic Tune thermostats, Ngenic Track meters | `ngenic` | [Ngenic Tune and Track](ngenic.md) |
| Notifications on your phone | `ntfy` | [Phone notifications](ntfy.md) |
| A device nobody wrote a plugin for | your own | [WebAssembly plugins](wasm.md) |

Modbus devices on RS-485 can also be wired to an ESP32 [PLC node](../../plc-nodes.md), which
polls them itself.

`enbygg plugins` lists the plugins in your build with every setting they take.

## How plugins behave

- **Pairing is once.** A hub that needs a button pressed (DIRIGERA, Hue) asks in the log the
  first time. What it gives enbygg is saved in `config/.storage/enbygg.plugin.<id>`, readable by
  you only.
- **Your network only.** A plugin can reach only the address in its section, and nothing else
  (a cloud plugin such as Ngenic: only its service's address).
  enbygg checks every connection. A device's certificate is pinned the first time, so another
  machine can't pretend to be your hub later.
- **Changes apply live.** Change a section and only that plugin restarts. Its entities keep their
  names, rooms and history.
- **A plugin that crashes is restarted**, waiting a little longer each time, and its entities
  show *unavailable* meanwhile. The log says what went wrong.
- **Names and rooms come from the hub.** Lights are named as in the IKEA or Hue app, and land in
  the same rooms, so a rule can say `sofa lamp on` or `living room lights off`.

## What isn't supported yet

Z-Wave, Matter, Thread, Bluetooth, Sonos, Chromecast, cloud services other than Ngenic, and most
of what Home Assistant connects to. Devices that speak MQTT, Modbus or a local HTTP API are the
easiest to add: see [Writing plugins](../../writing-plugins.md), or ask in
[Getting help](../help.md).
