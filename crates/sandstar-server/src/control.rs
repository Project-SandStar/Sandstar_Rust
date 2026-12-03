//! Configuration-driven control engine.
//!
//! Replaces the Sedona VM for simple HVAC control logic. Reads control
//! loop definitions from `control.toml` and executes PID + sequencing
//! against the engine's channel store. Also supports standalone components
//! (arithmetic, logic, timing, HVAC, scheduling) via `[[component]]` sections.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use sandstar_engine::components::{
    Add2, And2, DailyScheduleBool, DailyScheduleFloat, DelayOff, DelayOn, Div2, FloatOffset,
    Hysteresis, Mul2, Neg, Not, OneShot, Or2, Ramp, Round, SRLatch, ScheduleEntry, Sub2,
    Thermostat,
};
use sandstar_engine::pid::PidController;
use sandstar_engine::sequencer::LeadSequencer;
use sandstar_engine::{Engine, EngineStatus};
use sandstar_hal::{HalDiagnostics, HalRead, HalWrite};
use serde::Deserialize;
use tracing::{debug, info, warn};

// ── TOML deserialization structs ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct ControlToml {
    #[serde(rename = "loop", default)]
    loops: Vec<LoopConfig>,
    #[serde(default)]
    component: Vec<ComponentConfig>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct LoopConfig {
    name: String,
    feedback_channel: u32,
    setpoint_channel: u32,
    output_channels: Vec<u32>,
    #[serde(default = "default_write_level")]
    write_level: u8,
    pid: PidConfig,
    sequencer: Option<SeqConfig>,
    enable_query: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct PidConfig {
    #[serde(default = "default_kp")]
    kp: f64,
    #[serde(default)]
    ki: f64,
    #[serde(default)]
    kd: f64,
    #[serde(default)]
    min: f64,
    #[serde(default = "default_max")]
    max: f64,
    #[serde(default = "default_bias")]
    bias: f64,
    #[serde(default)]
    max_delta: f64,
    #[serde(default = "default_true")]
    direct: bool,
    #[serde(default = "default_interval")]
    exec_interval_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct SeqConfig {
    #[serde(default = "default_hysteresis")]
    hysteresis: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct ComponentConfig {
    name: String,
    #[serde(rename = "type")]
    component_type: String,
    #[serde(default)]
    input_channels: Vec<u32>,
    output_channel: u32,
    #[serde(default = "default_write_level")]
    write_level: u8,
    // Type-specific fields.
    value: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
    period_ms: Option<u64>,
    delay_ms: Option<u64>,
    duration_ms: Option<u64>,
    setpoint: Option<f64>,
    deadband: Option<f64>,
    heating: Option<bool>,
    rising_threshold: Option<f64>,
    falling_threshold: Option<f64>,
    high_value: Option<f64>,
    low_value: Option<f64>,
    default_value: Option<f64>,
    entries: Option<Vec<ScheduleEntryConfig>>,
    bool_entries: Option<Vec<BoolScheduleEntryConfig>>,
    offset: Option<f64>,
    decimals: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct ScheduleEntryConfig {
    hour: u8,
    minute: u8,
    value: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct BoolScheduleEntryConfig {
    hour: u8,
    minute: u8,
    value: bool,
}

fn default_write_level() -> u8 {
    8
}
fn default_kp() -> f64 {
    1.0
}
fn default_max() -> f64 {
    100.0
}
fn default_bias() -> f64 {
    50.0
}
fn default_true() -> bool {
    true
}
fn default_interval() -> u64 {
    1000
}
fn default_hysteresis() -> f64 {
    0.5
}

// ── Public types ─────────────────────────────────────────────

/// A configured control loop (PID + optional sequencer).
#[derive(Debug)]
pub struct ControlLoop {
    /// Human-readable name.
    pub name: String,
    /// Channel ID for the process variable (sensor input).
    pub feedback_channel: u32,
    /// Channel ID for the setpoint (may be a virtual channel).
    pub setpoint_channel: u32,
    /// Output channel IDs (if sequencer is used, one per stage; otherwise single output).
    pub output_channels: Vec<u32>,
    /// Priority level for writing outputs (default 8, matching Sedona).
    pub write_level: u8,
    /// PID controller instance.
    pub pid: PidController,
    /// Optional lead sequencer (if multiple output stages).
    pub sequencer: Option<LeadSequencer>,
    /// Haystack filter query that must match for this loop to be enabled.
    /// If set, the loop is only active when matching channels exist.
    pub enable_query: Option<String>,
    /// Whether this loop is currently enabled.
    enabled: bool,
    /// The definition this loop was built from; `None` for a loop that did
    /// not come from a control file. A reload keeps the state of a loop
    /// whose definition did not change.
    def: Option<LoopConfig>,
}

/// All supported component types.
#[derive(Debug)]
pub enum ComponentKind {
    Add2(Add2),
    Sub2(Sub2),
    Mul2(Mul2),
    Div2(Div2),
    Neg(Neg),
    Round(Round),
    FloatOffset(FloatOffset),
    ConstFloat(f64),
    Ramp(Ramp),
    Thermostat(Thermostat),
    Hysteresis(Hysteresis),
    DailyScheduleFloat(DailyScheduleFloat),
    DailyScheduleBool(DailyScheduleBool),
    DelayOn(DelayOn),
    DelayOff(DelayOff),
    OneShot(OneShot),
    And2(And2),
    Or2(Or2),
    Not(Not),
    SRLatch(SRLatch),
}

/// A standalone component instance wired to engine channels.
#[derive(Debug)]
pub struct ComponentInstance {
    pub name: String,
    pub input_channels: Vec<u32>,
    pub output_channel: u32,
    pub write_level: u8,
    pub kind: ComponentKind,
    pub enabled: bool,
    /// The definition this component was built from; see `ControlLoop::def`.
    def: Option<ComponentConfig>,
}

/// The control runner -- holds all configured control loops and components.
#[derive(Debug)]
pub struct ControlRunner {
    pub loops: Vec<ControlLoop>,
    pub components: Vec<ComponentInstance>,
    /// Indexes of loops / components currently held because an input is
    /// unusable. Used to log the transition once, not every cycle (R-35).
    held_loops: HashSet<usize>,
    held_components: HashSet<usize>,
    /// Text of the file this runner was built from; `None` for a runner
    /// that was not loaded from a file. `reload` compares against it.
    source: Option<String>,
}

/// The name control loops and components write to the priority array under.
/// A reload releases the levels of removed loops by this name, so it must
/// stay the only writer that uses it.
pub const WRITER: &str = "control";

/// What `ControlRunner::reload` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlReload {
    /// The file has the text the runner was built from; nothing was touched.
    Unchanged,
    /// The runner was rebuilt from the file. `kept_loops` of the `loops` and
    /// `kept_components` of the `components` have the definition they had
    /// before and kept their state; the others start fresh.
    Replaced {
        loops: usize,
        components: usize,
        kept_loops: usize,
        kept_components: usize,
    },
}

impl ControlRunner {
    /// Create an empty runner (no control loops or components).
    pub fn new() -> Self {
        Self {
            loops: Vec::new(),
            components: Vec::new(),
            held_loops: HashSet::new(),
            held_components: HashSet::new(),
            source: None,
        }
    }

    /// Load `path` again. A file with the same text as the one this runner
    /// was built from leaves the runner alone, so PID integrals, sequencer
    /// and timer state and the enabled flags survive. A changed file rebuilds
    /// the runner, and every loop and component whose definition is the same
    /// as before keeps its state (see `adopt_state`). On an error the runner
    /// stays as it was.
    pub fn reload(&mut self, path: &Path) -> Result<ControlReload, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        if self.source.as_deref() == Some(content.as_str()) {
            return Ok(ControlReload::Unchanged);
        }
        let mut runner = Self::from_text(content, path)?;
        // `adopt_state` empties `self`: nothing between it and the
        // assignment below may fail, or the old runner would be lost.
        let (kept_loops, kept_components) = runner.adopt_state(self);
        let done = ControlReload::Replaced {
            loops: runner.loop_count(),
            components: runner.component_count(),
            kept_loops,
            kept_components,
        };
        *self = runner;
        Ok(done)
    }

    /// Load control configuration from a TOML file.
    /// Returns `Ok(runner)` or `Err(message)`.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        Self::from_text(content, path)
    }

    /// Build a runner from the text of a control file; `path` is for messages.
    fn from_text(content: String, path: &Path) -> Result<Self, String> {
        let toml_cfg: ControlToml = toml::from_str(&content)
            .map_err(|e| format!("failed to parse {}: {}", path.display(), e))?;

        let mut loops = Vec::with_capacity(toml_cfg.loops.len());

        for lc in toml_cfg.loops {
            let def = lc.clone();
            // Validate write level.
            if lc.write_level == 0 || lc.write_level > 17 {
                return Err(format!(
                    "loop '{}': write_level {} out of range 1..=17",
                    lc.name, lc.write_level
                ));
            }

            // Build PID controller from config.
            let mut pid = PidController::new();
            pid.kp = lc.pid.kp;
            pid.ki = lc.pid.ki;
            pid.kd = lc.pid.kd;
            pid.out_min = lc.pid.min;
            pid.out_max = lc.pid.max;
            pid.bias = lc.pid.bias;
            pid.max_delta = lc.pid.max_delta;
            pid.direct = lc.pid.direct;
            pid.exec_interval_ms = lc.pid.exec_interval_ms;
            // A NaN gain or min > max would make the loop drive its outputs
            // with NaN or panic in clamp (R-9, R-10); reject like write_level.
            if let Some(reason) = pid.config_error() {
                return Err(format!("loop '{}': pid {}", lc.name, reason));
            }
            if let Some(sc) = &lc.sequencer {
                if !sc.hysteresis.is_finite() || sc.hysteresis < 0.0 {
                    return Err(format!(
                        "loop '{}': sequencer hysteresis {} must be finite and >= 0",
                        lc.name, sc.hysteresis
                    ));
                }
            }

            // Build optional sequencer.
            let sequencer = lc.sequencer.map(|sc| {
                let num_stages = lc.output_channels.len();
                let mut seq = LeadSequencer::new(num_stages);
                seq.hysteresis = sc.hysteresis;
                seq
            });

            if lc.output_channels.is_empty() {
                warn!(
                    loop_name = %lc.name,
                    "control loop has no output channels, skipping"
                );
                continue;
            }

            if let Some(query) = &lc.enable_query {
                warn!(
                    loop_name = %lc.name,
                    enable_query = %query,
                    "enable_query is not supported; the loop runs unconditionally"
                );
            }

            loops.push(ControlLoop {
                name: lc.name,
                feedback_channel: lc.feedback_channel,
                setpoint_channel: lc.setpoint_channel,
                output_channels: lc.output_channels,
                write_level: lc.write_level,
                pid,
                sequencer,
                enable_query: lc.enable_query,
                enabled: true,
                def: Some(def),
            });
        }

        // Build components.
        let mut components = Vec::with_capacity(toml_cfg.component.len());

        for cc in toml_cfg.component {
            if cc.write_level == 0 || cc.write_level > 17 {
                return Err(format!(
                    "component '{}': write_level {} out of range 1..=17",
                    cc.name, cc.write_level
                ));
            }

            let kind = build_component_kind(&cc)?;

            components.push(ComponentInstance {
                name: cc.name.clone(),
                input_channels: cc.input_channels.clone(),
                output_channel: cc.output_channel,
                write_level: cc.write_level,
                kind,
                enabled: true,
                def: Some(cc),
            });
        }

        info!(
            loops = loops.len(),
            components = components.len(),
            path = %path.display(),
            "control configuration loaded"
        );

        Ok(Self {
            loops,
            components,
            source: Some(content),
            ..Self::new()
        })
    }

    /// Execute one control cycle against the engine.
    /// Called after `poll_update()` in the main loop.
    pub fn execute<H: HalRead + HalWrite + HalDiagnostics>(
        &mut self,
        engine: &mut Engine<H>,
        now: Instant,
    ) {
        // Execute control loops.
        for (idx, ctrl_loop) in self.loops.iter_mut().enumerate() {
            if !ctrl_loop.enabled {
                continue;
            }

            // 1-2. Read feedback (process variable) and setpoint. Either one
            // not Ok holds the loop: a Down/Disabled channel reads
            // cur = 0.0, which must not become the target or the measurement
            // (R-35). The output keeps its last written value.
            let inputs =
                read_loop_input(engine, ctrl_loop.feedback_channel, "feedback").and_then(|pv| {
                    read_loop_input(engine, ctrl_loop.setpoint_channel, "setpoint")
                        .map(|sp| (sp, pv))
                });
            let (sp, pv) = match inputs {
                Ok(values) => {
                    if self.held_loops.remove(&idx) {
                        info!(loop_name = %ctrl_loop.name, "control loop inputs usable again, resuming");
                        // The held time is not a control interval.
                        ctrl_loop.pid.restart_timing(now);
                    }
                    values
                }
                Err(reason) => {
                    if self.held_loops.insert(idx) {
                        warn!(
                            loop_name = %ctrl_loop.name,
                            reason = %reason,
                            "control loop input unusable; holding outputs at their last value"
                        );
                    } else {
                        debug!(loop_name = %ctrl_loop.name, reason = %reason, "control loop still held");
                    }
                    continue;
                }
            };

            // 3. Execute PID.
            let pid_out = ctrl_loop.pid.execute(sp, pv, now);

            // 4. If sequencer, stage the outputs.
            if let Some(ref mut seq) = ctrl_loop.sequencer {
                let stages = seq.execute(pid_out);
                for (i, &channel) in ctrl_loop.output_channels.iter().enumerate() {
                    let value = if i < stages.len() && stages[i] {
                        1.0
                    } else {
                        0.0
                    };
                    if let Err(e) = engine.channel_write_level(
                        channel,
                        ctrl_loop.write_level,
                        Some(value),
                        WRITER,
                        0.0,
                    ) {
                        debug!(
                            loop_name = %ctrl_loop.name,
                            channel = channel,
                            error = %e,
                            "failed to write output channel"
                        );
                    }
                }
            } else if let Some(&channel) = ctrl_loop.output_channels.first() {
                // Single output: write PID output directly.
                if let Err(e) = engine.channel_write_level(
                    channel,
                    ctrl_loop.write_level,
                    Some(pid_out),
                    WRITER,
                    0.0,
                ) {
                    debug!(
                        loop_name = %ctrl_loop.name,
                        channel = channel,
                        error = %e,
                        "failed to write output channel"
                    );
                }
            }

            debug!(
                loop_name = %ctrl_loop.name,
                sp = sp,
                pv = pv,
                pid_out = pid_out,
                "control cycle"
            );
        }

        // Execute standalone components.
        for (idx, comp) in self.components.iter_mut().enumerate() {
            if !comp.enabled {
                continue;
            }

            // Read input channels. Any unusable input holds the output at
            // its last written value for this cycle (R-35).
            let inputs = match read_input_channels(engine, &comp.input_channels) {
                Ok(inputs) => {
                    if self.held_components.remove(&idx) {
                        info!(component = %comp.name, "component inputs usable again, resuming");
                    }
                    inputs
                }
                Err(reason) => {
                    if self.held_components.insert(idx) {
                        warn!(
                            component = %comp.name,
                            reason = %reason,
                            "component input unusable; holding output at its last value"
                        );
                    } else {
                        debug!(component = %comp.name, reason = %reason, "component still held");
                    }
                    continue;
                }
            };

            let output = execute_component(&mut comp.kind, &inputs, now);

            if let Some(value) = output {
                if let Err(e) = engine.channel_write_level(
                    comp.output_channel,
                    comp.write_level,
                    Some(value),
                    WRITER,
                    0.0,
                ) {
                    debug!(
                        component = %comp.name,
                        channel = comp.output_channel,
                        error = %e,
                        "failed to write component output"
                    );
                }
            }
        }
    }

    /// Take over the state of `old` for every loop and component that is
    /// defined exactly as before, and return how many loops and components
    /// that was. `old` is left without the items that were taken.
    ///
    /// An item is taken only if its name occurs once in the old runner and
    /// once in this one and every field of its definition is equal. Anything
    /// else (a changed gain, channel or level, a duplicate name, an item not
    /// loaded from a file) starts fresh: state built up under one definition
    /// must not drive an output under another.
    fn adopt_state(&mut self, old: &mut ControlRunner) -> (usize, usize) {
        let loops = adopt(
            &mut self.loops,
            std::mem::take(&mut old.loops),
            |l| l.name.as_str(),
            |a, b| a.def.is_some() && a.def == b.def,
            "loop",
        );
        let components = adopt(
            &mut self.components,
            std::mem::take(&mut old.components),
            |c| c.name.as_str(),
            |a, b| a.def.is_some() && a.def == b.def,
            "component",
        );
        // The held sets are by index; follow the items to their new place.
        self.held_loops = old
            .held_loops
            .iter()
            .filter_map(|i| loops.get(i).copied())
            .collect();
        self.held_components = old
            .held_components
            .iter()
            .filter_map(|i| components.get(i).copied())
            .collect();
        (loops.len(), components.len())
    }

    /// Every (channel, write level) this runner writes to: each output of
    /// each loop and the output of each component, enabled or not.
    pub fn output_slots(&self) -> BTreeSet<(u32, u8)> {
        let loops = self.loops.iter().flat_map(|l| {
            l.output_channels
                .iter()
                .map(move |&channel| (channel, l.write_level))
        });
        let components = self
            .components
            .iter()
            .map(|c| (c.output_channel, c.write_level));
        loops.chain(components).collect()
    }

    /// Number of configured loops.
    pub fn loop_count(&self) -> usize {
        self.loops.len()
    }

    /// Number of configured components.
    pub fn component_count(&self) -> usize {
        self.components.len()
    }

    /// Check if any loops or components are configured.
    pub fn is_empty(&self) -> bool {
        self.loops.is_empty() && self.components.is_empty()
    }

    /// Enable or disable a control loop by name.
    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        for ctrl_loop in &mut self.loops {
            if ctrl_loop.name == name {
                ctrl_loop.enabled = enabled;
                return true;
            }
        }
        for comp in &mut self.components {
            if comp.name == name {
                comp.enabled = enabled;
                return true;
            }
        }
        false
    }
}

impl Default for ControlRunner {
    fn default() -> Self {
        Self::new()
    }
}

// ── Helper functions ────────────────────────────────────────

/// Replace each item of `new` by the item of `old` with the same name when
/// `same` says the two are defined alike and the name is unique on both
/// sides. Returns old index -> new index for the items that were replaced.
/// An item that had a namesake but was not replaced is logged: its state
/// starts fresh.
fn adopt<T>(
    new: &mut [T],
    old: Vec<T>,
    name: impl Fn(&T) -> &str,
    same: impl Fn(&T, &T) -> bool,
    what: &'static str,
) -> HashMap<usize, usize> {
    // Name -> index, or None when the name occurs more than once.
    fn index_by_name<'a, T>(
        items: &'a [T],
        name: &impl Fn(&T) -> &str,
    ) -> HashMap<&'a str, Option<usize>> {
        let mut map = HashMap::new();
        for (i, item) in items.iter().enumerate() {
            map.entry(name(item))
                .and_modify(|slot| *slot = None)
                .or_insert(Some(i));
        }
        map
    }

    let mut moved = HashMap::new();
    let mut reset = Vec::new();
    {
        let old_index = index_by_name(&old, &name);
        let new_index = index_by_name(new, &name);
        for (j, item) in new.iter().enumerate() {
            let Some(found) = old_index.get(name(item)) else {
                continue; // a new name: nothing to keep or lose
            };
            let unique_here = new_index.get(name(item)) == Some(&Some(j));
            match found {
                Some(i) if unique_here && same(&old[*i], item) => {
                    moved.insert(*i, j);
                }
                _ => reset.push(name(item).to_string()),
            }
        }
    }
    for (i, item) in old.into_iter().enumerate() {
        if let Some(slot) = moved.get(&i).and_then(|j| new.get_mut(*j)) {
            *slot = item;
        }
    }
    for item_name in reset {
        info!(kind = what, name = %item_name, "control definition changed, state starts fresh");
    }
    moved
}

