// shared-editor:begin  (scripts/build-playground.sh copies from here to the end mark into the
// playground on the docs site, so keep it free of this page's state.)

const ST_KW = new Set(("PROGRAM END_PROGRAM FUNCTION END_FUNCTION FUNCTION_BLOCK END_FUNCTION_BLOCK VAR VAR_INPUT VAR_OUTPUT " +
  "VAR_IN_OUT VAR_GLOBAL VAR_EXTERNAL VAR_TEMP END_VAR RETAIN CONSTANT IF THEN ELSIF ELSE END_IF CASE OF END_CASE FOR TO BY DO " +
  "END_FOR WHILE END_WHILE REPEAT UNTIL END_REPEAT RETURN EXIT CONFIGURATION END_CONFIGURATION RESOURCE END_RESOURCE TASK WITH ON " +
  "AND OR XOR NOT MOD ARRAY").split(" "));
const ST_TYPES = new Set("BOOL BYTE WORD DWORD LWORD SINT INT DINT LINT USINT UINT UDINT ULINT REAL LREAL TIME TOD TIME_OF_DAY DATE STRING".split(" "));
const ST_FBS = new Set("TON TOF TP R_TRIG F_TRIG SR RS CTU CTD CTUD".split(" "));
const ST_FNS = new Set(("NOW_TOD WEEKDAY NOTIFY CALL_SERVICE ABS SQRT MIN MAX LIMIT SEL MUX CONCAT LEN LEFT RIGHT MID FIND REPLACE " +
  "INSERT DELETE TRUNC ROUND RISING").split(" "));
const RULE_KW = new Set("rule when while at every unless".split(" "));
const RULE_COND = new Set(("is are and or not above below over under goes rises opens closes turns changes becomes has have been " +
  "was in nobody someone somebody anyone everyone noone home away sun down up sunset sunrise before after between dark daylight " +
  "motion movement presence occupancy water leak moisture smoke gas fire detected open closed locked unlocked").split(" "));
const RULE_ACT = new Set("on off toggle keep for notify warm cold neutral set to wait lock unlock".split(" "));
const RULE_TIME = /^(on weekdays|on weekends|weekdays|weekends|mondays?|tuesdays?|wednesdays?|thursdays?|fridays?|saturdays?|sundays?)$/i;

function span(cls, text) { return `<span class="t-${cls}">${esc(text)}</span>`; }

function highlightSt(src) {
  const re = /\(\*[\s\S]*?(?:\*\)|$)|\/\/[^\n]*|\{[^}\n]*\}?|'(?:[^'\n$]|\$.)*'?|\b(?:T|TIME|TOD|TIME_OF_DAY|D|DATE|DT)#[\w:.\-]+|\b16#[0-9A-Fa-f_]+|\b\d[\d_]*(?:\.\d+)?(?:[eE][+-]?\d+)?\b|[A-Za-z_]\w*|:=|=>|[^\w\s]+|\s+/gy;
  let out = "", m;
  re.lastIndex = 0;
  while (re.lastIndex < src.length && (m = re.exec(src))) {
    const t = m[0];
    if (t.startsWith("(*") || t.startsWith("//")) out += span("com", t);
    else if (t.startsWith("{")) out += span("prag", t);
    else if (t.startsWith("'") || /^\d|#/.test(t)) out += span("lit", t);
    else if (/^[A-Za-z_]/.test(t)) {
      const u = t.toUpperCase();
      out += u === "TRUE" || u === "FALSE" ? span("lit", t)
        : ST_KW.has(u) ? span("kw", t)
        : ST_TYPES.has(u) ? span("type", t)
        : ST_FBS.has(u) || ST_FNS.has(u) ? span("fb", t)
        : esc(t);
    } else out += t === ":=" || t === "=>" ? span("op", t) : esc(t);
  }
  return out + esc(src.slice(re.lastIndex));
}

