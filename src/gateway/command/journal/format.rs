//! Compact, versioned command records. Legacy JSON v1 and binary v2 remain readable.
use super::Stored;
use crate::gateway::command::{Action, Command, Failure, MAX_COMMAND_ID_BYTES, Outcome};
use crate::gateway::model::DeviceId;
use anyhow::{Context, bail, ensure};
use serde::Deserialize;

const VERSION: u8 = 3;
const LEGACY_VERSION: u8 = 2;
const HEADER_BYTES: usize = 20;
const ON: u8 = 1 << 0;
const DELIVERED: u8 = 1 << 1;
const HAS_EXPIRY: u8 = 1 << 2;
const BLE_DEVICE: u8 = 1 << 3;
const BRIGHTNESS: u8 = 1 << 4;
const VALID_FLAGS: u8 = ON | DELIVERED | HAS_EXPIRY | BLE_DEVICE | BRIGHTNESS;

#[derive(Deserialize)]
struct LegacyRecord {
    command: LegacyCommand,
    outcome: Option<Outcome>,
    delivered: bool,
}
#[derive(Deserialize)]
struct LegacyCommand {
    command_id: String,
    device: [u8; 8],
    endpoint: u8,
    on: bool,
    expires_at_ms: Option<u64>,
}

impl Stored {
    pub(super) fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let id = self.command.command_id.as_bytes();
        ensure!(
            !id.is_empty() && id.len() <= MAX_COMMAND_ID_BYTES,
            "invalid command ID length"
        );
        ensure!(self.command.is_valid(), "invalid command");
        let mut flags = if self.delivered { DELIVERED } else { 0 };
        if self.command.expires_at_ms.is_some() {
            flags |= HAS_EXPIRY;
        }
        match (self.command.device, self.command.action) {
            (DeviceId::Zigbee(_), Action::SetPower(on)) => {
                if on {
                    flags |= ON;
                }
            }
            (DeviceId::Ble(_), Action::SetBrightness(_)) => flags |= BLE_DEVICE | BRIGHTNESS,
            (DeviceId::Ble(_), Action::SetPower(on)) => {
                flags |= BLE_DEVICE;
                if on {
                    flags |= ON;
                }
            }
            _ => bail!("invalid device/action combination"),
        }
        let mut bytes = Vec::with_capacity(HEADER_BYTES + id.len());
        bytes.extend_from_slice(&[
            VERSION,
            flags,
            self.command.endpoint,
            encode_outcome(self.outcome),
        ]);
        match (self.command.device, self.command.action) {
            (DeviceId::Zigbee(ieee), Action::SetPower(_)) => bytes.extend_from_slice(&ieee),
            (DeviceId::Ble(mac), Action::SetBrightness(value)) => {
                bytes.extend_from_slice(&mac);
                bytes.push(value);
                bytes.push(0);
            }
            (DeviceId::Ble(mac), Action::SetPower(_)) => {
                bytes.extend_from_slice(&mac);
                bytes.push(0);
                bytes.push(0);
            }
            _ => bail!("invalid device/action combination"),
        }
        bytes.extend_from_slice(&self.command.expires_at_ms.unwrap_or_default().to_le_bytes());
        bytes.extend_from_slice(id);
        Ok(bytes)
    }

    pub(super) fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        if bytes.first() == Some(&b'{') {
            let legacy: LegacyRecord = serde_json::from_slice(bytes)?;
            let device =
                DeviceId::from_ieee(legacy.command.device).context("invalid legacy device ID")?;
            let command = Command::set_power(
                legacy.command.command_id,
                device,
                legacy.command.endpoint,
                legacy.command.on,
                legacy.command.expires_at_ms,
            );
            ensure!(command.is_valid(), "invalid legacy command");
            return Ok(Self {
                command,
                outcome: legacy.outcome,
                delivered: legacy.delivered,
            });
        }
        ensure!(
            (HEADER_BYTES + 1..=HEADER_BYTES + MAX_COMMAND_ID_BYTES).contains(&bytes.len()),
            "invalid command record length"
        );
        match bytes[0] {
            LEGACY_VERSION => Self::decode_v2(bytes),
            VERSION => Self::decode_v3(bytes),
            version => bail!("invalid command record version {version}"),
        }
    }

    fn decode_v2(bytes: &[u8]) -> anyhow::Result<Self> {
        ensure!(
            bytes[1] & !(ON | DELIVERED | HAS_EXPIRY) == 0,
            "invalid v2 command flags"
        );
        let endpoint = bytes[2];
        ensure!((1..=240).contains(&endpoint), "invalid command endpoint");
        let device =
            DeviceId::from_ieee(bytes[4..12].try_into()?).context("invalid command device ID")?;
        let expiry = u64::from_le_bytes(bytes[12..20].try_into()?);
        ensure!(
            bytes[1] & HAS_EXPIRY != 0 || expiry == 0,
            "unexpected v2 expiry value"
        );
        let command_id = std::str::from_utf8(&bytes[20..])?.to_owned();
        let command = Command::set_power(
            command_id,
            device,
            endpoint,
            bytes[1] & ON != 0,
            (bytes[1] & HAS_EXPIRY != 0).then_some(expiry),
        );
        ensure!(command.is_valid(), "invalid v2 command");
        Ok(Self {
            command,
            outcome: decode_outcome(bytes[3])?,
            delivered: bytes[1] & DELIVERED != 0,
        })
    }

    fn decode_v3(bytes: &[u8]) -> anyhow::Result<Self> {
        let flags = bytes[1];
        ensure!(flags & !VALID_FLAGS == 0, "invalid command flags");
        let ble = flags & BLE_DEVICE != 0;
        let brightness = flags & BRIGHTNESS != 0;
        ensure!(
            !(!ble && brightness) && !(brightness && flags & ON != 0),
            "invalid action flags"
        );
        let endpoint = bytes[2];
        ensure!((1..=240).contains(&endpoint), "invalid command endpoint");
        let (device, action) = if ble && brightness {
            ensure!(
                endpoint == 1 && bytes[11] == 0 && bytes[10] <= 100,
                "invalid BLE record"
            );
            (
                DeviceId::from_ble(bytes[4..10].try_into()?).context("invalid BLE device ID")?,
                Action::SetBrightness(bytes[10]),
            )
        } else if ble {
            ensure!(
                endpoint == 2 && bytes[10] == 0 && bytes[11] == 0,
                "invalid BLE power record"
            );
            (
                DeviceId::from_ble(bytes[4..10].try_into()?).context("invalid BLE device ID")?,
                Action::SetPower(flags & ON != 0),
            )
        } else {
            (
                DeviceId::from_ieee(bytes[4..12].try_into()?)
                    .context("invalid Zigbee device ID")?,
                Action::SetPower(flags & ON != 0),
            )
        };
        let expiry = u64::from_le_bytes(bytes[12..20].try_into()?);
        ensure!(
            flags & HAS_EXPIRY != 0 || expiry == 0,
            "unexpected expiry value"
        );
        let command = Command {
            command_id: std::str::from_utf8(&bytes[20..])?.to_owned(),
            device,
            endpoint,
            action,
            expires_at_ms: (flags & HAS_EXPIRY != 0).then_some(expiry),
        };
        ensure!(command.is_valid(), "invalid command");
        Ok(Self {
            command,
            outcome: decode_outcome(bytes[3])?,
            delivered: flags & DELIVERED != 0,
        })
    }
}

