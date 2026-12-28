//! Zero-dependency strict TOML subset parser for `/sdcard/rules.toml`.
//!
//! Supported syntax:
//! - Blank lines and `#` full-line or trailing comments
//! - Top-level `version = 1`
//! - Repeated `[[rule]]` table sections with `key = value` entries
//!   (double-quoted strings, booleans, signed/floating numbers)
use super::model::{
    CompareOp, DEFAULT_COOLDOWN_S, MAX_RULES, MAX_RULES_BYTES, ParseError, Rule, RuleSet,
    SUPPORTED_VERSION, Threshold, TriggerDevice,
};
use crate::gateway::command::Action;
use crate::gateway::model::{BRIGHTNESS, DeviceId, HUMIDITY, ILLUMINANCE, POWER, TEMPERATURE};
use std::collections::HashSet;

#[derive(Clone, Debug)]
enum TomlValue {
    Str(String),
    Bool(bool),
    Num(String),
}

#[derive(Default)]
struct RawRule {
    header_line: usize,
    id: Option<String>,
    enabled: Option<bool>,
    trigger_device: Option<String>,
    trigger_endpoint: Option<u8>,
    trigger_property: Option<&'static str>,
    op: Option<CompareOp>,
    threshold: Option<TomlValue>,
    hysteresis: Option<f32>,
    cooldown_s: Option<u32>,
    action_device: Option<DeviceId>,
    action_endpoint: Option<u8>,
    action_kind: Option<String>,
    action_value: Option<TomlValue>,
}

pub fn parse_rules(input: &str) -> Result<RuleSet, ParseError> {
    if input.len() > MAX_RULES_BYTES {
        return Err(ParseError::new(
            0,
            format!("rules.toml exceeds {MAX_RULES_BYTES} byte limit"),
        ));
    }

    let mut version: Option<u32> = None;
    let mut raw_rules: Vec<RawRule> = Vec::new();

    for (index, raw_line) in input.lines().enumerate() {
        let line_no = index + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if line == "[[rule]]" {
                if raw_rules.len() >= MAX_RULES {
                    return Err(ParseError::new(
                        line_no,
                        format!("too many rules (max {MAX_RULES})"),
                    ));
                }
                raw_rules.push(RawRule {
                    header_line: line_no,
                    ..RawRule::default()
                });
                continue;
            }
            return Err(ParseError::new(
                line_no,
                format!("unsupported section header `{line}`; expected `[[rule]]`"),
            ));
        }

        let Some((key_raw, val_raw)) = line.split_once('=') else {
            return Err(ParseError::new(line_no, "expected `key = value`"));
        };
        let key = key_raw.trim();
        let val = parse_value(val_raw.trim(), line_no)?;

        if let Some(current) = raw_rules.last_mut() {
            assign_rule_field(current, key, val, line_no)?;
        } else if key == "version" {
            let parsed = as_u32(&val, line_no, "version")?;
            if parsed != SUPPORTED_VERSION {
                return Err(ParseError::new(
                    line_no,
                    format!("unsupported rules version {parsed}; expected {SUPPORTED_VERSION}"),
                ));
            }
            version = Some(parsed);
        } else {
            return Err(ParseError::new(
                line_no,
                format!("unexpected top-level key `{key}` before `[[rule]]`"),
            ));
        }
    }

    let version = version.unwrap_or(SUPPORTED_VERSION);
    let mut seen_ids = HashSet::with_capacity(raw_rules.len());
    let mut rules = Vec::with_capacity(raw_rules.len());
    for raw in raw_rules {
        let rule = finalize_rule(raw)?;
        if !seen_ids.insert(rule.id.clone()) {
            return Err(ParseError::new(
                0,
                format!("duplicate rule id `{}`", rule.id),
            ));
        }
        rules.push(rule);
    }

    Ok(RuleSet { version, rules })
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_value(raw: &str, line_no: usize) -> Result<TomlValue, ParseError> {
    if raw.is_empty() {
        return Err(ParseError::new(line_no, "missing value"));
    }
    if let Some(inner) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    _ => return Err(ParseError::new(line_no, "invalid escape in string")),
                },
                other => out.push(other),
            }
        }
        if !closed || !chars.as_str().trim().is_empty() {
            return Err(ParseError::new(line_no, "unterminated string literal"));
        }
        return Ok(TomlValue::Str(out));
    }
    match raw {
        "true" => Ok(TomlValue::Bool(true)),
        "false" => Ok(TomlValue::Bool(false)),
        other => {
            if other.parse::<f64>().is_ok() {
                Ok(TomlValue::Num(other.to_string()))
            } else {
                Err(ParseError::new(
                    line_no,
                    format!("invalid value `{other}`"),
                ))
            }
        }
    }
}