/// Read one control-loop input. Anything but a finite `Ok` value is an
/// error naming the channel: a Down/Disabled channel reads cur = 0.0 and a
/// Fault channel only holds its last good value (R-35).
fn read_loop_input<H: HalRead + HalWrite + HalDiagnostics>(
    engine: &mut Engine<H>,
    channel: u32,
    role: &str,
) -> Result<f64, String> {
    match engine.channel_read(channel) {
        Ok(val) if val.status == EngineStatus::Ok && val.cur.is_finite() => Ok(val.cur),
        Ok(val) if val.status == EngineStatus::Ok => {
            Err(format!("{role} channel {channel} is not finite"))
        }
        Ok(val) => Err(format!(
            "{role} channel {channel} status {}",
            val.status.as_str()
        )),
        Err(e) => Err(format!("{role} channel {channel} read failed: {e}")),
    }
}

/// Read component input values from the engine.
///
/// Fails if any input is not a finite `Ok` value (see [`read_loop_input`]).
/// Every channel is still read, so the number of engine reads per cycle
/// does not change; the first failure is reported.
fn read_input_channels<H: HalRead + HalWrite + HalDiagnostics>(
    engine: &mut Engine<H>,
    channels: &[u32],
) -> Result<Vec<f64>, String> {
    let mut values = Vec::with_capacity(channels.len());
    let mut first_error = None;
    for &ch in channels {
        match read_loop_input(engine, ch, "input") {
            Ok(v) => values.push(v),
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }
    match first_error {
        None => Ok(values),
        Some(e) => Err(e),
    }
}

/// Execute a component and return the output value (as f64).
/// Bool outputs are converted to 1.0 (true) / 0.0 (false).
fn execute_component(kind: &mut ComponentKind, inputs: &[f64], now: Instant) -> Option<f64> {
    match kind {
        ComponentKind::Add2(c) => {
            c.in1 = inputs.first().copied().unwrap_or(0.0);
            c.in2 = inputs.get(1).copied().unwrap_or(0.0);
            Some(c.execute())
        }
        ComponentKind::Sub2(c) => {
            c.in1 = inputs.first().copied().unwrap_or(0.0);
            c.in2 = inputs.get(1).copied().unwrap_or(0.0);
            Some(c.execute())
        }
        ComponentKind::Mul2(c) => {
            c.in1 = inputs.first().copied().unwrap_or(0.0);
            c.in2 = inputs.get(1).copied().unwrap_or(0.0);
            Some(c.execute())
        }
        ComponentKind::Div2(c) => {
            c.in1 = inputs.first().copied().unwrap_or(0.0);
            c.in2 = inputs.get(1).copied().unwrap_or(0.0);
            Some(c.execute())
        }
        ComponentKind::Neg(c) => {
            c.input = inputs.first().copied().unwrap_or(0.0);
            Some(c.execute())
        }
        ComponentKind::Round(c) => {
            c.input = inputs.first().copied().unwrap_or(0.0);
            Some(c.execute())
        }
        ComponentKind::FloatOffset(c) => {
            c.input = inputs.first().copied().unwrap_or(0.0);
            Some(c.execute())
        }
        ComponentKind::ConstFloat(val) => Some(*val),
        ComponentKind::Ramp(c) => Some(c.execute(now)),
        ComponentKind::Thermostat(c) => {
            let temp = inputs.first().copied().unwrap_or(0.0);
            let out = c.execute(temp);
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::Hysteresis(c) => {
            let input = inputs.first().copied().unwrap_or(0.0);
            Some(c.execute(input))
        }
        ComponentKind::DailyScheduleFloat(c) => {
            // Use system time for scheduling (hour, minute from inputs or system clock).
            // If two input channels are provided, use them as (hour, minute).
            // Otherwise use system local time.
            let (hour, minute) = if inputs.len() >= 2 {
                (inputs[0] as u8, inputs[1] as u8)
            } else {
                let now_time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let secs_in_day = now_time % 86400;
                (
                    (secs_in_day / 3600) as u8,
                    ((secs_in_day % 3600) / 60) as u8,
                )
            };
            Some(c.evaluate(hour, minute))
        }
        ComponentKind::DailyScheduleBool(c) => {
            let (hour, minute) = if inputs.len() >= 2 {
                (inputs[0] as u8, inputs[1] as u8)
            } else {
                let now_time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let secs_in_day = now_time % 86400;
                (
                    (secs_in_day / 3600) as u8,
                    ((secs_in_day % 3600) / 60) as u8,
                )
            };
            let out = c.evaluate(hour, minute);
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::DelayOn(c) => {
            c.input = inputs.first().copied().unwrap_or(0.0) != 0.0;
            let out = c.execute(now);
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::DelayOff(c) => {
            c.input = inputs.first().copied().unwrap_or(0.0) != 0.0;
            let out = c.execute(now);
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::OneShot(c) => {
            c.input = inputs.first().copied().unwrap_or(0.0) != 0.0;
            let out = c.execute(now);
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::And2(c) => {
            c.in1 = inputs.first().copied().unwrap_or(0.0) != 0.0;
            c.in2 = inputs.get(1).copied().unwrap_or(0.0) != 0.0;
            let out = c.execute();
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::Or2(c) => {
            c.in1 = inputs.first().copied().unwrap_or(0.0) != 0.0;
            c.in2 = inputs.get(1).copied().unwrap_or(0.0) != 0.0;
            let out = c.execute();
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::Not(c) => {
            c.input = inputs.first().copied().unwrap_or(0.0) != 0.0;
            let out = c.execute();
            Some(if out { 1.0 } else { 0.0 })
        }
        ComponentKind::SRLatch(c) => {
            c.set = inputs.first().copied().unwrap_or(0.0) != 0.0;
            c.reset = inputs.get(1).copied().unwrap_or(0.0) != 0.0;
            let out = c.execute();
            Some(if out { 1.0 } else { 0.0 })
        }
    }
}

/// Build a ComponentKind from the TOML config.
fn build_component_kind(cc: &ComponentConfig) -> Result<ComponentKind, String> {
    match cc.component_type.as_str() {
        "add2" => Ok(ComponentKind::Add2(Add2::new())),
        "sub2" => Ok(ComponentKind::Sub2(Sub2::new())),
        "mul2" => Ok(ComponentKind::Mul2(Mul2::new())),
        "div2" => Ok(ComponentKind::Div2(Div2::new())),
        "neg" => Ok(ComponentKind::Neg(Neg::new())),
        "round" => {
            let mut r = Round::new();
            if let Some(d) = cc.decimals {
                r.decimals = d;
            }
            Ok(ComponentKind::Round(r))
        }
        "float_offset" => {
            let mut fo = FloatOffset::new();
            if let Some(o) = cc.offset {
                fo.offset = o;
            }
            Ok(ComponentKind::FloatOffset(fo))
        }
        "const_float" => {
            let val = cc.value.ok_or_else(|| {
                format!(
                    "component '{}': const_float requires 'value' field",
                    cc.name
                )
            })?;
            Ok(ComponentKind::ConstFloat(val))
        }
        "ramp" => {
            let mut r = Ramp::new();
            if let Some(min) = cc.min {
                r.min = min;
            }
            if let Some(max) = cc.max {
                r.max = max;
            }
            if let Some(p) = cc.period_ms {
                r.period_ms = p;
            }
            Ok(ComponentKind::Ramp(r))
        }
        "thermostat" => {
            let mut t = Thermostat::new();
            if let Some(sp) = cc.setpoint {
                t.setpoint = sp;
            }
            if let Some(db) = cc.deadband {
                t.deadband = db;
            }
            if let Some(h) = cc.heating {
                t.heating = h;
            }
            Ok(ComponentKind::Thermostat(t))
        }
        "hysteresis" => {
            let mut h = Hysteresis::new();
            if let Some(rt) = cc.rising_threshold {
                h.rising_threshold = rt;
            }
            if let Some(ft) = cc.falling_threshold {
                h.falling_threshold = ft;
            }
            if let Some(hv) = cc.high_value {
                h.high_value = hv;
            }
            if let Some(lv) = cc.low_value {
                h.low_value = lv;
            }
            Ok(ComponentKind::Hysteresis(h))
        }
        "daily_schedule_float" => {
            let mut sched = DailyScheduleFloat::new();
            if let Some(dv) = cc.default_value {
                sched.default_value = dv;
            }
            if let Some(ref entries) = cc.entries {
                sched.entries = entries
                    .iter()
                    .map(|e| ScheduleEntry {
                        hour: e.hour,
                        minute: e.minute,
                        value: e.value,
                    })
                    .collect();
            }
            Ok(ComponentKind::DailyScheduleFloat(sched))
        }
        "daily_schedule_bool" => {
            let mut sched = DailyScheduleBool::new();
            if let Some(dv) = cc.default_value {
                sched.default_value = dv != 0.0;
            }
            if let Some(ref entries) = cc.bool_entries {
                sched.entries = entries
                    .iter()
                    .map(|e| sandstar_engine::components::BoolScheduleEntry {
                        hour: e.hour,
                        minute: e.minute,
                        value: e.value,
                    })
                    .collect();
            }
            Ok(ComponentKind::DailyScheduleBool(sched))
        }
        "delay_on" => {
            let mut d = DelayOn::new();
            if let Some(ms) = cc.delay_ms {
                d.delay_ms = ms;
            }
            Ok(ComponentKind::DelayOn(d))
        }
        "delay_off" => {
            let mut d = DelayOff::new();
            if let Some(ms) = cc.delay_ms {
                d.delay_ms = ms;
            }
            Ok(ComponentKind::DelayOff(d))
        }
        "one_shot" => {
            let mut os = OneShot::new();
            if let Some(ms) = cc.duration_ms {
                os.duration_ms = ms;
            }
            Ok(ComponentKind::OneShot(os))
        }
        "and2" => Ok(ComponentKind::And2(And2::new())),
        "or2" => Ok(ComponentKind::Or2(Or2::new())),
        "not" => Ok(ComponentKind::Not(Not::new())),
        "sr_latch" => Ok(ComponentKind::SRLatch(SRLatch::new())),
        other => Err(format!("component '{}': unknown type '{}'", cc.name, other)),
    }
}

// ── Tests ────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use sandstar_engine::channel::{Channel, ChannelDirection, ChannelType};
    use sandstar_engine::value::ValueConv;
    use sandstar_hal::mock::MockHal;
    use std::fs;
    use std::time::Duration;
    use tempfile::TempDir;

    /// Helper to create an engine with specific channels.
    /// Each channel gets a unique address (= channel ID) for MockHal keying.
    fn make_engine(channels: &[(u32, ChannelDirection)]) -> Engine<MockHal> {
        let hal = MockHal::new();
        let mut engine = Engine::new(hal);
        for &(id, dir) in channels {
            let ch = Channel::new(
                id,
                ChannelType::Analog,
                dir,
                0,  // device
                id, // address = channel ID (unique per channel)
                false,
                ValueConv::default(),
                &format!("ch{}", id),
            );
            engine.channels.add(ch).unwrap();
            // Enable the channel.
            engine.channels.get_mut(id).unwrap().enabled = true;
        }
        engine
    }

    /// Pre-seed MockHal with a sticky analog value for a given channel.
    fn seed_hal_value(engine: &Engine<MockHal>, channel_id: u32, value: f64) {
        // Address matches channel ID (set in make_engine).
        engine.hal.set_analog(0, channel_id, Ok(value));
    }

    // ── reload ──

    fn one_loop_toml(kp: f64) -> String {
        format!(
            "[[loop]]\nname = \"zone\"\nfeedback_channel = 4\nsetpoint_channel = 75\n\
             output_channels = [35]\n\n[loop.pid]\nkp = {kp:?}\nki = 1.0\n"
        )
    }

    /// A runner loaded from `one_loop_toml(1.0)` that has run two cycles
    /// with an error of 7, and has its loop switched off.
    fn used_runner(path: &Path) -> ControlRunner {
        fs::write(path, one_loop_toml(1.0)).unwrap();
        let mut runner = ControlRunner::load(path).unwrap();
        let fresh = runner.loops[0].pid.output();
        let mut engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
        ]);
        seed_hal_value(&engine, 4, 70.0);
        seed_hal_value(&engine, 75, 77.0);
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);
        runner.execute(&mut engine, t0 + Duration::from_millis(1000));
        assert_ne!(
            runner.loops[0].pid.output(),
            fresh,
            "the fixture must leave PID state behind"
        );
        assert!(runner.set_enabled("zone", false));
        runner
    }

    /// R-30: a loop input that the poll reads is taken from the poll; the
    /// loop does not read the hardware a second time in the same cycle.
    #[test]
    fn a_polled_loop_input_is_taken_from_the_poll() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(&path, one_loop_toml(1.0)).unwrap();
        let mut runner = ControlRunner::load(&path).unwrap();
        let mut engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
        ]);
        engine.polls.add(4).unwrap();
        seed_hal_value(&engine, 4, 70.0);
        seed_hal_value(&engine, 75, 77.0);
        engine.poll_update();
        let polled = engine.channels.get(4).unwrap().value;

        // The hardware moves on after the poll. A loop that read it again
        // would leave the new raw value in the channel.
        seed_hal_value(&engine, 4, 500.0);
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);
        runner.execute(&mut engine, t0 + Duration::from_millis(1000));
        assert_eq!(engine.channels.get(4).unwrap().value.raw, polled.raw);

        engine.poll_update();
        assert_ne!(engine.channels.get(4).unwrap().value.raw, polled.raw);
    }

    #[test]
    fn reload_of_the_same_text_keeps_the_loop_state() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        let mut runner = used_runner(&path);
        let output = runner.loops[0].pid.output();

        assert_eq!(runner.reload(&path), Ok(ControlReload::Unchanged));
        assert_eq!(runner.loops[0].pid.output(), output);
        assert!(!runner.loops[0].enabled);
    }

    #[test]
    fn reload_of_a_changed_file_replaces_the_runner() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        let mut runner = used_runner(&path);
        let fresh = ControlRunner::load(&path).unwrap().loops[0].pid.output();

        fs::write(&path, one_loop_toml(2.0)).unwrap();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 1,
                components: 0,
                kept_loops: 0,
                kept_components: 0,
            })
        );
        assert_eq!(runner.loops[0].pid.kp, 2.0);
        assert_eq!(runner.loops[0].pid.output(), fresh);
        assert!(runner.loops[0].enabled);
        // The new text is now the reference.
        assert_eq!(runner.reload(&path), Ok(ControlReload::Unchanged));
    }

    // ── reload of a changed file: state of unchanged items (S-67) ──

    const ZONE: &str = "[[loop]]\nname = \"zone\"\nfeedback_channel = 4\nsetpoint_channel = 75\n\
                        output_channels = [35]\n[loop.pid]\nkp = 1.0\nki = 1.0\n";

    fn hall(kp: f64) -> String {
        format!(
            "[[loop]]\nname = \"hall\"\nfeedback_channel = 5\nsetpoint_channel = 76\n\
             output_channels = [36]\n[loop.pid]\nkp = {kp:?}\nki = 1.0\n"
        )
    }

    fn delay(name: &str, delay_ms: u64) -> String {
        format!(
            "[[component]]\nname = \"{name}\"\ntype = \"delay_on\"\ninput_channels = [80]\n\
             output_channel = 90\ndelay_ms = {delay_ms}\n"
        )
    }

    fn engine_for_two_loops() -> Engine<MockHal> {
        let engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
            (5, ChannelDirection::In),
            (76, ChannelDirection::In),
            (36, ChannelDirection::Out),
        ]);
        for (channel, value) in [(4, 70.0), (75, 77.0), (5, 60.0), (76, 66.0)] {
            seed_hal_value(&engine, channel, value);
        }
        engine
    }

    /// Load `text`, run two cycles so both PIDs have state, and return the
    /// runner with the outputs of loop 0 and loop 1.
    fn run_two_loops(path: &Path, text: &str) -> (ControlRunner, f64, f64) {
        fs::write(path, text).unwrap();
        let mut runner = ControlRunner::load(path).unwrap();
        let fresh = runner.loops[0].pid.output();
        let mut engine = engine_for_two_loops();
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);
        runner.execute(&mut engine, t0 + Duration::from_millis(1000));
        let (a, b) = (runner.loops[0].pid.output(), runner.loops[1].pid.output());
        assert_ne!(a, fresh, "the fixture must leave PID state behind");
        assert_ne!(b, fresh, "the fixture must leave PID state behind");
        (runner, a, b)
    }

    #[test]
    fn a_changed_loop_starts_fresh_and_the_unchanged_one_keeps_its_state() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        let (mut runner, zone_out, _) = run_two_loops(&path, &format!("{ZONE}{}", hall(1.0)));
        let fresh = ControlRunner::load(&path).unwrap().loops[1].pid.output();
        assert!(runner.set_enabled("zone", false));
        assert!(runner.set_enabled("hall", false));

        fs::write(&path, format!("{ZONE}{}", hall(2.0))).unwrap();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 2,
                components: 0,
                kept_loops: 1,
                kept_components: 0,
            })
        );
        // zone: same definition, same state, still switched off.
        assert_eq!(runner.loops[0].name, "zone");
        assert_eq!(runner.loops[0].pid.output(), zone_out);
        assert!(!runner.loops[0].enabled);
        // hall: new gain, new controller, enabled like any new loop.
        assert_eq!(runner.loops[1].pid.kp, 2.0);
        assert_eq!(runner.loops[1].pid.output(), fresh);
        assert!(runner.loops[1].enabled);
    }

    #[test]
    fn a_comment_or_a_new_order_keeps_every_state() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        let (mut runner, zone_out, hall_out) =
            run_two_loops(&path, &format!("{ZONE}{}", hall(1.0)));

        // Other order, a comment, and one more component.
        fs::write(
            &path,
            format!("# tuned 2026\n{}{ZONE}{}", hall(1.0), delay("d1", 500)),
        )
        .unwrap();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 2,
                components: 1,
                kept_loops: 2,
                kept_components: 0,
            })
        );
        assert_eq!(runner.loops[0].name, "hall");
        assert_eq!(runner.loops[0].pid.output(), hall_out);
        assert_eq!(runner.loops[1].name, "zone");
        assert_eq!(runner.loops[1].pid.output(), zone_out);
    }

    #[test]
    fn a_removed_loop_is_gone_and_the_rest_keeps_its_state() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        let (mut runner, _, hall_out) = run_two_loops(&path, &format!("{ZONE}{}", hall(1.0)));

        fs::write(&path, hall(1.0)).unwrap();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 1,
                components: 0,
                kept_loops: 1,
                kept_components: 0,
            })
        );
        assert_eq!(runner.loops[0].name, "hall");
        assert_eq!(runner.loops[0].pid.output(), hall_out);
    }

    #[test]
    fn a_name_used_twice_is_never_matched() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        // Two loops called "zone" before; one "zone" after, defined like both.
        let (mut runner, _, _) = run_two_loops(&path, &format!("{ZONE}{ZONE}"));
        let fresh = ControlRunner::load(&path).unwrap().loops[0].pid.output();
        fs::write(&path, ZONE).unwrap();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 1,
                components: 0,
                kept_loops: 0,
                kept_components: 0,
            })
        );
        assert_eq!(runner.loops[0].pid.output(), fresh);

        // One "zone" before; two after.
        let (mut runner, _, _) = run_two_loops(&path, &format!("{ZONE}{}", hall(1.0)));
        fs::write(&path, format!("{ZONE}{ZONE}")).unwrap();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 2,
                components: 0,
                kept_loops: 0,
                kept_components: 0,
            })
        );
        assert_eq!(runner.loops[0].pid.output(), fresh);
        assert_eq!(runner.loops[1].pid.output(), fresh);
    }

    /// Components carry timer state, the enabled flag and their place in the
    /// held set; a changed one starts fresh.
    #[test]
    fn component_state_and_the_held_marks_follow_the_items() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            format!("{}{}", delay("keep", 500), delay("change", 500)),
        )
        .unwrap();
        let mut runner = ControlRunner::load(&path).unwrap();
        // Channel 80 does not exist: both components are held.
        let mut engine = make_engine(&[(90, ChannelDirection::Out)]);
        runner.execute(&mut engine, Instant::now());
        assert_eq!(runner.held_components.len(), 2);
        assert!(runner.set_enabled("keep", false));
        // Give "keep" state that a fresh DelayOn does not have.
        let fresh = format!("{:?}", runner.components[0].kind);
        let t0 = Instant::now();
        execute_component(&mut runner.components[0].kind, &[1.0], t0);
        let used = format!("{:?}", runner.components[0].kind);
        assert_ne!(used, fresh, "the fixture must leave timer state behind");

        // "change" gets another delay and moves to the front.
        fs::write(
            &path,
            format!("{}{}", delay("change", 900), delay("keep", 500)),
        )
        .unwrap();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 0,
                components: 2,
                kept_loops: 0,
                kept_components: 1,
            })
        );
        assert_eq!(runner.components[1].name, "keep");
        assert_eq!(format!("{:?}", runner.components[1].kind), used);
        assert!(!runner.components[1].enabled);
        assert_eq!(runner.components[0].name, "change");
        assert!(runner.components[0].enabled);
        // "keep" was held at index 0 and is held at index 1; the rebuilt
        // "change" is not marked, so its next hold is logged again.
        assert_eq!(runner.held_components, HashSet::from([1]));
    }

    /// Any field of the definition counts, not only the PID gains; a loop
    /// with a sequencer keeps its stage state when nothing changed.
    #[test]
    fn a_changed_level_or_channel_resets_and_a_sequencer_loop_is_kept() {
        let staged = |level: u8, out: &str| {
            format!(
                "[[loop]]\nname = \"zone\"\nfeedback_channel = 4\nsetpoint_channel = 75\n\
                 output_channels = {out}\nwrite_level = {level}\n[loop.pid]\nkp = 1.0\nki = 1.0\n\
                 [loop.sequencer]\nhysteresis = 0.5\n"
            )
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        let kept = |runner: &mut ControlRunner| match runner.reload(&path).unwrap() {
            ControlReload::Replaced { kept_loops, .. } => kept_loops,
            other => panic!("expected Replaced, got {other:?}"),
        };

        let (mut runner, _, _) =
            run_two_loops(&path, &format!("{}{}", staged(8, "[35, 37]"), hall(1.0)));
        let used = format!("{:?}", runner.loops[0]);

        // A comment only: the sequencer loop is the same object as before.
        fs::write(
            &path,
            format!("# note\n{}{}", staged(8, "[35, 37]"), hall(1.0)),
        )
        .unwrap();
        assert_eq!(kept(&mut runner), 2);
        assert_eq!(format!("{:?}", runner.loops[0]), used);

        // Another write level, then another output list: "zone" starts fresh.
        for text in [staged(9, "[35, 37]"), staged(9, "[35]")] {
            fs::write(&path, format!("{text}{}", hall(1.0))).unwrap();
            assert_eq!(kept(&mut runner), 1, "only hall is kept");
            let fresh = ControlRunner::load(&path).unwrap();
            assert_eq!(
                format!("{:?}", runner.loops[0]),
                format!("{:?}", fresh.loops[0])
            );
        }
    }

    /// A loop that was not loaded from a file has no definition to compare
    /// and is never carried over.
    #[test]
    fn a_hand_built_loop_is_not_matched() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(&path, ZONE).unwrap();
        let mut runner = ControlRunner::new();
        let mut hand_built = ControlRunner::load(&path).unwrap().loops.remove(0);
        hand_built.def = None;
        runner.loops.push(hand_built);
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 1,
                components: 0,
                kept_loops: 0,
                kept_components: 0,
            })
        );
    }

    #[test]
    fn reload_of_a_bad_or_unreadable_file_keeps_the_runner() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        let mut runner = used_runner(&path);
        let output = runner.loops[0].pid.output();

        for bad in ["[[loop]]\nname = ", "[[loop]]\nname = \"zone\"\nfeedback_channel = 4\nsetpoint_channel = 75\noutput_channels = [35]\nwrite_level = 99\n[loop.pid]\n"] {
            fs::write(&path, bad).unwrap();
            let err = runner.reload(&path).unwrap_err();
            assert!(err.contains("control.toml") || err.contains("write_level"), "{err}");
            assert_eq!(runner.loop_count(), 1);
            assert_eq!(runner.loops[0].pid.kp, 1.0);
            assert_eq!(runner.loops[0].pid.output(), output);
            assert!(!runner.loops[0].enabled);
        }
        fs::remove_file(&path).unwrap();
        assert!(runner.reload(&path).unwrap_err().contains("failed to read"));
        assert_eq!(runner.loop_count(), 1);

        // The good text again: still the text the runner was built from.
        fs::write(&path, one_loop_toml(1.0)).unwrap();
        assert_eq!(runner.reload(&path), Ok(ControlReload::Unchanged));
        assert_eq!(runner.loops[0].pid.output(), output);
    }

    #[test]
    fn reload_loads_the_file_into_a_runner_that_had_none() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(&path, one_loop_toml(1.0)).unwrap();
        let mut runner = ControlRunner::new();
        assert_eq!(
            runner.reload(&path),
            Ok(ControlReload::Replaced {
                loops: 1,
                components: 0,
                kept_loops: 0,
                kept_components: 0,
            })
        );
        assert_eq!(runner.loop_count(), 1);
    }

    #[test]
    fn test_load_empty_config() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(&path, "# Empty control config\n").unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.loop_count(), 0);
        assert_eq!(runner.component_count(), 0);
        assert!(runner.is_empty());
    }

    #[test]
    fn test_load_single_loop() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[loop]]
