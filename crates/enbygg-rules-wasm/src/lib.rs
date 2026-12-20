//! The rules engine and simulator for a web page, with no JavaScript glue library.
//!
//! The page writes a JSON request into memory from [`alloc`], calls [`run`], and reads the JSON
//! answer from the pointer it returns: four bytes of little-endian length, then the text. It
//! hands the answer back with [`free_result`].
//!
//! Requests:
//!
//! - `{"op": "check", "lang": "rules" | "st", "source": "…", "world": [entity…]}` compiles the
//!   source and returns `{"ok": true, "programs": n, "st": "…", "skipped": [error…]}` or
//!   `{"ok": false, "error": {"line", "col", "message"}}`. `skipped` lists the rules left out
//!   because of a problem while the others run.
//! - `{"op": "simulate", …the same…, "inputs": [{"t": ms, "entity", "state"}], "until": ms,
//!   "start_tod": ms, "weekday": 1..7}` runs the program against simulated devices and returns
//!   what the PLC page's Try it tab shows.
//!
//! An entity in `world` is `{"entity_id", "name", "device_class", "area", "state"}`: the home the
//! rules are written for. Its `state` is also the entity's state when the simulation starts.

use std::collections::BTreeMap;
use std::sync::Arc;

use enbygg_rules::sim::{SimInput, SimSetup, shown_entities, simulate};
use enbygg_rules::{EntityValue, Options, SourceCompiler, StCompiler, World, WorldEntity};
use enbygg_rules_dsl::DslCompiler;
use serde_json::{Value as Json, json};

/// Answer one request (also usable from Rust, for tests).
pub fn handle(request: &str) -> Json {
    match handle_inner(request) {
        Ok(v) => v,
        Err(e) => json!({ "ok": false, "error": { "line": 0, "col": 0, "message": e } }),
    }
}

fn str_of<'a>(v: &'a Json, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Json::as_str)
}