function highlightRules(src) {
  return src.split("\n").map((line) => {
    const re = /#[^\n]*|"[^"\n]*"?|\b\d{1,2}:\d{2}\b|\b\d+(?:\.\d+)?\s*(?:%|ms|s|secs?|seconds?|mins?|minutes?|h|hrs?|hours?|days?|k|kelvin|°c|w|kw|lx|lux)?(?![\w])|[A-Za-zÀ-ÿ_][\wÀ-ÿ]*|[^\w\s]+|\s+/gy;
    let out = "", m, first = true;
    while (re.lastIndex < line.length && (m = re.exec(line))) {
      const t = m[0], w = t.toLowerCase();
      if (t.startsWith("#")) out += span("com", t);
      else if (t.startsWith('"')) out += span("lit", t);
      else if (/^\d/.test(t)) out += span("lit", t);
      else if (/^[A-Za-zÀ-ÿ_]/.test(t)) {
        out += (first && RULE_KW.has(w)) || (w === "rule" || w === "when" || w === "while") ? span("kw", t)
          : RULE_TIME.test(t) ? span("lit", t)
          : RULE_ACT.has(w) ? span("fb", t)
          : RULE_COND.has(w) ? span("type", t)
          : esc(t);
      } else out += esc(t);
      if (!/^\s+$/.test(t)) first = false;
    }
    return out + esc(line.slice(re.lastIndex));
  }).join("\n");
}

