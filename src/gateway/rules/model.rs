//! Local TCA (Trigger-Condition-Action) automation rule data model.
use crate::gateway::command::Action;
use crate::gateway::model::DeviceId;
use std::fmt;

/// Hard bounds for ESP32-C6 memory predictability.
pub const MAX_RULES: usize = 16;
pub const MAX_RULES_BYTES: usize = 7 * 1024;
pub const MAX_TRACKED_PROPS: usize = 32;
pub const DEFAULT_COOLDOWN_S: u32 = 30;
pub const RULE_COMMAND_TIMEOUT_MS: u64 = 5_000;
pub const SUPPORTED_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerDevice {
    Any,
    Exact(DeviceId),
}

impl TriggerDevice {
    pub fn matches(self, device: DeviceId) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(expected) => expected == device,
        }
    }
}

impl fmt::Display for TriggerDevice {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => out.write_str("*"),
            Self::Exact(device) => write!(out, "{device}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl CompareOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
            Self::Eq => "eq",
            Self::Ne => "ne",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Threshold {
    Number(f32),
    Bool(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub id: String,
    pub enabled: bool,
    pub trigger_device: TriggerDevice,
    pub trigger_endpoint: u8,
    pub trigger_property: &'static str,
    pub op: CompareOp,
    pub threshold: Threshold,
    pub hysteresis: f32,
    pub cooldown_s: u32,
    pub action_device: DeviceId,
    pub action_endpoint: u8,
    pub action: Action,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleSet {
    pub version: u32,
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl ParseError {
    pub(crate) fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            out.write_str(&self.message)
        } else {
            write!(out, "line {}: {}", self.line, self.message)
        }
    }
}

impl std::error::Error for ParseError {}

/// One concrete command emitted by [`super::RuleEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FiredAction {
    pub rule_id: String,
    pub device: DeviceId,
    pub endpoint: u8,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RuleStatus {
    pub id: String,
    pub enabled: bool,
    pub trigger_device: String,
    pub trigger_endpoint: u8,
    pub trigger_property: &'static str,
    pub op: &'static str,
    pub action_device: String,
    pub action_endpoint: u8,
    pub action_name: &'static str,
    pub armed: bool,
    pub fire_count: u32,
}