fn assign_rule_field(
    rule: &mut RawRule,
    key: &str,
    val: TomlValue,
    line_no: usize,
) -> Result<(), ParseError> {
    match key {
        "id" => {
            let text = as_str(&val, line_no, "id")?;
            if text.is_empty() || text.len() > 48 || !text.is_ascii() {
                return Err(ParseError::new(
                    line_no,
                    "id must be 1..=48 ASCII characters",
                ));
            }
            rule.id = Some(text);
        }
        "enabled" => rule.enabled = Some(as_bool(&val, line_no, "enabled")?),
        "trigger_device" => rule.trigger_device = Some(as_str(&val, line_no, "trigger_device")?),
        "trigger_endpoint" => rule.trigger_endpoint = Some(as_endpoint(&val, line_no, key)?),
        "trigger_property" => {
            let name = as_str(&val, line_no, "trigger_property")?;
            rule.trigger_property = Some(parse_property_name(&name, line_no)?);
        }
        "op" => {
            let name = as_str(&val, line_no, "op")?;
            rule.op = Some(parse_op(&name, line_no)?);
        }
        "threshold" => rule.threshold = Some(val),
        "hysteresis" => {
            let h = as_f32(&val, line_no, "hysteresis")?;
            if !h.is_finite() || h < 0.0 {
                return Err(ParseError::new(line_no, "hysteresis must be >= 0"));
            }
            rule.hysteresis = Some(h);
        }
        "cooldown_s" => rule.cooldown_s = Some(as_u32(&val, line_no, "cooldown_s")?),
        "action_device" => {
            let text = as_str(&val, line_no, "action_device")?;
            let device = text
                .parse::<DeviceId>()
                .map_err(|err| ParseError::new(line_no, format!("action_device: {err}")))?;
            rule.action_device = Some(device);
        }
        "action_endpoint" => rule.action_endpoint = Some(as_endpoint(&val, line_no, key)?),
        "action" => rule.action_kind = Some(as_str(&val, line_no, "action")?),
        "value" => rule.action_value = Some(val),
        other => {
            return Err(ParseError::new(
                line_no,
                format!("unknown rule key `{other}`"),
            ));
        }
    }
    Ok(())
}

fn finalize_rule(raw: RawRule) -> Result<Rule, ParseError> {
    let line = raw.header_line;
    let id = raw
        .id
        .ok_or_else(|| ParseError::new(line, "rule missing `id`"))?;
    let trigger_device_str = raw
        .trigger_device
        .ok_or_else(|| ParseError::new(line, format!("rule `{id}` missing `trigger_device`")))?;
    let trigger_device = if trigger_device_str == "*" {
        TriggerDevice::Any
    } else {
        TriggerDevice::Exact(
            trigger_device_str
                .parse::<DeviceId>()
                .map_err(|err| ParseError::new(line, format!("rule `{id}` trigger_device: {err}")))?,
        )
    };
    let trigger_endpoint = raw.trigger_endpoint.unwrap_or(1);
    let trigger_property = raw
        .trigger_property
        .ok_or_else(|| ParseError::new(line, format!("rule `{id}` missing `trigger_property`")))?;
    let op = raw
        .op
        .ok_or_else(|| ParseError::new(line, format!("rule `{id}` missing `op`")))?;
    let threshold_val = raw
        .threshold
        .ok_or_else(|| ParseError::new(line, format!("rule `{id}` missing `threshold`")))?;
    let threshold = if trigger_property == POWER.name() {
        if !matches!(op, CompareOp::Eq | CompareOp::Ne) {
            return Err(ParseError::new(
                line,
                format!("rule `{id}`: boolean property `power` only supports `eq` or `ne`"),
            ));
        }
        Threshold::Bool(as_bool(&threshold_val, line, "threshold")?)
    } else {
        let num = as_f32(&threshold_val, line, "threshold")?;
        if !num.is_finite() {
            return Err(ParseError::new(line, "threshold must be finite"));
        }
        Threshold::Number(num)
    };

    let action_device = raw
        .action_device
        .ok_or_else(|| ParseError::new(line, format!("rule `{id}` missing `action_device`")))?;
    let action_endpoint = raw.action_endpoint.unwrap_or(1);
    let action_kind = raw
        .action_kind
        .ok_or_else(|| ParseError::new(line, format!("rule `{id}` missing `action`")))?;
    let action_val = raw
        .action_value
        .ok_or_else(|| ParseError::new(line, format!("rule `{id}` missing `value`")))?;

    let action = match action_kind.as_str() {
        "set_brightness" => {
            if action_device.ble_address().is_none() {
                return Err(ParseError::new(
                    line,
                    format!("rule `{id}`: `set_brightness` requires a `ble_*` action_device"),
                ));
            }
            let level = as_u32(&action_val, line, "value")?;
            if level > 100 {
                return Err(ParseError::new(
                    line,
                    format!("rule `{id}`: brightness value must be 0..=100"),
                ));
            }
            Action::SetBrightness(level as u8)
        }
        "set_power" => {
            if action_device.ble_address().is_some() && action_endpoint != 2 {
                return Err(ParseError::new(
                    line,
                    format!("rule `{id}`: BLE `set_power` requires action_endpoint = 2"),
                ));
            }
            Action::SetPower(as_bool(&action_val, line, "value")?)
        }
        other => {
            return Err(ParseError::new(
                line,
                format!("rule `{id}`: unsupported action `{other}`"),
            ));
        }
    };

    Ok(Rule {
        id,
        enabled: raw.enabled.unwrap_or(true),
        trigger_device,
        trigger_endpoint,
        trigger_property,
        op,
        threshold,
        hysteresis: raw.hysteresis.unwrap_or(0.0),
        cooldown_s: raw.cooldown_s.unwrap_or(DEFAULT_COOLDOWN_S),
        action_device,
        action_endpoint,
        action,
    })
}

