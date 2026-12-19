// End-to-end check of enbygg's auth flow, REST and WebSocket API, the way the HA frontend uses them.
const BASE = process.argv[2] ?? "http://127.0.0.1:18123";
const client_id = `${BASE}/`;
const ok = (cond, msg) => { if (!cond) { console.error("FAIL:", msg); process.exit(1); } console.log("ok:", msg); };

const index = await fetch(`${BASE}/`);
const html = await index.text();
ok(index.status === 200 && html.includes("#B7410E") && !html.includes("{{"), "index.html rendered");
const js = await fetch(`${BASE}/lovelace/0`);
ok(js.status === 200, "panel path serves the app");
const authorize = await fetch(`${BASE}/auth/authorize?response_type=code&client_id=x`);
ok(authorize.status === 200, "authorize page");

const verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const flow = await (await fetch(`${BASE}/auth/login_flow`, {
  method: "POST", headers: { "content-type": "application/json" },
  body: JSON.stringify({ client_id, handler: ["homeassistant", null], redirect_uri: `${BASE}/?auth_callback=1`,
    code_challenge: challenge, code_challenge_method: "S256" }),
})).json();
ok(flow.type === "form" && flow.flow_id, "login flow started");
const bad = await (await fetch(`${BASE}/auth/login_flow/${flow.flow_id}`, {
  method: "POST", headers: { "content-type": "application/json" },
  body: JSON.stringify({ client_id, username: "admin", password: "nope" }),
})).json();
ok(bad.errors?.base === "invalid_auth", "wrong password rejected");
const done = await (await fetch(`${BASE}/auth/login_flow/${flow.flow_id}`, {
  method: "POST", headers: { "content-type": "application/json" },
  body: JSON.stringify({ client_id, username: "admin", password: process.env.ENBYGG_ADMIN_PASSWORD ?? "devpass" }),
})).json();
ok(done.type === "create_entry", "logged in");
const tok = await (await fetch(`${BASE}/auth/token`, {
  method: "POST", headers: { "content-type": "application/x-www-form-urlencoded" },
  body: new URLSearchParams({ grant_type: "authorization_code", client_id, code: done.result, code_verifier: verifier }),
})).json();
ok(tok.access_token && tok.refresh_token, "token exchanged with PKCE");
const H = { authorization: `Bearer ${tok.access_token}` };

ok((await fetch(`${BASE}/api/`)).status === 401, "REST needs a token");
const states = await (await fetch(`${BASE}/api/states`, { headers: H })).json();
ok(states.length >= 7, `REST /api/states (${states.length} entities)`);
const changed = await (await fetch(`${BASE}/api/services/switch/toggle`, {
  method: "POST", headers: { ...H, "content-type": "application/json" },
  body: JSON.stringify({ entity_id: "switch.coffee_maker" }),
})).json();
ok(changed.length === 1 && changed[0].state === "on", "REST service call returns changed states");

const ws = new WebSocket(`${BASE.replace("http", "ws")}/api/websocket`);
const inbox = [];
let waiters = [];
ws.onmessage = (e) => {
  const data = JSON.parse(e.data);
  for (const m of Array.isArray(data) ? data : [data]) inbox.push(m);
  waiters.forEach((w) => w()); waiters = [];
};
const next = async (pred, what) => {
  const deadline = Date.now() + 3000;
  for (;;) {
    const i = inbox.findIndex(pred);
    if (i >= 0) return inbox.splice(i, 1)[0];
    if (Date.now() > deadline) { console.error("FAIL: timed out waiting for", what, JSON.stringify(inbox)); process.exit(1); }
    await new Promise((r) => { waiters.push(r); setTimeout(r, 100); });
  }
};
await new Promise((r) => (ws.onopen = r));
ok((await next((m) => m.type === "auth_required", "auth_required")).ha_version === "2026.11.2", "auth_required");
ws.send(JSON.stringify({ type: "auth", access_token: tok.access_token }));
await next((m) => m.type === "auth_ok", "auth_ok");
ok(true, "WebSocket auth_ok");

let id = 0;
const send = (msg) => { const i = ++id; ws.send(JSON.stringify({ id: i, ...msg })); return i; };
const resultOf = (i) => next((m) => m.id === i && m.type === "result", `result ${i}`);

let i = send({ type: "supported_features", features: { coalesce_messages: 1 } });
ok((await resultOf(i)).success, "supported_features");
const sub = send({ type: "subscribe_entities" });
ok((await resultOf(sub)).success, "subscribe_entities");
const initial = await next((m) => m.id === sub && m.type === "event" && m.event.a, "initial entities");
const lamp = initial.event.a["light.living_room_lamp"];
ok(lamp?.s === "off" && lamp.a.friendly_name === "Living Room Lamp", "compressed initial state");

for (const type of ["get_config", "get_services", "get_panels", "auth/current_user",
  "config/entity_registry/list_for_display", "config/device_registry/list", "frontend/get_themes",
  "lovelace/resources", "repairs/list_issues"]) {
  const r = await resultOf(send({ type }));
  ok(r.success, type);
}
ok(!(await resultOf(send({ type: "lovelace/config", url_path: null, force: false }))).success,
  "lovelace/config not found (frontend generates a dashboard)");
