---
title: Energy and the heat pump
---

# Energy and the heat pump

## The Energy page

**Energy** in the sidebar shows what the house uses and makes, per hour, day, month and year.
It is fed from enbygg's history, so it works as soon as an energy sensor exists.

The first time you open it, it walks you through the setup. Change it later under
**Settings → Dashboards → Energy**:

1. **Electricity grid:** a [P1 meter](plugins/p1.md)'s *Energy import* is the grid consumption,
   and its *Energy export* what you return to the grid (from solar panels). An
   [Ngenic Track](plugins/ngenic.md) on the meter gives the same.
2. **Individual devices:** plugs and meters with an energy sensor ([Shelly](plugins/shelly.md),
   DIRIGERA plugs, Zigbee plugs), to see what each one uses.
3. **Price:** a fixed price per kWh, in the currency set in `[core] currency`.

An energy sensor counts kWh upwards (`total_increasing`). A power sensor (W) is not enough on its
own: the Energy page needs the counter.

Gas and water from a P1 meter's sub-meters can be added the same way. Solar forecasts and
fossil-fuel shares need services enbygg doesn't use, so those parts of the page stay empty.

## The heat pump page

With a heat pump among your sensors, a **Heat pump** page appears in the sidebar: a schematic of
the ground loop, the compressor, the heating circuit, the house and the hot-water tank, with
every value in its place.

- Pipes take the colour of their real temperature. Pumps spin and the pipes flow while they run.
- The temperature drop across the ground loop and across the radiators is worked out for you.
- Below it: what runs now and for how long, the last 24 hours with the compressor's running
  time, and every value. Click a value for its graph.

Heat pumps reach enbygg in different ways: through an MQTT bridge like ThermIQ
([MQTT devices](plugins/mqtt.md)), or over [Modbus](plugins/modbus.md).

**Choose sensors.** Names differ a lot between makes ("Brine in", NIBE's "BT10", Swedish
"köldbärare in"), so the page's first guess comes from names in English and Swedish. **Choose
sensors** on the page corrects it. The choice is saved on the server, for everyone.

## Ventilation

A ventilation unit on [Modbus](plugins/modbus.md) gives its temperatures, fan speeds, heat
recovery and filter days as sensors, and its fan level as a choice. A rule can set it:

```text
when bathroom humidity goes above 70
  set ventilation to high
```