fn encode_outcome(outcome: Option<Outcome>) -> u8 {
    match outcome {
        None => 0,
        Some(Outcome::Accepted) => 1,
        Some(Outcome::Succeeded) => 2,
        Some(Outcome::Expired) => 3,
        Some(Outcome::Failed(Failure::ClockUnsynced)) => 4,
        Some(Outcome::Failed(Failure::DeviceOffline)) => 5,
        Some(Outcome::Failed(Failure::UnsupportedAction)) => 6,
        Some(Outcome::Failed(Failure::DeviceTimeout)) => 7,
        Some(Outcome::Failed(Failure::ExecutionUncertain)) => 8,
        Some(Outcome::Failed(Failure::Rejected)) => 9,
    }
}
fn decode_outcome(code: u8) -> anyhow::Result<Option<Outcome>> {
    Ok(match code {
        0 => None,
        1 => Some(Outcome::Accepted),
        2 => Some(Outcome::Succeeded),
        3 => Some(Outcome::Expired),
        4 => Some(Outcome::Failed(Failure::ClockUnsynced)),
        5 => Some(Outcome::Failed(Failure::DeviceOffline)),
        6 => Some(Outcome::Failed(Failure::UnsupportedAction)),
        7 => Some(Outcome::Failed(Failure::DeviceTimeout)),
        8 => Some(Outcome::Failed(Failure::ExecutionUncertain)),
        9 => Some(Outcome::Failed(Failure::Rejected)),
        _ => bail!("invalid command outcome {code}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(command: Command) -> Stored {
        Stored {
            command,
            outcome: Some(Outcome::Accepted),
            delivered: true,
        }
    }
    fn zigbee(id: String) -> Command {
        Command::set_power(
            id,
            DeviceId::from_ieee([7; 8]).unwrap(),
            240,
            true,
            Some(55),
        )
    }
    fn ble_power(id: String, on: bool) -> Command {
        Command::set_power(
            id,
            DeviceId::from_ble([1, 2, 3, 4, 5, 6]).unwrap(),
            2,
            on,
            Some(55),
        )
    }
    fn ble(id: String, value: u8) -> Command {
        Command::set_brightness(
            id,
            DeviceId::from_ble([1, 2, 3, 4, 5, 6]).unwrap(),
            1,
            value,
            None,
        )
    }

    #[test]
    fn reads_v1_json_and_v2_binary_and_round_trips_v3() {
        let json = br#"{"command":{"command_id":"old","device":[8,7,6,5,4,3,2,1],"endpoint":1,"on":true,"expires_at_ms":null},"outcome":"Accepted","delivered":false}"#;
        let decoded = Stored::decode(json).unwrap();
        assert_eq!(decoded.command.action, Action::SetPower(true));
        let mut v2 = vec![2, ON | HAS_EXPIRY, 1, 2];
        v2.extend_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]);
        v2.extend_from_slice(&55u64.to_le_bytes());
        v2.extend_from_slice(b"old");
        assert_eq!(
            Stored::decode(&v2).unwrap().command.action,
            Action::SetPower(true)
        );
        for command in [
            zigbee("zb-command".into()),
            ble("ble-command".into(), 0),
            ble("ble-command".into(), 50),
            ble("ble-command".into(), 100),
            ble_power("ble-bz-on".into(), true),
            ble_power("ble-bz-off".into(), false),
            zigbee("x".repeat(128)),
        ] {
            let bytes = stored(command.clone()).encode().unwrap();
            assert!(bytes.len() <= 148);
            assert_eq!(bytes[0], 3);
            assert_eq!(Stored::decode(&bytes).unwrap().command, command);
        }
    }

    #[test]
    fn rejects_invalid_brightness_flags_and_reserved_bytes() {
        assert!(stored(ble("bad".into(), 101)).encode().is_err());
        let mut bytes = stored(ble("ok".into(), 50)).encode().unwrap();
        bytes[1] &= !BLE_DEVICE;
        assert!(Stored::decode(&bytes).is_err());
        let mut bytes = stored(ble("ok".into(), 50)).encode().unwrap();
        bytes[1] |= ON;
        assert!(Stored::decode(&bytes).is_err());
        let mut bytes = stored(ble("ok".into(), 50)).encode().unwrap();
        bytes[11] = 1;
        assert!(Stored::decode(&bytes).is_err());
        let mut bytes = stored(ble("ok".into(), 50)).encode().unwrap();
        bytes[10] = 101;
        assert!(Stored::decode(&bytes).is_err());
        let mut bytes = stored(zigbee("ok".into())).encode().unwrap();
        bytes[1] |= 1 << 5;
        assert!(Stored::decode(&bytes).is_err());
    }
}