name = "zone_cooling"
feedback_channel = 4
setpoint_channel = 75
output_channels = [35, 50, 53, 47]
write_level = 8

[loop.pid]
kp = 20.0
ki = 5.0
kd = 0.0
min = 0.0
max = 100.0
direct = true
exec_interval_ms = 1000

[loop.sequencer]
hysteresis = 0.5
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.loop_count(), 1);

        let ctrl = &runner.loops[0];
        assert_eq!(ctrl.name, "zone_cooling");
        assert_eq!(ctrl.feedback_channel, 4);
        assert_eq!(ctrl.setpoint_channel, 75);
        assert_eq!(ctrl.output_channels, vec![35, 50, 53, 47]);
        assert_eq!(ctrl.write_level, 8);
        assert!((ctrl.pid.kp - 20.0).abs() < f64::EPSILON);
        assert!((ctrl.pid.ki - 5.0).abs() < f64::EPSILON);
        assert!(ctrl.sequencer.is_some());
        assert_eq!(ctrl.sequencer.as_ref().unwrap().num_stages, 4);
    }

    #[test]
    fn test_load_missing_file() {
        let result = ControlRunner::load(Path::new("/nonexistent/control.toml"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("failed to read"));
    }

    #[test]
    fn test_load_invalid_toml() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(&path, "this is not valid toml {{{\n").unwrap();

        let result = ControlRunner::load(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("failed to parse"));
    }

    #[test]
    fn test_load_invalid_write_level() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[loop]]
