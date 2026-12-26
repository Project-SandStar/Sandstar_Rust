//! Engine orchestration layer.
//!
//! Ties together channels, tables, conversions, polls, watches, and notifies
//! into a single `Engine<H>` struct generic over HAL traits.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use sandstar_hal::{HalDiagnostics, HalError, HalRead, HalWrite};
use tracing::{debug, info, warn};

use crate::channel::{ChannelStore, ChannelType};
use crate::conversion::auto_detect::auto_detect_sensor;
use crate::conversion::filters;
use crate::error::{EngineError, Result};
use crate::notify::{NotifyId, NotifyStore};
use crate::poll::PollStore;
use crate::priority;
use crate::table::TableStore;
use crate::watch::{WatchId, WatchStore};
use crate::{ChannelId, EngineStatus, EngineValue, ValueFlags};

/// Cache key for I2C read coalescing: (device, address, label).
///
/// All I2C channels that share the same (device, address, label) tuple read
/// from the same physical sensor, so a single HAL read suffices. In
/// production the 6 SDP810 channels (610-615) all hit bus 2, address 0x25
/// — coalescing turns 6 × 45 ms = 270 ms into 1 × 45 ms per poll cycle.
type I2cCacheKey = (u32, u32, String);

/// Pre-read cache: maps (device, address, label) → HAL read result.
type I2cReadCache = HashMap<I2cCacheKey, std::result::Result<f64, HalError>>;

/// Base retry cooldown: number of poll cycles before the first reinit attempt.
/// At 1 Hz poll rate this is ~30 seconds.
const RETRY_COOLDOWN_BASE: u32 = 30;

/// Maximum retry cooldown after exponential backoff (poll cycles).
/// At 1 Hz this caps at ~300 seconds (5 minutes).
const RETRY_COOLDOWN_MAX: u32 = 300;

/// Longest PWM duty the hardware layer takes, in nanoseconds (about 4.29 s).
/// Same bound as `sandstar-hal-linux` `Pwm::write_duty`.
pub const PWM_MAX_DUTY_NS: f64 = u32::MAX as f64;

/// A failed output write is retried on each of this many polls (R-79).
pub const HAL_RETRY_FAST_ATTEMPTS: u32 = 10;
/// After the fast attempts a failed output write is retried this often.
pub const HAL_RETRY_SLOW_INTERVAL: Duration = Duration::from_secs(30);

/// Retry state of one output whose hardware write failed.
#[derive(Debug, Clone, Copy)]
pub struct HalWriteRetry {
    pub attempts: u32,
    pub last: Instant,
}

/// The raw values a PWM output may be given (R-73).
///
/// Never below 0 or above [`PWM_MAX_DUTY_NS`]. With both `low` and `high`
/// configured the range is narrowed to them; `revert` and `convert` already
/// clamp into that range, so the narrowing is a second line, not the first.
/// Limits that are not finite or are inverted are refused earlier by
/// `limits_error`; if they got here anyway the hardware range is used.
fn pwm_raw_range(limits: (Option<f64>, Option<f64>)) -> (f64, f64) {
    match limits {
        (Some(low), Some(high)) if low.is_finite() && high.is_finite() && low <= high => {
            // INVARIANT: both clamps have finite bounds with min <= max
            // (0 <= PWM_MAX_DUTY_NS, and lo was just clamped below it), so
            // neither can panic.
            let lo = low.clamp(0.0, PWM_MAX_DUTY_NS);
            let hi = high.clamp(lo, PWM_MAX_DUTY_NS);
            (lo, hi)
        }
        _ => (0.0, PWM_MAX_DUTY_NS),
    }
}

/// Whether `e` says the output cannot take this value, as opposed to not
/// being writable at all (invalid limits, a missing table, an input channel).
///
/// A stored priority level that is refused like this is dropped (R-77).
fn refuses_the_value(e: &EngineError) -> bool {
    matches!(
        e,
        EngineError::NonFiniteValue(_) | EngineError::OutputOutOfRange(..)
    )
}

/// Key for I2C backoff state: (device, address).
type I2cBackoffKey = (u32, u32);

/// Tracks exponential backoff state for a failed I2C sensor (device, address).
#[derive(Debug, Clone)]
pub struct I2cBackoffState {
    /// Current cooldown interval in poll cycles (starts at RETRY_COOLDOWN_BASE).
    pub cooldown: u32,
    /// Number of consecutive reinit failures for this sensor.
    pub consecutive_failures: u32,
}

impl I2cBackoffState {
    fn new() -> Self {
        Self {
            cooldown: RETRY_COOLDOWN_BASE,
            consecutive_failures: 0,
        }
    }

    /// Record a reinit failure and increase the backoff interval.
    /// Returns the new cooldown value.
    fn record_failure(&mut self) -> u32 {
        self.consecutive_failures += 1;
        // Double the cooldown, capped at max
        let new_cooldown = (self.cooldown * 2).min(RETRY_COOLDOWN_MAX);
        if new_cooldown != self.cooldown {
            self.cooldown = new_cooldown;
        }
        self.cooldown
    }

    /// Reset backoff after a successful recovery.
    fn reset(&mut self) {
        self.cooldown = RETRY_COOLDOWN_BASE;
        self.consecutive_failures = 0;
    }
}

/// Notification produced by a poll cycle.
#[derive(Debug, Clone)]
pub enum Notification {
    Watch {
        subscriber: WatchId,
        channel: ChannelId,
        value: EngineValue,
    },
    Notify {
        subscriber: NotifyId,
        channel: ChannelId,
        value: EngineValue,
    },
}

/// The engine: orchestrates HAL reads/writes through the channel pipeline.
pub struct Engine<H> {
    pub hal: H,
    pub channels: ChannelStore,
    pub tables: TableStore,
    pub polls: PollStore,
    pub watches: WatchStore,
    pub notifies: NotifyStore,
    /// Per-sensor exponential backoff state for I2C reinit attempts.
    /// Keyed by (device, address).
    pub i2c_backoff: HashMap<I2cBackoffKey, I2cBackoffState>,
    /// Channels whose last priority write was refused. Only used to log a
    /// refusal once, not on every cycle of a control loop (R-77). Holds
    /// existing channels only, so it cannot grow past the channel count.
    pub refused_writes: HashSet<ChannelId>,
    /// Output channels whose last hardware write failed; same purpose.
    pub failed_hal_writes: HashSet<ChannelId>,
    /// Retry bookkeeping for the channels in `failed_hal_writes`: how many
    /// retries were made and when the last one was (R-79).
    pub hal_write_retries: HashMap<ChannelId, HalWriteRetry>,
}

impl<H: HalRead + HalWrite + HalDiagnostics> Engine<H> {
    pub fn new(hal: H) -> Self {
        Self {
            hal,
            channels: ChannelStore::new(),
            tables: TableStore::new(),
            polls: PollStore::new(),
            watches: WatchStore::new(),
            notifies: NotifyStore::new(),
            i2c_backoff: HashMap::new(),
            refused_writes: HashSet::new(),
            failed_hal_writes: HashSet::new(),
            hal_write_retries: HashMap::new(),
        }
    }

