//! Configuration loader: reads points.csv, tables.csv, table data files,
//! and database.zinc.
//!
//! Builds `ChannelStore` and `TableStore` from the real configuration files
//! used by the production Sandstar system.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use sandstar_engine::channel::{Channel, ChannelDirection, ChannelType};
use sandstar_engine::conversion::auto_detect::auto_detect_preview;
use sandstar_engine::conversion::{RateLimitConfig, SmoothMethod, SmoothingConfig, SpikeConfig};
use sandstar_engine::error::EngineError;
use sandstar_engine::table::{TableRanges, TableStore, MISSING_TABLE};
use sandstar_engine::value::{ConversionFn, FilterConfig, FlowConfig, ValueConv};
use sandstar_engine::Engine;
use sandstar_hal::{HalDiagnostics, HalRead, HalWrite};
use tracing::{info, warn};

use crate::zinc::ZincGrid;

/// Load channels from points.csv into the engine.
///
/// CSV format: `channel,label,jumper,type,direction,device,address,trigger`
///
/// Returns the number of channels loaded.
pub fn load_points<H: HalRead + HalWrite + HalDiagnostics>(
    engine: &mut Engine<H>,
    path: &Path,
) -> Result<usize, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(path)?;
    let mut count = 0;

    for (line_num, line) in content.lines().enumerate() {
        if line_num == 0 || line.trim().is_empty() {
            continue; // skip header
        }

        let fields: Vec<&str> = line.split(',').collect();
        if fields.len() < 7 {
            warn!(line = line_num + 1, "skipping malformed line in points.csv");
            continue;
        }

        let id: u32 = match fields[0].trim().parse() {
            Ok(v) => v,
            Err(_) => {
                warn!(
                    line = line_num + 1,
                    field = fields[0],
                    "invalid channel number"
                );
                continue;
            }
        };

        let label = fields[1].trim();
        let channel_type = parse_channel_type(fields[3].trim());
        let direction = parse_direction(fields[4].trim());
        let device: u32 = fields[5].trim().parse().unwrap_or(0);
        let address: u32 = fields[6].trim().parse().unwrap_or(0);
        let trigger = fields.get(7).is_some_and(|s| !s.trim().is_empty());

        let mut conv = ValueConv::default();
        // Auto-assign conversion function for I2C channels
        if channel_type == ChannelType::I2c {
            conv.conv_func = ConversionFn::from_channel_id(id);
        }

        let ch = Channel::new(
            id,
            channel_type,
            direction,
            device,
            address,
            trigger,
            conv,
            label,
        );

        match engine.channels.add(ch) {
            Ok(()) => count += 1,
            Err(EngineError::DuplicateChannel(_)) => {
                // Points.csv has multiple sensor types per physical input;
                // only the first one is loaded (the rest are selected via database.zinc)
            }
            Err(e) => warn!(channel = id, err = %e, "failed to add channel"),
        }
    }

    info!(count, path = %path.display(), "loaded channels from points.csv");
    Ok(count)
}

/// Find a table data file: `table_dir/<file name>` first (unchanged
/// behavior for every table found there), then the `tables.csv` path as
/// written. Returns `None` when neither exists.
fn resolve_table_path(table_dir: &Path, csv_path: &str) -> Option<std::path::PathBuf> {
    let csv_path = Path::new(csv_path);
    let by_name = csv_path
        .file_name()
        .map(|name| table_dir.join(name))
        .filter(|p| p.is_file());
    by_name.or_else(|| Some(csv_path.to_path_buf()).filter(|p| p.is_file()))
}

/// A table that `load_tables` did not load, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedTable {
    /// Line in tables.csv (1-based).
    pub line: usize,
    /// Table name from the first column (may be empty on a malformed line).
    pub name: String,
    pub reason: String,
}

impl std::fmt::Display for SkippedTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (line {}): {}", self.name, self.line, self.reason)
    }
}

/// What `load_tables` did: how many tables went in and which did not (R-63).
///
/// A table is loaded whole or not at all. Start-up carries on with the
/// tables that loaded; a reload treats any skipped table as a failure.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TableLoadReport {
    pub loaded: usize,
    pub skipped: Vec<SkippedTable>,
}