name = "bad_level"
feedback_channel = 1
setpoint_channel = 2
output_channels = [3]
write_level = 0

[loop.pid]
kp = 1.0
"#,
        )
        .unwrap();

        let result = ControlRunner::load(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("write_level"));
    }

    #[test]
    fn test_load_rejects_unusable_pid_and_sequencer_values() {
        // min > max panicked in clamp, NaN gains drove outputs with NaN
        // (R-9, R-10). TOML accepts nan and inf literals.
        let cases = [
            (
                "min = 100.0
max = 0.0",
                "min is above max",
            ),
            ("kp = nan", "kp is not finite"),
            ("ki = inf", "ki is not finite"),
            ("bias = -inf", "bias is not finite"),
        ];
        for (pid, want) in cases {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("control.toml");
            let toml = format!(
                "[[loop]]
name = \"bad\"
feedback_channel = 1
setpoint_channel = 2
output_channels = [3]

[loop.pid]
{pid}
"
            );
            fs::write(&path, toml).unwrap();
            let err = ControlRunner::load(&path).err().expect(want);
            assert!(err.contains(want), "{pid}: {err}");
        }

        for hysteresis in ["nan", "-0.5"] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("control.toml");
            let toml = format!(
                "[[loop]]
name = \"bad\"
feedback_channel = 1
setpoint_channel = 2
output_channels = [3, 4]

[loop.pid]
kp = 1.0

[loop.sequencer]
hysteresis = {hysteresis}
"
            );
            fs::write(&path, toml).unwrap();
            let err = ControlRunner::load(&path).err().expect(hysteresis);
            assert!(err.contains("hysteresis"), "{hysteresis}: {err}");
        }
    }

    #[test]
    fn test_load_no_output_channels_skipped() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[loop]]