fn handle_inner(request: &str) -> Result<Json, String> {
    let req: Json = serde_json::from_str(request).map_err(|e| format!("bad request: {e}"))?;
    let source = str_of(&req, "source").unwrap_or_default();
    let entities: Vec<WorldEntity> = req
        .get("world")
        .and_then(Json::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    Some(WorldEntity {
                        entity_id: str_of(e, "entity_id")?.to_string(),
                        name: str_of(e, "name").map(str::to_string),
                        device_class: str_of(e, "device_class").map(str::to_string),
                        state: str_of(e, "state").unwrap_or("unknown").to_string(),
                        area: str_of(e, "area").map(str::to_string),
                        options: e
                            .get("options")
                            .and_then(Json::as_array)
                            .map(|o| {
                                o.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let world = World { entities };
    let compiler: &dyn SourceCompiler = match str_of(&req, "lang") {
        Some("st") => &StCompiler,
        _ => &DslCompiler,
    };
    let opts = Options::default();
    let (unit, st, skipped) = match compiler.compile(source, &world, &opts) {
        Ok(c) => {
            let skipped: Vec<Json> = c
                .skipped
                .iter()
                .map(|e| json!({ "line": e.line, "col": e.col, "message": e.message }))
                .collect();
            (c.unit, c.structured_text, skipped)
        }
        Err(e) => {
            return Ok(json!({
                "ok": false,
                "error": { "line": e.line, "col": e.col, "message": e.message },
            }));
        }
    };
    match str_of(&req, "op") {
        Some("check") | None => Ok(json!({
            "ok": true,
            "programs": unit.instances.len(),
            "st": st,
            "skipped": skipped,
        })),
        Some("simulate") => {
            let by_id: BTreeMap<&str, &WorldEntity> = world
                .entities
                .iter()
                .map(|e| (e.entity_id.as_str(), e))
                .collect();
            let (ins, outs) = shown_entities(&unit, |id| by_id.contains_key(id));
            let mut initial = BTreeMap::new();
            for id in ins.iter().chain(&outs) {
                if let Some(e) = by_id.get(id.as_str()) {
                    initial.insert(
                        id.clone(),
                        EntityValue {
                            state: e.state.clone(),
                            attributes: Arc::default(),
                        },
                    );
                }
            }
            let inputs = req
                .get("inputs")
                .and_then(Json::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|i| {
                            Some(SimInput {
                                t: i.get("t")?.as_i64()?.saturating_mul(1000),
                                entity: str_of(i, "entity")?.to_string(),
                                state: str_of(i, "state")?.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let start_ms = req
                .get("start_tod")
                .and_then(Json::as_i64)
                .unwrap_or(18 * 3_600_000);
            let setup = SimSetup {
                start_tod: start_ms * 1000,
                weekday: req.get("weekday").and_then(Json::as_u64).unwrap_or(1) as u8,
                initial,
                inputs,
                until: req
                    .get("until")
                    .and_then(Json::as_i64)
                    .unwrap_or(60_000)
                    .saturating_mul(1000),
            };
            let names: serde_json::Map<String, Json> = ins
                .iter()
                .chain(&outs)
                .map(|id| {
                    let n = by_id
                        .get(id.as_str())
                        .and_then(|e| e.name.clone())
                        .unwrap_or_else(|| id.clone());
                    (id.clone(), json!(n))
                })
                .collect();
            let initial_states: serde_json::Map<String, Json> = setup
                .initial
                .iter()
                .map(|(k, v)| (k.clone(), json!(v.state)))
                .collect();
            let mut out = simulate(unit, &setup).to_json();
            out["ok"] = json!(true);
            out["st"] = json!(st);
            out["skipped"] = json!(skipped);
            out["inputs"] = json!(ins);
            out["outputs"] = json!(outs);
            out["names"] = Json::Object(names);
            out["initial"] = Json::Object(initial_states);
            out["start_tod"] = json!(start_ms);
            Ok(out)
        }
        Some(op) => Err(format!("unknown op `{op}`")),
    }
}

mod abi;
pub use abi::{alloc, free_result, run};

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> Json {
        json!([
            { "entity_id": "binary_sensor.hallway_motion", "name": "Hallway motion", "device_class": "motion", "area": "Hallway", "state": "off" },
            { "entity_id": "light.hallway", "name": "Hallway light", "area": "Hallway", "state": "off" },
        ])
    }

    #[test]
    fn checks_and_simulates_a_rule() {
        let src =
            "rule \"Light\"\nwhile hallway motion is on\n  hallway light on\n  keep 5 min after\n";
        let r = handle(
            &json!({ "op": "check", "lang": "rules", "source": src, "world": world() }).to_string(),
        );
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["programs"], 1);
        let r = handle(
            &json!({
                "op": "simulate", "lang": "rules", "source": src, "world": world(),
                "inputs": [
                    { "t": 1000, "entity": "binary_sensor.hallway_motion", "state": "on" },
                    { "t": 2000, "entity": "binary_sensor.hallway_motion", "state": "off" },
                ],
                "until": 400_000,
            })
            .to_string(),
        );
        assert_eq!(r["ok"], true, "{r}");
        let calls: Vec<(i64, String)> = r["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["t"].as_i64().unwrap() / 1000,
                    c["service"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            calls,
            vec![(1, "light.turn_on".into()), (302, "light.turn_off".into())]
        );
        assert_eq!(r["names"]["light.hallway"], "Hallway light");
    }

    #[test]
    fn reports_errors_with_their_position() {
        let src = "rule \"x\"\nwhile hallway motion is on\n  hallway lite on\n";
        let r = handle(
            &json!({ "op": "check", "lang": "rules", "source": src, "world": world() }).to_string(),
        );
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"]["line"], 3, "{r}");
    }

    #[test]
    #[allow(unsafe_code)]
    fn the_memory_protocol_round_trips() {
        let req = json!({ "op": "check", "lang": "st", "source": "PROGRAM P VAR x : BOOL; END_VAR x := TRUE; END_PROGRAM" }).to_string();
        let p = alloc(req.len());
        // SAFETY: as the page does it.
        unsafe {
            std::ptr::copy_nonoverlapping(req.as_ptr(), p, req.len());
            let out = run(p, req.len());
            let len = u32::from_le_bytes([*out, *out.add(1), *out.add(2), *out.add(3)]) as usize;
            let text = std::str::from_utf8(std::slice::from_raw_parts(out.add(4), len)).unwrap();
            assert!(text.contains("\"ok\":true"), "{text}");
            free_result(out);
        }
    }
}