const unknown = await resultOf(send({ type: "nope/nothing" }));
ok(unknown.error?.code === "unknown_command", "unknown commands answered like HA");

i = send({ type: "call_service", domain: "light", service: "turn_on",
  service_data: { brightness_pct: 50 }, target: { entity_id: "light.living_room_lamp" } });
const change = await next((m) => m.id === sub && m.type === "event" && m.event.c?.["light.living_room_lamp"], "state diff");
const plus = change.event.c["light.living_room_lamp"]["+"];
ok(plus.s === "on" && plus.a.brightness === 128 && plus.c?.user_id, "diff with state, attributes and user context");
const res = await resultOf(i);
ok(res.success && res.result.context.user_id, "call_service result with context");

const bad2 = await resultOf(send({ type: "call_service", domain: "light", service: "turn_on",
  service_data: { entity_id: "light.living_room_lamp", brightness: 999 } }));
ok(bad2.error?.code === "invalid_format", "invalid service data rejected");

// Templates are not part of enbygg: render_template is answered like any unknown command.
const tpl = await resultOf(send({ type: "render_template", template: "{{ 1 }}", variables: {} }));
ok(tpl.error?.code === "unknown_command", "no templates");

i = send({ type: "frontend/set_user_data", key: "core", value: { showAdvanced: true } });
ok((await resultOf(i)).success, "set user data");
const ud = await resultOf(send({ type: "frontend/get_user_data", key: "core" }));
ok(ud.result.value.showAdvanced === true, "get user data");

// Registries: areas, devices and user changes to entities.
const areas = await resultOf(send({ type: "config/area_registry/list" }));
ok(areas.result.some((a) => a.area_id === "kitchen"), "demo areas listed");
const devices = await resultOf(send({ type: "config/device_registry/list" }));
ok(devices.result.some((d) => d.name === "Kitchen Ceiling" && d.area_id === "kitchen"), "demo devices with areas");
const attic = await resultOf(send({ type: "config/area_registry/create", name: `Attic ${Date.now()}` }));
ok(attic.success && attic.result.area_id.startsWith("attic"), "area created");
i = send({ type: "config/entity_registry/update", entity_id: "light.hallway", name: "Hall light", area_id: attic.result.area_id });
const upd = await resultOf(i);
ok(upd.success && upd.result.entity_entry.name === "Hall light", "entity renamed and moved");
const st = await resultOf(send({ type: "get_states" }));
ok(st.result.find((s) => s.entity_id === "light.hallway").attributes.friendly_name === "Hall light", "state shows the new name");
i = send({ type: "call_service", domain: "light", service: "turn_on", service_data: {}, target: { area_id: attic.result.area_id } });
ok((await resultOf(i)).success, "area target");
const after = await resultOf(send({ type: "get_states" }));
ok(after.result.find((s) => s.entity_id === "light.hallway").state === "on", "area target reached the light");
await resultOf(send({ type: "config/entity_registry/update", entity_id: "light.hallway", name: null, area_id: null }));
ok((await resultOf(send({ type: "config/area_registry/delete", area_id: attic.result.area_id }))).success, "area deleted");

// The PLC manager: check, save, monitor, write a value online, delete.
const rules = (service, data) => resultOf(send({ type: "call_service", domain: "rules", service, service_data: data, return_response: true }));
const panels = await resultOf(send({ type: "get_panels" }));
ok(panels.result.plc?.config?.url === "/enbygg/plc", "PLC panel listed");
const typo = await rules("check", { file: "e2e.rules", source: 'rule "x"\nwhen front door opens\n  hallway lite on\n' });
ok(typo.result.response.ok === false && /did you mean/.test(typo.result.response.error.message), "check finds a typo and suggests a fix");
const escape = await rules("save", { file: "../escape.st", source: "x" });
ok(escape.success === false, "file names cannot leave the rules folder");
const prog = "{task 'on_change'}\nPROGRAM E2e\nVAR\n  n : INT;\n  flag : BOOL;\nEND_VAR\nEND_PROGRAM\n";
const saved = await rules("save", { file: "e2e_test.st", source: prog });
ok(saved.result.response.ok === true, "save runs a new file at once");
const w = await rules("write", { path: "e2e_test.st/E2e/n", value: "16#20" });
ok(w.result.response.value === 32, "online write, typed by the declaration");
const mon = await rules("monitor", {});
const unit = mon.result.response.units.find((u) => u.unit === "e2e_test.st");
ok(unit?.instances[0].vars.n === 32 && unit.instances[0].types.n === "INT", "monitor shows the written value and its type");
ok(mon.result.response.log.some((l) => l.source === "e2e_test.st" && l.kind === "write"), "activity log records the write");
ok((await rules("read", { file: "e2e_test.st" })).result.response.source === prog, "read returns the saved source");
ok((await rules("delete", { file: "e2e_test.st" })).result.response.ok, "delete stops and removes the file");
const gone = await rules("monitor", {});
ok(!gone.result.response.units.some((u) => u.unit === "e2e_test.st"), "deleted file no longer runs");

ws.close();
console.log("ALL PASSED");
process.exit(0);
