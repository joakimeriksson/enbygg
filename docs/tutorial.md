# Tutorial: automating your home with enbygg

This tutorial goes from a first rule to a real PLC program. Everything happens on the **PLC**
page in enbygg's sidebar. You need nothing else, and with the **Try it** tab you can follow along
without touching a single real device.

enbygg has two ways to write automations, and both run in the same engine:

- **Easy rules** (`.rules` files): plain words, for everyday automations.
- **Structured Text** (`.st` files): the IEC 61131-3 language PLCs use, for when you want full
  control, or want to learn PLC programming.

An easy rule is turned into Structured Text when it loads, so everything you learn about one
applies to the other.

**No enbygg yet?** Every example below also runs in the
**[rules playground](https://joakimeriksson.github.io/enbygg/play/)**, in your browser, against a simulated house. The ▶ links open
each one there.

---

## 1. Your first rule: a light that follows motion

On the PLC page, press **New file**. Give it a name (`hallway`), keep **Easy rules**, choose
**Light on with motion**, and press **Create**. enbygg fills in the template with a motion sensor
and a light from your home:

```
rule "Light with motion"
while hallway motion is on
  hallway light on
  keep 5 min after
```

Line by line:

- `rule "…"` names the rule. The name shows on the PLC page and in automation lists.
- `while … is on` is the condition. **while** means *for as long as this is true*: the light is
  held on while there is motion, and switched off again when there isn't.
- `hallway light on` is what to do. Name devices the way you would say them; enbygg finds the
  closest match, and if it is unsure it says so and suggests one.
- `keep 5 min after` keeps the light on for 5 minutes after the motion stops, so it doesn't go
  dark while you stand still.

Put the cursor on any word: the panel beside the editor explains it, with an example. With the
cursor nowhere in particular, the panel lists the building blocks; click one to read about it.

Press **Save and run** (or Ctrl/Cmd+S). The rule runs at once. No restart is needed.

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=motion)

## 2. Try it before it touches anything

Open the **Try it** tab. It runs your file against simulated devices on a clock of its own:

- **Inputs** lists what the rule reads. Press **Make it on** next to the motion sensor.
- **Outputs** shows what the rule sets: the light turns *on*.
- Press **Make it off**, then **+1 min** a few times: after 5 simulated minutes the light turns
  off.
- The **timeline** shows every input and output over time, and **What the program did** lists each
  call it made, with the simulated time of day.

Use **10×** or **60×** to speed the clock up, and **Start over** to begin again. The simulation
uses the text in the editor, saved or not, so you can try a change before saving it.

## 3. Rules that act once: `when`

`while` holds something for as long as a condition is true. `when` acts **once** each time
something happens:

```
rule "Water alarm"
when water in bathroom
  notify phone "Water in the bathroom!"
```

- `water in bathroom` finds the leak sensor(s) in the room *Bathroom*, and the rule fires when
  one of them detects water. English room names also find
  Swedish ones: *bathroom* finds *Badrum*, *attic* finds *Vind*. The same works for `motion in`,
  `smoke in`, `gas in` and `temperature in`.
- `notify phone` sends to your phone once the [ntfy plugin](https://github.com/joakimeriksson/enbygg#phone-notifications-through-ntfy-use--ntfy)
  is set up. `notify phone urgent "…"` rings even when the phone is on silent; `high`, `low`
  and `quietly` also work.
- `turns on` (`when fuktsensor badrum turns on`), `opens`, `closes` and `goes above 25` are
  *events*. Nothing fires just because enbygg started and the sensor was already wet; it fires
  when enbygg sees the change happen.

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=water)

More conditions:

```
rule "Door left open"
when front door has been open for 5 min
  notify phone "The front door has been open for 5 minutes"

rule "Frost warning"
when outdoor temperature goes below 0
  notify phone "Frost outside"

rule "Away"
when front door opens and nobody home
  notify phone "Front door opened while nobody is home!"
```

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=away)

`set … to …` picks one of a device's options, such as a ventilation unit's fan level:

```text
rule "Shower"
when bathroom humidity goes above 70
  set ventilation to high

rule "Shower over"
when bathroom humidity goes below 60
  set ventilation to normal
```

The option is checked against the device's own list when you save, in any case: `high` becomes
`High`, and `turbo` gets "`turbo` isn't one of Ventilation fan level's options: Off, Low, Normal,
High, Auto". With a number, `set` means a level instead: `set living room lamp to 40%`.