impl TableLoadReport {
    /// The skipped tables on one line, for an error message.
    pub fn skipped_summary(&self) -> String {
        self.skipped
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// A range column of tables.csv. Empty means "no range for this unit"
/// (voltage and current tables leave the Celsius and Kelvin columns empty)
/// and reads as 0. Anything else must be a finite number.
fn parse_range_field(field: &str) -> Option<f64> {
    let trimmed = field.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Load lookup tables from tables.csv and their data files.
///
/// CSV format: `name,description,path,unit_type,range_F_min,range_F_max,...,tag`
///
/// The `path` column points to the table data file on the target system.
/// We search for the file by name in `table_dir` first; if it is not there,
/// the `path` column itself is tried (SAHA-9: on the device a table that
/// only exists at its `tables.csv` path was reported as missing).
///
/// `Err` only when tables.csv itself cannot be read. A table that cannot be
/// loaded is left out and listed in the report; the others still load.
pub fn load_tables(
    tables: &mut TableStore,
    csv_path: &Path,
    table_dir: &Path,
) -> Result<TableLoadReport, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(csv_path)?;
    let mut report = TableLoadReport::default();

    for (line_num, line) in content.lines().enumerate() {
        if line_num == 0 || line.trim().is_empty() {
            continue; // skip header
        }
        let line_no = line_num + 1;

        let fields: Vec<&str> = line.split(',').collect();
        let name = fields.first().map_or("", |f| f.trim()).to_string();
        match load_one_table(tables, &fields, table_dir) {
            Ok(()) => report.loaded += 1,
            Err(reason) => {
                warn!(line = line_no, table = %name, %reason, "table not loaded");
                report.skipped.push(SkippedTable {
                    line: line_no,
                    name,
                    reason,
                });
            }
        }
    }

    info!(
        count = report.loaded,
        skipped = report.skipped.len(),
        path = %csv_path.display(),
        "loaded tables"
    );
    Ok(report)
}

/// Load the table of one tables.csv line. `Err` is the reason it was left out.
fn load_one_table(
    tables: &mut TableStore,
    fields: &[&str],
    table_dir: &Path,
) -> Result<(), String> {
    let [_name, _desc, remote_path, unit_type, f_min, f_max, c_min, c_max, k_min, k_max, tag, ..] =
        fields
    else {
        return Err(format!("{} fields, 11 expected", fields.len()));
    };
    let remote_path = remote_path.trim();
    let tag = tag.trim();
    if tag.is_empty() {
        return Err("empty tag".to_string());
    }

    // The second of two tables with one tag could never be reached: tables
    // are found by tag, first match.
    if tables.find_by_tag(tag).is_some() {
        return Err(format!("tag {tag:?} is already used by an earlier table"));
    }

    let range = |column: &str, field: &str| {
        parse_range_field(field)
            .ok_or_else(|| format!("{column} is not a number: {:?}", field.trim()))
    };
    let ranges = TableRanges {
        fahrenheit: (range("range_F_min", f_min)?, range("range_F_max", f_max)?),
        celsius: (range("range_C_min", c_min)?, range("range_C_max", c_max)?),
        kelvin: (range("range_K_min", k_min)?, range("range_K_max", k_max)?),
    };

    let Some(local_path) = resolve_table_path(table_dir, remote_path) else {
        // Find the data file locally: extract filename from remote path
        let filename = Path::new(remote_path)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("");
        return Err(format!(
            "data file not found at {} or {remote_path}",
            table_dir.join(filename).display()
        ));
    };

    let values =
        load_table_values(&local_path).map_err(|e| format!("{}: {e}", local_path.display()))?;
    if values.len() < 2 {
        return Err(format!(
            "{} has {} values, at least 2 needed",
            local_path.display(),
            values.len()
        ));
    }

    tables
        .add_with_values(tag, unit_type.trim(), values, ranges)
        .map_err(|e| e.to_string())
}

/// Load table data values from a text file (one f64 per line).
///
/// A line that is not a number fails the whole file: leaving the line out
/// would change the number of steps and move every point of the curve.
fn load_table_values(path: &Path) -> Result<Vec<f64>, String> {
    let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut values = Vec::new();

    for (index, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed.parse::<f64>() {
            Ok(v) => values.push(v),
            Err(_) => {
                let shown: String = trimmed.chars().take(40).collect();
                return Err(format!("line {} is not a number: {shown:?}", index + 1));
            }
        }
    }

    Ok(values)
}

/// Set up poll list: add all input channels to the poll list.
pub fn setup_polls<H: HalRead + HalWrite + HalDiagnostics>(engine: &mut Engine<H>) -> usize {
    let input_ids: Vec<u32> = engine
        .channels
        .iter()
        .filter(|(_, ch)| !ch.direction.is_output() && ch.enabled)
        .map(|(&id, _)| id)
        .collect();

    let mut count = 0;
    for id in input_ids {
        if engine.polls.add(id).is_ok() {
            count += 1;
        }
    }

    info!(count, "set up poll list");
    count
}

/// Build a tag→table_index mapping for auto-detection.
///
/// Maps sensor type tags (e.g., "thermistor10K2") to the table index
/// in the TableStore, so channels can find their lookup table.
pub fn build_tag_table_map(tables: &TableStore) -> HashMap<String, usize> {
    let mut map = HashMap::new();
    for i in 0..1000 {
        if let Some(item) = tables.get(i) {
            map.insert(item.tag.clone(), i);
        }
    }
    map
}

/// Load channel configuration from database.zinc into the engine.
///
/// For physical channels: calls `update_metadata()` on existing channels
/// that were previously loaded from points.csv.
/// For virtual channels: creates new `Channel` entries directly.
///
/// Returns the number of channels successfully configured.
pub fn load_database<H: HalRead + HalWrite + HalDiagnostics>(
    engine: &mut Engine<H>,
    path: &Path,
) -> Result<usize, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(path)?;
    let grid = ZincGrid::parse(&content)?;
    let mut count = 0;

    for row in 0..grid.row_count() {
        // 1. Read channel number — skip rows without a valid channel (device header rows)
        let channel_id = grid.integer(row, "channel", -1);
        if channel_id < 0 {
            continue;
        }
        let channel_id = channel_id as u32;

        // 2. Determine enabled state
        let enabled = grid.marker(row, "enabled") && !grid.marker(row, "disabled");

        // 3. Build ValueConv from zinc tags
        let conv = build_value_conv(&grid, row, engine);
        // Loaded anyway so the channel stays visible; the engine faults it
        // instead of panicking in clamp (R-10).
        if let Some(reason) = conv.limits_error() {
            warn!(
                channel = channel_id,
                %reason,
                "invalid conversion limits: channel reads as fault and rejects writes"
            );
        }

        // 4. Get display label
        let label = grid.string(row, "navName", "");

        // 5. Collect all non-null tags from this row for SVM bridge
        let mut tags = std::collections::HashMap::new();
        for col_name in grid.column_names() {
            if !grid.is_null(row, col_name) {
                let val = if grid.marker(row, col_name) {
                    "M".to_string()
                } else {
                    grid.string(row, col_name, "")
                };
                if !val.is_empty() {
                    tags.insert(col_name.clone(), val);
                }
            }
        }

        // 6. Branch: virtual vs physical channel
        if grid.marker(row, "virtualChannel") {
            // --- Virtual channel ---
            let channel_type = if grid.marker(row, "analog") {
                ChannelType::VirtualAnalog
            } else {
                ChannelType::VirtualDigital
            };

            let ch = Channel::new(
                channel_id,
                channel_type,
                ChannelDirection::None,
                u32::MAX,
                u32::MAX,
                false,
                conv,
                &label,
            );

            match engine.channels.add(ch) {
                Ok(()) => {
                    // Virtual channels always get polled
                    let _ = engine.polls.add(channel_id);
                    if let Some(ch) = engine.channels.get_mut(channel_id) {
                        if !enabled {
                            ch.enabled = false;
                        }
                        ch.tags = tags.clone();
                    }
                    count += 1;
                }
                Err(e) => {
                    warn!(channel = channel_id, err = %e, "failed to add virtual channel");
                }
            }
        } else {
            // --- Physical channel (must already exist from points.csv) ---
            if !engine.channels.contains(channel_id) {
                warn!(
                    channel = channel_id,
                    row, "channel in database.zinc not found in points.csv — skipping"
                );
                continue;
            }

            match engine
                .channels
                .update_metadata(channel_id, enabled, conv, &label)
            {
                Ok(()) => {
                    if let Some(ch) = engine.channels.get_mut(channel_id) {
                        ch.tags = tags.clone();
                    }
                    count += 1;
                }
                Err(e) => {
                    warn!(channel = channel_id, err = %e, "failed to update channel metadata");
                    continue;
                }
            }

            // Add to poll list if cur or raw marker is present
            if grid.marker(row, "cur") || grid.marker(row, "raw") {
                let _ = engine.polls.add(channel_id);
            }
        }
    }

    info!(count, path = %path.display(), "loaded channel config from database.zinc");
    Ok(count)
}

/// Result of a granular database.zinc reload.
///
/// Tracks which channels were added, removed, modified, or unchanged
/// so the caller can apply targeted poll list updates instead of
/// clearing and rebuilding the entire poll list.
pub struct GranularLoadResult {
    /// Number of channels whose config was updated (label, conv, tags changed).
    pub modified: usize,
    /// Number of channels that were already up-to-date.
    pub unchanged: usize,
    /// Channel IDs of newly added virtual channels.
    pub added: Vec<u32>,
    /// Channel IDs of virtual channels removed (present in engine but
    /// absent from the new database.zinc).
    pub removed: Vec<u32>,
    /// The set of channel IDs that should be polled according to the new config.
    pub expected_polls: HashSet<u32>,
    /// Per-channel errors (non-fatal).
    pub warnings: Vec<String>,
}

/// Granular reload of database.zinc — diff-based update.
///
/// Unlike [`load_database`], this function:
/// - Updates existing virtual channels in-place instead of failing on duplicates
/// - Tracks which virtual channels were added or removed
/// - Returns the set of expected poll IDs so the caller can diff the poll list
///   without clearing it (preserving runtime state like `last_value` and
///   `unchanged_count`)
/// - Compares channel config fields to distinguish "modified" from "unchanged"
///
/// Physical channels are still updated via `update_metadata()` (which already
/// preserves runtime state like priority_array and current value).
pub fn load_database_granular<H: HalRead + HalWrite + HalDiagnostics>(
    engine: &mut Engine<H>,
    path: &Path,
) -> Result<GranularLoadResult, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(path)?;
    let grid = ZincGrid::parse(&content)?;