name = "no_outputs"
feedback_channel = 1
setpoint_channel = 2
output_channels = []

[loop.pid]
kp = 1.0
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(
            runner.loop_count(),
            0,
            "loop with no outputs should be skipped"
        );
    }

    #[test]
    fn test_load_default_pid_values() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[loop]]
name = "defaults"
feedback_channel = 1
setpoint_channel = 2
output_channels = [3]

[loop.pid]
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.loop_count(), 1);

        let ctrl = &runner.loops[0];
        assert!((ctrl.pid.kp - 1.0).abs() < f64::EPSILON);
        assert!((ctrl.pid.ki - 0.0).abs() < f64::EPSILON);
        assert!((ctrl.pid.kd - 0.0).abs() < f64::EPSILON);
        assert!((ctrl.pid.out_min - 0.0).abs() < f64::EPSILON);
        assert!((ctrl.pid.out_max - 100.0).abs() < f64::EPSILON);
        assert!((ctrl.pid.bias - 50.0).abs() < f64::EPSILON);
        assert!(ctrl.pid.direct);
        assert_eq!(ctrl.pid.exec_interval_ms, 1000);
        assert_eq!(ctrl.write_level, 8);
        assert!(ctrl.sequencer.is_none());
    }

    #[test]
    fn test_execute_with_mock_engine() {
        // Create engine with channels: 4 (input/feedback), 75 (input/setpoint),
        // 35, 50, 53, 47 (outputs).
        let mut engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
            (50, ChannelDirection::Out),
            (53, ChannelDirection::Out),
            (47, ChannelDirection::Out),
        ]);

        // Seed MockHal so channel_read returns real values through the HAL pipeline.
        seed_hal_value(&engine, 4, 77.0); // feedback = 77F (zone temp)
        seed_hal_value(&engine, 75, 70.0); // setpoint = 70F

        // Create control runner with one loop.
        let mut runner = ControlRunner::new();
        let mut pid = PidController::new();
        pid.kp = 20.0;
        pid.ki = 5.0;
        pid.direct = true;

        let mut seq = LeadSequencer::new(4);
        seq.hysteresis = 0.5;

        runner.loops.push(ControlLoop {
            def: None,
            name: "test_cooling".to_string(),
            feedback_channel: 4,
            setpoint_channel: 75,
            output_channels: vec![35, 50, 53, 47],
            write_level: 8,
            pid,
            sequencer: Some(seq),
            enable_query: None,
            enabled: true,
        });

        // First execute: PID initializes.
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        // Second execute: PID computes. With kp=20, error=70-77=-7, direct -> error=-7.
        // p = 20*(-7) = -140, clamped to 0. Sequencer at 0 -> all stages off.
        let t1 = t0 + Duration::from_millis(1000);
        runner.execute(&mut engine, t1);

        // Check output channels. Since error is negative (sp < pv) and direct=true,
        // PID output will be clamped to 0 (min). All stages should be off (value=0.0).
        // Outputs are written via channel_write_level, so check priority arrays.
        for &ch_id in &[35u32, 50, 53, 47] {
            let ch = engine.channels.get(ch_id).unwrap();
            if let Some(ref pa) = ch.priority_array {
                let levels = pa.levels();
                // Level 8 (index 7) should have been written.
                if let Some(val) = levels[7].value {
                    // PID output was 0 (clamped), so all stages off -> 0.0.
                    assert!(
                        val.abs() < f64::EPSILON,
                        "stage output should be 0.0 for ch {}, got {}",
                        ch_id,
                        val
                    );
                }
            }
        }
    }

    #[test]
    fn test_execute_skips_disabled_loop() {
        let mut engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
        ]);

        seed_hal_value(&engine, 4, 77.0);
        seed_hal_value(&engine, 75, 70.0);

        let mut runner = ControlRunner::new();
        let pid = PidController::new();

        runner.loops.push(ControlLoop {
            def: None,
            name: "disabled_loop".to_string(),
            feedback_channel: 4,
            setpoint_channel: 75,
            output_channels: vec![35],
            write_level: 8,
            pid,
            sequencer: None,
            enable_query: None,
            enabled: false,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        // Output channel should have no priority array (never written).
        let ch35 = engine.channels.get(35).unwrap();
        assert!(
            ch35.priority_array.is_none(),
            "disabled loop should not write outputs"
        );
    }

    #[test]
    fn test_execute_skips_bad_feedback() {
        let mut engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
        ]);

        // Do NOT seed HAL for channel 4 -- it will fail with a HalError,
        // causing channel_read to return status Down.
        seed_hal_value(&engine, 75, 70.0);

        let mut runner = ControlRunner::new();
        let pid = PidController::new();

        runner.loops.push(ControlLoop {
            def: None,
            name: "bad_feedback".to_string(),
            feedback_channel: 4,
            setpoint_channel: 75,
            output_channels: vec![35],
            write_level: 8,
            pid,
            sequencer: None,
            enable_query: None,
            enabled: true,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        // Output should not be written because feedback status is not Ok.
        let ch35 = engine.channels.get(35).unwrap();
        assert!(
            ch35.priority_array.is_none(),
            "should not write output when feedback status is not ok"
        );
    }

    #[test]
    fn test_set_enabled() {
        let mut runner = ControlRunner::new();
        let pid = PidController::new();

        runner.loops.push(ControlLoop {
            def: None,
            name: "test".to_string(),
            feedback_channel: 1,
            setpoint_channel: 2,
            output_channels: vec![3],
            write_level: 8,
            pid,
            sequencer: None,
            enable_query: None,
            enabled: true,
        });

        assert!(runner.loops[0].enabled);

        let found = runner.set_enabled("test", false);
        assert!(found);
        assert!(!runner.loops[0].enabled);

        let not_found = runner.set_enabled("nonexistent", false);
        assert!(!not_found);
    }

    #[test]
    fn test_default_trait() {
        let runner = ControlRunner::default();
        assert!(runner.is_empty());
        assert_eq!(runner.loop_count(), 0);
        assert_eq!(runner.component_count(), 0);
    }

    #[test]
    fn test_single_output_no_sequencer() {
        // Test a loop with a single output and no sequencer (PID output written directly).
        let mut engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
        ]);

        // Seed MockHal: pv=70 (zone temp), sp=75 (setpoint).
        seed_hal_value(&engine, 4, 70.0);
        seed_hal_value(&engine, 75, 75.0);

        let mut runner = ControlRunner::new();
        let mut pid = PidController::new();
        pid.kp = 2.0;
        pid.ki = 0.0;
        pid.bias = 50.0;
        pid.direct = true;

        runner.loops.push(ControlLoop {
            def: None,
            name: "single_out".to_string(),
            feedback_channel: 4,
            setpoint_channel: 75,
            output_channels: vec![35],
            write_level: 8,
            pid,
            sequencer: None,
            enable_query: None,
            enabled: true,
        });

        // Init call.
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        // Compute call: error=75-70=5, p=2*5=10, output=10+50=60.
        let t1 = t0 + Duration::from_millis(1000);
        runner.execute(&mut engine, t1);

        // Check that channel 35 was written with the PID output.
        let ch35 = engine.channels.get(35).unwrap();
        assert!(
            ch35.priority_array.is_some(),
            "output should have been written"
        );
        let pa = ch35.priority_array.as_ref().unwrap();
        let levels = pa.levels();
        let written = levels[7].value; // level 8 -> index 7
        assert!(written.is_some(), "level 8 should have a value");
        let val = written.unwrap();
        assert!(
            (val - 60.0).abs() < 0.5,
            "PID output should be ~60.0, got {}",
            val
        );
    }

    // ── Component integration tests ─────────────────────────

    #[test]
    fn test_load_component_const_float() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "const_setpoint"