## 4. Times

```
rule "Good morning"
at 06:45 on weekdays
  kitchen light on at 40%, warm for 30 min

rule "Evening"
at sunset
  living room lamp on at 60%
```

- `at 06:45` acts at a time of day; add `on weekdays`, `on weekends` or a day name.
- `at 40%` sets brightness; `warm` or `cold` sets the colour of white.
- `for 30 min` turns it off again after 30 minutes.

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=morning)

Sunrise and sunset need your location: set `latitude` and `longitude` in `enbygg.toml`.

## 5. When something is wrong

The editor checks as you type. A mistake shows under the editor, names the line, and usually
suggests the fix:

```
Line 3, column 3: nothing matches "hallway lite"; did you mean "hallway light"?
```

Click it to jump there. A rule with a problem is left out until you fix it; the other rules in
the file keep running. A rule that names a device enbygg hasn't seen yet starts by itself when the
device appears, for example when a plugin connects. In a Structured Text file, an error keeps the
previous version running until you fix it.

If two files keep the same device on or off (two `while` rules, say), the editor warns you: they
would fight over it. Put both conditions in one rule, or let one file own the device.

---

## 6. The same light as a PLC program

Press **New file**, choose **Structured Text** and **Motion light with an off-delay (TOF)**:

```
{title 'Motion light'}
PROGRAM MotionLight
VAR_INPUT
  motion : BOOL; {entity 'binary_sensor.hallway_motion'}
END_VAR
VAR_OUTPUT
  lamp : BOOL; {entity 'light.hallway'}
END_VAR
VAR
  hold : TOF;
END_VAR

hold(IN := motion, PT := T#5m);
lamp := hold.Q;
END_PROGRAM
```

What is going on:

- A **PROGRAM** is what runs. Its variables keep their values from one scan to the next.
- **VAR_INPUT** declares what the program reads, and **VAR_OUTPUT** what it sets. The pragma
  `{entity '…'}` ties a variable to a device: `motion` is TRUE while the sensor reports motion,
  and setting `lamp` to TRUE turns the light on.
- **VAR** holds the program's own memory: here an instance of **TOF**, the standard *off-delay*
  timer. Its output `Q` follows its input `IN` at once when `IN` turns TRUE, and stays TRUE for
  `PT` after `IN` turns FALSE.
- `:=` assigns. `T#5m` is a duration of 5 minutes.

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=tof)

### How a PLC runs a program: the scan

Each run of a program is a **scan**, and every scan has three steps, exactly as on a PLC:

1. **Read the inputs**: every input tied to a device is copied into its variable at once, so the
   whole scan sees one consistent snapshot.
2. **Run the logic** top to bottom, once.
3. **Write the outputs**: outputs whose value changed are sent to their devices.

A program without a task runs on a 100 ms cycle, the usual PLC default.

### Watching it run

Open the **Online** tab:

- **Reads** and **Controls** show each input and output with the device's current state.
- **Timers** show each timer as a bar that counts while it runs.
- **Logic, live** shows your code with the current value of every variable next to it, like the
  online view of a PLC programming tool. TRUE values stand out, so you can see which condition is
  holding the light back.
- Click a variable's value to **write** it, as in a PLC tool. Inputs tied to devices can't be
  written; change the device instead.

## 7. Timers, edges and counters

The standard IEC function blocks are all there:

| Block | What it does | Typical use |
|---|---|---|
| `TON` | on-delay: `Q` turns TRUE once `IN` has been TRUE for `PT` | "only if the door has been open for 5 minutes" |
| `TOF` | off-delay: `Q` stays TRUE for `PT` after `IN` turns FALSE | "keep the light on 5 minutes after motion" |
| `TP` | pulse: `Q` is TRUE for exactly `PT` after `IN` turns TRUE | "ring the chime for 3 seconds" |
| `R_TRIG` | `Q` is TRUE for one scan when `CLK` goes FALSE → TRUE | do something once per press |
| `F_TRIG` | `Q` is TRUE for one scan when `CLK` goes TRUE → FALSE | do something once per release |
| `SR` / `RS` | latches: set and reset, with set or reset winning | an alarm that stays on until acknowledged |
| `CTU` / `CTD` / `CTUD` | counters of rising edges | count door openings |

The **Door left open (TON) and a counter (CTU)** template puts several together:

```
open2(IN := door, PT := T#2m);
warning := open2.Q;
opened(CLK := door);
count(CU := opened.Q, R := FALSE, PV := 1000);
```

Try it: open the door in **Try it**, press **+1 min** twice, and the warning comes on; close and
open it again and the count goes up by one each time.

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=ton)

`NOTIFY('phone', 'message')` (sends to `notify.phone`) and `CALL_SERVICE('light.turn_on', 'light.kitchen')` call services.
Called on every scan they would fire every time, so guard them with an edge:

```
leak(CLK := water);
IF leak.Q THEN NOTIFY('phone', 'Water in the bathroom!'); END_IF;
```

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=leak)

## 8. Tasks, and why enbygg barely scans

A real PLC program declares its tasks in a `CONFIGURATION`:

```
CONFIGURATION home
  RESOURCE main ON enbygg
    TASK slow (INTERVAL := T#500ms, PRIORITY := 5);
    PROGRAM living WITH slow : LivingRoom;
  END_RESOURCE
END_CONFIGURATION
```

[▶ Try it in the playground](https://joakimeriksson.github.io/enbygg/play/#ex=evening)

A cyclic task scans its programs on every tick: a 100 ms task scans 864,000 times a day, even
though a home program acts maybe a few hundred times. enbygg skips the scans that would change
nothing. A program that is **at rest** (its last scan changed nothing) sleeps until:

- an input it reads changes,
- one of its timers falls due, or
- a time of day it compares `NOW_TOD()` with arrives,

and then scans on the task's next tick, exactly when the cyclic task would have seen the change.
The result is **identical** to scanning every cycle; only the idle scans are left out. The Online
tab shows it on each program:

> **Event-driven:** 21 scans instead of 1,201 (98.3 % fewer), same results as scanning every cycle.

A few programs can't skip scans, and the Online tab says why:

- a program that reads a timer's elapsed time `ET` (it changes on every scan);
- a program that compares `NOW_TOD()` with a variable instead of a fixed time;
- a program that never comes to rest, such as `n := n + 1` on every scan.

These simply scan every cycle. To choose yourself, put a pragma before `PROGRAM`:

- `{events 'exact'}` skips idle scans; this is the default.
- `{events 'fast'}` also reacts at once instead of waiting for the next tick, and sees input
  pulses shorter than the cycle.
- `{events 'off'}` scans every cycle, as IEC 61131-3 describes.

`[rules] events = "exact"` in `enbygg.toml` sets the default. How it works, and how the tests
check that the results are identical:
[design.md](design.md#cyclic-plc-programs-run-event-driven-with-identical-results).

---

## Quick reference

**Easy rules**

| Words | Meaning |
|---|---|
| `rule "name"` | starts a rule |
| `when …` | acts once when something happens |
| `while …` | holds the actions while something is true |
| `at 07:00 on weekdays`, `at sunset` | acts at a time |
| `every 10 min` | acts at an interval |
| `… on`, `… off`, `toggle …` | lights and switches; `at 60%`, `warm`, `cold` |
| `for 20 min` | how long an action lasts, or how long a state must last first |
| `keep 5 min after` | holds a while-rule's actions after the condition ends |
| `set ventilation to high`, `set lamp to 40%` | an option (fan level, mode) or a number |
| `notify phone "…"`, `notify phone urgent "…"` | sends a message; urgent rings on silent |
| `is on`, `is above 22`, `turns on`, `opens`, `goes below 0` | conditions and events |
| `motion in hallway`, `water in bathroom` | devices of a kind, by room |
| `nobody home`, `someone home`, `sun is down` | presence and the sun |

**Structured Text**

| Code | Meaning |
|---|---|
| `{entity 'light.kitchen'}` | ties the variable before it to a device |
| `{entity 'sun.sun' is 'below_horizon'}` | TRUE while the device is in that state |
| `{entity 'light.kitchen' brightness_pct := 50}` | sets brightness when turning on |
| `{task 'on_change'}` | runs when an input changes, instead of on a cycle |
| `{title 'Name'}` | the name shown for the program |
| `T#5s`, `T#10m`, `TOD#07:30:00` | a duration, a time of day |
| `NOW_TOD()`, `WEEKDAY()` | the time of day, the day (1 = Monday) |

The full conformance table, data types and functions are in
[design.md](design.md#iec-61131-3-conformance).
