# End-to-end checks

Run against a fresh enbygg (a new config directory, so the owner password is known):

```sh
ENBYGG_ADMIN_PASSWORD=devpass target/release/enbygg --config /tmp/enbygg-e2e --port 18123 &
node tests/e2e/api.mjs http://127.0.0.1:18123          # auth, REST and WebSocket (Node 22+, no dependencies)
```

`ui.mjs` drives the official HA frontend in headless Chrome: it logs in through the real login page,
opens the Lights panel and toggles a light, saving screenshots. It needs Chrome
(`CHROME=/path/to/chrome`) and `puppeteer-core`, installed next to the script:
`(cd tests/e2e && npm i --no-save puppeteer-core)`.

```sh
node tests/e2e/ui.mjs http://127.0.0.1:18123 /tmp/shots
```

Run the API check before the UI check: it toggles `switch.coffee_maker`, which `ui.mjs` does not touch.