// What each word means. `ex` is a short example; `ins` (if set) is what "Insert" adds.
const HELP_ST = {
  PROGRAM: { t: "PROGRAM … END_PROGRAM", d: "A program: the thing that runs. Its variables keep their values from one scan to the next, so timers and counters carry on.", ex: "PROGRAM Hallway\nVAR\n  hold : TOF;\nEND_VAR\n(* logic here *)\nEND_PROGRAM" },
  VAR_INPUT: { t: "VAR_INPUT", d: "Values the program reads. Tie one to a device with {entity '…'}: it is read at the start of every scan, so the whole scan sees one consistent snapshot.", ex: "VAR_INPUT\n  motion : BOOL; {entity 'binary_sensor.hallway_motion'}\nEND_VAR" },
  VAR_OUTPUT: { t: "VAR_OUTPUT", d: "Values the program sets. Tied to a device with {entity '…'}, a change is sent to the device after the scan: TRUE turns a light or switch on, FALSE off.", ex: "VAR_OUTPUT\n  lamp : BOOL; {entity 'light.hallway'}\nEND_VAR" },
  VAR: { t: "VAR", d: "The program's own variables: memory that survives between scans. Timers and counters are declared here too.", ex: "VAR\n  hold  : TOF;\n  count : INT;\nEND_VAR" },
  VAR_GLOBAL: { t: "VAR_GLOBAL", d: "Variables shared by every program in the file. A program uses one by listing it under VAR_EXTERNAL." },
  VAR_EXTERNAL: { t: "VAR_EXTERNAL", d: "Uses a VAR_GLOBAL from this file inside a program." },
  END_VAR: { t: "END_VAR", d: "Ends a block of variable declarations." },
  AT: { t: "AT %IX0.0: a pin", d: "Ties a variable to a pin of the PLC node that runs the program: %IX is an input bit (a button), %IW an input word (a level, 0–65535), %QX an output bit (a relay), %QW an output word. The node lists its pins; outputs go to their safe value when the program stops.", ex: "VAR\n  start AT %IX0.0 : BOOL;\n  level AT %IW0 : INT;\n  pump AT %QX0.0 : BOOL;\nEND_VAR" },
  "{node": { t: "{node 'name'}", d: "Runs this file on a PLC node (an ESP32) instead of in enbygg. Saving checks it here and sends it to the node, signed; the node runs it on its own, even when enbygg or the network is down. Put it before PROGRAM.", ex: "{node 'Pump house'}\nPROGRAM Pump\n  (* … *)\nEND_PROGRAM" },
  RETAIN: { t: "RETAIN", d: "Keeps the variable's value when enbygg restarts (VAR RETAIN … END_VAR)." },
  IF: { t: "IF … THEN … ELSIF … ELSE … END_IF", d: "Does something only when a condition is TRUE.", ex: "IF humidity > 70.0 THEN\n  wet := TRUE;\nELSIF humidity < 60.0 THEN\n  wet := FALSE;\nEND_IF;", ins: "IF  THEN\n  \nEND_IF;\n" },
  CASE: { t: "CASE … OF … END_CASE", d: "Picks one branch by a number.", ex: "CASE step OF\n  0: lamp := FALSE;\n  1: lamp := TRUE;\nELSE\n  step := 0;\nEND_CASE;" },
  FOR: { t: "FOR … TO … DO … END_FOR", d: "Repeats with a counter. The whole loop runs within one scan.", ex: "FOR i := 1 TO 10 DO\n  total := total + i;\nEND_FOR;" },
  WHILE: { t: "WHILE … DO … END_WHILE", d: "Repeats while a condition holds, within one scan. To wait for something over time, use a timer instead." },
  REPEAT: { t: "REPEAT … UNTIL … END_REPEAT", d: "Repeats until a condition holds, within one scan." },
  AND: { t: "AND", d: "TRUE when both sides are TRUE." }, OR: { t: "OR", d: "TRUE when either side is TRUE." },
  XOR: { t: "XOR", d: "TRUE when exactly one side is TRUE." }, NOT: { t: "NOT", d: "Flips TRUE and FALSE." },
  MOD: { t: "MOD", d: "The remainder of a division: 7 MOD 3 is 1." },
  ":=": { t: ":=", d: "Assigns: the variable on the left gets the value on the right.", ex: "lamp := motion AND dark;" },
  TON: { t: "TON: on-delay timer", d: "Q turns TRUE once IN has been TRUE for PT without a break. ET is how long IN has been TRUE so far. Use it to ignore short blips: \"only if the door is open for 5 minutes\".", ex: "VAR open5 : TON; END_VAR\nopen5(IN := door, PT := T#5m);\nwarning := open5.Q;", ins: "delay(IN := , PT := T#5s);\n" },
  TOF: { t: "TOF: off-delay timer", d: "Q follows IN at once when IN turns TRUE, and stays TRUE for PT after IN turns FALSE. The classic \"keep the light on 5 minutes after the motion stops\".", ex: "VAR hold : TOF; END_VAR\nhold(IN := motion, PT := T#5m);\nlamp := hold.Q;", ins: "hold(IN := , PT := T#5m);\n" },
  TP: { t: "TP: pulse timer", d: "When IN turns TRUE, Q is TRUE for exactly PT, however long IN stays on. Good for \"ring the chime for 3 seconds\".", ex: "VAR ring : TP; END_VAR\nring(IN := doorbell, PT := T#3s);\nchime := ring.Q;", ins: "pulse(IN := , PT := T#1s);\n" },
  R_TRIG: { t: "R_TRIG: rising edge", d: "Q is TRUE for one scan when CLK goes from FALSE to TRUE. Use it to do something once per press or opening, not all the time.", ex: "VAR opened : R_TRIG; END_VAR\nopened(CLK := door);\nIF opened.Q THEN count := count + 1; END_IF;" },
  F_TRIG: { t: "F_TRIG: falling edge", d: "Q is TRUE for one scan when CLK goes from TRUE to FALSE.", ex: "VAR closed : F_TRIG; END_VAR\nclosed(CLK := door);" },
  SR: { t: "SR: set-dominant latch", d: "S1 sets Q1, R resets it; if both are TRUE, set wins. Q1 stays put in between: a memory.", ex: "VAR alarm : SR; END_VAR\nalarm(S1 := leak, R := acknowledge);\nsiren := alarm.Q1;" },
  RS: { t: "RS: reset-dominant latch", d: "S sets Q1, R1 resets it; if both are TRUE, reset wins.", ex: "VAR run : RS; END_VAR\nrun(S := start, R1 := stop);\npump := run.Q1;" },
  CTU: { t: "CTU: up counter", d: "CV goes up by one on each rising edge of CU. Q is TRUE once CV reaches PV. R puts CV back to 0.", ex: "VAR presses : CTU; END_VAR\npresses(CU := button, R := reset, PV := 3);\nthree := presses.Q;" },
  CTD: { t: "CTD: down counter", d: "CV goes down by one on each rising edge of CD; LD loads PV. Q is TRUE when CV is 0 or less." },
  CTUD: { t: "CTUD: up/down counter", d: "Counts up on CU and down on CD. QU is TRUE at PV or more, QD at 0 or less." },
  IN: { t: "IN", d: "A timer's input: the condition being timed." },
  PT: { t: "PT", d: "A timer's preset time, e.g. T#5m. Also a counter's limit is called PV." },
  Q: { t: "Q", d: "A timer's or counter's output, TRUE or FALSE." },
  ET: { t: "ET", d: "A timer's elapsed time. A program that reads ET has to scan every cycle (the time keeps moving), so it can't run event-driven." },
  CLK: { t: "CLK", d: "The input an edge detector watches." },
  PV: { t: "PV", d: "A counter's preset value." }, CV: { t: "CV", d: "A counter's current value." },
  BOOL: { t: "BOOL", d: "TRUE or FALSE. Tied to a device: on, open, home and detected read as TRUE." },
  INT: { t: "INT", d: "A whole number from -32768 to 32767. DINT is bigger (±2 billion)." },
  DINT: { t: "DINT", d: "A whole number up to about ±2 billion." },
  REAL: { t: "REAL", d: "A number with decimals, e.g. a temperature: 21.5." },
  LREAL: { t: "LREAL", d: "A number with decimals, double precision." },
  TIME: { t: "TIME", d: "A duration: T#500ms, T#5s, T#10m, T#2h30m." },
  TOD: { t: "TOD: time of day", d: "A clock time: TOD#07:30:00." },
  STRING: { t: "STRING", d: "Text in single quotes: 'hello'." },
  NOW_TOD: { t: "NOW_TOD()", d: "The current time of day. Compared with fixed times, the program is woken at exactly those times.", ex: "evening := NOW_TOD() >= TOD#17:00:00 AND NOW_TOD() < TOD#23:30:00;" },
  WEEKDAY: { t: "WEEKDAY()", d: "Today as a number: 1 is Monday, 7 is Sunday." },
  NOTIFY: { t: "NOTIFY(target, message)", d: "Sends a message to notify.<target>, e.g. NOTIFY('phone', 'Hello') calls notify.phone. Called on every scan it would send every time: guard it with an edge.", ex: "leakEdge(CLK := leak);\nIF leakEdge.Q THEN NOTIFY('phone', 'Water in the bathroom!'); END_IF;" },
  CALL_SERVICE: { t: "CALL_SERVICE(service, entity [, data])", d: "Calls any service, e.g. CALL_SERVICE('light.turn_on', 'light.kitchen', '{\"brightness_pct\": 40}'). Guard it with an edge, like NOTIFY." },
  CONFIGURATION: { t: "CONFIGURATION … END_CONFIGURATION", d: "Optional, as on a PLC: declares tasks and which program runs under which. Without one, a program runs on a 100 ms cycle (event-driven).", ex: "CONFIGURATION home\n  RESOURCE main ON enbygg\n    TASK slow (INTERVAL := T#500ms, PRIORITY := 5);\n    PROGRAM living WITH slow : LivingRoom;\n  END_RESOURCE\nEND_CONFIGURATION" },
  TASK: { t: "TASK", d: "Runs programs on a cycle (INTERVAL := T#100ms) or once per rising edge of a BOOL (SINGLE := go). Lower PRIORITY runs first." },
  TRUE: { t: "TRUE", d: "Yes, on." }, FALSE: { t: "FALSE", d: "No, off." },
  "{entity": { t: "{entity '…'}", d: "Ties the variable just declared to a device. An input reads its state; an output controls it. Add is 'value' to compare with a state, or brightness_pct := 50 to set brightness when turning on.", ex: "dark : BOOL; {entity 'sun.sun' is 'below_horizon'}\nlamp : BOOL; {entity 'light.kitchen' brightness_pct := 50}" },
  "{task": { t: "{task '…'}", d: "When the program runs: {task 'on_change'} when an input changes; {task 'cyclic' interval := T#100ms} on a cycle. Without it: every 100 ms, event-driven." },
  "{events": { t: "{events '…'}", d: "How a cyclic program is scheduled: 'exact' (default) skips the scans that would change nothing, with identical results; 'fast' also reacts at once; 'off' scans every cycle." },
  "{title": { t: "{title '…'}", d: "The name shown for the program on this page and in the automation list." },
  "T#": { t: "T#…: a duration", d: "T#500ms, T#5s, T#10m, T#1h30m." },
  "TOD#": { t: "TOD#…: a time of day", d: "TOD#07:00:00, TOD#22:30:00." },
};
const HELP_RULES = {
  rule: { t: "rule \"…\"", d: "Starts a rule and gives it a name. The lines below it say when it acts and what it does.", ex: "rule \"Hallway light at night\"\nwhile motion in hallway and sun is down\n  hallway light on\n  keep 2 min after" },
  when: { t: "when …", d: "Acts once each time something happens: a door opens, a value goes above a limit, a sensor turns on. Nothing happens when enbygg merely starts.", ex: "when front door opens and nobody home\n  notify phone \"Front door opened!\"", ins: "when  turns on\n  \n" },
  while: { t: "while …", d: "Holds the actions for as long as the condition is true, and undoes them when it stops being true (for lights and switches: off again).", ex: "while motion in hallway and sun is down\n  hallway light on\n  keep 2 min after", ins: "while  is on\n  \n" },
  at: { t: "at 07:00", d: "Acts at a time of day. Add on weekdays, on weekends or a day name. Also: at sunset, at sunrise.", ex: "at 07:00 on weekdays\n  kitchen light on at 30%, warm" },
  every: { t: "every …", d: "Acts at a fixed interval: every 10 min, every hour, every day at 07:00." },
  keep: { t: "keep … after", d: "Keeps a while-rule's actions on for a while after the condition ends: the off-delay of a motion light.", ex: "keep 5 min after" },
  for: { t: "for …", d: "After an action, how long it lasts: coffee maker on for 20 min. In a condition, how long it must hold first: when front door has been open for 5 min." },
  after: { t: "after", d: "Used with keep: keep 2 min after." },
  set: { t: "set … to …", d: "Sets something to an option or a number: a fan level, a mode, a brightness. Options are checked against the device's own list, in any case: set ventilation to high picks the fan level's High.", ex: "when kitchen humidity goes above 70\n  set ventilation to high" },
  notify: { t: "notify …", d: "Sends a message to a phone or another notifier (set one up with the ntfy plugin). Add urgent to ring even when the phone is on silent; high, low and quietly also work.", ex: "notify phone urgent \"Water in the bathroom!\"" },
  on: { t: "on", d: "Turns a light or switch on. Add at 60% for brightness, and warm or cold for the colour of white. In a condition: is on, turns on." },
  off: { t: "off", d: "Turns a light or switch off. In a condition: is off, turns off." },
  toggle: { t: "toggle", d: "Switches a light or switch the other way." },
  is: { t: "is …", d: "A condition about now: is on, is open, is above 22, is home." },
  goes: { t: "goes above / goes below", d: "Happens when a number crosses a limit: when outdoor temperature goes below 0." },
  above: { t: "above", d: "Greater than a number: is above 22, goes above 1000." },
  below: { t: "below", d: "Less than a number: is below 0, goes below 18." },
  turns: { t: "turns on / turns off", d: "Happens when something switches: when fuktsensor badrum turns on." },
  opens: { t: "opens", d: "Happens when a door or window opens." },
  closes: { t: "closes", d: "Happens when a door or window closes." },
  changes: { t: "changes", d: "Happens on any change of the thing's state." },
  has: { t: "has been … for …", d: "A state that has lasted: when front door has been open for 5 min." },
  and: { t: "and", d: "Both must be true." }, or: { t: "or", d: "Either is enough." }, not: { t: "not", d: "The opposite." },
  in: { t: "… in <room>", d: "Finds devices by room: motion in hallway, water in bathroom, temperature in attic. English room names also find Swedish ones (bathroom finds Badrum)." },
  motion: { t: "motion in …", d: "The motion sensor(s) in a room: true while motion is detected." },
  water: { t: "water in … / leak in …", d: "The water-leak sensor(s) in a room." },
  smoke: { t: "smoke in …", d: "The smoke detector(s) in a room." },
  nobody: { t: "nobody home / someone home", d: "Whether any person is at home." },
  someone: { t: "someone home", d: "True while at least one person is at home." },
  sun: { t: "sun is down / sun is up", d: "Whether the sun is below the horizon at your location (set latitude and longitude in enbygg.toml)." },
  warm: { t: "warm / cold", d: "The colour of white for a light: warm is about 2700 K, cold about 5000 K." },
};