type = "const_float"
value = 70.0
output_channel = 75
write_level = 8
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.loop_count(), 0);
        assert_eq!(runner.component_count(), 1);

        let comp = &runner.components[0];
        assert_eq!(comp.name, "const_setpoint");
        assert_eq!(comp.output_channel, 75);
        assert_eq!(comp.write_level, 8);
        assert!(
            matches!(comp.kind, ComponentKind::ConstFloat(v) if (v - 70.0).abs() < f64::EPSILON)
        );
    }

    #[test]
    fn test_load_component_div2() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "damper_calc"
type = "div2"
input_channels = [16, 10]
output_channel = 22
write_level = 8
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.component_count(), 1);
        let comp = &runner.components[0];
        assert_eq!(comp.input_channels, vec![16, 10]);
        assert!(matches!(comp.kind, ComponentKind::Div2(_)));
    }

    #[test]
    fn test_load_component_ramp() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "ramp_test"
type = "ramp"
min = 50.0
max = 100.0
period_ms = 5000
output_channel = 30
write_level = 8
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.component_count(), 1);
        assert!(matches!(runner.components[0].kind, ComponentKind::Ramp(_)));
    }

    #[test]
    fn test_load_component_schedule() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "cooling_schedule"
type = "daily_schedule_float"
default_value = 72.0
output_channel = 75
write_level = 8