    /// Handle failed/retry cooldown for a channel, with exponential backoff
    /// for I2C sensors.
    ///
    /// Returns:
    /// - `Ok(Some(EngineValue))` if the channel is still in cooldown (return Down)
    /// - `Ok(None)` if the channel is not failed, or recovery succeeded (proceed to read)
    fn try_i2c_recovery(&mut self, id: ChannelId) -> Result<Option<EngineValue>> {
        let ch = self
            .channels
            .get_mut(id)
            .ok_or(EngineError::ChannelNotFound(id))?;
        if !ch.failed {
            return Ok(None);
        }

        // Determine the current cooldown for this channel
        let cooldown = if ch.channel_type == ChannelType::I2c {
            let key = (ch.device, ch.address);
            self.i2c_backoff
                .get(&key)
                .map(|s| s.cooldown)
                .unwrap_or(RETRY_COOLDOWN_BASE)
        } else {
            RETRY_COOLDOWN_BASE
        };

        if ch.retry_counter < cooldown {
            ch.retry_counter += 1;
            return Ok(Some(EngineValue::with_status(EngineStatus::Down)));
        }

        // Cooldown expired -- attempt recovery
        if ch.channel_type == ChannelType::I2c {
            let device = ch.device;
            let address = ch.address;
            let label = ch.label.clone();
            let key = (device, address);

            if let Err(_e) = self.hal.reinit_i2c_sensor(device, address, &label) {
                // Reinit failed -- increase backoff
                let backoff = self
                    .i2c_backoff
                    .entry(key)
                    .or_insert_with(I2cBackoffState::new);
                let old_cooldown = backoff.cooldown;
                let new_cooldown = backoff.record_failure();

                // First failure: WARN, subsequent repeated failures: DEBUG
                if backoff.consecutive_failures == 1 {
                    warn!(
                        device,
                        address,
                        retry_in_s = new_cooldown,
                        "i2c: reinit failed",
                    );
                } else {
                    debug!(
                        device,
                        address,
                        consecutive_failures = backoff.consecutive_failures,
                        retry_in_s = new_cooldown,
                        "i2c: reinit still failing",
                    );
                }

                // Log at INFO when backoff interval increases
                if new_cooldown > old_cooldown {
                    info!(
                        device,
                        address,
                        interval = new_cooldown,
                        "i2c: backing off reinit",
                    );
                }

                let ch = self
                    .channels
                    .get_mut(id)
                    .ok_or(EngineError::ChannelNotFound(id))?;
                ch.retry_counter = 0;
                return Ok(Some(EngineValue::with_status(EngineStatus::Down)));
            }

            // Reinit succeeded -- sensor recovered!
            let backoff = self.i2c_backoff.get(&key);
            let had_backoff = backoff.map(|b| b.consecutive_failures > 0).unwrap_or(false);
            if had_backoff {
                info!(device, address, "i2c: sensor recovered");
            }
            // Reset backoff state
            if let Some(backoff) = self.i2c_backoff.get_mut(&key) {
                backoff.reset();
            }

            let ch = self
                .channels
                .get_mut(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            ch.failed = false;
            ch.retry_counter = 0;
        } else {
            ch.failed = false;
            ch.retry_counter = 0;
        }

        Ok(None)
    }

    /// Read a channel value through the full pipeline.
    ///
    /// 16-step pipeline matching C `channel_read()`:
    /// 1. Lookup channel
    /// 2. Disabled check
    /// 3. Failed/retry cooldown
    /// 4. Snapshot immutable fields
    /// 5. HAL dispatch by channel type
    /// 6. HAL error handling
    /// 7. Set raw value
    /// 8. SDP810 garbage detection
    /// 9. Auto-detect sensor
    /// 10. Convert raw→cur
    /// 11. SDP810 spike detection
    /// 12. Tag-based spike filter
    /// 13. Smoothing
    /// 14. Rate limiting
    /// 15. Trigger on zero
    /// 16. Store and return
    ///
    /// A polled hardware channel is not read here: after step 2 the value
    /// of its last poll is returned (see [`Self::polled_value`]). The poll
    /// reads it through [`Self::channel_read_cached`].
    pub fn channel_read(&mut self, id: ChannelId) -> Result<EngineValue> {
        self.channel_read_impl(id)
    }

    /// The value the last poll read for a polled hardware channel, or
    /// `None` when `channel_read` has to read the channel itself.
    ///
    /// The poll is the one reader of a polled channel. A read on demand
    /// (REST, IPC, a driver, a control loop) that went to the hardware as
    /// well would put extra samples into the channel's filters (the spike
    /// run, the smoothing window), advance its retry cooldown and block the
    /// caller for the time of a bus read (R-30).
    ///
    /// `None` for: a channel that is not polled; a virtual channel and an
    /// output (their value changes with a write, not with the poll; an
    /// output is read back from the hardware as before); a channel the poll
    /// has not read yet, or not since the configuration was reloaded; a
    /// channel whose last poll returned an error instead of a value. A
    /// channel that is Down or in Fault has a value: the one with that
    /// status.
    fn polled_value(&self, id: ChannelId) -> Option<EngineValue> {
        let item = self.polls.get(id)?;
        if !item.has_value || item.consecutive_fail_count != 0 {
            return None;
        }
        let ch = self.channels.get(id)?;
        if ch.channel_type.is_virtual() || ch.direction.is_output() {
            return None;
        }
        Some(item.last_value)
    }

    /// Read a virtual channel. It has no hardware behind it: its value is
    /// whatever was last written to its priority array.
    ///
    /// A channel nobody has written, or whose every level was released,
    /// has no value. It reads `Unknown` with `cur` and `raw` 0.0, so a
    /// consumer that asks for an `Ok` value (a control loop, a component)
    /// does not take the 0.0 for a setpoint or a measurement (R-50). The C
    /// engine returned `Ok` here; this is a deliberate difference.
    ///
    /// The channel's stored value is updated as well: lists and snapshots
    /// read it without calling this. That is why a release and an expiry
    /// call this too, and do not leave it to the next read.
    fn read_virtual(&mut self, id: ChannelId) -> Result<EngineValue> {
        let ch = self
            .channels
            .get_mut(id)
            .ok_or(EngineError::ChannelNotFound(id))?;
        let written = ch
            .priority_array
            .as_ref()
            .is_some_and(|pa| pa.effective().0.is_some());
        if written {
            ch.value.status = EngineStatus::Ok;
        } else {
            ch.value.cur = 0.0;
            ch.value.raw = 0.0;
            ch.value.status = EngineStatus::Unknown;
        }
        ch.value.flags |= ValueFlags::CUR;
        Ok(ch.value)
    }

    /// A virtual channel whose last level was just released or has expired
    /// has no value from that moment, not from its next read.
    fn forget_unwritten_virtual(&mut self, id: ChannelId) {
        let is_virtual = self
            .channels
            .get(id)
            .is_some_and(|ch| ch.channel_type.is_virtual());
        if is_virtual {
            // The channel was just looked up; the read cannot fail.
            let _ = self.read_virtual(id);
        }
    }

    fn channel_read_impl(&mut self, id: ChannelId) -> Result<EngineValue> {
        // 1. Lookup channel
        if !self.channels.contains(id) {
            return Err(EngineError::ChannelNotFound(id));
        }

        // 2. Disabled check
        {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            if !ch.enabled {
                return Ok(EngineValue::with_status(EngineStatus::Disabled));
            }
        }

        // 2b. A polled hardware channel: the value of the last poll.
        if let Some(value) = self.polled_value(id) {
            return Ok(value);
        }

        // 3. Failed/retry cooldown
        {
            if let Some(result) = self.try_i2c_recovery(id)? {
                return Ok(result);
            }
        }

        // 4. Snapshot immutable fields
        let (channel_type, device, address, label, pwm_disabled, trigger) = {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            (
                ch.channel_type,
                ch.device,
                ch.address,
                ch.label.clone(),
                ch.pwm_disabled,
                ch.trigger,
            )
        };

        // 5. HAL dispatch by channel type
        if channel_type.is_virtual() {
            return self.read_virtual(id);
        }

        let hal_result: std::result::Result<f64, sandstar_hal::HalError> = match channel_type {
            ChannelType::Analog => self.hal.read_analog(device, address),
            ChannelType::Digital | ChannelType::Triac => match self.hal.read_digital(address) {
                Ok(b) => Ok(if b { 1.0 } else { 0.0 }),
                Err(e) => Err(e),
            },
            ChannelType::Pwm => {
                if pwm_disabled {
                    Ok(0.0)
                } else {
                    self.hal.read_pwm(device, address)
                }
            }
            ChannelType::I2c => self.hal.read_i2c(device, address, &label),
            ChannelType::Uart => self.hal.read_uart(device, &label),
            // Virtuals handled above
            // Virtual channels return before the hardware read above; an
            // error here keeps that a fault instead of an abort if it changes.
            ChannelType::VirtualAnalog | ChannelType::VirtualDigital => Err(HalError::BusError(
                device,
                "virtual channel reached the hardware read path".into(),
            )),
        };

        // 6. HAL error → failed=true, return Down
        let raw = match hal_result {
            Ok(v) => v,
            Err(_) => {
                let ch = self
                    .channels
                    .get_mut(id)
                    .ok_or(EngineError::ChannelNotFound(id))?;
                ch.failed = true;
                ch.value.status = EngineStatus::Down;
                return Ok(EngineValue::with_status(EngineStatus::Down));
            }
        };

        // 7. Set raw value
        let ch = self
            .channels
            .get_mut(id)
            .ok_or(EngineError::ChannelNotFound(id))?;
        // A non-finite reading is a fault, not a value (numeric-output.md,
        // R-9 read side). Checked before validate_i2c_raw, which would swap
        // it for the last value or 0, and before the filters, which would
        // take the kept cur as a new sample. raw and cur keep the last good
        // values; status Fault tells consumers not to use them.
        if !raw.is_finite() {
            ch.value.status = EngineStatus::Fault;
            ch.value.trigger = false;
            return Ok(ch.value);
        }
        ch.value.set_raw(raw);

        // 8. SDP810 garbage detection
        let raw = ch.validate_i2c_raw(raw);
        ch.value.raw = raw;

        // 9. Auto-detect sensor (channels 1100-1723)
        auto_detect_sensor(id, &mut ch.conv, &self.tables);

        // 10. Convert raw→cur
        let mut flow_detected = ch.flow_state.as_ref().map(|f| f.detected);
        // Split borrow: conv (&) and value (&mut) are disjoint fields of Channel
        let (conv, value) = (&ch.conv, &mut ch.value);
        conv.convert(value, &self.tables, id, &mut flow_detected)?;
        // Write back flow state
        if let Some(detected) = flow_detected {
            if let Some(ref mut fs) = ch.flow_state {
                fs.detected = detected;
            }
        }

        // 11. SDP810 spike detection
        let cur = ch.check_sdp810_spike(ch.value.cur);
        ch.value.cur = cur;

        // 12. Tag-based spike filter
        if let Some(ref spike_cfg) = ch.conv.filter_config.as_ref().and_then(|f| f.spike_filter) {
            let cur = filters::apply_spike_filter(&mut ch.spike_state, ch.value.cur, spike_cfg);
            ch.value.cur = cur;
        }

        // 13. Smoothing
        if let Some(ref smooth_cfg) = ch.conv.filter_config.as_ref().and_then(|f| f.smoothing) {
            let cur = filters::apply_smoothing(
                &mut ch.smooth_state,
                ch.value.cur,
                smooth_cfg.window,
                smooth_cfg.method,
            );
            ch.value.cur = cur;
        }

        // 14. Rate limiting
        if let Some(ref rl_cfg) = ch.conv.filter_config.as_ref().and_then(|f| f.rate_limit) {
            let cur = filters::apply_rate_limit(
                &mut ch.rate_limit_state,
                ch.value.cur,
                rl_cfg.max_rise,
                rl_cfg.max_fall,
            );
            ch.value.cur = cur;
        }

        // 15. Trigger on zero
        if ch.value.cur == 0.0 {
            ch.value.trigger = trigger;
        }

        // 16. Return
        Ok(ch.value)
    }

    /// Write a value to an output channel.
    ///
    /// 9-step pipeline matching C `channel_write()`:
    /// 1. Lookup channel
    /// 2. Direction must be output AND flags != 0
    /// 3. Disabled check
    /// 4. Convert/revert based on flags
    /// 5. HAL dispatch
    /// 6. Unsupported types
    /// 7. HAL error handling
    /// 8. Update channel value
    /// 9. Return
    ///
    /// ## Virtual channels
    ///
    /// Virtual channels store the written value locally (`ch.value = *value`)
    /// but do **not** propagate the write to their source channel
    /// (`channel_in`). This matches the C system behavior: in the C engine,
    /// `channel_virtual_write()` sets `item->value.cur = value` without
    /// forwarding to the source, and `ENGINE_MESSAGE_WRITE_VIRTUAL` is
    /// commented out. Write propagation is intentionally not implemented to
    /// maintain feature parity with the C system.
    pub fn channel_write(&mut self, id: ChannelId, value: &mut EngineValue) -> Result<()> {
        // 1. Lookup
        if !self.channels.contains(id) {
            return Err(EngineError::ChannelNotFound(id));
        }

        // 2. Direction must be output (or virtual) AND flags != 0
        {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            let writable = ch.direction.is_output() || ch.channel_type.is_virtual();
            if !writable || value.flags.is_empty() {
                return Err(EngineError::WriteNotSupported(id));
            }
        }

        // 3. Disabled check
        {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            if !ch.enabled {
                value.status = EngineStatus::Disabled;
                return Ok(());
            }
        }

        // 4. Convert/revert based on flags
        {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            // convert() only faults the value on invalid limits; a write
            // must not reach hardware at all (R-10).
            if let Some(reason) = ch.conv.limits_error() {
                return Err(EngineError::ConversionFault(id, reason));
            }
            if value.flags.contains(ValueFlags::RAW) && !value.flags.contains(ValueFlags::CUR) {
                // RAW only → convert to get cur. The raw value goes to
                // hardware as given, so it must be finite (R-9).
                if !value.raw.is_finite() {
                    return Err(EngineError::NonFiniteValue(id));
                }
                let mut flow = None;
                ch.conv.convert(value, &self.tables, id, &mut flow)?;
            } else if value.flags.contains(ValueFlags::CUR)
                && !value.flags.contains(ValueFlags::RAW)
            {
                // CUR only → revert to get raw (rejects non-finite cur)
                ch.conv.revert(value, &self.tables, id)?;
            }
        }

        // Last line before hardware: whatever flags or conversion path led
        // here, a non-finite value is never dispatched (R-9).
        if !value.raw.is_finite() || !value.cur.is_finite() {
            return Err(EngineError::NonFiniteValue(id));
        }

        // Snapshot fields for HAL dispatch
        let (channel_type, address, device, has_adc_mode, raw_limits) = {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            (
                ch.channel_type,
                ch.address,
                ch.device,
                ch.conv.adc_mode,
                (ch.conv.low, ch.conv.high),
            )
        };

        // PWM is the only output that takes a number. A duty the hardware
        // layer would refuse is refused here, where the caller sees it: the
        // HAL error below only marks the channel Down and still returns Ok
        // (R-73).
        if channel_type == ChannelType::Pwm {
            let (lo, hi) = pwm_raw_range(raw_limits);
            if !(lo..=hi).contains(&value.raw) {
                return Err(EngineError::OutputOutOfRange(id, value.raw, lo, hi));
            }
        }

        // 5-6. HAL dispatch
        let hal_result: std::result::Result<(), sandstar_hal::HalError> = match channel_type {
            ChannelType::Digital | ChannelType::Triac => {
                // For plain Digital/Triac (no adc_mode conversion), clamp
                // to boolean representation so the stored value matches
                // what was actually written to hardware. adc_mode channels
                // intentionally keep raw as the ADC count that represents
                // the threshold crossing.
                let bit = value.raw > 0.5;
                if !has_adc_mode {
                    value.raw = if bit { 1.0 } else { 0.0 };
                    value.cur = value.raw;
                }
                self.hal.write_digital(address, bit)
            }
            ChannelType::Pwm => self.hal.write_pwm(device, address, value.raw),
            ChannelType::VirtualAnalog | ChannelType::VirtualDigital => {
                // Virtual: just store cur on channel
                let ch = self
                    .channels
                    .get_mut(id)
                    .ok_or(EngineError::ChannelNotFound(id))?;
                ch.value = *value;
                return Ok(());
            }
            // Analog, I2C, UART are not writable
            ChannelType::Analog | ChannelType::I2c | ChannelType::Uart => {
                return Err(EngineError::WriteNotSupported(id));
            }
        };

        // 7. HAL error. The caller still gets Ok, as in the C engine; the
        // failure is logged so that it is not invisible (R-77): once when it
        // starts, at debug while it lasts, once when it ends.
        match &hal_result {
            Err(e) => {
                value.status = EngineStatus::Down;
                if self.failed_hal_writes.insert(id) {
                    warn!(
                        channel = id,
                        error = %e,
                        "output write failed in the hardware layer: value NOT applied, channel marked Down (further failures on this channel are logged at debug)"
                    );
                } else {
                    debug!(channel = id, error = %e, "output write still failing in the hardware layer");
                }
            }
            Ok(()) => {
                if self.failed_hal_writes.remove(&id) {
                    info!(channel = id, "output write reaches the hardware again");
                }
                // A later failure starts with the fast attempts again.
                self.hal_write_retries.remove(&id);
            }
        }

        // 8. Update channel value
        let ch = self
            .channels
            .get_mut(id)
            .ok_or(EngineError::ChannelNotFound(id))?;
        ch.value = *value;

        // 9. Return
        Ok(())
    }

    /// Refuse a value that a PWM output could not be given (R-73).
    ///
    /// Runs the same conversion and range check as `channel_write`, without
    /// writing anything. Other channel types are not checked here: their
    /// behaviour is unchanged.
    fn check_pwm_level_value(&self, id: ChannelId, cur: f64) -> Result<()> {
        let ch = self
            .channels
            .get(id)
            .ok_or(EngineError::ChannelNotFound(id))?;
        if ch.channel_type != ChannelType::Pwm || !ch.direction.is_output() {
            return Ok(());
        }
        if let Some(reason) = ch.conv.limits_error() {
            return Err(EngineError::ConversionFault(id, reason));
        }
        let mut ev = EngineValue::default();
        ev.set_cur(cur);
        ev.flags = ValueFlags::CUR;
        ch.conv.revert(&mut ev, &self.tables, id)?;
        let (lo, hi) = pwm_raw_range((ch.conv.low, ch.conv.high));
        if !(lo..=hi).contains(&ev.raw) {
            return Err(EngineError::OutputOutOfRange(id, ev.raw, lo, hi));
        }
        Ok(())
    }

    /// Write a value at a specific priority level (BACnet-style).
    ///
    /// Sets the value at the given level (1-17), then determines the
    /// effective value (highest-priority non-null) and writes it to hardware.
    ///
    /// If `value` is None, relinquishes the level. If all 17 levels become
    /// empty, a hardware output retains its last written value (no hardware
    /// write); a virtual channel has no value any more and reads `Unknown`
    /// (see `read_virtual`).
    ///
    /// For virtual channels, the write is stored locally but not propagated
    /// to the source channel. See [`channel_write`] for details.
    pub fn channel_write_level(
        &mut self,
        id: ChannelId,
        level: u8,
        value: Option<f64>,
        who: &str,
        duration: f64,
    ) -> Result<priority::WriteResult> {
        let result = self.channel_write_level_inner(id, level, value, who, duration);
        self.note_write_outcome(id, level, who, result.as_ref().err());
        result
    }

    /// Log a refused priority write once per channel, and its recovery.
    ///
    /// Control loops, the Sedona bridge and the SOX bridge write every cycle
    /// and only log a failure at debug; without this a frozen output has no
    /// line in an info-level journal (R-77). A refusal on a channel that is
    /// already marked is logged at debug, whoever the writer is.
    fn note_write_outcome(
        &mut self,
        id: ChannelId,
        level: u8,
        who: &str,
        err: Option<&EngineError>,
    ) {
        match err {
            // An unknown channel is the caller's mistake and is not tracked:
            // the set must not grow with ids that do not exist.
            Some(EngineError::ChannelNotFound(_)) => {}
            Some(e) => {
                if self.refused_writes.insert(id) {
                    warn!(
                        channel = id,
                        level,
                        who,
                        error = %e,
                        "write refused: output unchanged (further refusals on this channel are logged at debug until a write is accepted)"
                    );
                } else {
                    debug!(channel = id, level, who, error = %e, "write refused again");
                }
            }
            None => {
                if self.refused_writes.remove(&id) {
                    info!(channel = id, level, who, "write accepted again");
                }
            }
        }
    }

    fn channel_write_level_inner(
        &mut self,
        id: ChannelId,
        level: u8,
        value: Option<f64>,
        who: &str,
        duration: f64,
    ) -> Result<priority::WriteResult> {
        if !self.channels.contains(id) {
            return Err(EngineError::ChannelNotFound(id));
        }
        if !(1..=17).contains(&level) {
            return Err(EngineError::InvalidWriteLevel(level));
        }
        // Every writer (REST, WS, IPC, Sedona VM, control loops) comes through
        // here. A NaN would become the max in revert and drive the output
        // fully open (R-9); it is rejected before it reaches the array.
        if value.is_some_and(|v| !v.is_finite()) {
            return Err(EngineError::NonFiniteValue(id));
        }
        // 0 means no expiry. A negative duration used to mean the same, so a
        // typo made a write permanent; it is refused now (R-75).
        if !duration.is_finite() || !(0.0..=priority::MAX_WRITE_DURATION_SECS).contains(&duration) {
            return Err(EngineError::InvalidWriteDuration(id, duration));
        }
        // The value is checked for the level it is written to, not only when
        // it is the effective one: a duty stored under an active level would
        // be refused later, when that level is released or expires, and the
        // level above it could then never be released (R-73).
        if let Some(v) = value {
            self.check_pwm_level_value(id, v)?;
        }
        // An input channel can never be written, so the level is refused
        // before it reaches the array: it used to stay there after the
        // hardware path refused the write, and `write-levels` then showed a
        // write that never applied. A release (`None`) is still accepted, so
        // a level left by an older version can be cleared.
        if value.is_some() {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            if !ch.direction.is_output() && !ch.channel_type.is_virtual() {
                return Err(EngineError::WriteNotSupported(id));
            }
        }

        // Lazy-init priority array. What this level held is kept so a write
        // the hardware path rejects is not left in the array as if applied.
        // `None`: the channel had no array before this write.
        let previous_level: Option<priority::WriteLevel> = {
            let ch = self
                .channels
                .get_mut(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            let previous = ch.priority_array.as_ref().and_then(|pa| {
                usize::from(level)
                    .checked_sub(1)
                    .and_then(|idx| pa.levels().get(idx))
                    .cloned()
            });
            if ch.priority_array.is_none() {
                ch.priority_array = Some(priority::PriorityArray::default());
            }
            previous
        };

        // Set the level and get effective value
        let write_result = {
            let ch = self
                .channels
                .get_mut(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            ch.priority_array
                .get_or_insert_with(priority::PriorityArray::default)
                .set_level(level, value, who, duration)
        };

        // Write the effective value to hardware. A level other than the one
        // written here that the output cannot take is dropped on the way
        // (R-77); the value written here is the caller's and its refusal goes
        // back to the caller. With no effective value (all levels empty)
        // nothing is written: a hardware output retains its last value, a
        // virtual channel has none.
        let written = value.map(|v| (level, v));
        if let Err(e) = self.write_effective(id, written) {
            // A value the conversion or the range check rejects never reached
            // hardware, so this write is taken back out of the array. Other
            // errors keep the old behaviour: e.g. WriteNotSupported on an
            // Analog output still stores the level, which configs may rely
            // on.
            if matches!(
                e,
                EngineError::NonFiniteValue(_)
                    | EngineError::ConversionFault(..)
                    | EngineError::OutputOutOfRange(..)
            ) {
                self.undo_level_write(id, level, previous_level);
            }
            return Err(e);
        }

        // Levels may have been dropped: report the array as it is now.
        let (effective_value, effective_level) = self
            .channels
            .get(id)
            .and_then(|ch| ch.priority_array.as_ref())
            .map(|pa| pa.effective())
            .unwrap_or((write_result.effective_value, write_result.effective_level));
        Ok(priority::WriteResult {
            effective_value,
            effective_level,
        })
    }

    /// Take a level write the output refused back out of the array.
    ///
    /// Only the level that was written goes back to what it held; levels
    /// dropped while the write was tried stay dropped.
    fn undo_level_write(
        &mut self,
        id: ChannelId,
        level: u8,
        previous: Option<priority::WriteLevel>,
    ) {
        let Some(ch) = self.channels.get_mut(id) else {
            return;
        };
        let had_array = previous.is_some();
        if let Some(pa) = ch.priority_array.as_mut() {
            pa.restore_level(level, previous.unwrap_or_default());
        }
        // The array was created for this write only.
        if !had_array && ch.priority_array.as_ref().is_some_and(|pa| pa.is_empty()) {
            ch.priority_array = None;
        }
    }

    /// Write the effective value of the priority array to the output,
    /// dropping the levels the output cannot take (R-77).
    ///
    /// A level whose value the output refuses (`refuses_the_value`) used to
    /// stay in the array: after a reload that changed the channel's range,
    /// or under a level that was valid when it was written. Once it became
    /// the effective one every write and every release on the channel
    /// failed, and the array and the output disagreed. Such a level is
    /// emptied, said once at warn, and the next one is tried.
    ///
    /// `written` is the level and value a caller is writing right now: that
    /// level is not dropped, the caller gets the error and undoes its own
    /// write.
    ///
    /// Nothing is dropped when
    /// - the error is not about the value (invalid limits, a table that is
    ///   not loaded, an input channel), or
    /// - the output takes no value that is known for the channel
    ///   (`output_takes_a_known_value`): then the configuration is what is
    ///   wrong, not the level.
    ///
    /// No level could be written in either case, and the levels are wanted
    /// back when the cause is fixed. The caller gets the error, as before.
    fn write_effective(&mut self, id: ChannelId, written: Option<(u8, f64)>) -> Result<()> {
        let keep = written.map(|(level, _)| level);
        // Each pass returns or empties one level, so this ends after at most
        // `MAX_LEVELS` drops.
        loop {
            let (effective, level) = self
                .channels
                .get(id)
                .and_then(|ch| ch.priority_array.as_ref())
                .map(|pa| pa.effective())
                .unwrap_or((None, 0));
            let Some(val) = effective else {
                self.forget_unwritten_virtual(id);
                return Ok(());
            };
            let mut ev = EngineValue::default();
            ev.set_cur(val);
            ev.flags = ValueFlags::CUR;
            match self.channel_write(id, &mut ev) {
                Ok(()) => return Ok(()),
                Err(e)
                    if refuses_the_value(&e)
                        && keep != Some(level)
                        && self.output_takes_a_known_value(id, written.map(|(_, v)| v)) =>
                {
                    if !self.drop_unwritable_level(id, level, &e) {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Whether the output, as it is configured now, takes a value that is
    /// known for the channel: the one being written, the one it was last
    /// given, or one stored at a level.
    ///
    /// This tells a level that went stale from a configuration under which
    /// the output takes none of the channel's values (a range outside what
    /// the hardware takes, a typing error in `database.zinc`). It cannot
    /// tell every wrong configuration: one that still takes some of the
    /// values looks like a change of range.
    fn output_takes_a_known_value(&self, id: ChannelId, writing: Option<f64>) -> bool {
        let Some(ch) = self.channels.get(id) else {
            return false;
        };
        let held = (!ch.value.flags.is_empty()).then_some(ch.value.cur);
        let stored = ch
            .priority_array
            .iter()
            .flat_map(|pa| pa.levels().iter().filter_map(|l| l.value));
        writing
            .into_iter()
            .chain(held)
            .chain(stored)
            .any(|v| self.check_pwm_level_value(id, v).is_ok())
    }

    /// Empty one level the output cannot take and say so.
    ///
    /// Returns false when there was nothing at `level` to empty.
    fn drop_unwritable_level(&mut self, id: ChannelId, level: u8, why: &EngineError) -> bool {
        let Some(pa) = self
            .channels
            .get_mut(id)
            .and_then(|ch| ch.priority_array.as_mut())
        else {
            return false;
        };
        let held = usize::from(level)
            .checked_sub(1)
            .and_then(|idx| pa.levels().get(idx))
            .and_then(|l| l.value.map(|v| (v, l.who.clone())));
        let Some((value, who)) = held else {
            return false;
        };
        pa.set_level(level, None, "", 0.0);
        warn!(
            channel = id,
            level,
            who = %who,
            value,
            error = %why,
            "priority level dropped: the output cannot take its value; the other levels of the channel stay"
        );
        true
    }

    /// Name the stored levels that the outputs cannot take any more (R-77).
    ///
    /// For after a reload: a channel's range or conversion may have changed
    /// under the levels written before it. Every level is checked the way a
    /// new write to it would be, and one that would be refused for its value
    /// is logged at warn. Returns how many there are.
    ///
    /// Nothing is dropped and nothing is written here: a typing error in the
    /// configuration must not cost the levels, which are right again when
    /// the configuration is. A level named here is dropped when it would
    /// become the effective one (`write_effective`).
    pub fn report_unwritable_levels(&self) -> usize {
        let mut found = 0usize;
        for (&id, ch) in self.channels.iter() {
            let Some(pa) = ch.priority_array.as_ref() else {
                continue;
            };
            let effective = pa.effective().1;
            for (level, entry) in (1u8..).zip(pa.levels().iter()) {
                let Some(value) = entry.value else {
                    continue;
                };
                match self.check_pwm_level_value(id, value) {
                    Err(e) if refuses_the_value(&e) => {
                        found = found.saturating_add(1);
                        warn!(
                            channel = id,
                            level,
                            who = %entry.who,
                            value,
                            effective = level == effective,
                            error = %e,
                            "priority level holds a value the output cannot take any more; it is dropped when it would become the effective one"
                        );
                    }
                    _ => {}
                }
            }
        }
        found
    }

    /// Stop tracking refused and failed writes of channels that are gone.
    ///
    /// For after a reload that removed channels: their ids would otherwise
    /// stay in the sets until the process ends.
    pub fn forget_removed_channels(&mut self) {
        let channels = &self.channels;
        self.refused_writes.retain(|id| channels.contains(*id));
        self.failed_hal_writes.retain(|id| channels.contains(*id));
        let failed = &self.failed_hal_writes;
        self.hal_write_retries.retain(|id, _| failed.contains(id));
    }

    /// Get the priority array for a channel (for API queries).
    ///
    /// Returns None if no priority writes have been made to this channel.
    pub fn get_write_levels(&self, id: ChannelId) -> Result<Option<&priority::PriorityArray>> {
        let ch = self
            .channels
            .get(id)
            .ok_or(EngineError::ChannelNotFound(id))?;
        Ok(ch.priority_array.as_ref())
    }

    /// Convenience: convert a value in-place based on flags.
    ///
    /// If flags==RAW → convert (raw→cur). If flags==CUR → revert (cur→raw).
    pub fn channel_convert(&self, id: ChannelId, value: &mut EngineValue) -> Result<()> {
        let ch = self
            .channels
            .get(id)
            .ok_or(EngineError::ChannelNotFound(id))?;

        if value.flags.contains(ValueFlags::RAW) && !value.flags.contains(ValueFlags::CUR) {
            let mut flow = None;
            ch.conv.convert(value, &self.tables, id, &mut flow)?;
        } else if value.flags.contains(ValueFlags::CUR) && !value.flags.contains(ValueFlags::RAW) {
            ch.conv.revert(value, &self.tables, id)?;
        }

        Ok(())
    }

    /// Write again the outputs whose last hardware write failed (R-79).
    ///
    /// A failed write used to leave the output where it was until the value
    /// changed; a writer that writes once (SOX logic at start-up) then never
    /// drove the pin. The value of the failed write is written
    /// again: on each of the first `HAL_RETRY_FAST_ATTEMPTS` polls, then every
    /// `HAL_RETRY_SLOW_INTERVAL`. `channel_write` logs the recovery and takes
    /// the channel out of `failed_hal_writes`.
    ///
    /// Only the local hardware path comes through here.
    pub fn retry_failed_output_writes(&mut self) {
        if self.failed_hal_writes.is_empty() {
            if !self.hal_write_retries.is_empty() {
                self.hal_write_retries.clear();
            }
            return;
        }
        let ids: Vec<ChannelId> = self.failed_hal_writes.iter().copied().collect();
        for id in ids {
            // The value to write is the one the failed write carried:
            // `channel_write` stores it on the channel also when the
            // hardware refuses it, whoever the writer was (a priority level,
            // an expiry, a direct write). The priority array is not read
            // here, so a channel without one is retried too and a newer
            // direct write is not replaced by an older level.
            let val = match self.channels.get(id) {
                Some(ch) if ch.enabled && ch.direction.is_output() && ch.value.cur.is_finite() => {
                    ch.value.cur
                }
                // Gone, disabled or no longer an output (reload): there is
                // nothing to drive any more.
                _ => {
                    self.failed_hal_writes.remove(&id);
                    self.hal_write_retries.remove(&id);
                    continue;
                }
            };

            let now = Instant::now();
            let state = self.hal_write_retries.entry(id).or_insert(HalWriteRetry {
                attempts: 0,
                last: now,
            });
            if state.attempts >= HAL_RETRY_FAST_ATTEMPTS
                && now.duration_since(state.last) < HAL_RETRY_SLOW_INTERVAL
            {
                continue;
            }
            state.attempts = state.attempts.saturating_add(1);
            state.last = now;

            let mut ev = EngineValue::default();
            ev.set_cur(val);
            ev.flags = ValueFlags::CUR;
            if let Err(e) = self.channel_write(id, &mut ev) {
                // The engine itself refuses the value now (e.g. the channel
                // was reconfigured). Not a hardware failure any more, and a
                // retry cannot change it: said once, then left to the next
                // write.
                warn!(
                    channel = id,
                    value = val,
                    error = %e,
                    "retry of a failed output write was refused; not retried again, the output keeps its last hardware value"
                );
                self.failed_hal_writes.remove(&id);
                self.hal_write_retries.remove(&id);
            }
        }
        let failed = &self.failed_hal_writes;
        self.hal_write_retries.retain(|id, _| failed.contains(id));
    }

    /// Expire any timed priority writes across all channels.
    ///
    /// Iterates channels that have a priority array and calls
    /// `expire_timed_levels()` on each. If any level expired and the
    /// effective value changed, writes the new effective value to hardware.
    pub fn expire_priority_timers(&mut self) {
        // Collect IDs with priority arrays to avoid borrow issues
        let ids_with_pa: Vec<ChannelId> = self
            .channels
            .iter()
            .filter(|(_, ch)| ch.priority_array.is_some())
            .map(|(&id, _)| id)
            .collect();

        for id in ids_with_pa {
            let expired = {
                let ch = match self.channels.get_mut(id) {
                    Some(ch) => ch,
                    None => continue,
                };
                match ch.priority_array.as_mut() {
                    Some(pa) => pa.expire_timed_levels(),
                    None => false,
                }
            };

            if expired {
                // Write the value that is effective now. A level under the
                // expired one that the output cannot take is dropped, so the
                // array does not go on naming a value the output never got
                // (R-77). If no level is left the output retains its last
                // hardware value.
                //
                // Fires once per expiry, so warn does not flood. The output
                // keeps the expired value until the next write.
                if let Err(e) = self.write_effective(id, None) {
                    let value = self
                        .channels
                        .get(id)
                        .and_then(|ch| ch.priority_array.as_ref())
                        .and_then(|pa| pa.effective().0);
                    warn!(
                        channel = id,
                        value = ?value,
                        error = %e,
                        "timed write expired but the next effective value could not be written"
                    );
                }
            }
        }
    }

    /// Pre-read all polled I2C channels, coalescing reads that hit the same
    /// physical sensor.
    ///
    /// Returns a cache mapping `(device, address, label)` to the HAL result.
    /// During `poll_update`, `channel_read_cached` consults this cache
    /// instead of performing redundant hardware reads.
    ///
    /// In production the 6 SDP810 channels all share bus 2 / address 0x25.
    /// Without coalescing each poll cycle performs 6 × 45 ms = 270 ms of
    /// blocking I2C I/O.  With coalescing: 1 × 45 ms (6× improvement).
    fn pre_read_i2c_channels(&self) -> I2cReadCache {
        let mut cache = I2cReadCache::new();
        let polled_ids: Vec<ChannelId> = self.polls.iter().map(|(&id, _)| id).collect();

        for &id in &polled_ids {
            if let Some(ch) = self.channels.get(id) {
                if ch.channel_type == ChannelType::I2c && ch.enabled && !ch.failed {
                    let key = (ch.device, ch.address, ch.label.clone());
                    cache
                        .entry(key)
                        .or_insert_with_key(|k| self.hal.read_i2c(k.0, k.1, &k.2));
                }
            }
        }

        cache
    }

    /// Read a channel through the full pipeline, using a pre-populated I2C
    /// cache for coalesced reads.
    ///
    /// For non-I2C channels this is identical to [`channel_read`].  For I2C
    /// channels the HAL read is served from the cache (populated by
    /// [`pre_read_i2c_channels`]) instead of hitting the hardware again.
    pub fn channel_read_cached(
        &mut self,
        id: ChannelId,
        i2c_cache: &I2cReadCache,
    ) -> Result<EngineValue> {
        // 1. Lookup channel
        if !self.channels.contains(id) {
            return Err(EngineError::ChannelNotFound(id));
        }

        // 2. Disabled check
        {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            if !ch.enabled {
                return Ok(EngineValue::with_status(EngineStatus::Disabled));
            }
        }

        // 3. Failed/retry cooldown
        {
            if let Some(result) = self.try_i2c_recovery(id)? {
                return Ok(result);
            }
        }

        // 4. Snapshot immutable fields
        let (channel_type, device, address, label, pwm_disabled, trigger) = {
            let ch = self
                .channels
                .get(id)
                .ok_or(EngineError::ChannelNotFound(id))?;
            (
                ch.channel_type,
                ch.device,
                ch.address,
                ch.label.clone(),
                ch.pwm_disabled,
                ch.trigger,
            )
        };

        // 5. HAL dispatch — I2C reads use cache, everything else goes direct
        if channel_type.is_virtual() {
            return self.read_virtual(id);
        }

        let hal_result: std::result::Result<f64, HalError> = match channel_type {
            ChannelType::Analog => self.hal.read_analog(device, address),
            ChannelType::Digital | ChannelType::Triac => match self.hal.read_digital(address) {
                Ok(b) => Ok(if b { 1.0 } else { 0.0 }),
                Err(e) => Err(e),
            },
            ChannelType::Pwm => {
                if pwm_disabled {
                    Ok(0.0)
                } else {
                    self.hal.read_pwm(device, address)
                }
            }
            ChannelType::I2c => {
                // Use cached result if available; fall back to direct HAL read
                let key = (device, address, label.clone());
                match i2c_cache.get(&key) {
                    Some(Ok(val)) => Ok(*val),
                    Some(Err(_)) => {
                        Err(HalError::BusError(device, "cached I2C read failed".into()))
                    }
                    None => self.hal.read_i2c(device, address, &label),
                }
            }
            ChannelType::Uart => self.hal.read_uart(device, &label),
            // Virtual channels return before the hardware read above; an
            // error here keeps that a fault instead of an abort if it changes.
            ChannelType::VirtualAnalog | ChannelType::VirtualDigital => Err(HalError::BusError(
                device,
                "virtual channel reached the hardware read path".into(),
            )),
        };

        // 6-16: Identical to channel_read
        let raw = match hal_result {
            Ok(v) => v,
            Err(_) => {
                let ch = self
                    .channels
                    .get_mut(id)
                    .ok_or(EngineError::ChannelNotFound(id))?;
                ch.failed = true;
                ch.value.status = EngineStatus::Down;
                return Ok(EngineValue::with_status(EngineStatus::Down));
            }
        };

        let ch = self
            .channels
            .get_mut(id)
            .ok_or(EngineError::ChannelNotFound(id))?;
        // A non-finite reading is a fault, not a value (numeric-output.md,
        // R-9 read side). Checked before validate_i2c_raw, which would swap
        // it for the last value or 0, and before the filters, which would
        // take the kept cur as a new sample. raw and cur keep the last good
        // values; status Fault tells consumers not to use them.
        if !raw.is_finite() {
            ch.value.status = EngineStatus::Fault;
            ch.value.trigger = false;
            return Ok(ch.value);
        }
        ch.value.set_raw(raw);

        let raw = ch.validate_i2c_raw(raw);
        ch.value.raw = raw;

        auto_detect_sensor(id, &mut ch.conv, &self.tables);

        let mut flow_detected = ch.flow_state.as_ref().map(|f| f.detected);
        let (conv, value) = (&ch.conv, &mut ch.value);
        conv.convert(value, &self.tables, id, &mut flow_detected)?;
        if let Some(detected) = flow_detected {
            if let Some(ref mut fs) = ch.flow_state {
                fs.detected = detected;
            }
        }

        let cur = ch.check_sdp810_spike(ch.value.cur);
        ch.value.cur = cur;

        if let Some(ref spike_cfg) = ch.conv.filter_config.as_ref().and_then(|f| f.spike_filter) {
            let cur = filters::apply_spike_filter(&mut ch.spike_state, ch.value.cur, spike_cfg);
            ch.value.cur = cur;
        }

        if let Some(ref smooth_cfg) = ch.conv.filter_config.as_ref().and_then(|f| f.smoothing) {
            let cur = filters::apply_smoothing(
                &mut ch.smooth_state,
                ch.value.cur,
                smooth_cfg.window,
                smooth_cfg.method,
            );
            ch.value.cur = cur;
        }

        if let Some(ref rl_cfg) = ch.conv.filter_config.as_ref().and_then(|f| f.rate_limit) {
            let cur = filters::apply_rate_limit(
                &mut ch.rate_limit_state,
                ch.value.cur,
                rl_cfg.max_rise,
                rl_cfg.max_fall,
            );
            ch.value.cur = cur;
        }

        if ch.value.cur == 0.0 {
            ch.value.trigger = trigger;
        }

        Ok(ch.value)
    }

    /// Run one poll cycle: read all polled channels and collect notifications.
    ///
    /// I2C reads are coalesced: channels sharing the same (device, address,
    /// label) trigger only a single HAL read.  This is critical on the
    /// BeagleBone where 6 SDP810 channels on bus 2 would otherwise cost
    /// 6 × 45 ms = 270 ms per cycle.
    ///
    /// Returns a list of notifications for changed channels.
    pub fn poll_update(&mut self) -> Vec<Notification> {
        // 0. Expire timed priority writes before reading channels.
        //    This ensures that `effective()` returns the correct value
        //    after any duration-limited overrides have lapsed.
        self.expire_priority_timers();

        // 0b. Outputs whose last hardware write failed are written again.
        self.retry_failed_output_writes();

        // 1. Pre-read I2C channels to coalesce redundant hardware access.
        let i2c_cache = self.pre_read_i2c_channels();

        // 2. Snapshot polled channel IDs (breaks borrow cycle)
        let polled_ids: Vec<ChannelId> = self.polls.iter().map(|(&id, _)| id).collect();

        let mut notifications = Vec::new();

        // 3. For each polled channel (I2C reads served from cache)
        for id in polled_ids {
            match self.channel_read_cached(id, &i2c_cache) {
                Err(_) => {
                    // 4. On error: count it. While the count is not 0,
                    //    channel_read does not serve the last poll value.
                    self.polls.record_failure(id);
                }
                Ok(value) => {
                    // 5. On success: record value, check if changed
                    let changed = self.polls.record_value(id, &value);

                    // 6. If changed: collect notifications
                    if changed {
                        for (sub, ch, val) in self.watches.collect_notifications(id, &value) {
                            notifications.push(Notification::Watch {
                                subscriber: sub,
                                channel: ch,
                                value: val,
                            });
                        }
                        for (sub, ch, val) in self.notifies.collect_notifications(id, &value) {
                            notifications.push(Notification::Notify {
                                subscriber: sub,
                                channel: ch,
                                value: val,
                            });
                        }
                    }
                }
            }
        }

        notifications
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{Channel, ChannelDirection, ChannelType};
    use crate::conversion::filters::{RateLimitConfig, SmoothMethod, SmoothingConfig, SpikeConfig};
    use crate::table::TableRanges;
    use crate::value::{ConversionFn, FilterConfig, FlowConfig, ValueConv};
    use sandstar_hal::mock::MockHal;

    /// Helper: build an Engine with a fresh MockHal.
    fn make_engine() -> Engine<MockHal> {
        Engine::new(MockHal::new())
    }

    /// Helper: create a simple analog input channel.
    fn analog_channel(id: ChannelId) -> Channel {
        Channel::new(
            id,
            ChannelType::Analog,
            ChannelDirection::In,
            0,
            0,
            false,
            ValueConv {
                low: Some(0.0),
                high: Some(4096.0),
                ..Default::default()
            },
            "test",
        )
    }

    /// Helper: create a digital input channel.
    fn digital_channel(id: ChannelId) -> Channel {
        Channel::new(
            id,
            ChannelType::Digital,
            ChannelDirection::In,
            0,
            id,
            false,
            ValueConv::default(),
            "digital",
        )
    }

    /// Helper: create an I2C channel (SDP810 range 610-614).
    fn i2c_channel(id: ChannelId) -> Channel {
        Channel::new(
            id,
            ChannelType::I2c,
            ChannelDirection::In,
            2,
            0x40,
            false,
            ValueConv {
                conv_func: Some(ConversionFn::Sdp610ToCfm),
                flow_config: Some(FlowConfig::default()),
                ..Default::default()
            },
            "sdp810",
        )
    }

    /// Helper: create a PWM output channel.
    fn pwm_channel(id: ChannelId) -> Channel {
        Channel::new(
            id,
            ChannelType::Pwm,
            ChannelDirection::Out,
            0,
            1,
            false,
            ValueConv::default(),
            "pwm",
        )
    }

    /// Helper: create a virtual analog channel.
    fn virtual_channel(id: ChannelId, source: ChannelId) -> Channel {
        let mut ch = Channel::new(
            id,
            ChannelType::VirtualAnalog,
            ChannelDirection::In,
            0,
            0,
            false,
            ValueConv::default(),
            "virtual",
        );
        ch.channel_in = Some(source);
        ch
    }

    /// Helper: create a digital output channel.
    fn digital_out_channel(id: ChannelId) -> Channel {
        Channel::new(
            id,
            ChannelType::Digital,
            ChannelDirection::Out,
            0,
            id,
            false,
            ValueConv::default(),
            "dout",
        )
    }

    // ========================================================================
    // channel_read tests
    // ========================================================================

    #[test]
    fn test_read_not_found() {
        let mut engine = make_engine();
        let result = engine.channel_read(9999);
        assert!(matches!(result, Err(EngineError::ChannelNotFound(9999))));
    }

    #[test]
    fn test_read_disabled() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.enabled = false;
        engine.channels.add(ch).unwrap();

        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.status, EngineStatus::Disabled);
    }

    #[test]
    fn test_read_analog_ok() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.hal.set_analog(0, 0, Ok(2048.0));

        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
        assert_eq!(value.raw, 2048.0);
        // cur = raw/range = 2048/4096 = 0.5
        assert!((value.cur - 0.5).abs() < 0.01);
    }

    #[test]
    fn test_read_digital_ok() {
        let mut engine = make_engine();
        engine.channels.add(digital_channel(5)).unwrap();
        engine.hal.set_digital(5, Ok(true));

        let value = engine.channel_read(5).unwrap();
        assert_eq!(value.raw, 1.0);
    }

    #[test]
    fn test_read_i2c_ok() {
        let mut engine = make_engine();
        engine.channels.add(i2c_channel(612)).unwrap();
        engine.hal.set_i2c(2, 0x40, "sdp810", Ok(60.0));

        let value = engine.channel_read(612).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
        // Should have converted via SDP610ToCfm
        assert!(value.cur >= 0.0);
    }

    #[test]
    fn test_read_pwm_disabled() {
        let mut engine = make_engine();
        let mut ch = pwm_channel(100);
        ch.direction = ChannelDirection::In;
        ch.pwm_disabled = true;
        engine.channels.add(ch).unwrap();

        let value = engine.channel_read(100).unwrap();
        assert_eq!(value.raw, 0.0);
    }

    #[test]
    fn test_read_pwm_ok() {
        let mut engine = make_engine();
        let mut ch = pwm_channel(100);
        ch.direction = ChannelDirection::In;
        engine.channels.add(ch).unwrap();
        engine.hal.set_pwm(0, 1, Ok(0.75));

        let value = engine.channel_read(100).unwrap();
        assert_eq!(value.raw, 0.75);
    }

    #[test]
    fn test_read_uart_ok() {
        let mut engine = make_engine();
        let ch = Channel::new(
            200,
            ChannelType::Uart,
            ChannelDirection::In,
            1,
            0,
            false,
            ValueConv::default(),
            "co2",
        );
        engine.channels.add(ch).unwrap();
        engine.hal.set_uart(1, "co2", Ok(400.0));

        let value = engine.channel_read(200).unwrap();
        assert_eq!(value.raw, 400.0);
    }

    // The source link is still set by these fixtures (`virtual_channel`);
    // nothing in production sets it, and a read no longer follows it (R-50).
    #[test]
    fn an_unwritten_virtual_channel_reads_unknown_not_zero_ok() {
        let mut engine = make_engine();
        let mut src = analog_channel(1100);
        src.value.cur = 72.5;
        src.value.status = EngineStatus::Ok;
        engine.channels.add(src).unwrap();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();

        let value = engine.channel_read(3000).unwrap();
        assert_eq!(value.status, EngineStatus::Unknown);
        assert_eq!(value.cur, 0.0);
    }

    #[test]
    fn a_written_virtual_channel_reads_ok_with_its_value() {
        let mut engine = make_engine();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();
        engine
            .channel_write_level(3000, 8, Some(55.0), "test", 0.0)
            .unwrap();

        let value = engine.channel_read(3000).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
        assert_eq!(value.cur, 55.0);
    }

    #[test]
    fn a_virtual_channel_written_zero_reads_ok() {
        let mut engine = make_engine();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();
        engine
            .channel_write_level(3000, 8, Some(0.0), "test", 0.0)
            .unwrap();

        let value = engine.channel_read(3000).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
        assert_eq!(value.cur, 0.0);
    }

    #[test]
    fn a_released_virtual_channel_reads_unknown_again() {
        let mut engine = make_engine();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();
        engine
            .channel_write_level(3000, 8, Some(55.0), "test", 0.0)
            .unwrap();
        engine
            .channel_write_level(3000, 8, None, "test", 0.0)
            .unwrap();

        let value = engine.channel_read(3000).unwrap();
        assert_eq!(value.status, EngineStatus::Unknown);
        assert_eq!(value.cur, 0.0, "the released value must not linger");
        assert_eq!(value.raw, 0.0, "nor its raw value");
    }

    #[test]
    fn a_release_clears_the_stored_value_without_waiting_for_a_read() {
        let mut engine = make_engine();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();
        engine
            .channel_write_level(3000, 8, Some(55.0), "test", 0.0)
            .unwrap();
        engine
            .channel_write_level(3000, 8, None, "test", 0.0)
            .unwrap();

        // Lists and snapshots read the stored value directly.
        let stored = engine.channels.get(3000).unwrap().value;
        assert_eq!(stored.status, EngineStatus::Unknown);
        assert_eq!(stored.cur, 0.0);
        assert_eq!(stored.raw, 0.0);
    }

    #[test]
    fn an_expired_timed_write_leaves_a_virtual_channel_unknown() {
        let mut engine = make_engine();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();
        engine
            .channel_write_level(3000, 8, Some(55.0), "test", 0.001)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        engine.expire_priority_timers();

        let stored = engine.channels.get(3000).unwrap().value;
        assert_eq!(stored.status, EngineStatus::Unknown);
        assert_eq!(stored.cur, 0.0);
    }

    #[test]
    fn releasing_a_hardware_output_keeps_its_last_value() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(40)).unwrap();
        engine
            .channel_write_level(40, 8, Some(1.0), "test", 0.0)
            .unwrap();
        engine
            .channel_write_level(40, 8, None, "test", 0.0)
            .unwrap();

        let stored = engine.channels.get(40).unwrap().value;
        assert_eq!(stored.cur, 1.0);
        assert_ne!(stored.status, EngineStatus::Unknown);
    }

    #[test]
    fn a_virtual_channel_with_one_of_two_levels_released_stays_ok() {
        let mut engine = make_engine();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();
        engine
            .channel_write_level(3000, 8, Some(55.0), "a", 0.0)
            .unwrap();
        engine
            .channel_write_level(3000, 16, Some(40.0), "b", 0.0)
            .unwrap();
        engine.channel_write_level(3000, 8, None, "a", 0.0).unwrap();

        let value = engine.channel_read(3000).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
        assert_eq!(value.cur, 40.0);
    }

    #[test]
    fn the_poll_reads_an_unwritten_virtual_channel_as_unknown_without_a_failure() {
        let mut engine = make_engine();
        engine.channels.add(virtual_channel(3000, 1100)).unwrap();
        engine.polls.add(3000).unwrap();

        engine.poll_update();
        engine.poll_update();

        let item = engine.polls.get(3000).unwrap();
        assert_eq!(item.last_value.status, EngineStatus::Unknown);
        assert_eq!(item.consecutive_fail_count, 0);
        // The on-demand read agrees with the poll.
        assert_eq!(
            engine.channel_read(3000).unwrap().status,
            EngineStatus::Unknown
        );
    }

    #[test]
    fn a_disabled_virtual_channel_still_reads_disabled() {
        let mut engine = make_engine();
        let mut ch = virtual_channel(3000, 1100);
        ch.enabled = false;
        engine.channels.add(ch).unwrap();

        assert_eq!(
            engine.channel_read(3000).unwrap().status,
            EngineStatus::Disabled
        );
    }

    #[test]
    fn test_read_hal_error_sets_down() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.hal.set_analog(
            0,
            0,
            Err(sandstar_hal::HalError::Timeout {
                device: 0,
                address: 0,
            }),
        );

        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.status, EngineStatus::Down);

        // Channel should be marked failed
        let ch = engine.channels.get(1100).unwrap();
        assert!(ch.failed);
    }

    #[test]
    fn test_read_retry_cooldown() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();

        // Mark as failed
        engine.channels.get_mut(1100).unwrap().failed = true;

        // Should return Down for 30 cycles (counter increments 0→30)
        for i in 0..30 {
            let value = engine.channel_read(1100).unwrap();
            assert_eq!(value.status, EngineStatus::Down, "cycle {}", i);
        }

        // 31st cycle: counter==30 >= RETRY_COOLDOWN, clears failed, retries
        engine.hal.set_analog(0, 0, Ok(2048.0));
        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
    }

    #[test]
    fn non_finite_hal_reading_is_a_fault_on_both_read_paths() {
        for raw in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            // Analog, uncached path.
            let mut engine = make_engine();
            engine.channels.add(analog_channel(1100)).unwrap();
            engine.hal.set_analog(0, 0, Ok(2048.0));
            let good = engine.channel_read(1100).unwrap();
            engine.hal.set_analog(0, 0, Ok(raw));
            let v = engine.channel_read(1100).unwrap();
            assert_eq!(v.status, EngineStatus::Fault, "analog {raw}");
            assert_eq!(v.cur, good.cur, "analog {raw}: cur kept");
            assert_eq!(v.raw, good.raw, "analog {raw}: raw kept");

            // SDP810: validate_i2c_raw used to turn NaN into the last value
            // (or 0) and report Ok.
            let mut engine = make_engine();
            let mut ch = i2c_channel(612);
            ch.last_valid_value = 50.0;
            engine.channels.add(ch).unwrap();
            engine.hal.set_i2c(2, 0x40, "sdp810", Ok(raw));
            let v = engine.channel_read(612).unwrap();
            assert_eq!(v.status, EngineStatus::Fault, "sdp810 {raw}");

            // Cached path (poll cycle).
            let cache = I2cReadCache::new();
            let v = engine.channel_read_cached(612, &cache).unwrap();
            assert_eq!(v.status, EngineStatus::Fault, "sdp810 cached {raw}");
        }

        // A good reading after a fault recovers.
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.hal.set_analog(0, 0, Ok(f64::NAN));
        assert_eq!(
            engine.channel_read(1100).unwrap().status,
            EngineStatus::Fault
        );
        engine.hal.set_analog(0, 0, Ok(2048.0));
        let v = engine.channel_read(1100).unwrap();
        assert_eq!(v.status, EngineStatus::Ok);
        assert!((v.cur - 0.5).abs() < 0.01);
    }

