//! Deterministic, I/O-free TCA rule engine with edge-triggering, hysteresis,
//! cooldown, and target-state deduplication.
use super::model::{FiredAction, MAX_TRACKED_PROPS, Rule, RuleSet, RuleStatus};
use super::vm::Program;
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
                expression: rule.expression.clone(),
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
                return self.evaluate_for_trigger(device, endpoint, property.name(), now_ms);
            }
            GatewayEvent::RadioZigbee { .. } => return Vec::new(),
        }
    }

    fn evaluate_program(&self, program: &Program) -> bool {
        program.eval(|needed| {
            self.props
                .iter()
                .rev()
                .find(|entry| {
                    needed.device.matches(entry.device)
                        && entry.endpoint == needed.endpoint
                        && entry.property == needed.property
                })
                .map(|entry| entry.value)
        })
    }

    fn evaluate_for_trigger(
        &mut self,
        device: DeviceId,
        endpoint: u8,
        property: &'static str,
        now_ms: u64,
    ) -> Vec<FiredAction> {
        let mut actions = Vec::new();
        for index in 0..self.rules.len() {
            let rule = &self.rules[index];
            if !rule.enabled
                || !rule
                    .trigger
                    .props
                    .iter()
                    .any(|needed| needed.matches_event(device, endpoint, property))
            {
                continue;
            }
            if let Some(fired) = self.try_fire_rule(index, now_ms) {
                actions.push(fired);
            }
        }
        actions
    }

    fn evaluate_for_target(&mut self, target: DeviceId, now_ms: u64) -> Vec<FiredAction> {
        let mut actions = Vec::new();
        for index in 0..self.rules.len() {
            let rule = &self.rules[index];
            if !rule.enabled || rule.action_device != target {
                continue;
            }
            if let Some(fired) = self.try_fire_rule(index, now_ms) {
                actions.push(fired);
            }
        }
        actions
    }

    fn try_fire_rule(&mut self, index: usize, now_ms: u64) -> Option<FiredAction> {
        let triggered = self.evaluate_program(&self.rules[index].trigger);
        let rearm = self.evaluate_program(&self.rules[index].rearm);
        if rearm {
            self.states[index].armed = true;
        }
        if !triggered || !self.states[index].armed {
            return None;
        }

        let action_device = self.rules[index].action_device;
        let action_endpoint = self.rules[index].action_endpoint;
        let action = self.rules[index].action;
        let cooldown_s = self.rules[index].cooldown_s;

        // Keep rule armed until target device is actually online (avoids boot-race DEVICE_OFFLINE).
        if !self.is_online(action_device) {
            return None;
        }

        let cooldown_ms = u64::from(cooldown_s).saturating_mul(1_000);
        if self.states[index]
            .last_fired_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < cooldown_ms)
        {
            return None;
        }

        if self.target_already_matches(action_device, action_endpoint, action) {
            self.states[index].armed = false;
            return None;
        }

        self.states[index].armed = false;
        self.states[index].last_fired_ms = Some(now_ms);
        self.states[index].fire_count = self.states[index].fire_count.saturating_add(1);
        self.total_fired = self.total_fired.saturating_add(1);
        Some(FiredAction {
            rule_id: self.rules[index].id.clone(),
            device: action_device,
            endpoint: action_endpoint,
            action,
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
        if let Some(index) = self.props.iter().position(|entry| {
            entry.device == device && entry.endpoint == endpoint && entry.property == property
        }) {
            let mut updated = self.props.remove(index);
            updated.value = value;
            self.props.push(updated);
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
        let Some(entry) = self.props.iter().rev().find(|entry| {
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

fn action_name(action: Action) -> &'static str {
    match action {
        Action::SetBrightness(_) => "set_brightness",
        Action::SetPower(_) => "set_power",
    }
}
