//! Deterministic, I/O-free TCA rule engine with edge-triggering, hysteresis,
//! cooldown, and target-state deduplication.
use super::model::{
    CompareOp, FiredAction, MAX_TRACKED_PROPS, Rule, RuleSet, RuleStatus, Threshold,
};
use crate::gateway::command::Action;
use crate::gateway::model::{BRIGHTNESS, DeviceId, GatewayEvent, POWER, Value};

#[derive(Clone, Copy, Debug)]
struct RuleRuntime {
    armed: bool,
    last_fired_ms: Option<u64>,
    fire_count: u32,
}

impl Default for RuleRuntime {
    fn default() -> Self {
        Self {
            armed: true,
            last_fired_ms: None,
            fire_count: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TrackedProp {
    device: DeviceId,
    endpoint: u8,
    property: &'static str,
    value: Value,
}

pub struct RuleEngine {
    version: u32,
    rules: Vec<Rule>,
    states: Vec<RuleRuntime>,
    props: Vec<TrackedProp>,
    online_devices: Vec<DeviceId>,
    total_fired: u32,
}

impl RuleEngine {
    pub fn new(ruleset: RuleSet) -> Self {
        let len = ruleset.rules.len();
        Self {
            version: ruleset.version,
            rules: ruleset.rules,
            states: vec![RuleRuntime::default(); len],
            props: Vec::new(),
            online_devices: Vec::new(),
            total_fired: 0,
        }
    }

    pub fn empty() -> Self {
        Self::new(RuleSet::default())
    }

    /// Replace active rules while keeping the known device-property cache so
    /// target deduplication stays accurate immediately after hot reload.
    pub fn reload(&mut self, ruleset: RuleSet) {
        let len = ruleset.rules.len();
        self.version = ruleset.version;
        self.rules = ruleset.rules;
        self.states = vec![RuleRuntime::default(); len];
    }

    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn total_fired(&self) -> u32 {
        self.total_fired
    }

    pub fn statuses(&self) -> Vec<RuleStatus> {
        self.rules
            .iter()
            .zip(self.states.iter())
            .map(|(rule, state)| RuleStatus {
                id: rule.id.clone(),
                enabled: rule.enabled,
                trigger_device: rule.trigger_device.to_string(),
                trigger_endpoint: rule.trigger_endpoint,
                trigger_property: rule.trigger_property,
                op: rule.op.as_str(),
                action_device: rule.action_device.to_string(),
                action_endpoint: rule.action_endpoint,
                action_name: action_name(rule.action),
                armed: state.armed,
                fire_count: state.fire_count,
            })
            .collect()
    }

    pub fn on_event(&mut self, event: GatewayEvent, now_ms: u64) -> Vec<FiredAction> {
        match event {
            GatewayEvent::PeerPresence { device, online, .. } => {
                self.set_online(device, online);
                if online {
                    return self.evaluate_for_target(device, now_ms);
                }
                return Vec::new();
            }
            GatewayEvent::Property {
                device,
                endpoint,
                property,
                value,
            } => {
                self.set_online(device, true);
                self.remember(device, endpoint, property.name(), value);
                return self.evaluate_for_trigger(device, endpoint, property.name(), value, now_ms);
            }
            GatewayEvent::RadioZigbee { .. } => return Vec::new(),
        }
    }

    fn evaluate_for_trigger(
        &mut self,
        device: DeviceId,
        endpoint: u8,
        property: &'static str,
        value: Value,
        now_ms: u64,
    ) -> Vec<FiredAction> {
        let mut actions = Vec::new();
        for index in 0..self.rules.len() {
            let rule = &self.rules[index];
            if !rule.enabled
                || !rule.trigger_device.matches(device)
                || rule.trigger_endpoint != endpoint
                || rule.trigger_property != property
            {
                continue;
            }
            if let Some(fired) = self.try_fire_rule(index, value, now_ms) {
                actions.push(fired);
            }
        }
        actions
    }

    fn evaluate_for_target(&mut self, target: DeviceId, now_ms: u64) -> Vec<FiredAction> {
        let mut actions = Vec::new();
        for index in 0..self.rules.len() {
            let (enabled, action_device, trig_dev, trig_ep, trig_prop) = {
                let r = &self.rules[index];
                (
                    r.enabled,
                    r.action_device,
                    r.trigger_device,
                    r.trigger_endpoint,
                    r.trigger_property,
                )
            };
            if !enabled || action_device != target {
                continue;
            }
            let matching_value = self
                .props
                .iter()
                .rev()
                .find(|entry| {
                    trig_dev.matches(entry.device)
                        && entry.endpoint == trig_ep
                        && entry.property == trig_prop
                })
                .map(|entry| entry.value);
            if let Some(value) = matching_value
                && let Some(fired) = self.try_fire_rule(index, value, now_ms)
            {
                actions.push(fired);
            }
        }
        actions
    }

    fn try_fire_rule(&mut self, index: usize, value: Value, now_ms: u64) -> Option<FiredAction> {
        let rule = &self.rules[index];
        let triggered = evaluate(value, rule.op, rule.threshold);
        let rearm = evaluate_rearm(value, rule.op, rule.threshold, rule.hysteresis);

        if rearm {
            self.states[index].armed = true;
        }
        if !triggered || !self.states[index].armed {
            return None;
        }

        // Keep rule armed until target device is actually online (avoids boot-race DEVICE_OFFLINE).
        if !self.is_online(rule.action_device) {
            return None;
        }

        let cooldown_ms = u64::from(rule.cooldown_s).saturating_mul(1_000);
        if self.states[index]
            .last_fired_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < cooldown_ms)
        {
            return None;
        }

        if self.target_already_matches(rule.action_device, rule.action_endpoint, rule.action) {
            self.states[index].armed = false;
            return None;
        }

        self.states[index].armed = false;
        self.states[index].last_fired_ms = Some(now_ms);
        self.states[index].fire_count = self.states[index].fire_count.saturating_add(1);
        self.total_fired = self.total_fired.saturating_add(1);
        Some(FiredAction {
            rule_id: self.rules[index].id.clone(),
            device: self.rules[index].action_device,
            endpoint: self.rules[index].action_endpoint,
            action: self.rules[index].action,
        })
    }

    fn set_online(&mut self, device: DeviceId, online: bool) {
        if online {
            if !self.online_devices.contains(&device) {
                if self.online_devices.len() >= MAX_TRACKED_PROPS {
                    self.online_devices.remove(0);
                }
                self.online_devices.push(device);
            }
        } else {
            self.online_devices.retain(|d| *d != device);
        }
    }

    fn is_online(&self, device: DeviceId) -> bool {
        self.online_devices.contains(&device)
    }

    fn remember(&mut self, device: DeviceId, endpoint: u8, property: &'static str, value: Value) {
        if let Some(entry) = self.props.iter_mut().find(|entry| {
            entry.device == device && entry.endpoint == endpoint && entry.property == property
        }) {
            entry.value = value;
            return;
        }
        if self.props.len() >= MAX_TRACKED_PROPS {
            self.props.remove(0);
        }
        self.props.push(TrackedProp {
            device,
            endpoint,
            property,
            value,
        });
    }

    fn target_already_matches(&self, device: DeviceId, endpoint: u8, action: Action) -> bool {
        let prop_name = match action {
            Action::SetBrightness(_) => BRIGHTNESS.name(),
            Action::SetPower(_) => POWER.name(),
        };
        let Some(entry) = self.props.iter().find(|entry| {
            entry.device == device && entry.endpoint == endpoint && entry.property == prop_name
        }) else {
            return false;
        };
        match (action, entry.value) {
            (Action::SetBrightness(target), Value::Number(current)) => {
                (current - f32::from(target)).abs() < 0.5
            }
            (Action::SetPower(target), Value::Bool(current)) => current == target,
            _ => false,
        }
    }
}

fn evaluate(value: Value, op: CompareOp, threshold: Threshold) -> bool {
    match (value, threshold) {
        (Value::Number(v), Threshold::Number(t)) => match op {
            CompareOp::Lt => v < t,
            CompareOp::Le => v <= t,
            CompareOp::Gt => v > t,
            CompareOp::Ge => v >= t,
            CompareOp::Eq => (v - t).abs() < 1e-4,
            CompareOp::Ne => (v - t).abs() >= 1e-4,
        },
        (Value::Bool(v), Threshold::Bool(t)) => match op {
            CompareOp::Eq => v == t,
            CompareOp::Ne => v != t,
            _ => false,
        },
        _ => false,
    }
}

fn evaluate_rearm(value: Value, op: CompareOp, threshold: Threshold, hysteresis: f32) -> bool {
    match (value, threshold) {
        (Value::Number(v), Threshold::Number(t)) => match op {
            CompareOp::Lt => v >= t + hysteresis,
            CompareOp::Le => v > t + hysteresis,
            CompareOp::Gt => v <= t - hysteresis,
            CompareOp::Ge => v < t - hysteresis,
            CompareOp::Eq => (v - t).abs() >= hysteresis.max(1e-4),
            CompareOp::Ne => (v - t).abs() < 1e-4,
        },
        (Value::Bool(v), Threshold::Bool(t)) => !evaluate(Value::Bool(v), op, Threshold::Bool(t)),
        _ => false,
    }
}

fn action_name(action: Action) -> &'static str {
    match action {
        Action::SetBrightness(_) => "set_brightness",
        Action::SetPower(_) => "set_power",
    }
}
