---
title: enbygg
---

# enbygg

A small, fast home automation core in Rust. It speaks Home Assistant's API, so the Home
Assistant app and frontend work with it, and it is built to run on a Raspberry Pi.

Automations are meant to be easy: plain-word rules for everyday things, and IEC 61131-3
Structured Text, the language PLCs use, when you want full control. Both run in the same engine.

- **[Rules playground](play/)**: write a rule or a PLC program and watch it run against a
  simulated house, in your browser.
- **[Tutorial](tutorial.html)**: from a first rule to a PLC program with timers, edges and counters.
- **[Architecture](architecture.html)**: how the server fits together.
- **[Design](design.html)**: goals, decisions and how each part works.
- **[Source on GitHub](https://github.com/joakimeriksson/enbygg)**
