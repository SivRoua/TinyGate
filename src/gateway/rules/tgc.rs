//! Binary compiled rule container `.tgc` (tg compiled file).
//!
//! The gateway executes rules loaded from `/sdcard/rules.tgc`; `.tgs` script
//! sources are compiled to this format by the host tool or by the gateway's
//! upload paths. The format stores validated postfix VM programs, rule
//! metadata and a trailing CRC32 so corrupted or truncated SD files are
//! rejected instead of silently running a partial rule set.
use super::model::{
    CompareOp, MAX_RULES, Rule, RuleSet, SUPPORTED_VERSION, TriggerDevice,
};
use super::vm::{self, ConstValue, Instr, Program, PropRef};
use crate::gateway::command::Action;
use crate::gateway::model::{
    BRIGHTNESS, DeviceId, HUMIDITY, ILLUMINANCE, POWER, TEMPERATURE,
};
use std::fmt;

pub const MAGIC: &[u8; 4] = b"TGC1";
pub const FORMAT_VERSION: u8 = 1;
/// Maximum compiled file size accepted from SD or local HTTP upload.
pub const MAX_TGC_BYTES: usize = 7 * 1024;
/// Maximum compiled payload accepted in a remote MQTT `tgc-v1` update.
pub const MAX_REMOTE_TGC_BYTES: usize = 4 * 1024;

const RULE_FLAG_ENABLED: u8 = 0x01;
const ACTION_SET_POWER: u8 = 1;
const ACTION_SET_BRIGHTNESS: u8 = 2;
const DEVICE_ANY: u8 = 0;
const DEVICE_ZIGBEE: u8 = 1;
const DEVICE_BLE: u8 = 2;
const CONST_BOOL: u8 = 0;
const CONST_NUMBER: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TgCError(pub String);

impl fmt::Display for TgCError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for TgCError {}

fn error(message: impl Into<String>) -> TgCError {
    TgCError(message.into())
}

fn property_id(name: &str) -> Option<u8> {
    match name {
        "temperature" => Some(0),
        "humidity" => Some(1),
        "illuminance" => Some(2),
        "power" => Some(3),
        "brightness" => Some(4),
        _ => None,
    }
}

fn property_name(id: u8) -> Option<&'static str> {
    match id {
        0 => Some(TEMPERATURE.name()),
        1 => Some(HUMIDITY.name()),
        2 => Some(ILLUMINANCE.name()),
        3 => Some(POWER.name()),
        4 => Some(BRIGHTNESS.name()),
        _ => None,
    }
}

fn compare_code(op: CompareOp) -> u8 {
    match op {
        CompareOp::Eq => 0,
        CompareOp::Ne => 1,
        CompareOp::Lt => 2,
        CompareOp::Le => 3,
        CompareOp::Gt => 4,
        CompareOp::Ge => 5,
    }
}

fn compare_from_code(code: u8) -> Option<CompareOp> {
    match code {
        0 => Some(CompareOp::Eq),
        1 => Some(CompareOp::Ne),
        2 => Some(CompareOp::Lt),
        3 => Some(CompareOp::Le),
        4 => Some(CompareOp::Gt),
        5 => Some(CompareOp::Ge),
        _ => None,
    }
}

fn write_device(out: &mut Vec<u8>, device: TriggerDevice) {
    match device {
        TriggerDevice::Any => out.push(DEVICE_ANY),
        TriggerDevice::Exact(DeviceId::Zigbee(ieee)) => {
            out.push(DEVICE_ZIGBEE);
            out.extend_from_slice(&ieee);
        }
        TriggerDevice::Exact(DeviceId::Ble(mac)) => {
            out.push(DEVICE_BLE);
            out.extend_from_slice(&mac);
        }
    }
}