[[component.entries]]
hour = 6
minute = 0
value = 70.0

[[component.entries]]
hour = 18
minute = 0
value = 76.0

[[component.entries]]
hour = 22
minute = 0
value = 72.0
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.component_count(), 1);
        if let ComponentKind::DailyScheduleFloat(ref sched) = runner.components[0].kind {
            assert_eq!(sched.entries.len(), 3);
            assert!((sched.default_value - 72.0).abs() < f64::EPSILON);
        } else {
            panic!("expected DailyScheduleFloat");
        }
    }

    #[test]
    fn test_load_component_unknown_type() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "bad"
type = "unknown_type"
output_channel = 1
"#,
        )
        .unwrap();

        let result = ControlRunner::load(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("unknown type"));
    }

    #[test]
    fn test_load_component_invalid_write_level() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "bad_level"
type = "const_float"
value = 1.0
output_channel = 1
write_level = 0
"#,
        )
        .unwrap();

        let result = ControlRunner::load(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("write_level"));
    }

    #[test]
    fn test_load_const_float_missing_value() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "bad_const"
type = "const_float"
output_channel = 1
"#,
        )
        .unwrap();

        let result = ControlRunner::load(&path);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("requires 'value'"));
    }

    #[test]
    fn test_component_div2_integration() {
        // Div2 reads two channels and writes result to output channel.
        let mut engine = make_engine(&[
            (16, ChannelDirection::In),
            (10, ChannelDirection::In),
            (22, ChannelDirection::Out),
        ]);

        seed_hal_value(&engine, 16, 100.0);
        seed_hal_value(&engine, 10, 4.0);

        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "damper_calc".to_string(),
            input_channels: vec![16, 10],
            output_channel: 22,
            write_level: 8,
            kind: ComponentKind::Div2(Div2::new()),
            enabled: true,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        // 100.0 / 4.0 = 25.0
        let ch22 = engine.channels.get(22).unwrap();
        assert!(
            ch22.priority_array.is_some(),
            "output should have been written"
        );
        let pa = ch22.priority_array.as_ref().unwrap();
        let val = pa.levels()[7].value.unwrap();
        assert!(
            (val - 25.0).abs() < 0.001,
            "Div2 output should be 25.0, got {}",
            val
        );
    }

    /// Level-8 value of a channel's priority array, if written.
    fn level8(engine: &Engine<MockHal>, id: u32) -> Option<f64> {
        engine
            .channels
            .get(id)
            .unwrap()
            .priority_array
            .as_ref()
            .and_then(|pa| pa.levels()[7].value)
    }

    fn single_output_loop(setpoint_channel: u32) -> ControlLoop {
        let mut pid = PidController::new();
        pid.kp = 1.0;
        pid.out_min = 0.0;
        pid.out_max = 100.0;
        ControlLoop {
            def: None,
            name: "sp_test".to_string(),
            feedback_channel: 4,
            setpoint_channel,
            output_channels: vec![35],
            write_level: 8,
            pid,
            sequencer: None,
            enable_query: None,
            enabled: true,
        }
    }

    #[test]
    fn setpoint_down_or_disabled_holds_the_loop_output() {
        let mut engine = make_engine(&[
            (4, ChannelDirection::In),
            (75, ChannelDirection::In),
            (35, ChannelDirection::Out),
        ]);
        seed_hal_value(&engine, 4, 70.0);
        engine.hal.set_analog(
            0,
            75,
            Err(sandstar_hal::HalError::Timeout {
                device: 0,
                address: 75,
            }),
        );

        let mut runner = ControlRunner::new();
        runner.loops.push(single_output_loop(75));
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);
        runner.execute(&mut engine, t0 + Duration::from_millis(1000));
        // A Down setpoint reads cur = 0.0; it must not drive the output.
        assert_eq!(level8(&engine, 35), None, "Down setpoint must not write");
        assert!(runner.held_loops.contains(&0));

        // Disabled setpoint: same rule.
        engine.channels.get_mut(75).unwrap().enabled = false;
        runner.execute(&mut engine, t0 + Duration::from_millis(2000));
        assert_eq!(
            level8(&engine, 35),
            None,
            "Disabled setpoint must not write"
        );

        // A healthy setpoint on another channel: the loop writes again.
        engine
            .channels
            .add(Channel::new(
                76,
                ChannelType::Analog,
                ChannelDirection::In,
                0,
                76,
                false,
                ValueConv::default(),
                "ch76",
            ))
            .unwrap();
        engine.channels.get_mut(76).unwrap().enabled = true;
        seed_hal_value(&engine, 76, 72.0);
        runner.loops[0].setpoint_channel = 76;
        runner.execute(&mut engine, t0 + Duration::from_millis(3000));
        runner.execute(&mut engine, t0 + Duration::from_millis(4000));
        assert!(level8(&engine, 35).is_some(), "Ok setpoint must write");
        assert!(runner.held_loops.is_empty());
    }

    fn thermostat_component(input: u32) -> ComponentInstance {
        ComponentInstance {
            def: None,
            name: "tstat".to_string(),
            input_channels: vec![input],
            output_channel: 22,
            write_level: 8,
            kind: ComponentKind::Thermostat(Thermostat::new()),
            enabled: true,
        }
    }

    #[test]
    fn component_input_down_or_fault_holds_the_output() {
        let mut engine = make_engine(&[
            (16, ChannelDirection::In),
            (17, ChannelDirection::In),
            (22, ChannelDirection::Out),
        ]);
        // Down: HAL read error (cur = 0.0 would mean "very cold" -> heat on).
        engine.hal.set_analog(
            0,
            16,
            Err(sandstar_hal::HalError::Timeout {
                device: 0,
                address: 16,
            }),
        );
        // Fault: non-finite reading.
        seed_hal_value(&engine, 17, f64::NAN);

        let mut runner = ControlRunner::new();
        runner.components.push(thermostat_component(16));
        runner.components.push(thermostat_component(17));
        runner.execute(&mut engine, Instant::now());
        assert_eq!(level8(&engine, 22), None, "unusable input must not write");

        assert_eq!(runner.held_components.len(), 2);

        // A good input: the thermostat writes and is no longer held.
        seed_hal_value(&engine, 17, 60.0);
        runner.execute(&mut engine, Instant::now());
        assert_eq!(
            level8(&engine, 22),
            Some(1.0),
            "60F is below setpoint: heat on"
        );
        assert!(!runner.held_components.contains(&1));
        assert!(runner.held_components.contains(&0), "Down input still held");
    }

    fn add_virtual(engine: &mut Engine<MockHal>, id: u32) {
        engine
            .channels
            .add(Channel::new(
                id,
                ChannelType::VirtualAnalog,
                ChannelDirection::Out,
                0,
                0,
                false,
                ValueConv::default(),
                "virtual",
            ))
            .unwrap();
        engine.channels.get_mut(id).unwrap().enabled = true;
    }

    #[test]
    fn a_setpoint_nobody_has_written_holds_the_loop() {
        let mut engine = make_engine(&[(4, ChannelDirection::In), (35, ChannelDirection::Out)]);
        add_virtual(&mut engine, 7500);
        seed_hal_value(&engine, 4, 70.0);

        let mut runner = ControlRunner::new();
        runner.loops.push(single_output_loop(7500));
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);
        runner.execute(&mut engine, t0 + Duration::from_millis(1000));
        // An unwritten virtual channel reads cur = 0.0; that is not a
        // setpoint of 0 (R-50).
        assert_eq!(level8(&engine, 35), None, "no setpoint, no output");
        assert!(runner.held_loops.contains(&0));

        // The setpoint is written: the loop runs.
        engine
            .channel_write_level(7500, 8, Some(72.0), "test", 0.0)
            .unwrap();
        runner.execute(&mut engine, t0 + Duration::from_millis(2000));
        runner.execute(&mut engine, t0 + Duration::from_millis(3000));
        assert!(level8(&engine, 35).is_some(), "written setpoint must write");
        assert!(runner.held_loops.is_empty());

        // The setpoint is released: the loop is held again and the output
        // keeps its last value.
        let before = level8(&engine, 35);
        engine
            .channel_write_level(7500, 8, None, "test", 0.0)
            .unwrap();
        runner.execute(&mut engine, t0 + Duration::from_millis(4000));
        assert!(runner.held_loops.contains(&0));
        assert_eq!(level8(&engine, 35), before);
    }

    #[test]
    fn a_component_input_nobody_has_written_holds_the_output() {
        let mut engine = make_engine(&[(22, ChannelDirection::Out)]);
        add_virtual(&mut engine, 8000);

        let mut runner = ControlRunner::new();
        runner.components.push(thermostat_component(8000));
        runner.execute(&mut engine, Instant::now());
        // cur = 0.0 would mean "very cold" and switch the heat on.
        assert_eq!(level8(&engine, 22), None, "no input, no output");
        assert!(runner.held_components.contains(&0));

        engine
            .channel_write_level(8000, 8, Some(60.0), "test", 0.0)
            .unwrap();
        runner.execute(&mut engine, Instant::now());
        assert_eq!(level8(&engine, 22), Some(1.0), "60F: heat on");
        assert!(runner.held_components.is_empty());
    }

    #[test]
    fn enable_query_still_loads_and_runs() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[loop]]