    let mut result = GranularLoadResult {
        modified: 0,
        unchanged: 0,
        added: Vec::new(),
        removed: Vec::new(),
        expected_polls: HashSet::new(),
        warnings: Vec::new(),
    };

    // Track which virtual channels appear in the new config so we can
    // detect removals afterwards.
    let mut new_virtual_ids: HashSet<u32> = HashSet::new();

    // Collect existing virtual channel IDs before we start mutating
    let old_virtual_ids: HashSet<u32> = engine
        .channels
        .iter()
        .filter(|(_, ch)| ch.channel_type.is_virtual())
        .map(|(&id, _)| id)
        .collect();

    for row in 0..grid.row_count() {
        // 1. Read channel number — skip rows without a valid channel (device header rows)
        let channel_id = grid.integer(row, "channel", -1);
        if channel_id < 0 {
            continue;
        }
        let channel_id = channel_id as u32;

        // 2. Determine enabled state
        let enabled = grid.marker(row, "enabled") && !grid.marker(row, "disabled");

        // 3. Build ValueConv from zinc tags
        let conv = build_value_conv(&grid, row, engine);
        // Loaded anyway so the channel stays visible; the engine faults it
        // instead of panicking in clamp (R-10).
        if let Some(reason) = conv.limits_error() {
            warn!(
                channel = channel_id,
                %reason,
                "invalid conversion limits: channel reads as fault and rejects writes"
            );
        }

        // 4. Get display label
        let label = grid.string(row, "navName", "");

        // 5. Collect all non-null tags from this row for SVM bridge
        let mut tags = std::collections::HashMap::new();
        for col_name in grid.column_names() {
            if !grid.is_null(row, col_name) {
                let val = if grid.marker(row, col_name) {
                    "M".to_string()
                } else {
                    grid.string(row, col_name, "")
                };
                if !val.is_empty() {
                    tags.insert(col_name.clone(), val);
                }
            }
        }

        // 6. Branch: virtual vs physical channel
        if grid.marker(row, "virtualChannel") {
            // --- Virtual channel ---
            new_virtual_ids.insert(channel_id);
            result.expected_polls.insert(channel_id); // virtual channels always polled

            let channel_type = if grid.marker(row, "analog") {
                ChannelType::VirtualAnalog
            } else {
                ChannelType::VirtualDigital
            };

            if engine.channels.contains(channel_id) {
                // Virtual channel already exists — update in-place
                let changed = if let Some(ch) = engine.channels.get(channel_id) {
                    channel_config_changed(ch, &conv, &label, &tags, enabled)
                } else {
                    false
                };

                if changed {
                    if let Some(ch) = engine.channels.get_mut(channel_id) {
                        ch.conv = conv;
                        ch.label = label.clone();
                        ch.tags = tags;
                        ch.enabled = enabled;
                        ch.channel_type = channel_type;
                    }
                    result.modified += 1;
                } else {
                    result.unchanged += 1;
                }
            } else {
                // New virtual channel — add it
                let ch = Channel::new(
                    channel_id,
                    channel_type,
                    ChannelDirection::None,
                    u32::MAX,
                    u32::MAX,
                    false,
                    conv,
                    &label,
                );

                match engine.channels.add(ch) {
                    Ok(()) => {
                        if let Some(ch) = engine.channels.get_mut(channel_id) {
                            if !enabled {
                                ch.enabled = false;
                            }
                            ch.tags = tags;
                        }
                        result.added.push(channel_id);
                    }
                    Err(e) => {
                        result.warnings.push(format!(
                            "failed to add virtual channel {}: {}",
                            channel_id, e
                        ));
                    }
                }
            }
        } else {
            // --- Physical channel (must already exist from points.csv) ---
            if !engine.channels.contains(channel_id) {
                result.warnings.push(format!(
                    "channel {} in database.zinc not found in points.csv — skipping",
                    channel_id
                ));
                continue;
            }

            // Check if config actually changed before updating.
            //
            // On its first read the engine fills in the table bounds and
            // the range of an auto-detected sensor (auto_detect_sensor), so
            // the channel no longer equals its bare row. It is compared
            // with the row as the engine would complete it as well;
            // otherwise such a channel counts as modified on every reload.
            let changed = if let Some(ch) = engine.channels.get(channel_id) {
                channel_config_changed(ch, &conv, &label, &tags, enabled) && {
                    let mut completed = conv.clone();
                    auto_detect_preview(channel_id, &mut completed, &engine.tables);
                    channel_config_changed(ch, &completed, &label, &tags, enabled)
                }
            } else {
                false
            };

            match engine
                .channels
                .update_metadata(channel_id, enabled, conv, &label)
            {
                Ok(()) => {
                    if let Some(ch) = engine.channels.get_mut(channel_id) {
                        ch.tags = tags;
                    }
                    if changed {
                        result.modified += 1;
                    } else {
                        result.unchanged += 1;
                    }
                }
                Err(e) => {
                    result.warnings.push(format!(
                        "failed to update channel {} metadata: {}",
                        channel_id, e
                    ));
                    continue;
                }
            }

            // Add to expected poll set if cur or raw marker is present
            if grid.marker(row, "cur") || grid.marker(row, "raw") {
                result.expected_polls.insert(channel_id);
            }
        }
    }