fn parse_property_name(name: &str, line_no: usize) -> Result<&'static str, ParseError> {
    match name {
        "temperature" => Ok(TEMPERATURE.name()),
        "humidity" => Ok(HUMIDITY.name()),
        "illuminance" => Ok(ILLUMINANCE.name()),
        "power" => Ok(POWER.name()),
        "brightness" => Ok(BRIGHTNESS.name()),
        other => Err(ParseError::new(
            line_no,
            format!("unsupported trigger_property `{other}`"),
        )),
    }
}

fn parse_op(name: &str, line_no: usize) -> Result<CompareOp, ParseError> {
    match name {
        "lt" => Ok(CompareOp::Lt),
        "le" => Ok(CompareOp::Le),
        "gt" => Ok(CompareOp::Gt),
        "ge" => Ok(CompareOp::Ge),
        "eq" => Ok(CompareOp::Eq),
        "ne" => Ok(CompareOp::Ne),
        other => Err(ParseError::new(
            line_no,
            format!("unsupported op `{other}`"),
        )),
    }
}

fn as_str(val: &TomlValue, line_no: usize, field: &str) -> Result<String, ParseError> {
    match val {
        TomlValue::Str(s) => Ok(s.clone()),
        _ => Err(ParseError::new(line_no, format!("`{field}` must be a string"))),
    }
}

fn as_bool(val: &TomlValue, line_no: usize, field: &str) -> Result<bool, ParseError> {
    match val {
        TomlValue::Bool(b) => Ok(*b),
        _ => Err(ParseError::new(line_no, format!("`{field}` must be a boolean"))),
    }
}

fn as_f32(val: &TomlValue, line_no: usize, field: &str) -> Result<f32, ParseError> {
    match val {
        TomlValue::Num(text) => text
            .parse::<f32>()
            .map_err(|_| ParseError::new(line_no, format!("`{field}` must be a number"))),
        _ => Err(ParseError::new(line_no, format!("`{field}` must be a number"))),
    }
}

fn as_u32(val: &TomlValue, line_no: usize, field: &str) -> Result<u32, ParseError> {
    match val {
        TomlValue::Num(text) => text
            .parse::<u32>()
            .map_err(|_| ParseError::new(line_no, format!("`{field}` must be an unsigned integer"))),
        _ => Err(ParseError::new(
            line_no,
            format!("`{field}` must be an unsigned integer"),
        )),
    }
}

fn as_endpoint(val: &TomlValue, line_no: usize, field: &str) -> Result<u8, ParseError> {
    let ep = as_u32(val, line_no, field)?;
    if ep == 0 || ep > u32::from(u8::MAX) {
        return Err(ParseError::new(
            line_no,
            format!("`{field}` must be in 1..=255"),
        ));
    }
    Ok(ep as u8)
}
