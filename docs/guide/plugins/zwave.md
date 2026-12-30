---
title: Z-Wave
---

# Z-Wave

Z-Wave devices through a Z-Wave USB stick, with enbygg's own Z-Wave implementation: there is no
Z-Wave JS or Node.js to install. Tested with an Aeotec Z-Stick Gen5 (500 series). 700 and 800
series sticks use the same functions, but haven't been tried yet.

```toml
[[plugin]]
use = "zwave"
serial = "/dev/serial/by-id/usb-0658_0200-if00"   # the stick
```

| Setting | |
|---|---|
| `serial` | The stick's serial port. `ls /dev/serial/by-id/` lists them; that name stays the same when other USB devices are plugged in |
| `host`, `port` | Instead of `serial`: a stick on another machine, served over TCP (by ser2net, for example). `port` defaults to 4001 |

On Linux, the user enbygg runs as must be in the `dialout` group to open the stick:
`sudo usermod -aG dialout <user>`, or `SupplementaryGroups=dialout` in a systemd service.

## What happens at the start

The devices are already in the stick's network, so there's nothing to list in `enbygg.toml`.
enbygg reads the network from the stick, and learns each device: what it is, its maker, and its
channels. It also asks each device to report its changes to the stick, so they arrive at once.
The log names every device as it goes:

```text
Z-Wave network c0ffee01: 4 node(s) besides the stick: 4, 6, 8, 9
Z-Wave node 4: binary switch; command classes 25 32 72 85 86
Z-Wave node 8 sleeps: it is read when it next wakes up (or wake it with its button)
```

Battery devices sleep most of the time, and are read when they next wake up: press their button
to wake one now. What enbygg learned is saved, so a restart doesn't wait for them again.

## What you get

- **Switches and plugs** as switches; **dimmers** as lights with brightness.
- **Relays with more than one channel:** one switch per channel.
- **Meters:** power, voltage and current, and energy in kWh for the [Energy page](../energy.md);
  gas and water meters too.
- **Sensors:** temperature, humidity, light level, CO₂ and more.
- **Binary sensors:** motion, doors and windows, water leaks, smoke, tampering.
- **Batteries** of battery devices.

Entities are named after the node, "Z-Wave node 4", until you rename them. A device that stops
answering (unplugged, out of range) shows *unavailable* until it answers again. If the stick
itself is lost, mains-powered devices show *unavailable* until it is back, and battery devices
keep their last values.

## Adding and removing devices

The stick has a control of its own, **Z-Wave pairing**, with three choices: *off*, *add a device*
and *remove a device*.

1. Pick **add a device**. The log says when the stick is listening, for 60 seconds.
2. Press the new device's pairing button: often once, or three times quickly. Its manual says
   which.
3. The log says which node it became. Its entities appear within seconds, and the control goes
   back to *off* by itself.

A battery device is read straight away too, as it stays awake a while after being added. While the
stick is listening, commands to other devices wait.

**Removing** works the same way, with **remove a device**: the device's entities go with it. A
device from another network must be removed before it can be added, and removing works whatever
network it was in: pick *remove a device*, press its button, then add it.

The stick's own button works too, with the stick out of the USB port (the Aeotec stick has a
battery for this). Restart enbygg after adding a device that way.

## Not supported yet

- **Security (S0, S2).** Devices are added without it, which is what enbygg can read. A device
  that was added securely elsewhere is named in the log, and what it sends securely isn't read.
- **Configuration parameters,** thermostats, covers and locks.

## enbygg in Docker on a Mac

Docker on a Mac can't reach USB devices. `scripts/serial-bridge.py` serves the stick over TCP
instead:

```sh
scripts/serial-bridge.py /dev/cu.usbmodem…   # the stick; serves it on port 4001
```

Then set `host = "host.docker.internal"` instead of `serial`.