    // Detect removed virtual channels: existed before but absent in new config
    for id in &old_virtual_ids {
        if !new_virtual_ids.contains(id) {
            engine.channels.remove(*id).ok();
            result.removed.push(*id);
        }
    }

    info!(
        added = result.added.len(),
        removed = result.removed.len(),
        modified = result.modified,
        unchanged = result.unchanged,
        expected_polls = result.expected_polls.len(),
        path = %path.display(),
        "granular database.zinc reload"
    );

    Ok(result)
}

/// Compare channel config fields to determine if anything changed.
///
/// Compares label, enabled state, conversion parameters (unit, table_index,
/// min/max, low/high, offset/scale, adc_mode), and tags. Does NOT compare
/// runtime state (priority_array, value, filter states, etc.).
fn channel_config_changed(
    ch: &Channel,
    new_conv: &ValueConv,
    new_label: &str,
    new_tags: &HashMap<String, String>,
    new_enabled: bool,
) -> bool {
    if ch.label != new_label {
        return true;
    }
    if ch.enabled != new_enabled {
        return true;
    }
    if ch.tags != *new_tags {
        return true;
    }
    // Compare conversion parameters (the parts that affect behavior)
    if ch.conv.unit != new_conv.unit {
        return true;
    }
    if ch.conv.table_index != new_conv.table_index {
        return true;
    }
    if ch.conv.low != new_conv.low || ch.conv.high != new_conv.high {
        return true;
    }
    if ch.conv.offset != new_conv.offset || ch.conv.scale != new_conv.scale {
        return true;
    }
    if ch.conv.min != new_conv.min || ch.conv.max != new_conv.max {
        return true;
    }
    if ch.conv.adc_mode != new_conv.adc_mode {
        return true;
    }
    // Compare flow config presence and key fields
    match (&ch.conv.flow_config, &new_conv.flow_config) {
        (None, None) => {}
        (Some(_), None) | (None, Some(_)) => return true,
        (Some(old), Some(new)) => {
            if (old.k_factor - new.k_factor).abs() > f64::EPSILON
                || (old.dead_band - new.dead_band).abs() > f64::EPSILON
                || (old.scale_factor - new.scale_factor).abs() > f64::EPSILON
                || old.hysteresis_enabled != new.hysteresis_enabled
                || old.allow_reverse != new.allow_reverse
            {
                return true;
            }
        }
    }
    // Compare filter config
    match (&ch.conv.filter_config, &new_conv.filter_config) {
        (None, None) => {}
        (Some(_), None) | (None, Some(_)) => return true,
        (Some(old), Some(new)) => {
            if old.spike_filter != new.spike_filter
                || old.smoothing != new.smoothing
                || old.rate_limit != new.rate_limit
            {
                return true;
            }
        }
    }
    false
}