fn write_program(out: &mut Vec<u8>, program: &Program) -> Result<(), TgCError> {
    program.validate().map_err(|message| error(message))?;
    let code_len = u8::try_from(program.code.len())
        .map_err(|_| error("program has too many instructions"))?;
    let const_len = u8::try_from(program.consts.len())
        .map_err(|_| error("program has too many constants"))?;
    let prop_len =
        u8::try_from(program.props.len()).map_err(|_| error("program reads too many properties"))?;
    out.push(code_len);
    out.push(const_len);
    out.push(prop_len);
    for constant in &program.consts {
        match constant {
            ConstValue::Bool(value) => {
                out.push(CONST_BOOL);
                out.push(u8::from(*value));
            }
            ConstValue::Number(value) => {
                if !value.is_finite() {
                    return Err(error("non-finite numeric constant"));
                }
                out.push(CONST_NUMBER);
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    for prop in &program.props {
        write_device(out, prop.device);
        out.push(prop.endpoint);
        let id = property_id(prop.property).ok_or_else(|| error("unknown property"))?;
        out.push(id);
    }
    for instr in &program.code {
        match *instr {
            Instr::LoadConst(index) => {
                out.push(1);
                out.push(index);
            }
            Instr::LoadProp(index) => {
                out.push(2);
                out.push(index);
            }
            Instr::Compare(op) => {
                out.push(3);
                out.push(compare_code(op));
            }
            Instr::Not => {
                out.push(4);
                out.push(0);
            }
            Instr::And => {
                out.push(5);
                out.push(0);
            }
            Instr::Or => {
                out.push(6);
                out.push(0);
            }
        }
    }
    Ok(())
}

/// Serialize a validated rule set to deterministic `.tgc` bytes (trailing
/// CRC32 included).
pub fn encode_ruleset(ruleset: &RuleSet) -> Result<Vec<u8>, TgCError> {
    if ruleset.rules.len() > MAX_RULES {
        return Err(error(format!("too many rules (max {MAX_RULES})")));
    }
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(MAGIC);
    out.push(FORMAT_VERSION);
    out.extend_from_slice(&ruleset.version.to_le_bytes());
    out.push(ruleset.rules.len() as u8);
    for rule in &ruleset.rules {
        if rule.id.is_empty() || rule.id.len() > usize::from(u8::MAX) {
            return Err(error("rule id length out of range"));
        }
        if rule.expression.len() > usize::from(u16::MAX) {
            return Err(error("rule expression too long"));
        }
        out.push(rule.id.len() as u8);
        out.extend_from_slice(rule.id.as_bytes());
        out.push(if rule.enabled { RULE_FLAG_ENABLED } else { 0 });
        out.extend_from_slice(&(rule.expression.len() as u16).to_le_bytes());
        out.extend_from_slice(rule.expression.as_bytes());
        out.extend_from_slice(&rule.cooldown_s.to_le_bytes());
        let (kind, value) = match rule.action {
            Action::SetPower(on) => (ACTION_SET_POWER, u8::from(on)),
            Action::SetBrightness(level) => (ACTION_SET_BRIGHTNESS, level),
        };
        out.push(kind);
        write_device(&mut out, TriggerDevice::Exact(rule.action_device));
        out.push(rule.action_endpoint);
        out.push(value);
        write_program(&mut out, &rule.trigger)?;
        write_program(&mut out, &rule.rearm)?;
    }
    let checksum = crc32(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    if out.len() > MAX_TGC_BYTES {
        return Err(error(format!(
            "compiled rules {} bytes exceed {} byte limit",
            out.len(),
            MAX_TGC_BYTES
        )));
    }
    Ok(out)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn read_u8(&mut self) -> Result<u8, TgCError> {
        let byte = *self
            .data
            .get(self.pos)
            .ok_or_else(|| error("unexpected end of tgc file"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], TgCError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| error("tgc length overflow"))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| error("unexpected end of tgc file"))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u16(&mut self) -> Result<u16, TgCError> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, TgCError> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_f32(&mut self) -> Result<f32, TgCError> {
        let bytes = self.read_bytes(4)?;
        Ok(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_string(&mut self, len: usize) -> Result<String, TgCError> {
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| error("tgc string is not valid UTF-8"))
    }
}

fn read_device(reader: &mut Reader<'_>) -> Result<TriggerDevice, TgCError> {
    match reader.read_u8()? {
        DEVICE_ANY => Ok(TriggerDevice::Any),
        DEVICE_ZIGBEE => {
            let bytes = reader.read_bytes(8)?;
            let mut ieee = [0u8; 8];
            ieee.copy_from_slice(bytes);
            DeviceId::from_ieee(ieee)
                .map(TriggerDevice::Exact)
                .ok_or_else(|| error("invalid Zigbee device ID in tgc"))
        }
        DEVICE_BLE => {
            let bytes = reader.read_bytes(6)?;
            let mut mac = [0u8; 6];
            mac.copy_from_slice(bytes);
            DeviceId::from_ble(mac)
                .map(TriggerDevice::Exact)
                .ok_or_else(|| error("invalid BLE device ID in tgc"))
        }
        _ => Err(error("unknown device type in tgc")),
    }
}

fn read_program(reader: &mut Reader<'_>) -> Result<Program, TgCError> {
    let code_len = usize::from(reader.read_u8()?);
    let const_len = usize::from(reader.read_u8()?);
    let prop_len = usize::from(reader.read_u8()?);
    if code_len == 0 || code_len > vm::MAX_INSTRUCTIONS {
        return Err(error("invalid instruction count in tgc"));
    }
    if const_len > vm::MAX_CONSTS {
        return Err(error("invalid constant count in tgc"));
    }
    if prop_len > vm::MAX_PROPS {
        return Err(error("invalid property count in tgc"));
    }
    let mut consts = Vec::with_capacity(const_len);
    for _ in 0..const_len {
        match reader.read_u8()? {
            CONST_BOOL => match reader.read_u8()? {
                0 => consts.push(ConstValue::Bool(false)),
                1 => consts.push(ConstValue::Bool(true)),
                _ => return Err(error("invalid boolean constant in tgc")),
            },
            CONST_NUMBER => {
                let value = reader.read_f32()?;
                if !value.is_finite() {
                    return Err(error("non-finite numeric constant in tgc"));
                }
                consts.push(ConstValue::Number(value));
            }
            _ => return Err(error("unknown constant type in tgc")),
        }
    }
    let mut props = Vec::with_capacity(prop_len);
    for _ in 0..prop_len {
        let device = read_device(reader)?;
        let endpoint = reader.read_u8()?;
        if endpoint == 0 {
            return Err(error("invalid endpoint in tgc"));
        }
        let property = property_name(reader.read_u8()?)
            .ok_or_else(|| error("unknown property id in tgc"))?;
        props.push(PropRef {
            device,
            endpoint,
            property,
        });
    }
    let mut code = Vec::with_capacity(code_len);
    for _ in 0..code_len {
        let opcode = reader.read_u8()?;
        let operand = reader.read_u8()?;
        let instr = match opcode {
            1 => Instr::LoadConst(operand),
            2 => Instr::LoadProp(operand),
            3 => Instr::Compare(
                compare_from_code(operand).ok_or_else(|| error("unknown compare op in tgc"))?,
            ),
            4 if operand == 0 => Instr::Not,
            5 if operand == 0 => Instr::And,
            6 if operand == 0 => Instr::Or,
            4..=6 => return Err(error("invalid operand for opcode in tgc")),
            _ => return Err(error("unknown opcode in tgc")),
        };
        code.push(instr);
    }
    let program = Program {
        code,
        consts,
        props,
    };
    program.validate().map_err(|message| error(message))?;
    Ok(program)
}

/// Parse and validate `.tgc` bytes. Rejects bad magic/version, CRC mismatch,
/// out-of-range indices, unknown opcodes, invalid devices and malformed actions.
pub fn decode_ruleset(data: &[u8]) -> Result<RuleSet, TgCError> {
    if data.len() < 4 + 4 {
        return Err(error("tgc file is too short"));
    }
    if data.len() > MAX_TGC_BYTES {
        return Err(error(format!(
            "tgc file {} bytes exceeds {} byte limit",
            data.len(),
            MAX_TGC_BYTES
        )));
    }
    let body = &data[..data.len() - 4];
    let stored = u32::from_le_bytes([
        data[data.len() - 4],
        data[data.len() - 3],
        data[data.len() - 2],
        data[data.len() - 1],
    ]);
    if crc32(body) != stored {
        return Err(error("tgc checksum mismatch"));
    }
    let mut reader = Reader::new(body);
    if reader.read_bytes(4)? != MAGIC {
        return Err(error("bad tgc magic"));
    }
    if reader.read_u8()? != FORMAT_VERSION {
        return Err(error("unsupported tgc format version"));
    }
    let rules_version = reader.read_u32()?;
    if rules_version != SUPPORTED_VERSION {
        return Err(error("unsupported rules version in tgc"));
    }
    let rule_count = usize::from(reader.read_u8()?);
    if rule_count > MAX_RULES {
        return Err(error(format!("too many rules in tgc (max {MAX_RULES})")));
    }
    let mut rules = Vec::with_capacity(rule_count);
    for _ in 0..rule_count {
        let id_len = usize::from(reader.read_u8()?);
        if id_len == 0 {
            return Err(error("empty rule id in tgc"));
        }
        let id = reader.read_string(id_len)?;
        let flags = reader.read_u8()?;
        if flags & !RULE_FLAG_ENABLED != 0 {
            return Err(error("unknown rule flags in tgc"));
        }
        let enabled = flags & RULE_FLAG_ENABLED != 0;
        let expression_len = usize::from(reader.read_u16()?);
        let expression = reader.read_string(expression_len)?;
        let cooldown_s = reader.read_u32()?;
        let action_kind = reader.read_u8()?;
        let action_device = match read_device(&mut reader)? {
            TriggerDevice::Exact(device) => device,
            TriggerDevice::Any => return Err(error("action device cannot be wildcard")),
        };
        let action_endpoint = reader.read_u8()?;
        let action_value = reader.read_u8()?;
        let action = match action_kind {
            ACTION_SET_POWER => {
                if action_value > 1 {
                    return Err(error("invalid boolean action value in tgc"));
                }
                if action_device.ble_address().is_some() {
                    if action_endpoint != 2 {
                        return Err(error("BLE set_power endpoint must be 2"));
                    }
                } else if !(1..=240).contains(&action_endpoint) {
                    return Err(error("Zigbee action endpoint must be in 1..=240"));
                }
                Action::SetPower(action_value == 1)
            }
            ACTION_SET_BRIGHTNESS => {
                if action_device.ble_address().is_none() {
                    return Err(error("set_brightness requires a BLE device"));
                }
                if action_endpoint != 1 || action_value > 100 {
                    return Err(error("invalid BLE set_brightness action in tgc"));
                }
                Action::SetBrightness(action_value)
            }
            _ => return Err(error("unknown action kind in tgc")),
        };
        let trigger = read_program(&mut reader)?;
        if trigger.props.is_empty() {
            return Err(error("trigger expression has no property reads in tgc"));
        }
        let rearm = read_program(&mut reader)?;
        rules.push(Rule {
            id,
            enabled,
            expression,
            trigger,
            rearm,
            cooldown_s,
            action_device,
            action_endpoint,
            action,
        });
    }
    if reader.remaining() != 0 {
        return Err(error("trailing bytes in tgc"));
    }
    Ok(RuleSet {
        version: rules_version,
        rules,
    })
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard padded base64 encoding for the MQTT `tgc-v1` payload.
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(BASE64_ALPHABET[usize::from(b0 >> 2)] as char);
        out.push(BASE64_ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[usize::from(b2 & 0x3f)] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode standard padded base64, bounded by `max_bytes` to avoid oversized
/// allocations from a malicious MQTT payload.
pub fn base64_decode(text: &str, max_bytes: usize) -> Result<Vec<u8>, TgCError> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(error("invalid base64 length"));
    }
    let max_encoded = max_bytes.div_ceil(3) * 4;
    if bytes.len() > max_encoded {
        return Err(error("base64 payload exceeds size limit"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (chunk_index, chunk) in bytes.chunks_exact(4).enumerate() {
        let last = chunk_index + 1 == bytes.len() / 4;
        let padding = usize::from(chunk[2] == b'=') + usize::from(chunk[3] == b'=');
        if padding > 0 && !last {
            return Err(error("base64 padding before end"));
        }
        if chunk[2] == b'=' && chunk[3] != b'=' {
            return Err(error("invalid base64 padding"));
        }
        let a = base64_value(chunk[0])?;
        let b = base64_value(chunk[1])?;
        let c = if chunk[2] == b'=' {
            0
        } else {
            base64_value(chunk[2])?
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            base64_value(chunk[3])?
        };
        if padding == 2 && b & 0x0f != 0 {
            return Err(error("non-canonical base64 padding bits"));
        }
        if padding == 1 && c & 0x03 != 0 {
            return Err(error("non-canonical base64 padding bits"));
        }
        out.push((a << 2) | (b >> 4));
        if padding < 2 {
            out.push((b << 4) | (c >> 2));
        }
        if padding == 0 {
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn base64_value(byte: u8) -> Result<u8, TgCError> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(error("invalid base64 character")),
    }
}