// The word around position `pos`, including the characters that make up ST tokens.
function wordAt(text, pos) {
  const ok = /[\w#:{=]/;
  let a = pos, b = pos;
  while (a > 0 && ok.test(text[a - 1])) a--;
  while (b < text.length && ok.test(text[b])) b++;
  return text.slice(a, b);
}
function helpFor(file, text, pos) {
  const w = wordAt(text, pos);
  if (!w) return null;
  if (file.endsWith(".st")) {
    if (w.startsWith("{")) return HELP_ST[w.toLowerCase().split(/\W/).filter(Boolean).map((x, i) => i ? x : "{" + x)[0]] || null;
    const lineStart = text.lastIndexOf("\n", pos - 1) + 1;
    const line = text.slice(lineStart, text.indexOf("\n", pos) < 0 ? undefined : text.indexOf("\n", pos));
    const prag = line.match(/\{(entity|task|events|title|node)\b/i);
    if (prag && pos - lineStart >= line.indexOf("{")) return HELP_ST["{" + prag[1].toLowerCase()];
    const u = w.toUpperCase();
    if (/^T#|^TIME#/.test(u)) return HELP_ST["T#"];
    if (/^TOD#|^TIME_OF_DAY#/.test(u)) return HELP_ST["TOD#"];
    if (w.includes(":=")) return HELP_ST[":="];
    const key = u.replace(/[^\w]/g, "");
    return HELP_ST[key] || (key.startsWith("VAR") ? HELP_ST.VAR : null) || (key.startsWith("END_") ? { t: key, d: `Ends the ${key.slice(4)} block.` } : null);
  }
  return HELP_RULES[w.toLowerCase().replace(/[^\wåäö]/g, "")] || null;
}

const OVERVIEW = {
  rules: { t: "Easy rules", d: "Each rule says when it acts and what it does, in plain words. Name devices the way you would say them; the checker finds the closest match and suggests one when it is unsure. Saving runs the file at once, and a broken rule leaves the previous version running.",
    blocks: ["rule", "when", "while", "at", "keep", "for", "set", "notify", "in"] },
  st: { t: "Structured Text (IEC 61131-3)", d: "A PLC program: declare variables, tie inputs and outputs to devices with {entity '…'}, then write the logic. Each scan reads all inputs, runs the logic top to bottom, then writes the outputs, exactly as on a PLC. Timers and counters are the standard IEC blocks.",
    blocks: ["VAR_INPUT", "VAR_OUTPUT", "{entity", "TON", "TOF", "TP", "R_TRIG", "SR", "CTU", "IF", "NOW_TOD", "{events"] },
};

function helpHtml(file, h) {
  const st = file.endsWith(".st");
  const hl = st ? highlightSt : highlightRules;
  if (!h) {
    const o = OVERVIEW[st ? "st" : "rules"];
    const dict = st ? HELP_ST : HELP_RULES;
    return `<h4>${esc(o.t)}</h4><p>${esc(o.d)}</p><p class="hint">Put the cursor on a word to see what it means.</p>
      <div class="blocks">${o.blocks.map((k) => `<button type="button" class="chip" data-help="${esc(k)}">${esc(dict[k].t.split(": ")[0])}</button>`).join("")}</div>`;
  }
  return `<h4>${esc(h.t)}</h4><p>${esc(h.d)}</p>${h.ex ? `<pre class="ex">${hl(h.ex)}</pre>` : ""}
    ${h.ex || h.ins ? `<button type="button" class="btn" data-insert="1">Insert example</button>` : ""}
    <p class="hint"><button type="button" class="link" data-help="">All building blocks</button></p>`;
}

// shared-editor:end
