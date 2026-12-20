// The playground's simulated house and its examples. Every example is also in docs/tutorial.md.

const WORLD = [
  { entity_id: "binary_sensor.hallway_motion", name: "Hallway motion", device_class: "motion", area: "Hallway", state: "off" },
  { entity_id: "light.hallway", name: "Hallway light", area: "Hallway", state: "off" },
  { entity_id: "binary_sensor.front_door", name: "Front door", device_class: "door", area: "Hallway", state: "off" },
  { entity_id: "switch.door_chime", name: "Door chime", area: "Hallway", state: "off" },
  { entity_id: "binary_sensor.bathroom_leak", name: "Bathroom leak sensor", device_class: "moisture", area: "Bathroom", state: "off" },
  { entity_id: "sensor.bathroom_humidity", name: "Bathroom humidity", device_class: "humidity", area: "Bathroom", state: "45" },
  { entity_id: "select.ventilation_fan_level", name: "Ventilation fan level", area: "Utility room", state: "Normal", options: ["Off", "Low", "Normal", "High", "Auto"] },
  { entity_id: "light.kitchen", name: "Kitchen light", area: "Kitchen", state: "off" },
  { entity_id: "switch.coffee_maker", name: "Coffee maker", area: "Kitchen", state: "off" },
  { entity_id: "light.living_room_lamp", name: "Living room lamp", area: "Living room", state: "off" },
  { entity_id: "sensor.outdoor_temperature", name: "Outdoor temperature", device_class: "temperature", area: "Garden", state: "3.5" },
  { entity_id: "person.alex", name: "Alex", state: "home" },
  { entity_id: "sun.sun", name: "Sun", state: "above_horizon" },
];
const EXAMPLES = [
  { id: "motion", lang: "rules", title: "Light with motion", d: "while … keep 5 min after: on with motion, off 5 minutes after it stops.", try: "Make the hallway motion on, then off, and skip ahead 5 minutes.",
    src: `rule "Light with motion"
while hallway motion is on
  hallway light on
  keep 5 min after
` },
  { id: "water", lang: "rules", title: "Water alarm", d: "when …: acts once when something happens. urgent rings even on silent.", try: "Make the leak sensor on.",
    src: `rule "Water alarm"
when water in bathroom
  notify phone urgent "Water in the bathroom!"
` },
  { id: "door", lang: "rules", title: "Door left open", d: "has been … for: only if a state lasts.", try: "Open the front door and skip ahead 5 minutes. Close it sooner and nothing happens.",
    src: `rule "Door left open"
when front door has been open for 5 min
  notify phone "The front door has been open for 5 minutes"
` },
  { id: "away", lang: "rules", title: "Door opens while away", d: "and: two conditions together.", try: "Make Alex not home, then open the front door.",
    src: `rule "Away"
when front door opens and nobody home
  notify phone "Front door opened while nobody is home!"
` },
  { id: "frost", lang: "rules", title: "Frost warning", d: "goes below: a number crossing a limit.", try: "Set the outdoor temperature to -2.",
    src: `rule "Frost warning"
when outdoor temperature goes below 0
  notify phone "Frost outside"
` },
  { id: "shower", lang: "rules", title: "Ventilation after a shower", d: "set … to …: one of a device's options, such as a fan level.", try: "Set the bathroom humidity to 80, then to 55.",
    src: `rule "Shower"
when bathroom humidity goes above 70
  set ventilation to high

rule "Shower over"
when bathroom humidity goes below 60
  set ventilation to normal
` },
  { id: "morning", lang: "rules", title: "Good morning", d: "at … on weekdays, with brightness, warm white and a duration.", try: "The clock starts at 06:44 on a Monday: wait a minute, then skip ahead 30.",
    start: 6 * 3600000 + 44 * 60000, src: `rule "Good morning"
at 06:45 on weekdays
  kitchen light on at 40%, warm for 30 min
  coffee maker on for 20 min
` },
  { id: "tof", lang: "st", title: "Motion light (TOF)", d: "The same light as a PLC program, with the standard off-delay timer.", try: "Make the hallway motion on and off; watch hold.Q in the Structured Text.",
    src: `(* TOF is the standard off-delay timer: Q follows IN, and stays TRUE
   for PT after IN turns FALSE. *)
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
` },
  { id: "ton", lang: "st", title: "Door timer and counter (TON, CTU)", d: "On-delay, edge detection and a counter.", try: "Open the door for 2 minutes: the chime comes on. Open and close it a few times.",
    src: `(* TON: Q turns TRUE once IN has been TRUE for PT.
   R_TRIG: Q is TRUE for one scan when CLK goes FALSE -> TRUE.
   CTU: counts those pulses. *)
{title 'Door left open'}
PROGRAM DoorTimer
VAR_INPUT
  door : BOOL; {entity 'binary_sensor.front_door'}
END_VAR
VAR_OUTPUT
  chime : BOOL; {entity 'switch.door_chime'}
END_VAR
VAR
  open2  : TON;
  opened : R_TRIG;
  count  : CTU;
END_VAR

open2(IN := door, PT := T#2m);
chime := open2.Q;
opened(CLK := door);
count(CU := opened.Q, R := FALSE, PV := 1000);
END_PROGRAM
` },
  { id: "leak", lang: "st", title: "Alarm once per leak (R_TRIG, NOTIFY)", d: "Services called on every scan would repeat: guard them with an edge.", try: "Make the leak sensor on, off and on again.",
    src: `{title 'Leak alarm'}
PROGRAM LeakAlarm
VAR_INPUT
  water : BOOL; {entity 'binary_sensor.bathroom_leak'}
END_VAR
VAR
  leak : R_TRIG;
END_VAR

leak(CLK := water);
IF leak.Q THEN
  NOTIFY('phone', 'Water in the bathroom!');
END_IF;
END_PROGRAM
` },
  { id: "evening", lang: "st", title: "Evening light with a task", d: "A CONFIGURATION with a cyclic task, the time of day and the sun.", try: "The clock starts at 16:59 with Alex home: make the sun below horizon and wait.",
    start: 16 * 3600000 + 59 * 60000, src: `CONFIGURATION home
  RESOURCE main ON enbygg
    TASK slow (INTERVAL := T#500ms, PRIORITY := 5);
    PROGRAM living WITH slow : LivingRoom;
  END_RESOURCE
END_CONFIGURATION

{title 'Living room evening light'}
PROGRAM LivingRoom
VAR_INPUT
  dark : BOOL; {entity 'sun.sun' is 'below_horizon'}
  home : BOOL; {entity 'person.alex' is 'home'}
END_VAR
VAR_OUTPUT
  lamp : BOOL; {entity 'light.living_room_lamp' brightness_pct := 50}
END_VAR
VAR
  evening : BOOL;
  hold    : TOF;
END_VAR

evening := NOW_TOD() >= TOD#17:00:00 AND NOW_TOD() < TOD#23:30:00;
hold(IN := dark AND home AND evening, PT := T#10m);
lamp := hold.Q;
END_PROGRAM
` },
];
if (typeof module !== "undefined") module.exports = { WORLD, EXAMPLES };
