//! Minimal stateless stack VM for rule condition expressions.
//!
//! Programs are postfix bytecode compiled by [`super::script`]. There are no
//! jumps, loops, variables or calls: execution is bounded by the program size
//! and the fixed stack depth. Any missing property, type mismatch or non-finite
//! number makes evaluation return `false`; the VM never panics.
use super::model::{CompareOp, TriggerDevice};
use crate::gateway::model::{DeviceId, Value};

pub const MAX_INSTRUCTIONS: usize = 64;
pub const MAX_STACK_DEPTH: usize = 8;
pub const MAX_CONSTS: usize = 32;
pub const MAX_PROPS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConstValue {
    Bool(bool),
    Number(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropRef {
    pub device: TriggerDevice,
    pub endpoint: u8,
    pub property: &'static str,
}

impl PropRef {
    pub fn matches_event(self, device: DeviceId, endpoint: u8, property: &'static str) -> bool {
        self.device.matches(device) && self.endpoint == endpoint && self.property == property
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instr {
    LoadConst(u8),
    LoadProp(u8),
    Compare(CompareOp),
    Not,
    And,
    Or,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Program {
    pub code: Vec<Instr>,
    pub consts: Vec<ConstValue>,
    pub props: Vec<PropRef>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum StackValue {
    Bool(bool),
    Number(f32),
    /// Missing property, wrong type or non-finite value. Comparisons treat it
    /// as false; boolean operators propagate it with three-valued logic.
    Invalid,
}

impl Program {
    /// Structural validation: bounded length, valid indices, balanced stack.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.code.is_empty() {
            return Err("empty expression");
        }
        if self.code.len() > MAX_INSTRUCTIONS {
            return Err("expression too long");
        }
        if self.consts.len() > MAX_CONSTS {
            return Err("too many constants");
        }
        if self.props.len() > MAX_PROPS {
            return Err("too many property reads");
        }
        let mut depth: usize = 0;
        for instr in &self.code {
            match *instr {
                Instr::LoadConst(index) => {
                    if usize::from(index) >= self.consts.len() {
                        return Err("constant index out of range");
                    }
                    depth += 1;
                    if depth > MAX_STACK_DEPTH {
                        return Err("expression nesting too deep");
                    }
                }
                Instr::LoadProp(index) => {
                    if usize::from(index) >= self.props.len() {
                        return Err("property index out of range");
                    }
                    depth += 1;
                    if depth > MAX_STACK_DEPTH {
                        return Err("expression nesting too deep");
                    }
                }
                Instr::Compare(_) | Instr::And | Instr::Or => {
                    if depth < 2 {
                        return Err("expression stack underflow");
                    }
                    depth -= 1;
                }
                Instr::Not => {
                    if depth == 0 {
                        return Err("expression stack underflow");
                    }
                }
            }
        }
        if depth != 1 {
            return Err("expression does not produce one value");
        }
        Ok(())
    }

    /// Evaluate the expression against cached property values.
    pub fn eval(&self, mut lookup: impl FnMut(&PropRef) -> Option<Value>) -> bool {
        if self.validate().is_err() {
            return false;
        }
        let mut stack = [StackValue::Bool(false); MAX_STACK_DEPTH];
        let mut depth: usize = 0;
        for instr in &self.code {
            match *instr {
                Instr::LoadConst(index) => {
                    let Some(&constant) = self.consts.get(usize::from(index)) else {
                        return false;
                    };
                    let value = match constant {
                        ConstValue::Bool(value) => StackValue::Bool(value),
                        ConstValue::Number(value) if value.is_finite() => StackValue::Number(value),
                        ConstValue::Number(_) => StackValue::Invalid,
                    };
                    if depth >= MAX_STACK_DEPTH {
                        return false;
                    }
                    stack[depth] = value;
                    depth += 1;
                }
                Instr::LoadProp(index) => {
                    let Some(prop) = self.props.get(usize::from(index)) else {
                        return false;
                    };
                    let value = match lookup(prop) {
                        Some(Value::Bool(value)) => StackValue::Bool(value),
                        Some(Value::Number(value)) if value.is_finite() => {
                            StackValue::Number(value)
                        }
                        Some(Value::Number(_)) | Some(Value::Text(_)) | None => StackValue::Invalid,
                    };
                    if depth >= MAX_STACK_DEPTH {
                        return false;
                    }
                    stack[depth] = value;
                    depth += 1;
                }
                Instr::Compare(op) => {
                    if depth < 2 {
                        return false;
                    }
                    let rhs = stack[depth - 1];
                    let lhs = stack[depth - 2];
                    let result = match compare(lhs, rhs, op) {
                        Some(result) => StackValue::Bool(result),
                        None => StackValue::Invalid,
                    };
                    depth -= 1;
                    stack[depth - 1] = result;
                }
                Instr::Not => {
                    if depth < 1 {
                        return false;
                    }
                    stack[depth - 1] = match stack[depth - 1] {
                        StackValue::Bool(value) => StackValue::Bool(!value),
                        StackValue::Number(_) | StackValue::Invalid => StackValue::Invalid,
                    };
                }
                Instr::And | Instr::Or => {
                    if depth < 2 {
                        return false;
                    }
                    let rhs = stack[depth - 1];
                    let lhs = stack[depth - 2];
                    let result = match (instr, lhs, rhs) {
                        (Instr::And, StackValue::Bool(false), _)
                        | (Instr::And, _, StackValue::Bool(false)) => StackValue::Bool(false),
                        (Instr::And, StackValue::Bool(true), StackValue::Bool(true)) => {
                            StackValue::Bool(true)
                        }
                        (Instr::Or, StackValue::Bool(true), _)
                        | (Instr::Or, _, StackValue::Bool(true)) => StackValue::Bool(true),
                        (Instr::Or, StackValue::Bool(false), StackValue::Bool(false)) => {
                            StackValue::Bool(false)
                        }
                        _ => StackValue::Invalid,
                    };
                    depth -= 1;
                    stack[depth - 1] = result;
                }
            }
        }
        depth == 1 && stack[0] == StackValue::Bool(true)
    }
}

fn compare(lhs: StackValue, rhs: StackValue, op: CompareOp) -> Option<bool> {
    match (lhs, rhs) {
        (StackValue::Number(a), StackValue::Number(b)) if a.is_finite() && b.is_finite() => {
            Some(match op {
                CompareOp::Lt => a < b,
                CompareOp::Le => a <= b,
                CompareOp::Gt => a > b,
                CompareOp::Ge => a >= b,
                CompareOp::Eq => (a - b).abs() < 1e-4,
                CompareOp::Ne => (a - b).abs() >= 1e-4,
            })
        }
        (StackValue::Bool(a), StackValue::Bool(b)) => match op {
            CompareOp::Eq => Some(a == b),
            CompareOp::Ne => Some(a != b),
            _ => None,
        },
        _ => None,
    }
}