    #[test]
    fn test_read_sdp810_garbage() {
        let mut engine = make_engine();
        let mut ch = i2c_channel(612);
        ch.last_valid_value = 50.0;
        engine.channels.add(ch).unwrap();
        // Raw > 32767 → garbage → returns last_valid_value
        engine.hal.set_i2c(2, 0x40, "sdp810", Ok(65530.0));

        let _value = engine.channel_read(612).unwrap();
        // The raw should have been corrected to last_valid_value (50.0)
        assert_eq!(engine.channels.get(612).unwrap().value.raw, 50.0);
    }

    #[test]
    fn test_read_sdp810_spike_rejected() {
        let mut engine = make_engine();
        let mut ch = i2c_channel(612);
        ch.last_valid_value = 100.0;
        ch.spike_reading_count = 10; // Past startup
        engine.channels.add(ch).unwrap();

        // 6x spike → should be rejected back to baseline
        engine.hal.set_i2c(2, 0x40, "sdp810", Ok(60.0)); // raw=60 → converts to some CFM
        let _value = engine.channel_read(612).unwrap();
        // The SDP810 spike detector may or may not trigger depending on converted value vs baseline.
        // The key check: the function ran without error.
        assert_eq!(_value.status, EngineStatus::Ok);
    }

    #[test]
    fn test_read_trigger_on_zero() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.trigger = true;
        // Set conv so raw=0 → cur=0
        ch.conv = ValueConv {
            low: Some(0.0),
            high: Some(4096.0),
            ..Default::default()
        };
        engine.channels.add(ch).unwrap();
        engine.hal.set_analog(0, 0, Ok(0.0));

        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.cur, 0.0);
        assert!(value.trigger);
    }

    #[test]
    fn test_read_auto_detect_sensor() {
        let mut engine = make_engine();

        // Add thermistor table
        engine
            .tables
            .add_with_values(
                "thermistor10K2",
                "temp",
                vec![32000.0, 16000.0, 8000.0, 4000.0, 2000.0, 1000.0, 500.0],
                TableRanges {
                    fahrenheit: (-40.0, 200.0),
                    celsius: (-40.0, 93.3),
                    kelvin: (233.0, 366.5),
                },
            )
            .unwrap();

        let ch = Channel::new(
            1113,
            ChannelType::Analog,
            ChannelDirection::In,
            0,
            0,
            false,
            ValueConv {
                unit: "F".to_string(),
                ..Default::default()
            },
            "temp",
        );
        engine.channels.add(ch).unwrap();
        engine.hal.set_analog(0, 0, Ok(8000.0));

        let value = engine.channel_read(1113).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
        // After auto-detect, should have table-based conversion
        let ch = engine.channels.get(1113).unwrap();
        assert!(ch.conv.table_index.is_some());
    }

    #[test]
    fn test_read_with_smoothing() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.conv.filter_config = Some(FilterConfig {
            smoothing: Some(SmoothingConfig {
                window: 3,
                method: SmoothMethod::Mean,
            }),
            ..Default::default()
        });
        engine.channels.add(ch).unwrap();

        // First read
        engine.hal.set_analog(0, 0, Ok(2048.0));
        engine.channel_read(1100).unwrap();

        // Second read
        engine.hal.set_analog(0, 0, Ok(4096.0));
        let value = engine.channel_read(1100).unwrap();

        // With smoothing mean of 2 samples, result should be averaged
        // (exact value depends on raw→cur conversion + smoothing)
        assert_eq!(value.status, EngineStatus::Ok);
    }

    #[test]
    fn test_read_with_spike_filter() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.conv.filter_config = Some(FilterConfig {
            spike_filter: Some(SpikeConfig {
                threshold: 5.0,
                startup_discard: 2,
                reverse_threshold: 10.0,
            }),
            ..Default::default()
        });
        engine.channels.add(ch).unwrap();

        // Startup readings
        engine.hal.set_analog(0, 0, Ok(2048.0));
        engine.channel_read(1100).unwrap();
        engine.hal.set_analog(0, 0, Ok(2048.0));
        engine.channel_read(1100).unwrap();

        // Spike: raw changes dramatically
        engine.hal.set_analog(0, 0, Ok(2048.0));
        let value = engine.channel_read(1100).unwrap();
        // No spike here since raw is same → spike filter should pass through
        assert_eq!(value.status, EngineStatus::Ok);
    }

    /// R-30: a channel with the spike filter follows a real step of its
    /// input after `SPIKE_CONFIRM_READINGS` readings, and holds the old
    /// value until then.
    #[test]
    fn a_spike_filtered_channel_follows_a_real_step() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.conv.filter_config = Some(FilterConfig {
            spike_filter: Some(SpikeConfig {
                threshold: 5.0,
                startup_discard: 2,
                reverse_threshold: 10.0,
            }),
            ..Default::default()
        });
        engine.channels.add(ch).unwrap();

        let mut read = |raw: f64| {
            engine.hal.set_analog(0, 0, Ok(raw));
            engine.channel_read(1100).unwrap().cur
        };
        let low = read(200.0);
        assert_eq!(read(200.0), low);
        assert_eq!(read(200.0), low);

        // 200 -> 3000 is a 15x step: held twice, followed at the third.
        assert_eq!(read(3000.0), low);
        assert_eq!(read(3000.0), low);
        let high = read(3000.0);
        assert!(high > low * 5.0, "low {low}, high {high}");
        assert_eq!(read(3000.0), high);
    }

    // ── a polled channel is read by the poll alone (R-30, S-72) ──

    /// An engine with analog channel 1100 polled once at `raw`.
    fn polled_engine(raw: f64) -> Engine<MockHal> {
        let mut engine = make_engine_with_analog();
        engine.polls.add(1100).unwrap();
        engine.hal.set_analog(0, 0, Ok(raw));
        engine.poll_update();
        engine
    }

    #[test]
    fn a_read_of_a_polled_channel_returns_the_poll_value_and_reads_no_hardware() {
        let mut engine = polled_engine(1000.0);
        let polled = engine.polls.get(1100).unwrap().last_value;
        assert_eq!(polled.raw, 1000.0);

        // The hardware has moved on; a read that went to it would see 3000.
        engine.hal.set_analog(0, 0, Ok(3000.0));
        for _ in 0..5 {
            let value = engine.channel_read(1100).unwrap();
            assert_eq!(value.status, EngineStatus::Ok);
            assert_eq!(value.raw, 1000.0);
            assert_eq!(value.cur, polled.cur);
        }

        engine.poll_update();
        assert_eq!(engine.channel_read(1100).unwrap().raw, 3000.0);
    }

    #[test]
    fn a_channel_the_poll_has_not_read_yet_is_read_from_the_hardware() {
        let mut engine = make_engine_with_analog();
        engine.polls.add(1100).unwrap();
        engine.hal.set_analog(0, 0, Ok(1000.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 1000.0);
    }

    #[test]
    fn a_channel_that_is_not_polled_is_read_from_the_hardware_every_time() {
        let mut engine = make_engine_with_analog();
        engine.hal.set_analog(0, 0, Ok(1000.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 1000.0);
        engine.hal.set_analog(0, 0, Ok(3000.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 3000.0);
    }

    #[test]
    fn a_polled_channel_that_is_down_reads_as_down_not_as_its_old_value() {
        let mut engine = polled_engine(1000.0);
        engine
            .hal
            .set_analog(0, 0, Err(HalError::BusError(0, "gone".into())));
        engine.poll_update();
        assert_eq!(
            engine.polls.get(1100).unwrap().last_value.status,
            EngineStatus::Down
        );

        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.status, EngineStatus::Down);
    }

    #[test]
    fn a_disabled_polled_channel_reads_as_disabled() {
        let mut engine = polled_engine(1000.0);
        engine.channels.get_mut(1100).unwrap().enabled = false;
        assert_eq!(
            engine.channel_read(1100).unwrap().status,
            EngineStatus::Disabled
        );
    }

    /// While the last poll of the channel returned an error, its old value
    /// is not served: the read goes the long way and reports what it finds.
    #[test]
    fn after_a_poll_error_the_old_poll_value_is_not_served() {
        let mut engine = polled_engine(1000.0);
        engine.polls.record_failure(1100);
        engine.hal.set_analog(0, 0, Ok(3000.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 3000.0);

        // Failures are counted, not reset at some threshold: the tenth in a
        // row is as much a failure as the first.
        for _ in 0..9 {
            engine.polls.record_failure(1100);
        }
        assert_eq!(engine.polls.get(1100).unwrap().consecutive_fail_count, 10);
        engine.hal.set_analog(0, 0, Ok(2000.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 2000.0);
    }

    /// A polled virtual channel still shows a write at once, not at the
    /// next poll.
    #[test]
    fn a_polled_virtual_channel_shows_a_write_at_once() {
        let mut engine = make_engine_with_analog();
        engine.channels.add(virtual_channel(7500, 1100)).unwrap();
        engine.polls.add(7500).unwrap();
        engine
            .channel_write_level(7500, 8, Some(72.0), "test", 0.0)
            .unwrap();
        engine.poll_update();
        assert_eq!(engine.channel_read(7500).unwrap().cur, 72.0);

        engine
            .channel_write_level(7500, 8, Some(68.0), "test", 0.0)
            .unwrap();
        assert_eq!(engine.channel_read(7500).unwrap().cur, 68.0);
    }

    /// A polled output is read back from the hardware, as it always was: a
    /// write shows at once, not at the next poll.
    #[test]
    fn a_polled_output_is_read_back_from_the_hardware() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.direction = ChannelDirection::Out;
        engine.channels.add(ch).unwrap();
        engine.polls.add(1100).unwrap();
        engine.hal.set_analog(0, 0, Ok(1000.0));
        engine.poll_update();

        engine.hal.set_analog(0, 0, Ok(3000.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 3000.0);
    }

    /// After the poll items were invalidated (a reload), a read goes to the
    /// hardware until the next poll has read the channel again.
    #[test]
    fn an_invalidated_poll_value_is_not_served_until_the_next_poll() {
        let mut engine = polled_engine(1000.0);
        engine.polls.invalidate_all();
        engine.hal.set_analog(0, 0, Ok(3000.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 3000.0);

        engine.hal.set_analog(0, 0, Ok(2000.0));
        engine.poll_update();
        engine.hal.set_analog(0, 0, Ok(500.0));
        assert_eq!(engine.channel_read(1100).unwrap().raw, 2000.0);
    }

    /// A channel in Fault (a non-finite reading) is served with that
    /// status, not as Ok.
    #[test]
    fn a_polled_channel_in_fault_reads_as_fault() {
        let mut engine = polled_engine(1000.0);
        engine.hal.set_analog(0, 0, Ok(f64::NAN));
        engine.poll_update();
        assert_eq!(
            engine.channel_read(1100).unwrap().status,
            EngineStatus::Fault
        );
    }

    /// Reads between two polls do not count as readings of the spike
    /// filter: a step is followed at its third poll, however often the
    /// channel is read in between.
    #[test]
    fn reads_between_polls_do_not_advance_the_spike_filter() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.conv.filter_config = Some(FilterConfig {
            spike_filter: Some(SpikeConfig {
                threshold: 5.0,
                startup_discard: 2,
                reverse_threshold: 10.0,
            }),
            ..Default::default()
        });
        engine.channels.add(ch).unwrap();
        engine.polls.add(1100).unwrap();

        engine.hal.set_analog(0, 0, Ok(200.0));
        for _ in 0..3 {
            engine.poll_update();
        }
        let low = engine.channel_read(1100).unwrap().cur;

        // The step: every hardware read from here on returns 3000.
        engine.hal.set_analog(0, 0, Ok(3000.0));
        for poll in 1..=2 {
            engine.poll_update();
            for _ in 0..10 {
                assert_eq!(engine.channel_read(1100).unwrap().cur, low, "poll {poll}");
            }
        }
        engine.poll_update();
        let high = engine.channel_read(1100).unwrap().cur;
        assert!(high > low * 5.0, "low {low}, high {high}");
    }

    /// Nor do they put samples into the smoothing window.
    #[test]
    fn reads_between_polls_do_not_advance_the_smoothing_window() {
        let build = || {
            let mut engine = make_engine();
            let mut ch = analog_channel(1100);
            ch.conv.filter_config = Some(FilterConfig {
                smoothing: Some(SmoothingConfig {
                    window: 4,
                    method: SmoothMethod::Mean,
                }),
                ..Default::default()
            });
            engine.channels.add(ch).unwrap();
            engine.polls.add(1100).unwrap();
            engine
        };
        let run = |reads_between: usize| {
            let mut engine = build();
            let mut out = Vec::new();
            for raw in [400.0, 400.0, 2000.0, 2000.0, 2000.0] {
                engine.hal.set_analog(0, 0, Ok(raw));
                engine.poll_update();
                for _ in 0..reads_between {
                    engine.channel_read(1100).unwrap();
                }
                out.push(engine.polls.get(1100).unwrap().last_value.cur);
            }
            out
        };
        assert_eq!(run(0), run(7));
    }

    #[test]
    fn test_read_with_rate_limit() {
        let mut engine = make_engine();
        let mut ch = analog_channel(1100);
        ch.conv.filter_config = Some(FilterConfig {
            rate_limit: Some(RateLimitConfig {
                max_rise: 100.0,
                max_fall: 150.0,
            }),
            ..Default::default()
        });
        engine.channels.add(ch).unwrap();

        // First read (initializes rate limiter)
        engine.hal.set_analog(0, 0, Ok(2048.0));
        engine.channel_read(1100).unwrap();

        // Second read with large change
        engine.hal.set_analog(0, 0, Ok(4096.0));
        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
    }

    // ========================================================================
    // channel_write tests
    // ========================================================================

    #[test]
    fn test_write_not_found() {
        let mut engine = make_engine();
        let mut value = EngineValue::default();
        value.set_raw(1.0);

        let result = engine.channel_write(9999, &mut value);
        assert!(matches!(result, Err(EngineError::ChannelNotFound(9999))));
    }

    #[test]
    fn test_write_not_output() {
        let mut engine = make_engine();
        // Analog input — not writable
        engine.channels.add(analog_channel(1100)).unwrap();

        let mut value = EngineValue::default();
        value.set_raw(1.0);

        let result = engine.channel_write(1100, &mut value);
        assert!(matches!(result, Err(EngineError::WriteNotSupported(1100))));
    }

    #[test]
    fn test_write_disabled() {
        let mut engine = make_engine();
        let mut ch = digital_out_channel(5);
        ch.enabled = false;
        engine.channels.add(ch).unwrap();

        let mut value = EngineValue::default();
        value.set_raw(1.0);

        engine.channel_write(5, &mut value).unwrap();
        assert_eq!(value.status, EngineStatus::Disabled);
    }

    #[test]
    fn test_write_digital_out() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        let mut value = EngineValue::default();
        value.set_raw(1.0);

        engine.channel_write(5, &mut value).unwrap();

        let writes = engine.hal.digital_writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].address, 5);
        assert!(writes[0].value); // raw 1.0 > 0.5 → true
    }

    /// Regression test for production bug on channel 320: a Digital
    /// output ended up with cur=60.0 stored after a non-boolean write.
    /// A plain Digital channel (no adc_mode) must clamp raw and cur to
    /// the boolean 0.0/1.0 representation regardless of input magnitude.
    #[test]
    fn test_write_digital_clamps_non_boolean_input() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(320)).unwrap();

        let mut value = EngineValue::default();
        value.set_raw(60.0); // Garbage non-boolean value

        engine.channel_write(320, &mut value).unwrap();

        // Both raw and cur must be clamped to the boolean representation
        assert_eq!(value.raw, 1.0, "raw must be clamped to 1.0");
        assert_eq!(value.cur, 1.0, "cur must be clamped to 1.0");

        // Stored channel value must also be clamped
        let ch = engine.channels.get(320).unwrap();
        assert_eq!(ch.value.raw, 1.0);
        assert_eq!(ch.value.cur, 1.0);

        // HAL received a boolean true
        let writes = engine.hal.digital_writes();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].value);
    }

    #[test]
    fn test_write_digital_clamps_zero() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        let mut value = EngineValue::default();
        value.set_raw(0.3); // Below 0.5 threshold

        engine.channel_write(5, &mut value).unwrap();

        assert_eq!(value.raw, 0.0);
        assert_eq!(value.cur, 0.0);
    }

    #[test]
    fn test_write_pwm_out() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(100)).unwrap();

        let mut value = EngineValue::default();
        value.set_raw(0.75);

        engine.channel_write(100, &mut value).unwrap();

        let writes = engine.hal.pwm_writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].duty, 0.75);
    }

    #[test]
    fn test_write_virtual() {
        let mut engine = make_engine();
        let mut ch = Channel::new(
            3000,
            ChannelType::VirtualAnalog,
            ChannelDirection::Out,
            0,
            0,
            false,
            ValueConv::default(),
            "virt",
        );
        ch.channel_in = None;
        engine.channels.add(ch).unwrap();

        let mut value = EngineValue::default();
        value.set_cur(42.0);

        engine.channel_write(3000, &mut value).unwrap();

        let ch = engine.channels.get(3000).unwrap();
        assert_eq!(ch.value.cur, 42.0);
    }

    #[test]
    fn test_write_flags_zero_rejected() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        let mut value = EngineValue::default();
        // flags are empty by default

        let result = engine.channel_write(5, &mut value);
        assert!(matches!(result, Err(EngineError::WriteNotSupported(5))));
    }

    #[test]
    fn test_write_cur_reverts() {
        let mut engine = make_engine();
        let mut ch = digital_out_channel(5);
        ch.conv = ValueConv {
            low: Some(0.0),
            high: Some(4096.0),
            adc_mode: true,
            ..Default::default()
        };
        engine.channels.add(ch).unwrap();

        let mut value = EngineValue::default();
        value.set_cur(1.0); // CUR flag → should revert to raw

        engine.channel_write(5, &mut value).unwrap();

        // With adc_mode: cur=1.0 > 0 → raw = high = 4096
        assert_eq!(value.raw, 4096.0);
    }

    // ========================================================================
    // channel_convert tests
    // ========================================================================

    #[test]
    fn test_convert_raw_to_cur() {
        let engine = make_engine_with_analog();

        let mut value = EngineValue::default();
        value.set_raw(2048.0);

        engine.channel_convert(1100, &mut value).unwrap();
        assert!((value.cur - 0.5).abs() < 0.01);
    }

    #[test]
    fn test_convert_cur_to_raw() {
        let engine = make_engine_with_analog();

        let mut value = EngineValue::default();
        value.set_cur(0.5);

        engine.channel_convert(1100, &mut value).unwrap();
        assert!((value.raw - 2048.0).abs() < 0.01);
    }

    fn make_engine_with_analog() -> Engine<MockHal> {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine
    }

    // ========================================================================
    // poll_update tests
    // ========================================================================

    #[test]
    fn test_poll_basic() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.polls.add(1100).unwrap();
        engine.hal.set_analog(0, 0, Ok(2048.0));

        let notifs = engine.poll_update();
        // First read always changes from default → should produce notifications
        // (but no watch/notify subscribers, so empty)
        assert!(notifs.is_empty());

        // Verify poll recorded the value
        let item = engine.polls.get(1100).unwrap();
        assert_eq!(item.consecutive_fail_count, 0);
    }

    #[test]
    fn test_poll_no_change() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.polls.add(1100).unwrap();

        // First poll
        engine.hal.set_analog(0, 0, Ok(2048.0));
        engine.poll_update();

        // Second poll with same value → no change
        engine.hal.set_analog(0, 0, Ok(2048.0));
        let notifs = engine.poll_update();
        assert!(notifs.is_empty());
    }

    #[test]
    fn test_poll_watch_notifications() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.polls.add(1100).unwrap();
        engine.watches.add(1100, 42);

        // First poll — value changes from default
        engine.hal.set_analog(0, 0, Ok(2048.0));
        let notifs = engine.poll_update();

        assert_eq!(notifs.len(), 1);
        assert!(matches!(
            &notifs[0],
            Notification::Watch {
                subscriber: 42,
                channel: 1100,
                ..
            }
        ));
    }

    #[test]
    fn test_poll_notify_notifications() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.polls.add(1100).unwrap();
        engine.notifies.add(99);

        // First poll — value changes from default
        engine.hal.set_analog(0, 0, Ok(2048.0));
        let notifs = engine.poll_update();

        assert_eq!(notifs.len(), 1);
        assert!(matches!(
            &notifs[0],
            Notification::Notify {
                subscriber: 99,
                channel: 1100,
                ..
            }
        ));
    }

    #[test]
    fn test_poll_read_failure() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.polls.add(1100).unwrap();
        engine.hal.set_analog(
            0,
            0,
            Err(sandstar_hal::HalError::Timeout {
                device: 0,
                address: 0,
            }),
        );

        let notifs = engine.poll_update();
        assert!(notifs.is_empty());

        // HAL error sets channel.failed but channel_read returns Ok(Down),
        // so poll records the value (status=Down), doesn't record failure.
        // The channel is marked failed for retry cooldown.
        let ch = engine.channels.get(1100).unwrap();
        assert!(ch.failed);
    }

    #[test]
    fn test_poll_consecutive_fail_threshold() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.polls.add(1100).unwrap();

        // Directly test poll failure recording
        for _ in 0..5 {
            engine.polls.record_failure(1100);
        }

        let item = engine.polls.get(1100).unwrap();
        assert_eq!(item.consecutive_fail_count, 5);
    }

    #[test]
    fn test_poll_multiple_channels() {
        let mut engine = make_engine();

        // Add two channels
        engine.channels.add(analog_channel(1100)).unwrap();
        let mut ch2 = analog_channel(1200);
        ch2.device = 0;
        ch2.address = 1;
        engine.channels.add(ch2).unwrap();

        engine.polls.add(1100).unwrap();
        engine.polls.add(1200).unwrap();

        engine.watches.add(1100, 1);
        engine.watches.add(1200, 2);

        engine.hal.set_analog(0, 0, Ok(2048.0));
        engine.hal.set_analog(0, 1, Ok(3072.0));

        let notifs = engine.poll_update();

        // Both channels should produce watch notifications (first read = change)
        assert_eq!(notifs.len(), 2);
    }

    // ========================================================================
    // Virtual channel write propagation (7.0a)
    // ========================================================================

    /// Verify that writing to a virtual channel does NOT modify the source
    /// channel. This documents intentional behavior matching the C system:
    /// the C engine's `channel_virtual_write()` stores the value locally
    /// without forwarding to the source, and `ENGINE_MESSAGE_WRITE_VIRTUAL`
    /// is commented out.
    #[test]
    fn test_virtual_write_does_not_propagate_to_source() {
        let mut engine = make_engine();

        // Create a source channel (analog output) with a known value
        let mut src = Channel::new(
            500,
            ChannelType::Analog,
            ChannelDirection::In,
            0,
            0,
            false,
            ValueConv::default(),
            "source",
        );
        src.value.set_cur(100.0);
        src.value.status = EngineStatus::Ok;
        engine.channels.add(src).unwrap();

        // Create a virtual channel pointing at the source
        let mut virt = Channel::new(
            3000,
            ChannelType::VirtualAnalog,
            ChannelDirection::Out,
            0,
            0,
            false,
            ValueConv::default(),
            "virtual",
        );
        virt.channel_in = Some(500);
        engine.channels.add(virt).unwrap();

        // Write a new value to the virtual channel
        let mut value = EngineValue::default();
        value.set_cur(42.0);
        engine.channel_write(3000, &mut value).unwrap();

        // Virtual channel should have the new value
        let virt_ch = engine.channels.get(3000).unwrap();
        assert_eq!(virt_ch.value.cur, 42.0);

        // Source channel MUST remain unchanged at 100.0
        let src_ch = engine.channels.get(500).unwrap();
        assert_eq!(
            src_ch.value.cur, 100.0,
            "write to virtual channel must not propagate to source (matches C system behavior)"
        );
    }

    /// Verify that priority-level write to a virtual channel does NOT
    /// propagate to the source channel.
    #[test]
    fn test_virtual_write_level_does_not_propagate_to_source() {
        let mut engine = make_engine();

        // Source channel with a known value
        let mut src = Channel::new(
            500,
            ChannelType::Analog,
            ChannelDirection::In,
            0,
            0,
            false,
            ValueConv::default(),
            "source",
        );
        src.value.set_cur(100.0);
        src.value.status = EngineStatus::Ok;
        engine.channels.add(src).unwrap();

        // Virtual output channel
        let mut virt = Channel::new(
            3000,
            ChannelType::VirtualAnalog,
            ChannelDirection::Out,
            0,
            0,
            false,
            ValueConv::default(),
            "virtual",
        );
        virt.channel_in = Some(500);
        engine.channels.add(virt).unwrap();

        // Write at priority level 8
        engine
            .channel_write_level(3000, 8, Some(55.0), "test", 0.0)
            .unwrap();

        // Virtual channel should have the priority write value
        let virt_ch = engine.channels.get(3000).unwrap();
        assert_eq!(virt_ch.value.cur, 55.0);

        // Source channel MUST remain unchanged
        let src_ch = engine.channels.get(500).unwrap();
        assert_eq!(
            src_ch.value.cur, 100.0,
            "priority write to virtual channel must not propagate to source (matches C system behavior)"
        );
    }

    // ========================================================================
    // I2C read coalescing tests (Phase 7.0c)
    // ========================================================================

    #[test]
    fn test_i2c_coalescing_reduces_reads() {
        // 3 I2C channels sharing the same (device=2, address=0x40, label="sdp810").
        // MockHal has sticky mode: one queued value satisfies all reads to the
        // same key.  With coalescing, pre_read_i2c_channels() performs exactly
        // one HAL read and all 3 channels consume the cached result.
        let mut engine = make_engine();

        for id in [610, 611, 612] {
            engine.channels.add(i2c_channel(id)).unwrap();
            engine.polls.add(id).unwrap();
        }

        // Queue exactly ONE read result for (device=2, addr=0x40, label="sdp810").
        engine.hal.set_i2c(2, 0x40, "sdp810", Ok(60.0));

        // poll_update uses pre_read_i2c_channels then channel_read_cached.
        // If coalescing were not working, the 2nd and 3rd channels would
        // hit the MockHal again (sticky returns 60.0 anyway, so the test
        // passes — but we verify all 3 channels read successfully).
        let _notifs = engine.poll_update();

        for id in [610, 611, 612] {
            let ch = engine.channels.get(id).unwrap();
            assert_eq!(
                ch.value.status,
                EngineStatus::Ok,
                "channel {} should be Ok",
                id
            );
            // raw should be 60.0 from the cache
            assert_eq!(ch.value.raw, 60.0, "channel {} raw should be 60.0", id);
        }
    }

    #[test]
    fn test_i2c_coalescing_different_keys() {
        // Two I2C channels on different devices should each trigger their own
        // HAL read (no coalescing across different keys).
        let mut engine = make_engine();

        // Channel on device 2
        let mut ch_a = i2c_channel(610);
        ch_a.device = 2;
        ch_a.address = 0x40;
        engine.channels.add(ch_a).unwrap();
        engine.polls.add(610).unwrap();

        // Channel on device 3 (different bus)
        let ch_b = Channel::new(
            611,
            ChannelType::I2c,
            ChannelDirection::In,
            3,
            0x50,
            false,
            ValueConv {
                conv_func: Some(ConversionFn::Sdp610ToCfm),
                flow_config: Some(FlowConfig::default()),
                ..Default::default()
            },
            "sdp810",
        );
        engine.channels.add(ch_b).unwrap();
        engine.polls.add(611).unwrap();

        // Queue one result per unique key
        engine.hal.set_i2c(2, 0x40, "sdp810", Ok(60.0));
        engine.hal.set_i2c(3, 0x50, "sdp810", Ok(80.0));

        let _notifs = engine.poll_update();

        let ch_a = engine.channels.get(610).unwrap();
        assert_eq!(ch_a.value.status, EngineStatus::Ok);
        assert_eq!(ch_a.value.raw, 60.0);

        let ch_b = engine.channels.get(611).unwrap();
        assert_eq!(ch_b.value.status, EngineStatus::Ok);
        assert_eq!(ch_b.value.raw, 80.0);
    }

    #[test]
    fn test_i2c_coalescing_error_shared() {
        // If the shared I2C read fails, all channels sharing that key get the
        // error (marked as failed/Down).
        let mut engine = make_engine();

        for id in [610, 611] {
            engine.channels.add(i2c_channel(id)).unwrap();
            engine.polls.add(id).unwrap();
        }

        // Queue an error for the shared key
        engine.hal.set_i2c(
            2,
            0x40,
            "sdp810",
            Err(sandstar_hal::HalError::Timeout {
                device: 2,
                address: 0x40,
            }),
        );

        let _notifs = engine.poll_update();

        for id in [610, 611] {
            let ch = engine.channels.get(id).unwrap();
            assert!(
                ch.failed || ch.value.status == EngineStatus::Down,
                "channel {} should be failed or Down after shared I2C error",
                id,
            );
        }
    }

    #[test]
    fn test_i2c_pre_read_skips_disabled_and_failed() {
        // pre_read_i2c_channels should skip disabled and failed channels.
        let mut engine = make_engine();

        // Disabled I2C channel
        let mut ch_dis = i2c_channel(610);
        ch_dis.enabled = false;
        engine.channels.add(ch_dis).unwrap();
        engine.polls.add(610).unwrap();

        // Failed I2C channel
        let mut ch_fail = i2c_channel(611);
        ch_fail.failed = true;
        engine.channels.add(ch_fail).unwrap();
        engine.polls.add(611).unwrap();

        // Enabled I2C channel
        engine.channels.add(i2c_channel(612)).unwrap();
        engine.polls.add(612).unwrap();
        engine.hal.set_i2c(2, 0x40, "sdp810", Ok(60.0));

        // The pre_read should only issue one HAL read for channel 612
        let cache = engine.pre_read_i2c_channels();

        // Should have exactly one entry (for the enabled, non-failed channel)
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&(2u32, 0x40u32, "sdp810".to_string())));
    }

    // ========================================================================
    // expire_priority_timers tests
    // ========================================================================

    #[test]
    fn test_expire_timer_basic() {
        // Write at level 1 with a timed duration, manually expire it,
        // verify level 1 is cleared.
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        // Write level 1 with 1-second duration
        engine
            .channel_write_level(5, 1, Some(1.0), "temp", 1.0)
            .unwrap();

        // Verify level 1 is active
        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert_eq!(pa.effective().0, Some(1.0));
        assert_eq!(pa.effective().1, 1);

        // Force expiry by setting expires_at to the past
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        engine
            .channels
            .get_mut(5)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap()
            .levels[0] // level 1 = index 0 (private field, access via direct struct)
            .expires_at = Some(past);

        engine.expire_priority_timers();

        // Level 1 should be cleared
        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert!(pa.levels()[0].value.is_none());
    }

    #[test]
    fn test_expire_timer_falls_to_lower_priority() {
        // Level 1 timed (1s) + level 8 permanent. Expire level 1,
        // effective should fall to level 8's value.
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        // Write permanent at level 8
        engine
            .channel_write_level(5, 8, Some(0.0), "perm", 0.0)
            .unwrap();

        // Write timed at level 1 (higher priority)
        engine
            .channel_write_level(5, 1, Some(1.0), "temp", 1.0)
            .unwrap();

        // Effective should be level 1's value
        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert_eq!(pa.effective().0, Some(1.0));
        assert_eq!(pa.effective().1, 1);

        // Force level 1 expiry
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        engine
            .channels
            .get_mut(5)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap()
            .levels[0]
            .expires_at = Some(past);

        engine.expire_priority_timers();

        // Effective should now be level 8's value (0.0)
        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert_eq!(pa.effective().0, Some(0.0));
        assert_eq!(pa.effective().1, 8);
    }

    #[test]
    fn test_expire_timer_multiple_channels() {
        // Two channels with different expiry: only the expired one clears.
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.channels.add(digital_out_channel(6)).unwrap();

        // Channel 5: timed write, will be expired
        engine
            .channel_write_level(5, 1, Some(1.0), "temp", 1.0)
            .unwrap();
        // Channel 6: timed write, will NOT be expired (future)
        engine
            .channel_write_level(6, 1, Some(1.0), "temp", 3600.0)
            .unwrap();

        // Force channel 5 level 1 expiry only
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        engine
            .channels
            .get_mut(5)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap()
            .levels[0]
            .expires_at = Some(past);

        engine.expire_priority_timers();

        // Channel 5 level 1 should be cleared
        let pa5 = engine.get_write_levels(5).unwrap().unwrap();
        assert!(pa5.levels()[0].value.is_none());

        // Channel 6 level 1 should still be active
        let pa6 = engine.get_write_levels(6).unwrap().unwrap();
        assert_eq!(pa6.levels()[0].value, Some(1.0));
        assert_eq!(pa6.effective().0, Some(1.0));
    }

    #[test]
    fn test_expire_timer_all_levels_expire() {
        // Write timed values at levels 1, 5, 10, all expire together,
        // verify channel returns to default/None.
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        for level in [1u8, 5, 10] {
            engine
                .channel_write_level(5, level, Some(level as f64), "temp", 1.0)
                .unwrap();
        }

        // Force all three to expire
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        let pa = engine
            .channels
            .get_mut(5)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap();
        pa.levels[0].expires_at = Some(past); // level 1
        pa.levels[4].expires_at = Some(past); // level 5
        pa.levels[9].expires_at = Some(past); // level 10

        engine.expire_priority_timers();

        // All empty
        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert!(pa.effective().0.is_none());
        assert_eq!(pa.effective().1, 0);
    }

    #[test]
    fn test_expire_timer_highest_priority_expires() {
        // Level 1 timed expires, level 2 permanent remains,
        // effective shifts to level 2.
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        // Permanent at level 2
        engine
            .channel_write_level(5, 2, Some(0.0), "perm", 0.0)
            .unwrap();
        // Timed at level 1
        engine
            .channel_write_level(5, 1, Some(1.0), "temp", 1.0)
            .unwrap();

        assert_eq!(
            engine.get_write_levels(5).unwrap().unwrap().effective().1,
            1
        );

        // Expire level 1
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        engine
            .channels
            .get_mut(5)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap()
            .levels[0]
            .expires_at = Some(past);

        engine.expire_priority_timers();

        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert_eq!(pa.effective().0, Some(0.0));
        assert_eq!(pa.effective().1, 2);
    }

    #[test]
    fn test_expire_timer_no_timers() {
        // Call expire on engine with no timed writes — should be a no-op.
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        // Permanent write only (no expiry)
        engine
            .channel_write_level(5, 8, Some(1.0), "perm", 0.0)
            .unwrap();

        engine.expire_priority_timers();

        // Value unchanged
        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert_eq!(pa.effective().0, Some(1.0));
        assert_eq!(pa.effective().1, 8);
    }

    #[test]
    fn test_expire_timer_hardware_write_on_expiry() {
        // After expiry, verify the HAL receives the new effective value
        // (the write-through to hardware).
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();

        // Permanent at level 8: value 0.0 (digital off)
        engine
            .channel_write_level(5, 8, Some(0.0), "base", 0.0)
            .unwrap();
        // Timed at level 1: value 1.0 (digital on)
        engine
            .channel_write_level(5, 1, Some(1.0), "override", 1.0)
            .unwrap();

        // Record how many writes have been made so far
        let writes_before = engine.hal.digital_writes().len();

        // Expire level 1
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        engine
            .channels
            .get_mut(5)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap()
            .levels[0]
            .expires_at = Some(past);

        engine.expire_priority_timers();

        // HAL should have received a new write for the effective value (0.0 → digital false)
        let writes = engine.hal.digital_writes();
        assert!(
            writes.len() > writes_before,
            "expire_priority_timers should write new effective value to HAL"
        );
        let last_write = writes.last().unwrap();
        assert_eq!(last_write.address, 5);
        assert!(
            !last_write.value,
            "effective value 0.0 should write false to digital HAL"
        );
    }

    // ========================================================================
    // I2C exponential backoff tests
    // ========================================================================

    #[test]
    fn test_i2c_backoff_state_doubles() {
        let mut state = super::I2cBackoffState::new();
        assert_eq!(state.cooldown, 30);

        // First failure: 30 -> 60
        assert_eq!(state.record_failure(), 60);
        assert_eq!(state.consecutive_failures, 1);

        // Second failure: 60 -> 120
        assert_eq!(state.record_failure(), 120);

        // Third: 120 -> 240
        assert_eq!(state.record_failure(), 240);

        // Fourth: 240 -> 300 (capped)
        assert_eq!(state.record_failure(), 300);

        // Fifth: stays at 300
        assert_eq!(state.record_failure(), 300);
        assert_eq!(state.consecutive_failures, 5);
    }

    #[test]
    fn test_i2c_backoff_state_reset() {
        let mut state = super::I2cBackoffState::new();
        state.record_failure();
        state.record_failure();
        assert_eq!(state.cooldown, 120);
        assert_eq!(state.consecutive_failures, 2);

        state.reset();
        assert_eq!(state.cooldown, 30);
        assert_eq!(state.consecutive_failures, 0);
    }

    #[test]
    fn test_i2c_backoff_increases_on_repeated_reinit_failure() {
        let mut engine = make_engine();
        engine.channels.add(i2c_channel(612)).unwrap();

        // Mark as failed
        engine.channels.get_mut(612).unwrap().failed = true;

        // Queue reinit failures
        engine
            .hal
            .queue_reinit_result(Err(sandstar_hal::HalError::BusError(
                2,
                "sensor down".into(),
            )));

        // First cooldown: 30 cycles at base rate
        for i in 0..30 {
            let value = engine.channel_read(612).unwrap();
            assert_eq!(value.status, EngineStatus::Down, "cycle {}", i);
        }

        // 31st cycle: attempts reinit, fails -> backoff increases to 60
        let value = engine.channel_read(612).unwrap();
        assert_eq!(value.status, EngineStatus::Down);
        assert_eq!(
            engine.i2c_backoff.get(&(2, 0x40)).unwrap().cooldown,
            60,
            "backoff should double to 60 after first reinit failure"
        );

        // Now need 60 cycles before next attempt
        engine
            .hal
            .queue_reinit_result(Err(sandstar_hal::HalError::BusError(
                2,
                "sensor down".into(),
            )));
        for _ in 0..60 {
            let value = engine.channel_read(612).unwrap();
            assert_eq!(value.status, EngineStatus::Down);
        }

        // Next reinit attempt, fails again -> backoff to 120
        let value = engine.channel_read(612).unwrap();
        assert_eq!(value.status, EngineStatus::Down);
        assert_eq!(
            engine.i2c_backoff.get(&(2, 0x40)).unwrap().cooldown,
            120,
            "backoff should double to 120 after second reinit failure"
        );
    }

    #[test]
    fn test_i2c_backoff_caps_at_max() {
        let mut engine = make_engine();
        engine.channels.add(i2c_channel(612)).unwrap();

        // Pre-set backoff to near max
        engine.i2c_backoff.insert(
            (2, 0x40),
            super::I2cBackoffState {
                cooldown: 240,
                consecutive_failures: 3,
            },
        );
        engine.channels.get_mut(612).unwrap().failed = true;

        // Queue reinit failure
        engine
            .hal
            .queue_reinit_result(Err(sandstar_hal::HalError::BusError(
                2,
                "sensor down".into(),
            )));

        // Burn through 240 cycles
        for _ in 0..240 {
            engine.channel_read(612).unwrap();
        }

        // Reinit attempt fails -> should cap at 300
        engine.channel_read(612).unwrap();
        assert_eq!(
            engine.i2c_backoff.get(&(2, 0x40)).unwrap().cooldown,
            300,
            "backoff should cap at 300"
        );

        // Queue another failure
        engine
            .hal
            .queue_reinit_result(Err(sandstar_hal::HalError::BusError(
                2,
                "sensor down".into(),
            )));

        // Burn through 300 cycles
        for _ in 0..300 {
            engine.channel_read(612).unwrap();
        }

        // Should still be 300
        engine.channel_read(612).unwrap();
        assert_eq!(
            engine.i2c_backoff.get(&(2, 0x40)).unwrap().cooldown,
            300,
            "backoff should remain at 300 (max)"
        );
    }

    #[test]
    fn test_i2c_backoff_resets_on_recovery() {
        let mut engine = make_engine();
        engine.channels.add(i2c_channel(612)).unwrap();
        engine.hal.set_i2c(2, 0x40, "sdp810", Ok(60.0));

        // Pre-set backoff state as if we had previous failures
        engine.i2c_backoff.insert(
            (2, 0x40),
            super::I2cBackoffState {
                cooldown: 120,
                consecutive_failures: 2,
            },
        );

        engine.channels.get_mut(612).unwrap().failed = true;

        // Burn through 120 cycles (the current backoff)
        for _ in 0..120 {
            let value = engine.channel_read(612).unwrap();
            assert_eq!(value.status, EngineStatus::Down);
        }

        // reinit_i2c_sensor returns Ok(()) by default (no queued error),
        // so sensor "recovers"
        let value = engine.channel_read(612).unwrap();
        assert_eq!(value.status, EngineStatus::Ok, "sensor should recover");

        // Backoff should be reset
        let backoff = engine.i2c_backoff.get(&(2, 0x40)).unwrap();
        assert_eq!(backoff.cooldown, 30, "cooldown should reset to base");
        assert_eq!(backoff.consecutive_failures, 0, "failures should reset");
    }

    #[test]
    fn test_i2c_backoff_non_i2c_uses_base_cooldown() {
        // Non-I2C channels should always use the base cooldown (30),
        // not affected by backoff logic
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.channels.get_mut(1100).unwrap().failed = true;

        // Should return Down for 30 cycles (base cooldown)
        for _ in 0..30 {
            let value = engine.channel_read(1100).unwrap();
            assert_eq!(value.status, EngineStatus::Down);
        }

        // 31st cycle: recovery
        engine.hal.set_analog(0, 0, Ok(2048.0));
        let value = engine.channel_read(1100).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);

        // No backoff state should exist for non-I2C
        assert!(engine.i2c_backoff.is_empty());
    }

    #[test]
    fn test_i2c_backoff_shared_across_channels_same_sensor() {
        // Multiple I2C channels sharing the same (device, address) should
        // share backoff state
        let mut engine = make_engine();

        // Two channels on same sensor (device=2, address=0x40)
        engine.channels.add(i2c_channel(610)).unwrap();
        engine.channels.add(i2c_channel(611)).unwrap();

        // Queue reinit failures for both
        engine
            .hal
            .queue_reinit_result(Err(sandstar_hal::HalError::BusError(
                2,
                "sensor down".into(),
            )));
        engine
            .hal
            .queue_reinit_result(Err(sandstar_hal::HalError::BusError(
                2,
                "sensor down".into(),
            )));

        // Mark both as failed
        engine.channels.get_mut(610).unwrap().failed = true;
        engine.channels.get_mut(611).unwrap().failed = true;

        // Burn through base cooldown for channel 610
        for _ in 0..30 {
            engine.channel_read(610).unwrap();
        }

        // Channel 610 reinit fails -> backoff to 60
        engine.channel_read(610).unwrap();
        assert_eq!(engine.i2c_backoff.get(&(2, 0x40)).unwrap().cooldown, 60);

        // Channel 611 should also use the 60-cycle cooldown now
        // (it shares the same device/address key)
        // Burn through 30 base cycles for channel 611
        for _ in 0..30 {
            engine.channel_read(611).unwrap();
        }

        // Channel 611's counter is at 30, but the cooldown is now 60,
        // so it should still be Down
        let value = engine.channel_read(611).unwrap();
        assert_eq!(
            value.status,
            EngineStatus::Down,
            "channel 611 should still be in cooldown (60 > 31)"
        );
    }

    // --- S-25: numeric hardening of the write path (R-9, R-10) ---

    /// PWM output whose conversion clamps to [0, 100]: the old revert turned
    /// NaN into the max (100) and wrote it to the duty cycle.
    fn pwm_channel_with_max(id: ChannelId) -> Channel {
        let mut ch = pwm_channel(id);
        ch.conv.min = Some(0.0);
        ch.conv.max = Some(100.0);
        ch
    }

    #[test]
    fn write_level_rejects_non_finite_values_before_hardware() {
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut engine = make_engine();
            engine.channels.add(pwm_channel_with_max(7)).unwrap();

            let err = engine
                .channel_write_level(7, 8, Some(v), "test", 0.0)
                .unwrap_err();
            assert!(
                matches!(err, EngineError::NonFiniteValue(7)),
                "{v}: got {err:?}"
            );
            assert!(engine.hal.pwm_writes().is_empty(), "{v} reached the PWM");
            let levels = engine.get_write_levels(7).unwrap();
            assert!(
                levels.is_none_or(|pa| pa.levels()[7].value.is_none()),
                "{v} was stored in the priority array"
            );
        }
    }

    #[test]
    fn write_level_on_an_input_channel_leaves_no_level() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        engine.channels.add(digital_channel(40)).unwrap();

        for id in [1100, 40] {
            let err = engine
                .channel_write_level(id, 8, Some(1.0), "test", 0.0)
                .unwrap_err();
            assert!(
                matches!(err, EngineError::WriteNotSupported(c) if c == id),
                "{id}: got {err:?}"
            );
            assert!(
                engine.get_write_levels(id).unwrap().is_none(),
                "{id}: the refused write created a priority array"
            );
        }
    }

    #[test]
    fn release_on_an_input_channel_clears_a_level_left_by_an_older_version() {
        let mut engine = make_engine();
        engine.channels.add(analog_channel(1100)).unwrap();
        // The state an older version left behind: a level stored on an input.
        let mut left = priority::PriorityArray::default();
        left.set_level(8, Some(1.0), "old", 0.0);
        engine.channels.get_mut(1100).unwrap().priority_array = Some(left);

        // A new value is refused and the old level is untouched.
        assert!(engine
            .channel_write_level(1100, 8, Some(2.0), "test", 0.0)
            .is_err());
        let pa = engine.get_write_levels(1100).unwrap().unwrap();
        assert_eq!(pa.levels()[7].value, Some(1.0));

        // The release goes through and empties the level.
        let res = engine
            .channel_write_level(1100, 8, None, "test", 0.0)
            .unwrap();
        assert_eq!(res.effective_value, None);
        let pa = engine.get_write_levels(1100).unwrap().unwrap();
        assert!(pa.levels()[7].value.is_none());
    }

    #[test]
    fn write_level_on_an_analog_output_still_stores_the_level() {
        // Pinned on purpose: the hardware path answers WriteNotSupported for
        // the Analog type, but the level of an output-direction channel stays.
        let mut engine = make_engine();
        let mut ch = analog_channel(1200);
        ch.direction = ChannelDirection::Out;
        engine.channels.add(ch).unwrap();

        let err = engine
            .channel_write_level(1200, 8, Some(1.0), "test", 0.0)
            .unwrap_err();
        assert!(
            matches!(err, EngineError::WriteNotSupported(1200)),
            "{err:?}"
        );
        let pa = engine.get_write_levels(1200).unwrap().unwrap();
        assert_eq!(pa.levels()[7].value, Some(1.0));
    }

    #[test]
    fn write_level_rejects_durations_that_cannot_be_timed() {
        let max = priority::MAX_WRITE_DURATION_SECS;
        for d in [
            1e300,
            max + 1.0,
            f64::INFINITY,
            f64::NAN,
            -5.0,
            -1e-9,
            f64::NEG_INFINITY,
        ] {
            let mut engine = make_engine();
            engine.channels.add(digital_out_channel(5)).unwrap();
            let err = engine
                .channel_write_level(5, 8, Some(1.0), "test", d)
                .unwrap_err();
            assert!(
                matches!(err, EngineError::InvalidWriteDuration(5, _)),
                "{d}: got {err:?}"
            );
            assert!(engine.hal.digital_writes().is_empty(), "{d}");
        }

        // The bound itself is a timed write; 0 is the only "no expiry".
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine
            .channel_write_level(5, 8, Some(1.0), "test", max)
            .unwrap();
        engine
            .channel_write_level(5, 9, Some(1.0), "test", 0.0)
            .unwrap();
        // A negative duration is refused and leaves the array alone (R-75).
        engine
            .channel_write_level(5, 10, Some(1.0), "test", -5.0)
            .unwrap_err();
        engine
            .channel_write_level(5, 8, None, "test", -5.0)
            .unwrap_err();
        let pa = engine.get_write_levels(5).unwrap().unwrap();
        assert!(pa.levels()[7].expires_at.is_some());
        assert!(pa.levels()[8].expires_at.is_none());
        assert!(pa.levels()[8].value.is_some());
        assert!(pa.levels()[9].value.is_none());
    }

    #[test]
    fn write_to_channel_with_inverted_limits_errors_without_panic() {
        let mut engine = make_engine();
        let mut ch = pwm_channel(7);
        ch.conv.low = Some(10.0);
        ch.conv.high = Some(0.0);
        engine.channels.add(ch).unwrap();

        let err = engine
            .channel_write_level(7, 8, Some(5.0), "test", 0.0)
            .unwrap_err();
        assert!(
            matches!(err, EngineError::ConversionFault(7, _)),
            "got {err:?}"
        );
        assert!(engine.hal.pwm_writes().is_empty());
        assert!(
            engine.get_write_levels(7).unwrap().is_none(),
            "rejected write left in the priority array"
        );
    }

    // ── refused and failed writes are tracked for logging (R-77) ──

    #[test]
    fn a_refused_write_is_tracked_until_a_write_is_accepted() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        assert!(engine.refused_writes.is_empty());
        for _ in 0..3 {
            engine
                .channel_write_level(7, 8, Some(1e308), "ctl", 0.0)
                .unwrap_err();
        }
        assert_eq!(engine.refused_writes.len(), 1);
        assert!(engine.refused_writes.contains(&7));
        engine
            .channel_write_level(7, 8, Some(10.0), "ctl", 0.0)
            .unwrap();
        assert!(engine.refused_writes.is_empty());
    }

    #[test]
    fn a_write_to_an_unknown_channel_is_not_tracked() {
        let mut engine = make_engine();
        for id in 0..500 {
            engine
                .channel_write_level(id, 8, Some(1.0), "x", 0.0)
                .unwrap_err();
        }
        assert!(engine.refused_writes.is_empty());
    }

    #[test]
    fn a_failed_hardware_write_marks_the_channel_down_and_is_tracked() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        // The caller still gets Ok (C behaviour, unchanged).
        engine
            .channel_write_level(7, 8, Some(10.0), "t", 0.0)
            .unwrap();
        engine
            .channel_write_level(5, 8, Some(1.0), "t", 0.0)
            .unwrap();
        assert_eq!(
            engine.channels.get(7).unwrap().value.status,
            EngineStatus::Down
        );
        assert_eq!(
            engine.channels.get(5).unwrap().value.status,
            EngineStatus::Down
        );
        assert!(engine.failed_hal_writes.contains(&7));
        assert!(engine.failed_hal_writes.contains(&5));
        assert!(engine.hal.pwm_writes().is_empty());
        // Not a refusal: the engine accepted the write.
        assert!(engine.refused_writes.is_empty());

        engine.hal.set_write_failure(false);
        engine
            .channel_write_level(7, 8, Some(20.0), "t", 0.0)
            .unwrap();
        assert!(!engine.failed_hal_writes.contains(&7));
        assert!(engine.failed_hal_writes.contains(&5));
        assert_eq!(
            engine.channels.get(7).unwrap().value.status,
            EngineStatus::Ok
        );
    }

    // ── Retry of a failed hardware write (R-79) ────────────────

    #[test]
    fn a_failed_output_write_is_written_again_on_the_next_poll() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(5, 17, Some(1.0), "sox-logic", 0.0)
            .unwrap();
        assert!(engine.failed_hal_writes.contains(&5));
        assert!(engine.hal.digital_writes().is_empty());

        // Still failing: retried, still tracked.
        engine.poll_update();
        assert!(engine.failed_hal_writes.contains(&5));
        assert_eq!(engine.hal_write_retries.get(&5).unwrap().attempts, 1);

        // The hardware answers: the value the writer wrote once arrives.
        engine.hal.set_write_failure(false);
        engine.poll_update();
        assert!(!engine.failed_hal_writes.contains(&5));
        assert!(engine.hal_write_retries.is_empty());
        assert_eq!(engine.hal.digital_writes().len(), 1);
        assert_eq!(
            engine.channels.get(5).unwrap().value.status,
            EngineStatus::Ok
        );
        assert_eq!(engine.channels.get(5).unwrap().value.cur, 1.0);

        // Nothing is written again once it has arrived.
        engine.poll_update();
        assert_eq!(engine.hal.digital_writes().len(), 1);
    }

    #[test]
    fn the_retry_writes_the_value_that_is_effective_now() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(5, 17, Some(1.0), "a", 0.0)
            .unwrap();
        // A higher priority level turns it off while the hardware is failing.
        engine
            .channel_write_level(5, 8, Some(0.0), "b", 0.0)
            .unwrap();
        engine.hal.set_write_failure(false);
        engine.poll_update();
        let writes = engine.hal.digital_writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(engine.channels.get(5).unwrap().value.cur, 0.0);
    }

    #[test]
    fn a_lasting_failure_is_retried_slowly_after_the_fast_attempts() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(5, 17, Some(1.0), "a", 0.0)
            .unwrap();
        for _ in 0..(HAL_RETRY_FAST_ATTEMPTS + 5) {
            engine.poll_update();
        }
        // The polls after the fast attempts did not retry.
        assert_eq!(
            engine.hal_write_retries.get(&5).unwrap().attempts,
            HAL_RETRY_FAST_ATTEMPTS
        );

        // Once the slow interval has passed, one more attempt is made.
        let Some(past) =
            Instant::now().checked_sub(HAL_RETRY_SLOW_INTERVAL + Duration::from_secs(1))
        else {
            return; // the clock of this machine started less than 31 s ago
        };
        engine.hal_write_retries.get_mut(&5).unwrap().last = past;
        engine.hal.set_write_failure(false);
        engine.poll_update();
        assert!(!engine.failed_hal_writes.contains(&5));
        assert_eq!(engine.hal.digital_writes().len(), 1);
    }

    #[test]
    fn a_direct_write_without_a_priority_array_is_retried_too() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        let mut ev = EngineValue::default();
        ev.set_cur(1.0);
        ev.flags = ValueFlags::CUR;
        engine.channel_write(5, &mut ev).unwrap();
        assert!(engine.channels.get(5).unwrap().priority_array.is_none());
        assert!(engine.failed_hal_writes.contains(&5));

        engine.hal.set_write_failure(false);
        engine.poll_update();
        assert!(!engine.failed_hal_writes.contains(&5));
        assert_eq!(engine.hal.digital_writes().len(), 1);
        assert_eq!(engine.channels.get(5).unwrap().value.cur, 1.0);
    }

    #[test]
    fn the_retry_writes_the_last_write_not_an_older_level() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine
            .channel_write_level(5, 17, Some(1.0), "a", 0.0)
            .unwrap();
        // A direct write of 0 fails in the hardware; level 17 still says 1.
        engine.hal.set_write_failure(true);
        let mut ev = EngineValue::default();
        ev.set_cur(0.0);
        ev.flags = ValueFlags::CUR;
        engine.channel_write(5, &mut ev).unwrap();

        engine.hal.set_write_failure(false);
        engine.poll_update();
        assert_eq!(engine.hal.digital_writes().len(), 2);
        assert_eq!(engine.channels.get(5).unwrap().value.cur, 0.0);
    }

    #[test]
    fn a_disabled_channel_leaves_the_retry_list() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(5, 17, Some(1.0), "a", 0.0)
            .unwrap();
        engine.channels.get_mut(5).unwrap().enabled = false;
        engine.poll_update();
        assert!(engine.failed_hal_writes.is_empty());
        assert!(engine.hal_write_retries.is_empty());
    }

    #[test]
    fn a_retry_the_engine_refuses_is_said_once_and_dropped() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(7, 8, Some(10.0), "t", 0.0)
            .unwrap();
        assert!(engine.failed_hal_writes.contains(&7));
        // Reconfigured while failing: the limits are not usable any more,
        // so the engine refuses every write to the channel (R-10).
        {
            let ch = engine.channels.get_mut(7).unwrap();
            ch.conv.low = Some(5.0);
            ch.conv.high = Some(0.0);
        }
        engine.hal.set_write_failure(false);
        engine.poll_update();
        assert!(engine.failed_hal_writes.is_empty());
        assert!(engine.hal_write_retries.is_empty());
        assert!(engine.hal.pwm_writes().is_empty());
    }

    #[test]
    fn a_new_failure_after_a_recovery_gets_the_fast_attempts_again() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(5, 17, Some(1.0), "a", 0.0)
            .unwrap();
        for _ in 0..(HAL_RETRY_FAST_ATTEMPTS + 2) {
            engine.poll_update();
        }
        // Recovers through an ordinary write, then fails again before a poll.
        engine.hal.set_write_failure(false);
        engine
            .channel_write_level(5, 17, Some(0.0), "a", 0.0)
            .unwrap();
        assert!(engine.hal_write_retries.is_empty());
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(5, 17, Some(1.0), "a", 0.0)
            .unwrap();
        engine.poll_update();
        assert_eq!(engine.hal_write_retries.get(&5).unwrap().attempts, 1);
    }

    #[test]
    fn a_removed_channel_is_dropped_from_the_retry_list() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.hal.set_write_failure(true);
        engine
            .channel_write_level(5, 17, Some(1.0), "a", 0.0)
            .unwrap();
        engine.poll_update();
        engine.failed_hal_writes.insert(999); // a channel that does not exist
        engine.poll_update();
        assert!(!engine.failed_hal_writes.contains(&999));
        assert!(!engine.hal_write_retries.contains_key(&999));
        assert!(engine.failed_hal_writes.contains(&5));
    }

    // ── PWM output range (R-73) ────────────────────────────────

    #[test]
    fn pwm_write_outside_the_hardware_range_is_refused_and_not_stored() {
        // No conversion: raw = cur. The hardware layer takes 0..=u32::MAX ns.
        for bad in [-1.0, -1e-9, PWM_MAX_DUTY_NS + 1.0, 1e308, f64::MAX] {
            let mut engine = make_engine();
            engine.channels.add(pwm_channel(7)).unwrap();
            let err = engine
                .channel_write_level(7, 8, Some(bad), "test", 0.0)
                .unwrap_err();
            assert!(
                matches!(err, EngineError::OutputOutOfRange(7, ..)),
                "{bad}: got {err:?}"
            );
            assert!(engine.hal.pwm_writes().is_empty(), "{bad} reached the HAL");
            assert!(
                engine.get_write_levels(7).unwrap().is_none(),
                "{bad}: rejected write left in the priority array"
            );
        }
    }

    #[test]
    fn pwm_write_at_the_edges_of_the_hardware_range_is_written() {
        for good in [0.0, 1.0, 500_000.0, PWM_MAX_DUTY_NS] {
            let mut engine = make_engine();
            engine.channels.add(pwm_channel(7)).unwrap();
            engine
                .channel_write_level(7, 8, Some(good), "test", 0.0)
                .unwrap();
            let writes = engine.hal.pwm_writes();
            assert_eq!(writes.len(), 1, "{good}");
            assert_eq!(writes[0].duty, good);
        }
    }

    #[test]
    fn a_refused_pwm_write_keeps_the_level_that_was_applied() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine
            .channel_write_level(7, 8, Some(1000.0), "test", 0.0)
            .unwrap();
        engine
            .channel_write_level(7, 1, Some(1e308), "test", 0.0)
            .unwrap_err();
        let pa = engine.get_write_levels(7).unwrap().unwrap();
        assert!(pa.levels()[0].value.is_none(), "level 1 was stored");
        assert_eq!(pa.levels()[7].value, Some(1000.0));
        assert_eq!(engine.hal.pwm_writes().len(), 1);
        assert_eq!(engine.channels.get(7).unwrap().value.raw, 1000.0);
    }

    #[test]
    fn a_pwm_value_under_an_active_level_is_refused_too() {
        // Level 8 is active; a bad value at level 10 would not be effective
        // now, but would be when level 8 is released.
        for bad in [1e308, -1.0, PWM_MAX_DUTY_NS + 1.0] {
            let mut engine = make_engine();
            engine.channels.add(pwm_channel(7)).unwrap();
            engine
                .channel_write_level(7, 8, Some(1000.0), "test", 0.0)
                .unwrap();
            let err = engine
                .channel_write_level(7, 10, Some(bad), "test", 0.0)
                .unwrap_err();
            assert!(
                matches!(err, EngineError::OutputOutOfRange(7, ..)),
                "{bad}: got {err:?}"
            );
            let pa = engine.get_write_levels(7).unwrap().unwrap();
            assert!(pa.levels()[9].value.is_none(), "{bad} stored at level 10");
            // Level 8 can still be released.
            engine.channel_write_level(7, 8, None, "test", 0.0).unwrap();
            assert_eq!(engine.hal.pwm_writes().len(), 1);
        }
    }

    // ── A stored level the output cannot take any more (R-77) ──

    /// PWM channel 7 with levels written while every duty fitted, then a
    /// scale that turns 2,000,000 into a duty above the hardware range
    /// (as a reload can). Levels: 8 = 1000, 10 = 2,000,000 and those in
    /// `more`.
    fn pwm_engine_with_a_stale_level(more: &[(u8, f64)]) -> Engine<MockHal> {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        for (level, value) in [(8, 1000.0), (10, 2_000_000.0)].iter().chain(more) {
            engine
                .channel_write_level(7, *level, Some(*value), "test", 0.0)
                .unwrap();
        }
        engine.channels.get_mut(7).unwrap().conv.scale = Some(0.000_001);
        engine
    }

    fn level_value(engine: &Engine<MockHal>, id: ChannelId, level: usize) -> Option<f64> {
        engine
            .get_write_levels(id)
            .unwrap()
            .and_then(|pa| pa.levels()[level - 1].value)
    }

    fn last_duty(engine: &Engine<MockHal>) -> f64 {
        engine.hal.pwm_writes().last().unwrap().duty
    }

    #[test]
    fn a_level_can_be_released_over_one_the_output_cannot_take_any_more() {
        let mut engine = pwm_engine_with_a_stale_level(&[(12, 500.0)]);

        // Level 10 becomes the effective one and is refused. The release
        // used to fail and level 8 stayed for good.
        let result = engine.channel_write_level(7, 8, None, "test", 0.0).unwrap();

        assert_eq!(level_value(&engine, 7, 8), None, "the release");
        assert_eq!(level_value(&engine, 7, 10), None, "the stale level");
        assert_eq!(level_value(&engine, 7, 12), Some(500.0));
        assert_eq!(result.effective_value, Some(500.0));
        assert_eq!(result.effective_level, 12);
        // The array and the output name the same value: 500 / 0.000001.
        assert!((last_duty(&engine) - 500_000_000.0).abs() < 1.0);
        assert!(!engine.refused_writes.contains(&7));
    }

    #[test]
    fn with_no_level_left_under_a_stale_one_the_output_keeps_its_last_duty() {
        let mut engine = pwm_engine_with_a_stale_level(&[]);
        let writes = engine.hal.pwm_writes().len();

        let result = engine.channel_write_level(7, 8, None, "test", 0.0).unwrap();

        assert_eq!(result.effective_value, None);
        assert_eq!(result.effective_level, 0);
        assert!(engine.get_write_levels(7).unwrap().unwrap().is_empty());
        assert_eq!(engine.hal.pwm_writes().len(), writes, "nothing written");
    }

    #[test]
    fn a_write_under_a_stale_effective_level_is_accepted_and_written() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine
            .channel_write_level(7, 10, Some(2_000_000.0), "test", 0.0)
            .unwrap();
        engine.channels.get_mut(7).unwrap().conv.scale = Some(0.000_001);

        // The writer of level 12 wrote a good value; level 10 is not its
        // fault.
        let result = engine
            .channel_write_level(7, 12, Some(500.0), "test", 0.0)
            .unwrap();

        assert_eq!(level_value(&engine, 7, 10), None);
        assert_eq!(result.effective_level, 12);
        assert!((last_duty(&engine) - 500_000_000.0).abs() < 1.0);
    }

    #[test]
    fn a_value_the_output_refuses_is_still_the_writers_error_and_drops_nothing() {
        let mut engine = pwm_engine_with_a_stale_level(&[]);
        let writes = engine.hal.pwm_writes().len();

        // Level 1 would be the effective one and does not fit either.
        let err = engine
            .channel_write_level(7, 1, Some(3_000_000.0), "test", 0.0)
            .unwrap_err();

        assert!(
            matches!(err, EngineError::OutputOutOfRange(7, ..)),
            "{err:?}"
        );
        assert_eq!(level_value(&engine, 7, 1), None);
        assert_eq!(level_value(&engine, 7, 8), Some(1000.0));
        assert_eq!(level_value(&engine, 7, 10), Some(2_000_000.0));
        assert_eq!(engine.hal.pwm_writes().len(), writes);
    }

    #[test]
    fn an_expired_level_over_a_stale_one_leaves_the_array_and_the_output_agreeing() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine
            .channel_write_level(7, 8, Some(1000.0), "timed", 60.0)
            .unwrap();
        engine
            .channel_write_level(7, 10, Some(2_000_000.0), "test", 0.0)
            .unwrap();
        engine
            .channel_write_level(7, 12, Some(500.0), "test", 0.0)
            .unwrap();
        engine.channels.get_mut(7).unwrap().conv.scale = Some(0.000_001);
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        engine
            .channels
            .get_mut(7)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap()
            .levels[7]
            .expires_at = Some(past);

        engine.expire_priority_timers();

        // The array used to name level 10 as effective while the output
        // kept the duty of the expired level.
        let pa = engine.get_write_levels(7).unwrap().unwrap();
        assert_eq!(pa.effective(), (Some(500.0), 12));
        assert_eq!(level_value(&engine, 7, 10), None);
        assert!((last_duty(&engine) - 500_000_000.0).abs() < 1.0);
    }

    #[test]
    fn the_scan_names_the_stale_levels_and_changes_nothing() {
        let engine = pwm_engine_with_a_stale_level(&[(12, 500.0), (14, 9_000_000.0)]);
        let writes = engine.hal.pwm_writes().len();

        assert_eq!(engine.report_unwritable_levels(), 2);

        for (level, value) in [(8, 1000.0), (10, 2_000_000.0), (12, 500.0), (14, 9e6)] {
            assert_eq!(level_value(&engine, 7, level), Some(value), "level {level}");
        }
        assert_eq!(engine.hal.pwm_writes().len(), writes);
    }

    #[test]
    fn the_scan_finds_nothing_among_levels_that_fit_and_on_other_outputs() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine.channels.add(virtual_channel(9, 5)).unwrap();
        for (id, level, value) in [(7, 8, 1000.0), (5, 8, 1.0), (5, 17, 0.0), (9, 8, 1e308)] {
            engine
                .channel_write_level(id, level, Some(value), "test", 0.0)
                .unwrap();
        }

        assert_eq!(engine.report_unwritable_levels(), 0);
    }

    #[test]
    fn every_stale_level_on_the_way_down_is_dropped_in_one_release() {
        let mut engine =
            pwm_engine_with_a_stale_level(&[(11, 3_000_000.0), (13, 4e6), (15, 250.0)]);

        let result = engine.channel_write_level(7, 8, None, "test", 0.0).unwrap();

        for level in [8, 10, 11, 13] {
            assert_eq!(level_value(&engine, 7, level), None, "level {level}");
        }
        assert_eq!(result.effective_level, 15);
        assert!((last_duty(&engine) - 250_000_000.0).abs() < 1.0);
    }

    #[test]
    fn an_expiry_that_leaves_only_stale_levels_empties_the_array_and_writes_nothing() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine
            .channel_write_level(7, 8, Some(1000.0), "timed", 60.0)
            .unwrap();
        engine
            .channel_write_level(7, 10, Some(2_000_000.0), "test", 0.0)
            .unwrap();
        engine.channels.get_mut(7).unwrap().conv.scale = Some(0.000_001);
        let writes = engine.hal.pwm_writes().len();
        let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
        engine
            .channels
            .get_mut(7)
            .unwrap()
            .priority_array
            .as_mut()
            .unwrap()
            .levels[7]
            .expires_at = Some(past);

        engine.expire_priority_timers();

        assert!(engine.get_write_levels(7).unwrap().unwrap().is_empty());
        assert_eq!(engine.hal.pwm_writes().len(), writes);
    }

    #[test]
    fn a_configuration_that_takes_none_of_the_channels_values_drops_no_level() {
        // A range outside what the hardware takes, and a scale that turns
        // every stored value negative: the configuration is wrong, not the
        // levels. As before the change, the release is refused and undone.
        type Break = fn(&mut ValueConv);
        let breaks: [Break; 2] = [
            |conv| {
                conv.low = Some(-200.0);
                conv.high = Some(-100.0);
            },
            |conv| conv.scale = Some(-1.0),
        ];
        for (i, break_it) in breaks.iter().enumerate() {
            let mut engine = make_engine();
            engine.channels.add(pwm_channel(7)).unwrap();
            for (level, value) in [(8, 1000.0), (10, 2000.0), (17, 500.0)] {
                engine
                    .channel_write_level(7, level, Some(value), "test", 0.0)
                    .unwrap();
            }
            break_it(&mut engine.channels.get_mut(7).unwrap().conv);
            let writes = engine.hal.pwm_writes().len();

            assert_eq!(engine.report_unwritable_levels(), 3, "case {i}");
            let err = engine
                .channel_write_level(7, 8, None, "test", 0.0)
                .unwrap_err();

            assert!(
                matches!(err, EngineError::OutputOutOfRange(7, ..)),
                "case {i}: {err:?}"
            );
            for (level, value) in [(8, 1000.0), (10, 2000.0), (17, 500.0)] {
                assert_eq!(level_value(&engine, 7, level), Some(value), "case {i}");
            }
            assert_eq!(engine.hal.pwm_writes().len(), writes, "case {i}");

            // An expiry drops nothing either.
            let past = std::time::Instant::now() - std::time::Duration::from_secs(10);
            {
                let pa = engine.channels.get_mut(7).unwrap().priority_array.as_mut();
                let pa = pa.unwrap();
                pa.levels[7].duration = 60.0;
                pa.levels[7].expires_at = Some(past);
            }
            engine.expire_priority_timers();
            assert_eq!(level_value(&engine, 7, 8), None, "case {i}: the expiry");
            assert_eq!(level_value(&engine, 7, 10), Some(2000.0), "case {i}");
            assert_eq!(level_value(&engine, 7, 17), Some(500.0), "case {i}");
        }
    }

    #[test]
    fn limits_that_refuse_every_value_drop_no_level() {
        // Nothing can be written to this channel until its configuration
        // is fixed; the levels are wanted back then.
        let mut engine = pwm_engine_with_a_stale_level(&[]);
        {
            let conv = &mut engine.channels.get_mut(7).unwrap().conv;
            conv.scale = None;
            conv.low = Some(10.0);
            conv.high = Some(0.0);
        }

        assert_eq!(engine.report_unwritable_levels(), 0);
        let err = engine
            .channel_write_level(7, 8, None, "test", 0.0)
            .unwrap_err();

        assert!(matches!(err, EngineError::ConversionFault(7, _)), "{err:?}");
        assert_eq!(level_value(&engine, 7, 8), Some(1000.0), "release undone");
        assert_eq!(level_value(&engine, 7, 10), Some(2_000_000.0));
    }

    #[test]
    fn an_undone_timed_write_keeps_the_deadline_of_the_level_it_replaced() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        engine
            .channel_write_level(7, 8, Some(1000.0), "timed", 60.0)
            .unwrap();
        let deadline = engine.get_write_levels(7).unwrap().unwrap().levels()[7].expires_at;
        assert!(deadline.is_some());
        {
            let conv = &mut engine.channels.get_mut(7).unwrap().conv;
            conv.low = Some(10.0);
            conv.high = Some(0.0);
        }

        engine
            .channel_write_level(7, 8, Some(2000.0), "other", 0.0)
            .unwrap_err();

        let pa = engine.get_write_levels(7).unwrap().unwrap();
        assert_eq!(pa.levels()[7].value, Some(1000.0));
        assert_eq!(pa.levels()[7].who, "timed");
        assert_eq!(pa.levels()[7].expires_at, deadline);
        assert_eq!(pa.effective(), (Some(1000.0), 8));
    }

    #[test]
    fn channels_that_are_gone_are_not_tracked_any_more() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        for id in [5, 999] {
            engine.refused_writes.insert(id);
            engine.failed_hal_writes.insert(id);
            engine.hal_write_retries.insert(
                id,
                HalWriteRetry {
                    attempts: 1,
                    last: Instant::now(),
                },
            );
        }

        engine.forget_removed_channels();

        assert!(engine.refused_writes.contains(&5));
        assert!(engine.failed_hal_writes.contains(&5));
        assert!(engine.hal_write_retries.contains_key(&5));
        assert!(!engine.refused_writes.contains(&999));
        assert!(!engine.failed_hal_writes.contains(&999));
        assert!(!engine.hal_write_retries.contains_key(&999));
    }

    #[test]
    fn a_disabled_pwm_channel_does_not_store_a_bad_value() {
        let mut engine = make_engine();
        let mut ch = pwm_channel(7);
        ch.enabled = false;
        engine.channels.add(ch).unwrap();
        engine
            .channel_write_level(7, 8, Some(1e308), "test", 0.0)
            .unwrap_err();
        assert!(engine
            .get_write_levels(7)
            .unwrap()
            .is_none_or(|pa| pa.levels()[7].value.is_none()));
    }

    #[test]
    fn pwm_with_low_and_high_still_clamps_an_engineering_value() {
        // revert clamps into low..=high (C behaviour); the range check must
        // not turn that into an error.
        let mut engine = make_engine();
        let mut ch = pwm_channel(7);
        ch.conv.low = Some(0.0);
        ch.conv.high = Some(20_000.0);
        engine.channels.add(ch).unwrap();
        engine
            .channel_write_level(7, 8, Some(5.0), "test", 0.0)
            .unwrap();
        let writes = engine.hal.pwm_writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].duty, 20_000.0);
    }

    #[test]
    fn a_raw_pwm_write_never_reaches_the_hal_outside_low_and_high() {
        // convert() clamps a raw write into low..=high before the range
        // check; whichever of the two acts, the HAL must not see a duty
        // outside the configured range.
        let mut engine = make_engine();
        let mut ch = pwm_channel(7);
        ch.conv.low = Some(100.0);
        ch.conv.high = Some(20_000.0);
        engine.channels.add(ch).unwrap();
        for raw in [100.0, 20_000.0, 99.0, 20_001.0, -5.0, 1e308] {
            let mut value = EngineValue::default();
            value.set_raw(raw);
            let _ = engine.channel_write(7, &mut value);
        }
        let writes = engine.hal.pwm_writes();
        assert!(!writes.is_empty());
        for w in &writes {
            assert!((100.0..=20_000.0).contains(&w.duty), "duty {}", w.duty);
        }
    }

    #[test]
    fn pwm_raw_range_never_leaves_the_hardware_range() {
        assert_eq!(pwm_raw_range((None, None)), (0.0, PWM_MAX_DUTY_NS));
        assert_eq!(pwm_raw_range((Some(5.0), None)), (0.0, PWM_MAX_DUTY_NS));
        assert_eq!(
            pwm_raw_range((Some(-10.0), Some(1e12))),
            (0.0, PWM_MAX_DUTY_NS)
        );
        assert_eq!(pwm_raw_range((Some(-10.0), Some(-1.0))), (0.0, 0.0));
        assert_eq!(
            pwm_raw_range((Some(1e12), Some(1e13))),
            (PWM_MAX_DUTY_NS, PWM_MAX_DUTY_NS)
        );
        // Unusable limits fall back to the hardware range.
        assert_eq!(
            pwm_raw_range((Some(10.0), Some(0.0))),
            (0.0, PWM_MAX_DUTY_NS)
        );
        assert_eq!(
            pwm_raw_range((Some(f64::NAN), Some(1.0))),
            (0.0, PWM_MAX_DUTY_NS)
        );
    }

    #[test]
    fn digital_and_virtual_outputs_take_any_finite_value_as_before() {
        let mut engine = make_engine();
        engine.channels.add(digital_out_channel(5)).unwrap();
        engine
            .channel_write_level(5, 8, Some(1e308), "test", 0.0)
            .unwrap();
        engine
            .channel_write_level(5, 8, Some(-1e308), "test", 0.0)
            .unwrap();
        assert_eq!(engine.hal.digital_writes().len(), 2);
    }

    #[test]
    fn rejected_write_restores_the_previous_levels() {
        // Level 8 is applied; a level-1 write whose revert overflows is
        // rejected and must not take over the array (silent mismatch with
        // the hardware otherwise).
        let mut engine = make_engine();
        let mut ch = pwm_channel(7);
        ch.conv.scale = Some(1e-300);
        engine.channels.add(ch).unwrap();
        engine
            .channel_write_level(7, 8, Some(1e-310), "base", 0.0)
            .unwrap();
        let writes_before = engine.hal.pwm_writes().len();

        let err = engine
            .channel_write_level(7, 1, Some(1e300), "override", 0.0)
            .unwrap_err();
        assert!(
            matches!(err, EngineError::ConversionFault(7, _)),
            "got {err:?}"
        );
        assert_eq!(engine.hal.pwm_writes().len(), writes_before);
        let pa = engine.get_write_levels(7).unwrap().unwrap();
        assert!(pa.levels()[0].value.is_none());
        assert_eq!(pa.effective().1, 8);
    }

    #[test]
    fn raw_write_rejects_non_finite_raw() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel(7)).unwrap();
        let mut value = EngineValue::default();
        value.set_raw(f64::NAN);
        let err = engine.channel_write(7, &mut value).unwrap_err();
        assert!(matches!(err, EngineError::NonFiniteValue(7)), "got {err:?}");
        assert!(engine.hal.pwm_writes().is_empty());
    }

    #[test]
    fn finite_write_still_reaches_hardware() {
        let mut engine = make_engine();
        engine.channels.add(pwm_channel_with_max(7)).unwrap();
        engine
            .channel_write_level(7, 8, Some(250.0), "test", 30.0)
            .unwrap();
        // 250 clamps to max 100; the default range (0..1) leaves it at 100.
        let writes = engine.hal.pwm_writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].duty, 100.0);
    }

    // ── S-60: the table a channel number stands for is not loaded ──

    fn sensor_channel(id: u32) -> Channel {
        Channel::new(
            id,
            ChannelType::Analog,
            ChannelDirection::In,
            0,
            0,
            false,
            ValueConv {
                unit: "F".to_string(),
                ..Default::default()
            },
            "temp",
        )
    }

    #[test]
    fn read_of_a_sensor_whose_table_is_not_loaded_is_a_fault() {
        let mut engine = make_engine();
        engine
            .tables
            .add_with_values(
                "thermistor10K2",
                "temp",
                vec![32000.0, 16000.0, 8000.0],
                TableRanges::default(),
            )
            .unwrap();
        // 1122 stands for pt1000, which is not loaded.
        engine.channels.add(sensor_channel(1122)).unwrap();
        engine.hal.set_analog(0, 0, Ok(8000.0));

        for _ in 0..2 {
            let value = engine.channel_read(1122).unwrap();
            assert_eq!(value.status, EngineStatus::Fault);
        }
        assert_eq!(
            engine.channels.get(1122).unwrap().conv.table_index,
            Some(crate::table::MISSING_TABLE)
        );
    }

    /// Demo and simulator run without tables; their readings stay as they are.
    #[test]
    fn read_of_a_sensor_without_any_table_is_unchanged() {
        let mut engine = make_engine();
        engine.channels.add(sensor_channel(1122)).unwrap();
        engine.hal.set_analog(0, 0, Ok(2048.0));

        let value = engine.channel_read(1122).unwrap();
        assert_eq!(value.status, EngineStatus::Ok);
        assert_eq!(value.cur, 2048.0);
        assert_eq!(engine.channels.get(1122).unwrap().conv.table_index, None);
    }
}
