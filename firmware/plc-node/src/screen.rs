//! What a board with a screen shows: kept up to date by the main loop, drawn by the board.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Screen {
    pub name: String,
    /// `running`, `stopped`, `faulted` or `no_program`, as the node reports it.
    pub state: String,
    pub program: Option<String>,
    pub error: Option<String>,
    /// How many pins are forced.
    pub forced: usize,
    /// The node's address on Wi-Fi, when it is connected.
    pub ip: Option<String>,
    /// Whether the node is connected to enbygg's broker.
    pub broker: bool,
    pub secured: bool,
}

impl Screen {
    /// Takes in a status message the node sends.
    pub fn status(&mut self, payload: &[u8]) {
        let Ok(s) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return;
        };
        if let Some(state) = s["state"].as_str() {
            self.state = state.to_string();
        }
        self.program = s["program"]["name"].as_str().map(str::to_string);
        self.error = s["error"].as_str().map(str::to_string);
        self.forced = s["forced"].as_array().map_or(0, Vec::len);
        self.secured = s["secured"].as_bool().unwrap_or(false);
    }
}

/// Options for the board, read from the settings before the pins are set up.
#[derive(Clone, Copy, Debug, Default)]
pub struct BoardOptions {
    /// Turns every digital input around (TRUE when the terminal is off).
    pub invert_inputs: bool,
    /// Turns the screen upside down.
    #[cfg_attr(not(feature = "stamplc"), allow(dead_code))]
    pub flip_display: bool,
}