name = "q"
feedback_channel = 4
setpoint_channel = 75
output_channels = [35]
enable_query = "ahu and cooling"
[loop.pid]
kp = 1.0
"#,
        )
        .unwrap();
        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.loop_count(), 1);
        assert!(runner.loops[0].enabled);
    }

    #[test]
    fn test_component_ramp_integration() {
        let mut engine = make_engine(&[(30, ChannelDirection::Out)]);

        let mut ramp = Ramp::new();
        ramp.min = 0.0;
        ramp.max = 100.0;
        ramp.period_ms = 1000;

        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "ramp_test".to_string(),
            input_channels: vec![],
            output_channel: 30,
            write_level: 8,
            kind: ComponentKind::Ramp(ramp),
            enabled: true,
        });

        // First call: initializes ramp at min.
        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        let ch30 = engine.channels.get(30).unwrap();
        let val0 = ch30.priority_array.as_ref().unwrap().levels()[7]
            .value
            .unwrap();
        assert!(val0.abs() < 0.001, "ramp should start at 0.0, got {}", val0);

        // At 500ms: should be ~50.
        let t1 = t0 + Duration::from_millis(500);
        runner.execute(&mut engine, t1);

        let ch30 = engine.channels.get(30).unwrap();
        let val1 = ch30.priority_array.as_ref().unwrap().levels()[7]
            .value
            .unwrap();
        assert!(
            (val1 - 50.0).abs() < 1.0,
            "ramp should be ~50.0 at 500ms, got {}",
            val1
        );
    }

    #[test]
    fn test_component_schedule_integration() {
        let mut engine = make_engine(&[
            (100, ChannelDirection::In), // hour channel
            (101, ChannelDirection::In), // minute channel
            (75, ChannelDirection::Out), // output
        ]);

        // Simulate time 12:00 via input channels.
        seed_hal_value(&engine, 100, 12.0);
        seed_hal_value(&engine, 101, 0.0);

        let mut sched = DailyScheduleFloat::new();
        sched.default_value = 72.0;
        sched.entries = vec![
            ScheduleEntry {
                hour: 6,
                minute: 0,
                value: 70.0,
            },
            ScheduleEntry {
                hour: 18,
                minute: 0,
                value: 76.0,
            },
        ];

        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "schedule".to_string(),
            input_channels: vec![100, 101],
            output_channel: 75,
            write_level: 8,
            kind: ComponentKind::DailyScheduleFloat(sched),
            enabled: true,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        // At 12:00, the 06:00 entry (70.0) is the latest that has passed.
        let ch75 = engine.channels.get(75).unwrap();
        let val = ch75.priority_array.as_ref().unwrap().levels()[7]
            .value
            .unwrap();
        assert!(
            (val - 70.0).abs() < 0.001,
            "schedule at 12:00 should output 70.0, got {}",
            val
        );
    }

    #[test]
    fn test_mixed_loops_and_components() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[loop]]
name = "zone_cooling"
feedback_channel = 4
setpoint_channel = 75
output_channels = [35]
write_level = 8

[loop.pid]
kp = 1.0

[[component]]
name = "const_sp"
type = "const_float"
value = 72.0
output_channel = 76
write_level = 8

[[component]]
name = "adder"
type = "add2"
input_channels = [1, 2]
output_channel = 3
write_level = 8
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.loop_count(), 1);
        assert_eq!(runner.component_count(), 2);
        assert!(!runner.is_empty());
    }

    #[test]
    fn test_set_enabled_component() {
        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "test_comp".to_string(),
            input_channels: vec![],
            output_channel: 1,
            write_level: 8,
            kind: ComponentKind::ConstFloat(42.0),
            enabled: true,
        });

        assert!(runner.components[0].enabled);
        let found = runner.set_enabled("test_comp", false);
        assert!(found);
        assert!(!runner.components[0].enabled);
    }

    #[test]
    fn test_component_disabled_skips_execution() {
        let mut engine = make_engine(&[(1, ChannelDirection::Out)]);

        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "disabled".to_string(),
            input_channels: vec![],
            output_channel: 1,
            write_level: 8,
            kind: ComponentKind::ConstFloat(99.0),
            enabled: false,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        let ch1 = engine.channels.get(1).unwrap();
        assert!(
            ch1.priority_array.is_none(),
            "disabled component should not write output"
        );
    }

    #[test]
    fn test_component_const_float_execution() {
        let mut engine = make_engine(&[(75, ChannelDirection::Out)]);

        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "const_sp".to_string(),
            input_channels: vec![],
            output_channel: 75,
            write_level: 8,
            kind: ComponentKind::ConstFloat(70.0),
            enabled: true,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        let ch75 = engine.channels.get(75).unwrap();
        assert!(ch75.priority_array.is_some());
        let val = ch75.priority_array.as_ref().unwrap().levels()[7]
            .value
            .unwrap();
        assert!(
            (val - 70.0).abs() < f64::EPSILON,
            "const_float should output 70.0, got {}",
            val
        );
    }

    #[test]
    fn test_component_add2_execution() {
        let mut engine = make_engine(&[
            (1, ChannelDirection::In),
            (2, ChannelDirection::In),
            (3, ChannelDirection::Out),
        ]);

        seed_hal_value(&engine, 1, 30.0);
        seed_hal_value(&engine, 2, 12.5);

        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "adder".to_string(),
            input_channels: vec![1, 2],
            output_channel: 3,
            write_level: 8,
            kind: ComponentKind::Add2(Add2::new()),
            enabled: true,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        let ch3 = engine.channels.get(3).unwrap();
        let val = ch3.priority_array.as_ref().unwrap().levels()[7]
            .value
            .unwrap();
        assert!(
            (val - 42.5).abs() < 0.001,
            "add2 should output 42.5, got {}",
            val
        );
    }

    #[test]
    fn test_component_thermostat_execution() {
        let mut engine = make_engine(&[(4, ChannelDirection::In), (90, ChannelDirection::Out)]);

        seed_hal_value(&engine, 4, 68.0); // below setpoint - deadband/2

        let mut therm = Thermostat::new();
        therm.setpoint = 72.0;
        therm.deadband = 2.0;
        therm.heating = true;

        let mut runner = ControlRunner::new();
        runner.components.push(ComponentInstance {
            def: None,
            name: "heat".to_string(),
            input_channels: vec![4],
            output_channel: 90,
            write_level: 8,
            kind: ComponentKind::Thermostat(therm),
            enabled: true,
        });

        let t0 = Instant::now();
        runner.execute(&mut engine, t0);

        // 68.0 < 71.0 (setpoint - deadband/2), so heating should be on (1.0).
        let ch90 = engine.channels.get(90).unwrap();
        let val = ch90.priority_array.as_ref().unwrap().levels()[7]
            .value
            .unwrap();
        assert!(
            (val - 1.0).abs() < f64::EPSILON,
            "thermostat should output 1.0 (heating on), got {}",
            val
        );
    }

    #[test]
    fn test_load_all_component_types() {
        // Verify all component types can be loaded from TOML.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.toml");
        fs::write(
            &path,
            r#"
[[component]]
name = "c_add2"
type = "add2"
input_channels = [1, 2]
output_channel = 100

[[component]]
name = "c_sub2"
type = "sub2"
input_channels = [1, 2]
output_channel = 101

[[component]]
name = "c_mul2"
type = "mul2"
input_channels = [1, 2]
output_channel = 102

[[component]]
name = "c_div2"
type = "div2"
input_channels = [1, 2]
output_channel = 103

[[component]]
name = "c_neg"
type = "neg"
input_channels = [1]
output_channel = 104

[[component]]
name = "c_round"
type = "round"
input_channels = [1]
output_channel = 105
decimals = 2

[[component]]
name = "c_offset"
type = "float_offset"
input_channels = [1]
output_channel = 106
offset = 5.0

[[component]]
name = "c_const"
type = "const_float"
value = 42.0
output_channel = 107

[[component]]
name = "c_ramp"
type = "ramp"
min = 10.0
max = 90.0
period_ms = 2000
output_channel = 108

[[component]]
name = "c_therm"
type = "thermostat"
input_channels = [1]
output_channel = 109
setpoint = 72.0
deadband = 2.0
heating = true

[[component]]
name = "c_hyst"
type = "hysteresis"
input_channels = [1]
output_channel = 110
rising_threshold = 80.0
falling_threshold = 70.0
high_value = 100.0
low_value = 0.0

[[component]]
name = "c_delay_on"
type = "delay_on"
input_channels = [1]
output_channel = 111
delay_ms = 500

[[component]]
name = "c_delay_off"
type = "delay_off"
input_channels = [1]
output_channel = 112
delay_ms = 500

[[component]]
name = "c_oneshot"
type = "one_shot"
input_channels = [1]
output_channel = 113
duration_ms = 200

[[component]]
name = "c_and2"
type = "and2"
input_channels = [1, 2]
output_channel = 114

[[component]]
name = "c_or2"
type = "or2"
input_channels = [1, 2]
output_channel = 115

[[component]]
name = "c_not"
type = "not"
input_channels = [1]
output_channel = 116

[[component]]
name = "c_latch"
type = "sr_latch"
input_channels = [1, 2]
output_channel = 117
"#,
        )
        .unwrap();

        let runner = ControlRunner::load(&path).unwrap();
        assert_eq!(runner.component_count(), 18);
    }
}
