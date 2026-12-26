# enbygg PLC node firmware

Firmware that turns an ESP32-S3 into an enbygg PLC node: it runs a Structured Text program
deployed from enbygg's PLC page, on its own pins, and keeps running it when enbygg or the
network is down. What a PLC node is and how to use one: [docs/plc-nodes.md](../../docs/plc-nodes.md).

All the PLC behaviour (deploys, signatures, safe outputs, RETAIN, force, monitoring) is in the
`enbygg-plc-node` crate, the same code enbygg's simulated node and tests run. This firmware only
connects it to the chip: pins, flash (NVS), Wi-Fi, SNTP, MQTT on a thread of its own, and a
serial console for the settings. It is Rust on ESP-IDF (`esp-idf-svc`), so ESP-IDF's C
components (LVGL, sensor drivers) can be added through bindings.

## Pins (generic ESP32-S3 profile)

| Address | Pin | What |
|---|---|---|
| `%IX0.0`–`%IX0.3` | GPIO 4–7 | inputs, pulled up: TRUE when closed to ground |
| `%IW0`, `%IW1` | GPIO 1, 2 (ADC1) | analog inputs in millivolts, 0–3100 |
| `%QX0.0`–`%QX0.3` | GPIO 10–13 | outputs, low at start and whenever the program stops |

## M5Stack StamPLC

Build with `--features stamplc` (below). The StamPLC's terminals, buttons and sensors:

| Address | Terminal | What |
|---|---|---|
| `%IX0.0`–`%IX0.7` | IN1–IN8 | isolated inputs (5–36 V DC): TRUE when powered |
| `%IX1.0`–`%IX1.2` | buttons A, B, C | the front buttons: TRUE while pressed |
| `%IW0` | | the supply voltage, in millivolts |
| `%IW1` | | the board's temperature, in tenths of a degree Celsius |
| `%QX0.0`–`%QX0.3` | relays 1–4 | relays: TRUE closes the contact; open at start and whenever the program stops |

The PWR-485 connector is an RS-485 port (UART 1 in RS-485 half-duplex mode: TX GPIO 0, RX GPIO
39, driver enable GPIO 46, SIT3088 transceiver). enbygg uses it to poll Modbus devices through
the node: see [PLC nodes](../../docs/plc-nodes.md#modbus-devices-on-the-nodes-rs-485-port) for
the setup and the connector's wiring.

The screen shows the node's name, whether its program runs (and its name), any fault or forced
pin, the connection to enbygg, the inputs and relays as lamps, and the supply and temperature.
The status light is green while the program runs, red when it faulted and blue otherwise.

The wiring comes from M5Stack's own libraries; the polarity of the inputs and the screen's
orientation are still to be checked on a board. If an input reads backwards, `set
invert_inputs 1`; if the screen is upside down, `set flip_display 1`; then `reboot`.

A StamPLC build on another board stops at start ("the StamPLC's I/O chip … does not answer")
and touches no pins but its own bus.

## Waveshare ESP32-S3-Relay-1CH

One relay, RS-485 and no screen, on a DIN rail; the server's PLC page shows what it does. Build
with `--features relay1ch` (below). The pins come from Waveshare's demo code (`WS_GPIO.h`):

| Address | Terminal | Pin |
|---|---|---|
| `%QX0.0` | the relay: COM to NO closes | GPIO 47 |
| `%IX0.0`, `%IX0.1` | the side header's GPIO 1 and 2, pulled up: TRUE when closed to ground | GPIO 1, 2 |
| `%IX0.2` | the BOOT button: TRUE while pressed | GPIO 0 |
| RS-485 | A+ and B-, for Modbus devices (docs/plc-nodes.md) | GPIO 17 TX, 18 RX, 21 DE |

Its USB-C port is the chip's own USB: the build puts the console there (`sdkconfig.relay1ch`).

Another board is another file like `src/board.rs` or `src/stamplc/`.

## Build and flash

Needs Espressif's Rust toolchain: `cargo install espup ldproxy espflash`, then `espup install`
and `source ~/export-esp.sh`. The first build downloads ESP-IDF (about 1 GB, into `.embuild`).

```sh
cd firmware/plc-node
cargo build --release                      # generic ESP32-S3
ESP_IDF_SDKCONFIG_DEFAULTS="sdkconfig.defaults;sdkconfig.stamplc" \
  cargo build --release --features stamplc # M5Stack StamPLC
ESP_IDF_SDKCONFIG_DEFAULTS="sdkconfig.defaults;sdkconfig.relay1ch" \
  cargo build --release --features relay1ch # Waveshare ESP32-S3-Relay-1CH
espflash flash --monitor target/xtensa-esp32s3-espidf/release/enbygg-plc-node
```

On the StamPLC, flash and use the console through its USB-C port. Its build puts the console
there (`sdkconfig.stamplc`): the usual console pins, GPIO 43 and 44, are its CAN receiver and
buzzer. Built without it, the StamPLC firmware refuses to compile.

## Settings

Over the serial console (the monitor above), one per line:

```text
show
set wifi_ssid Home
set wifi_pass a-secret
set mqtt_host 192.168.1.10
set key 3f2a…          (64 hex digits: run `enbygg plc-key <id>`; the id is in `show`)
set name Pump house
reboot
```

Also `mqtt_port` (1883), `mqtt_user`, `mqtt_pass`, `utc_offset` (minutes east of UTC; 60),
`eu_dst` (1: EU summer time, the default for offset 60), `invert_inputs` and `flip_display`.
`erase program` forgets the program.

For a test board or the emulator, the same settings can be given at build time instead:
`ENBYGG_WIFI_SSID`, `ENBYGG_WIFI_PASS`, `ENBYGG_MQTT_HOST`, `ENBYGG_MQTT_PORT`,
`ENBYGG_NODE_KEY`, `ENBYGG_NODE_NAME`. Don't build a key into firmware you share.

## Run it in the emulator

[esp32sim](https://github.com/mikroverk/esp32sim) runs the firmware with Wi-Fi, buttons and ADC
voltages, without a board. Tested this way: deploy from enbygg, the pins driven by the program,
and a power cycle with no network, after which the node starts its saved program by itself.

```sh
espflash save-image --chip esp32s3 --merge --flash-size 8mb \
  target/xtensa-esp32s3-espidf/release/enbygg-plc-node plc-node-flash.bin
esp32sim --boot rom --board none --flash-image plc-node-flash.bin --flash-file flash.bin \
  --wifi ssid=Home,psk=a-secret --realtime --script inputs.txt --vcd gpio.vcd --max-seconds 60
```

`--flash-file` keeps the flash (and so the program and settings) between runs. In
`inputs.txt`, one action per line, at seconds since power-on:

```text
6.0  uart0 set mqtt_host 192.168.1.10
6.3  uart0 set key 3f2a…
7.0  uart0 reboot
20.0 adc 1 2.0     # 2.0 V on GPIO 1: %IW0 reads 2000
25.0 gpio 4 0      # input 1 closed: %IX0.0 TRUE
26.0 gpio 4 1
```

`gpio.vcd` shows the outputs (GPIO 10–13) switching. The emulated network's gateway is not
the computer itself: give the broker as the computer's address on its network.

## Notes

- `Cargo.lock` pins `libc` to 0.2.190: later versions dropped `flock` for ESP-IDF, which
  `esp-idf-sys` 0.39 checks for.
- The node's watchdog is ESP-IDF's task watchdog (10 s): a program that hangs the chip restarts
  it, and it starts again with its outputs safe.
