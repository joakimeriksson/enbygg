(* IEC 61131-3 Structured Text, as on a PLC. Bind variables to entities with
   {entity '...'} pragmas; inputs are read at the start of each cycle and
   outputs written at the end, exactly like a PLC's process image.

   This program runs in a cyclic task every 500 ms: it turns the living room
   lamp on in the evening when it is dark and someone is home, and keeps it on
   for at least 10 minutes once on (no flicker). *)

CONFIGURATION home
  RESOURCE main ON enbygg
    TASK slow (INTERVAL := T#500ms, PRIORITY := 5);
    PROGRAM living WITH slow : LivingRoom;
  END_RESOURCE
END_CONFIGURATION

{title 'Living room evening light'}
PROGRAM LivingRoom
VAR_INPUT
  dark  : BOOL; {entity 'sun.sun' is 'below_horizon'}
  home  : BOOL; {entity 'person.alex' is 'home'}
END_VAR
VAR_OUTPUT
  lamp  : BOOL; {entity 'light.living_room_lamp' brightness_pct := 50}
END_VAR
VAR
  evening : BOOL;
  hold    : TOF;
END_VAR
evening := NOW_TOD() >= TOD#17:00:00 AND NOW_TOD() < TOD#23:30:00;
hold(IN := dark AND home AND evening, PT := T#10m);
lamp := hold.Q;
END_PROGRAM