/// Build a `ValueConv` from zinc grid tags for a given row.
fn build_value_conv<H: HalRead + HalWrite + HalDiagnostics>(
    grid: &ZincGrid,
    row: usize,
    engine: &Engine<H>,
) -> ValueConv {
    let mut conv = ValueConv::default();

    // --- Core conversion parameters ---
    if !grid.is_null(row, "low") {
        conv.low = Some(grid.number(row, "low", 0.0));
    }
    if !grid.is_null(row, "high") {
        conv.high = Some(grid.number(row, "high", 1.0));
    }
    if !grid.is_null(row, "offset") {
        conv.offset = Some(grid.number(row, "offset", 0.0));
    }
    if !grid.is_null(row, "scale") {
        conv.scale = Some(grid.number(row, "scale", 1.0));
    }

    // min/max: MARKER presence gates the number from minVal/maxVal
    if grid.marker(row, "min") {
        conv.min = Some(grid.number(row, "minVal", 0.0));
    }
    if grid.marker(row, "max") {
        conv.max = Some(grid.number(row, "maxVal", 1.0));
    }

    // Unit (critical for auto-detect)
    conv.unit = grid.string(row, "unit", "");

    // ADC mode: analog + binary markers both present
    if grid.marker(row, "analog") && grid.marker(row, "binary") {
        conv.adc_mode = true;
    }

    // --- Table lookup via legacy marker tags ---
    let known_table_tags = [
        "thermistor2200",
        "thermistor3000",
        "thermistor10K1",
        "thermistor10K2",
        "thermistor10K3",
        "thermistor20K",
        "thermistor100K",
        "pt100",
        "pt500",
        "pt1000",
        "ni1000",
        "range0to10V",
        "range0to5V",
        "range0to20mA",
        "range4to20mA",
        // In tables.csv but not reachable by channel number (S-60).
        "thermistor20K4",
        "thermistor10K2_wts",
    ];
    let mut asked_for_a_table = false;
    for tag in &known_table_tags {
        if grid.marker(row, tag) {
            asked_for_a_table = true;
            if let Some(idx) = engine.tables.find_by_tag(tag) {
                conv.table_index = Some(idx);
                break;
            }
        }
    }
    // The row names a table and none of the named ones is loaded. Without
    // the mark the channel would convert by range scaling, or get a table
    // picked by its channel number, and report a good value (R-63).
    if asked_for_a_table && conv.table_index.is_none() {
        conv.table_index = Some(MISSING_TABLE);
    }

    // --- Flow config (SDP610/SDP810) ---
    let has_flow_tags = !grid.is_null(row, "kFactor")
        || !grid.is_null(row, "deadBand")
        || grid.marker(row, "hysteresis")
        || !grid.is_null(row, "scaleFactor");

    if has_flow_tags {
        let mut flow = FlowConfig::default();

        if !grid.is_null(row, "kFactor") {
            flow.k_factor = grid.number(row, "kFactor", flow.k_factor);
        }
        if !grid.is_null(row, "deadBand") {
            flow.dead_band = grid.number(row, "deadBand", flow.dead_band);
        }
        if !grid.is_null(row, "scaleFactor") {
            flow.scale_factor = grid.number(row, "scaleFactor", flow.scale_factor);
        }
        if grid.marker(row, "hysteresis") {
            flow.hysteresis_enabled = true;
            if !grid.is_null(row, "hystOn") {
                flow.hyst_on = grid.number(row, "hystOn", flow.hyst_on);
            }
            if !grid.is_null(row, "hystOff") {
                flow.hyst_off = grid.number(row, "hystOff", flow.hyst_off);
            }
        }
        if grid.marker(row, "allowReverse") {
            flow.allow_reverse = true;
            if !grid.is_null(row, "reverseThreshold") {
                flow.reverse_threshold =
                    grid.number(row, "reverseThreshold", flow.reverse_threshold);
            }
        }

        conv.flow_config = Some(flow);
    }

    // --- Filter config ---
    let mut filter = FilterConfig::default();
    let mut has_filter = false;

    if grid.marker(row, "spikeFilter") {
        has_filter = true;
        filter.spike_filter = Some(SpikeConfig {
            threshold: grid.number(row, "spikeThreshold", 5.0),
            startup_discard: grid.number(row, "startupDiscard", 8.0) as u32,
            reverse_threshold: grid.number(row, "reverseThreshold", 10.0),
        });
    }

    if grid.marker(row, "smoothing") {
        has_filter = true;
        let method_str = grid.string(row, "smoothMethod", "median");
        let method = match method_str.to_lowercase().as_str() {
            "mean" | "average" => SmoothMethod::Mean,
            "ewma" | "exponential" => SmoothMethod::Ewma,
            _ => SmoothMethod::Median,
        };
        filter.smoothing = Some(SmoothingConfig {
            window: grid.number(row, "smoothWindow", 5.0) as usize,
            method,
        });
    }

    if grid.marker(row, "rateLimit") {
        has_filter = true;
        filter.rate_limit = Some(RateLimitConfig {
            max_rise: grid.number(row, "maxRiseRate", 100.0),
            max_fall: grid.number(row, "maxFallRate", 150.0),
        });
    }

    if has_filter {
        conv.filter_config = Some(filter);
    }

    conv
}

/// Cross-check loaded channels against available hardware subsystems.
///
/// Returns warnings for channels whose hardware is unavailable.
pub fn validate_channels_vs_hardware<H: HalRead + HalWrite + HalDiagnostics>(
    engine: &Engine<H>,
    validation: &sandstar_hal::HalValidation,
) -> Vec<String> {
    let checks: &[(ChannelType, &str)] = &[
        (ChannelType::Analog, "adc"),
        (ChannelType::I2c, "i2c"),
        (ChannelType::Digital, "gpio"),
        (ChannelType::Triac, "gpio"),
        (ChannelType::Pwm, "pwm"),
        (ChannelType::Uart, "uart"),
    ];

    let mut warnings = Vec::new();
    for &(ct, subsystem) in checks {
        if validation.is_available(subsystem) {
            continue;
        }
        let ids: Vec<u32> = engine
            .channels
            .iter()
            .filter(|(_, ch)| ch.enabled && ch.channel_type == ct)
            .map(|(&id, _)| id)
            .collect();
        if ids.is_empty() {
            continue;
        }
        let sample: Vec<String> = ids.iter().take(5).map(|id: &u32| id.to_string()).collect();
        let extra = if ids.len() > 5 {
            format!(" +{} more", ids.len() - 5)
        } else {
            String::new()
        };
        warnings.push(format!(
            "{} {:?} channels loaded but {} hardware not detected (channels: [{}]{})",
            ids.len(),
            ct,
            subsystem,
            sample.join(", "),
            extra
        ));
    }

    // A PWM output without `low` and `high` has no range of its own: any
    // duty up to the hardware limit (about 4.29 s) is written (R-73).
    let mut unbounded: Vec<u32> = engine
        .channels
        .iter()
        .filter(|(_, ch)| {
            ch.enabled
                && ch.channel_type == ChannelType::Pwm
                && ch.direction.is_output()
                && (ch.conv.low.is_none() || ch.conv.high.is_none())
        })
        .map(|(&id, _)| id)
        .collect();
    unbounded.sort_unstable();
    if !unbounded.is_empty() {
        let sample: Vec<String> = unbounded.iter().take(5).map(|id| id.to_string()).collect();
        let extra = if unbounded.len() > 5 {
            format!(" +{} more", unbounded.len() - 5)
        } else {
            String::new()
        };
        warnings.push(format!(
            "{} PWM output channel(s) have no low/high range: writes are limited only by the hardware range of 0 to {} ns (channels: [{}]{})",
            unbounded.len(),
            u32::MAX,
            sample.join(", "),
            extra
        ));
    }

    warnings
}

fn parse_channel_type(s: &str) -> ChannelType {
    match s.to_lowercase().as_str() {
        "analog" => ChannelType::Analog,
        "digital" => ChannelType::Digital,
        "pwm" => ChannelType::Pwm,
        "triac" => ChannelType::Triac,
        "i2c" => ChannelType::I2c,
        "uart" => ChannelType::Uart,
        "virtual_analog" | "virtualanalog" => ChannelType::VirtualAnalog,
        "virtual_digital" | "virtualdigital" => ChannelType::VirtualDigital,
        _ => {
            warn!(type_str = s, "unknown channel type, defaulting to Analog");
            ChannelType::Analog
        }
    }
}

