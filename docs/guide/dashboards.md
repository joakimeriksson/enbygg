---
title: Rooms, devices and dashboards
---

# Rooms, devices and dashboards

## Rooms

enbygg calls rooms *areas*, as Home Assistant does. A device that knows its room lands in it by
itself: a DIRIGERA device in its IKEA room, a Hue light in its Hue room, a Zigbee2MQTT device
named `Kitchen/Ceiling` in Kitchen. An area is made the first time a room is seen.

Change or add rooms under **Settings → Areas**. Rename a device or move it to another room under
**Settings → Devices & entities**: click it, then the pencil. Changes apply at once and are kept
in `config/.storage/core.*_registry`.

Rooms are what make rules short. `while motion in attic` / `attic light on` finds the motion
sensor and the light in the Attic, whatever they are called. Room names work in English and
Swedish (`kitchen` and `kök`).

## Devices and entities

A device is one thing on your network or one thing a hub has: a lamp, a plug, a sensor, a heat
pump. Each device has entities, the values and controls you see: `light.sofa_lamp`,
`sensor.fridge_power`, `switch.fridge`.

- **Settings → Devices & entities** lists them all. Search by name, room or plugin.
- Click an entity for its value and history; the cog lets you rename it, change its icon or
  hide it.
- The cog also changes the entity's id, say `sensor.ventilation_defrosting_2` to
  `sensor.ventilation_defrosting`. It takes effect at once, without a restart:
  - the device keeps working under the new id, including commands and a PLC node's registers;
  - its history and graphs move with it.

  Rules and dashboard cards that name the old id don't change by themselves. The rules page
  and the log tell you when a rule still uses the old id, so you can change it there.
- An entity whose plugin has stopped or not started yet shows as *unavailable* instead of
  disappearing, so dashboards and rules keep their place.

## Dashboards

The **Overview** page arranges everything by room by itself. To make your own:

1. Open **Overview**, then the three dots → **Edit dashboard**.
2. The first time, choose **Take control**. From then on, the layout is yours.
3. Add cards with **Add card**: entities, graphs, gauges, buttons, a picture.

The dashboard is saved on the server (`config/.storage/lovelace`), so every browser and the phone
app show the same one. enbygg has one dashboard for now; more dashboards and custom cards from
other projects are not supported yet.

## enbygg's own pages

These are in the sidebar next to Home Assistant's:

| Page | What it does |
|---|---|
| **Graphs** | Any sensor over a day or a year, zoom by dragging, CSV download. See [History and graphs](history.md) |
| **PLC** | Your automations: live values, the editor, a simulator. See [Automations](automations.md) |
| **Heat pump** | A live schematic of the heat pump, when you have one. See [Energy and the heat pump](energy.md#the-heat-pump-page) |
| **Docs** | This guide |

Where a page of Home Assistant's interface needs something enbygg doesn't have (voice,
backups from the interface, add-ons), its help link leads to
[What enbygg leaves out](not-in-enbygg.md).