fn parse_direction(s: &str) -> ChannelDirection {
    match s.to_lowercase().as_str() {
        "in" => ChannelDirection::In,
        "out" => ChannelDirection::Out,
        "high" => ChannelDirection::High,
        "low" => ChannelDirection::Low,
        _ => ChannelDirection::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandstar_hal::mock::MockHal;

    #[test]
    fn a_pwm_output_without_low_and_high_is_reported() {
        let mut validation = sandstar_hal::HalValidation::default();
        for name in ["adc", "i2c", "gpio", "pwm", "uart"] {
            validation.add(name, true, "ok");
        }
        let pwm = |id: u32, dir, low: Option<f64>, high: Option<f64>, enabled| {
            let conv = ValueConv {
                low,
                high,
                ..ValueConv::default()
            };
            let mut ch = Channel::new(id, ChannelType::Pwm, dir, 0, 0, false, conv, "pwm");
            ch.enabled = enabled;
            ch
        };
        let mut engine = Engine::new(MockHal::new());
        let out = ChannelDirection::Out;
        engine.channels.add(pwm(10, out, None, None, true)).unwrap();
        engine
            .channels
            .add(pwm(11, out, Some(0.0), None, true))
            .unwrap();
        // Not reported: has a range, is disabled, is an input.
        engine
            .channels
            .add(pwm(12, out, Some(0.0), Some(20_000.0), true))
            .unwrap();
        engine
            .channels
            .add(pwm(13, out, None, None, false))
            .unwrap();
        engine
            .channels
            .add(pwm(14, ChannelDirection::In, None, None, true))
            .unwrap();

        let warnings = validate_channels_vs_hardware(&engine, &validation);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("2 PWM output channel(s)"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("[10, 11]"), "{warnings:?}");

        let bounded = {
            let mut e = Engine::new(MockHal::new());
            e.channels
                .add(pwm(12, out, Some(0.0), Some(20_000.0), true))
                .unwrap();
            e
        };
        assert!(validate_channels_vs_hardware(&bounded, &validation).is_empty());
    }
    use std::io::Write;
    use tempfile::NamedTempFile;

    const TABLES_HEADER: &str =
        "name,description,path,unit_type,range_F_min,range_F_max,range_C_min,range_C_max,range_K_min,range_K_max,tag";

    fn table_row(name: &str, path: &Path, tag: &str) -> String {
        format!(
            "{name},desc,{},temp,-40,257,-40,125,233.15,398.15,{tag}",
            path.display()
        )
    }

    #[test]
    fn load_tables_skips_a_table_with_non_finite_values() {
        // One bad table must not stop the others (S-27).
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        std::fs::write(dir.join("bad.txt"), "1\nnan\n3\n").unwrap();
        std::fs::write(dir.join("good.txt"), "1\n2\n3\n").unwrap();
        let csv = dir.join("tables.csv");
        let body = [
            TABLES_HEADER.to_string(),
            table_row("Bad", &dir.join("bad.txt"), "bad"),
            table_row("Good", &dir.join("good.txt"), "good"),
        ]
        .join("\n");
        std::fs::write(&csv, body).unwrap();

        let mut tables = TableStore::new();
        let report = load_tables(&mut tables, &csv, dir).unwrap();
        assert_eq!(report.loaded, 1);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].name, "Bad");
        assert_eq!(report.skipped[0].line, 2);
        assert!(tables.find_by_tag("bad").is_none());
        assert!(tables.find_by_tag("good").is_some());
    }

    #[test]
    fn load_tables_prefers_table_dir_then_csv_path() {
        let root = tempfile::tempdir().unwrap();
        let table_dir = root.path().join("EacIo");
        let csv_dir = root.path().join("config");
        std::fs::create_dir_all(&table_dir).unwrap();
        std::fs::create_dir_all(&csv_dir).unwrap();

        // "a": present in both places with different content -> table_dir wins.
        std::fs::write(
            table_dir.join("a.txt"),
            "1
2
",
        )
        .unwrap();
        std::fs::write(
            csv_dir.join("a.txt"),
            "9
9
",
        )
        .unwrap();
        // "wts": only at the csv path (the device case) -> now loaded.
        std::fs::write(
            csv_dir.join("wts.txt"),
            "5
6
",
        )
        .unwrap();

        let csv = root.path().join("tables.csv");
        let body = [
            TABLES_HEADER.to_string(),
            table_row("A", &csv_dir.join("a.txt"), "a"),
            table_row("WTS", &csv_dir.join("wts.txt"), "wts"),
            table_row("Missing", &csv_dir.join("none.txt"), "none"),
        ]
        .join(
            "
",
        );
        std::fs::write(&csv, body).unwrap();

        let mut tables = TableStore::new();
        let report = load_tables(&mut tables, &csv, &table_dir).unwrap();
        assert_eq!(report.loaded, 2);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].name, "Missing");
        assert!(report.skipped[0].reason.contains("not found"));

        let a = tables.get(tables.find_by_tag("a").unwrap()).unwrap();
        assert_eq!(a.values, vec![1.0, 2.0]);
        let wts = tables.get(tables.find_by_tag("wts").unwrap()).unwrap();
        assert_eq!(wts.values, vec![5.0, 6.0]);
        assert!(tables.find_by_tag("none").is_none());
        // Order is unchanged: earlier tables keep their index.
        assert_eq!(tables.find_by_tag("a"), Some(0));
    }

    #[test]
    fn resolve_table_path_edge_cases() {
        let root = tempfile::tempdir().unwrap();
        assert!(resolve_table_path(root.path(), "").is_none());
        assert!(resolve_table_path(root.path(), "/").is_none());
        // A directory is not a table file.
        assert!(resolve_table_path(root.path(), root.path().to_str().unwrap()).is_none());
        let utf8 = root.path().join("çğü_tablo.txt");
        std::fs::write(
            &utf8, "1
",
        )
        .unwrap();
        assert_eq!(
            resolve_table_path(root.path(), "/x/çğü_tablo.txt"),
            Some(utf8)
        );
    }

    #[test]
    fn test_load_table_values() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "3927\n3921\n3915\n3909").unwrap();
        let values = load_table_values(f.path()).unwrap();
        assert_eq!(values.len(), 4);
        assert_eq!(values[0], 3927.0);
        assert_eq!(values[3], 3909.0);
    }

    #[test]
    fn test_parse_channel_type() {
        assert_eq!(parse_channel_type("analog"), ChannelType::Analog);
        assert_eq!(parse_channel_type("digital"), ChannelType::Digital);
        assert_eq!(parse_channel_type("pwm"), ChannelType::Pwm);
        assert_eq!(parse_channel_type("i2c"), ChannelType::I2c);
        assert_eq!(parse_channel_type("ANALOG"), ChannelType::Analog);
    }

    #[test]
    fn test_parse_direction() {
        assert_eq!(parse_direction("in"), ChannelDirection::In);
        assert_eq!(parse_direction("out"), ChannelDirection::Out);
        assert_eq!(parse_direction("IN"), ChannelDirection::In);
    }

    // --- database.zinc loader tests ---

    fn make_engine_with_channel(id: u32, ct: ChannelType) -> Engine<MockHal> {
        let mut engine = Engine::new(MockHal::new());
        let ch = Channel::new(
            id,
            ct,
            ChannelDirection::In,
            0,
            0,
            false,
            ValueConv::default(),
            "test",
        );
        engine.channels.add(ch).unwrap();
        engine
    }

    #[test]
    fn test_load_database_physical_channel() {
        let mut engine = make_engine_with_channel(1113, ChannelType::Analog);

        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            "ver:\"3.0\"\nchannel,enabled,unit,analog,min,minVal,max,maxVal,cur\n\
             1113,M,\"°F\",M,M,-40,M,303,M"
        )
        .unwrap();

        let count = load_database(&mut engine, f.path()).unwrap();
        assert_eq!(count, 1);

        let ch = engine.channels.get(1113).unwrap();
        assert!(ch.enabled);
        assert_eq!(ch.conv.unit, "°F");
        assert_eq!(ch.conv.min, Some(-40.0));
        assert_eq!(ch.conv.max, Some(303.0));
        assert!(engine.polls.contains(1113));
    }

    #[test]
    fn test_load_database_virtual_channel() {
        let mut engine = Engine::<MockHal>::new(MockHal::new());

        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            "ver:\"3.0\"\nchannel,enabled,virtualChannel,analog,navName\n\
             102,M,M,M,\"Test Virtual\""
        )
        .unwrap();

        let count = load_database(&mut engine, f.path()).unwrap();
        assert_eq!(count, 1);
        assert!(engine.channels.contains(102));

        let ch = engine.channels.get(102).unwrap();
        assert_eq!(ch.channel_type, ChannelType::VirtualAnalog);
        assert_eq!(ch.label, "Test Virtual");
        assert!(engine.polls.contains(102));
    }

    #[test]
    fn test_load_database_flow_config() {
        let mut engine = make_engine_with_channel(612, ChannelType::I2c);

        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            "ver:\"3.0\"\nchannel,enabled,analog,kFactor,deadBand,hysteresis,hystOn,hystOff,scaleFactor,cur,spikeFilter,spikeThreshold,startupDiscard\n\
             612,M,M,3200,1,M,16,8,60,M,M,5,5"
        )
        .unwrap();

        let count = load_database(&mut engine, f.path()).unwrap();
        assert_eq!(count, 1);

        let ch = engine.channels.get(612).unwrap();
        let flow = ch.conv.flow_config.as_ref().unwrap();
        assert_eq!(flow.k_factor, 3200.0);
        assert_eq!(flow.dead_band, 1.0);
        assert!(flow.hysteresis_enabled);
        assert_eq!(flow.hyst_on, 16.0);
        assert_eq!(flow.hyst_off, 8.0);
        assert_eq!(flow.scale_factor, 60.0);

        // Spike filter
        let spike = ch
            .conv
            .filter_config
            .as_ref()
            .unwrap()
            .spike_filter
            .as_ref()
            .unwrap();
        assert_eq!(spike.threshold, 5.0);
        assert_eq!(spike.startup_discard, 5);
    }

    #[test]
    fn test_load_database_skips_missing_physical() {
        let mut engine = Engine::<MockHal>::new(MockHal::new());
        // No channels loaded from points.csv

        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "ver:\"3.0\"\nchannel,enabled,analog\n1113,M,M").unwrap();

        let count = load_database(&mut engine, f.path()).unwrap();
        assert_eq!(count, 0); // skipped: 1113 not in ChannelStore
    }

    #[test]
    fn test_load_database_skips_device_row() {
        let mut engine = make_engine_with_channel(612, ChannelType::I2c);

        let mut f = NamedTempFile::new().unwrap();
        writeln!(f, "ver:\"3.0\"\nchannel,enabled,device,cur\n,,M,\n612,M,,M").unwrap();

        let count = load_database(&mut engine, f.path()).unwrap();
        assert_eq!(count, 1); // only row with channel=612
    }

    #[test]
    fn test_load_database_offset_scale() {
        let mut engine = make_engine_with_channel(615, ChannelType::I2c);

        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            "ver:\"3.0\"\nchannel,enabled,offset,scale,cur\n\
             615,M,32,0.009,M"
        )
        .unwrap();

        let count = load_database(&mut engine, f.path()).unwrap();
        assert_eq!(count, 1);

        let ch = engine.channels.get(615).unwrap();
        assert_eq!(ch.conv.offset, Some(32.0));
        assert_eq!(ch.conv.scale, Some(0.009));
    }

    // ── S-56: load_tables reports what it left out (R-63) ──

    /// tables.csv with the given body lines and data files, in a new dir.
    fn tables_dir(rows: &[String], files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (name, body) in files {
            std::fs::write(root.path().join(name), body).unwrap();
        }
        let mut body = vec![TABLES_HEADER.to_string()];
        body.extend(rows.iter().cloned());
        std::fs::write(root.path().join("tables.csv"), body.join("\n")).unwrap();
        root
    }

    fn load_report(root: &tempfile::TempDir) -> (TableStore, TableLoadReport) {
        let mut tables = TableStore::new();
        let report =
            load_tables(&mut tables, &root.path().join("tables.csv"), root.path()).unwrap();
        (tables, report)
    }

    #[test]
    fn load_tables_reports_nothing_skipped_for_a_good_set() {
        let root = tables_dir(
            &[
                "A,desc,a.txt,temp,-40,257,-40,125,233.15,398.15,a".to_string(),
                // Voltage tables leave the Celsius and Kelvin columns empty.
                "V,desc,v.txt,voltage,0,5,,,,,v".to_string(),
            ],
            &[("a.txt", "1\n2\n3\n"), ("v.txt", "0\n\n4095\n")],
        );
        let (tables, report) = load_report(&root);
        assert_eq!(report.loaded, 2);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(tables.count(), 2);
        let v = tables.get(tables.find_by_tag("v").unwrap()).unwrap();
        assert_eq!(v.ranges.celsius, (0.0, 0.0));
        assert_eq!(v.values, vec![0.0, 4095.0]);
    }

    #[test]
    fn load_tables_skips_and_names_every_kind_of_bad_table() {
        let root = tables_dir(
            &[
                "Short,desc,a.txt,temp,1,2".to_string(),
                "BadRange,desc,a.txt,temp,-40,abc,-40,125,233,398,badrange".to_string(),
                "InfRange,desc,a.txt,temp,-40,inf,-40,125,233,398,infrange".to_string(),
                "NoFile,desc,none.txt,temp,-40,257,-40,125,233,398,nofile".to_string(),
                "Text,desc,text.txt,temp,-40,257,-40,125,233,398,text".to_string(),
                "One,desc,one.txt,temp,-40,257,-40,125,233,398,one".to_string(),
                "Empty,desc,empty.txt,temp,-40,257,-40,125,233,398,empty".to_string(),
                "Nan,desc,nan.txt,temp,-40,257,-40,125,233,398,nan".to_string(),
                "NoTag,desc,a.txt,temp,-40,257,-40,125,233,398, ".to_string(),
                "Good,desc,a.txt,temp,-40,257,-40,125,233,398,good".to_string(),
                "Twin,desc,a.txt,voltage,-40,257,-40,125,233,398,good".to_string(),
            ],
            &[
                ("a.txt", "1\n2\n3\n"),
                ("text.txt", "1\n2\nthree\n4\n"),
                ("one.txt", "1\n"),
                ("empty.txt", ""),
                ("nan.txt", "1\nnan\n3\n"),
            ],
        );
        let (tables, report) = load_report(&root);

        assert_eq!(report.loaded, 1);
        assert_eq!(tables.count(), 1);
        assert_eq!(tables.find_by_tag("good"), Some(0));
        let names: Vec<&str> = report.skipped.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Short", "BadRange", "InfRange", "NoFile", "Text", "One", "Empty", "Nan", "NoTag",
                "Twin"
            ]
        );
        let lines: Vec<usize> = report.skipped.iter().map(|s| s.line).collect();
        assert_eq!(lines, [2, 3, 4, 5, 6, 7, 8, 9, 10, 12]);
        for skipped in &report.skipped {
            assert!(!skipped.reason.is_empty(), "{skipped}");
        }
        let summary = report.skipped_summary();
        assert!(summary.contains("BadRange (line 3)"), "{summary}");
    }

    /// Dropping the line would leave a three-step table where four were
    /// meant, and every reading would move.
    #[test]
    fn a_data_file_with_a_non_numeric_line_is_not_loaded_short() {
        let root = tables_dir(
            &["T,desc,t.txt,temp,-40,257,-40,125,233,398,t".to_string()],
            &[("t.txt", "100\n200\n3OO\n400\n")],
        );
        let (tables, report) = load_report(&root);
        assert_eq!(report.loaded, 0);
        assert!(tables.find_by_tag("t").is_none());
        assert!(
            report.skipped[0].reason.contains("line 3"),
            "{}",
            report.skipped[0]
        );
    }

    #[test]
    fn load_tables_handles_empty_header_only_and_multibyte_input() {
        for body in ["", "name,description\n", "\n\n\n"] {
            let root = tempfile::tempdir().unwrap();
            let csv = root.path().join("tables.csv");
            std::fs::write(&csv, body).unwrap();
            let mut tables = TableStore::new();
            let report = load_tables(&mut tables, &csv, root.path()).unwrap();
            assert_eq!(report, TableLoadReport::default(), "{body:?}");
        }

        // Multi-byte text in every column and in a data file.
        let root = tables_dir(
            &[
                "Isı,açıklama,ş.txt,sıcaklık,ö,257,-40,125,233,398,ısı".to_string(),
                "Çok,açıklama,ç.txt,temp,-40,257,-40,125,233,398,çok".to_string(),
                "ğ".to_string(),
            ],
            &[(
                "ç.txt",
                "1\n2\nüç değil sayı ğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğğ\n",
            )],
        );
        let (tables, report) = load_report(&root);
        assert_eq!(report.loaded, 0);
        assert_eq!(report.skipped.len(), 3);
        assert_eq!(tables.count(), 0);
    }

    #[test]
    fn load_tables_fails_only_when_the_csv_cannot_be_read() {
        let root = tempfile::tempdir().unwrap();
        let mut tables = TableStore::new();
        assert!(load_tables(&mut tables, &root.path().join("none.csv"), root.path()).is_err());
        // Not UTF-8.
        let csv = root.path().join("tables.csv");
        std::fs::write(&csv, [0xff, 0xfe, 0x00, 0x41]).unwrap();
        assert!(load_tables(&mut tables, &csv, root.path()).is_err());
        // A data file that is not UTF-8 costs its table only.
        std::fs::write(root.path().join("bin.txt"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(root.path().join("ok.txt"), "1\n2\n").unwrap();
        std::fs::write(
            &csv,
            format!(
                "{TABLES_HEADER}\nBin,d,bin.txt,temp,0,1,0,1,0,1,bin\nOk,d,ok.txt,temp,0,1,0,1,0,1,ok\n"
            ),
        )
        .unwrap();
        let report = load_tables(&mut tables, &csv, root.path()).unwrap();
        assert_eq!(report.loaded, 1);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].name, "Bin");
    }
}
