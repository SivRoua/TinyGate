//! Host harness: the Zigbee policy runs against a fake radio and memory store.
#![allow(dead_code)]

extern crate self as esp_idf_svc;

#[path = "../../../src/gateway/ble_command.rs"]
pub mod ble_command;
#[path = "../../../src/gateway/ble_scan.rs"]
pub mod ble_scan;
#[path = "../../../src/gateway/bus.rs"]
pub mod bus;
#[path = "../../../src/gateway/command/mod.rs"]
pub mod command;
#[path = "../../../src/gateway/management.rs"]
pub mod management;
#[path = "../../../src/gateway/mdns.rs"]
pub mod mdns;
#[path = "../../../src/gateway/model.rs"]
pub mod model;
#[path = "../../../src/gateway/power_policy.rs"]
pub mod power_policy;
#[path = "../../../src/gateway/provisioning.rs"]
pub mod provisioning;
#[path = "../../../src/gateway/zigbee/service.rs"]
pub mod service;
#[path = "../../../src/gateway/rules/mod.rs"]
pub mod rules;
#[path = "../../../src/gateway/settings.rs"]
pub mod settings;
#[path = "../../../src/gateway/storage/files.rs"]
pub mod storage_files;
#[path = "../../../src/gateway/storage/spool.rs"]
pub mod storage_spool;
#[path = "../../../src/drivers/radio/zigbee_event.rs"]
pub mod zigbee_event;

#[path = "../../../src/gateway/uplink/client.rs"]
pub mod uplink_client;
#[path = "../../../src/gateway/uplink/mqtt.rs"]
pub mod uplink_mqtt;
pub use uplink_mqtt as mqtt;
#[path = "../../../src/gateway/uplink/translate.rs"]
pub mod uplink_translate;
#[path = "../../../src/ui/render.rs"]
pub mod ui_render;
pub mod uplink {
    pub use crate::uplink_client as client;
    pub use crate::uplink_mqtt as mqtt;
    pub use crate::uplink_translate as translate;
}

#[path = "../../../src/gateway/wifi_keepalive.rs"]
pub mod wifi_keepalive;

pub mod gateway {
    pub use crate::{
        ble_command, ble_scan, bus, command, management, mdns, model, provisioning, rules,
        settings, uplink, wifi_keepalive,
    };
}

pub mod drivers {
    pub mod radio {
        pub use crate::zigbee_event;
    }
}

// Keep the std timer-queue implementation linked even though this harness
// never starts an executor.
#[allow(dead_code)]
const _: fn() -> embassy_executor::Executor = embassy_executor::Executor::new;

pub mod nvs {
    use anyhow::Result;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub struct EspDefaultNvsPartition(Arc<Mutex<HashMap<String, Vec<u8>>>>);

    impl EspDefaultNvsPartition {
        pub fn take() -> Result<Self> {
            Ok(Self::default())
        }
    }

    pub struct EspDefaultNvs(EspDefaultNvsPartition);

    impl EspDefaultNvs {
        pub fn new(partition: EspDefaultNvsPartition, _: &str, _: bool) -> Result<Self> {
            Ok(Self(partition))
        }

        pub fn blob_len(&self, key: &str) -> Result<Option<usize>> {
            Ok(self.0.0.lock().unwrap().get(key).map(Vec::len))
        }

        pub fn get_blob<'a>(&self, key: &str, out: &'a mut [u8]) -> Result<Option<&'a [u8]>> {
            let records = self.0.0.lock().unwrap();
            let Some(bytes) = records.get(key) else {
                return Ok(None);
            };
            out.copy_from_slice(bytes);
            Ok(Some(out))
        }

        pub fn set_blob(&self, key: &str, value: &[u8]) -> Result<()> {
            self.0
                .0
                .lock()
                .unwrap()
                .insert(key.to_owned(), value.to_vec());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{Action, Command, Failure, Outcome, Store, Work};
    use crate::model::{DeviceId, HUMIDITY, ILLUMINANCE, POWER, TEMPERATURE, Value};
    use crate::service::Service;
    use crate::service::decode::{decode, reporting, supported};
    use crate::service::peer::Phase;
    use crate::service::pending::{Op, Pending, Receipt};
    use crate::zigbee_event::{
        Attribute, Event, OnOffError, Payload, Radio, Reporting, Source, Status, Target,
        VALUE_CAPACITY,
    };
    use anyhow::Result as AnyResult;
    use embassy_time::{Duration, Instant};

    const IEEE: [u8; 8] = [8, 7, 6, 5, 4, 3, 2, 1];
    const TARGET: Target = Target {
        address: 0x1234,
        endpoint: 2,
        cluster: 0x0006,
    };
    const HEALTHY: Status = Status {
        ready: true,
        channel: 15,
        pan_id: 123,
        last_peer: 0xffff,
        dropped_events: 0,
        join_open: false,
    };

    #[derive(Default)]
    struct FakeRadio {
        writes: Vec<(Target, [u8; 8], bool, u32)>,
        reads: Vec<(Target, u16, u32)>,
        resolutions: Vec<u16>,
        onoff_error: Option<OnOffError>,
    }

    impl Radio for FakeRadio {
        fn status(&mut self) -> AnyResult<Status> {
            anyhow::bail!("fixture supplies status")
        }
        fn poll(&mut self) -> AnyResult<Option<Event>> {
            Ok(None)
        }
        fn permit_join(&mut self, _: u8) -> AnyResult<()> {
            Ok(())
        }
        fn resolve(&mut self, address: u16) -> AnyResult<()> {
            self.resolutions.push(address);
            Ok(())
        }
        fn address_for(&mut self, _: [u8; 8]) -> AnyResult<u16> {
            anyhow::bail!("unknown address")
        }
        fn discover(&mut self, _: u16) -> AnyResult<()> {
            Ok(())
        }
        fn read(&mut self, target: Target, attribute: u16, id: u32) -> AnyResult<()> {
            self.reads.push((target, attribute, id));
            Ok(())
        }
        fn onoff(
            &mut self,
            target: Target,
            ieee: [u8; 8],
            on: bool,
            id: u32,
        ) -> std::result::Result<(), OnOffError> {
            if let Some(error) = self.onoff_error.take() {
                return Err(error);
            }
            self.writes.push((target, ieee, on, id));
            Ok(())
        }
        fn bind(&mut self, _: Target, _: [u8; 8], _: u32) -> AnyResult<()> {
            Ok(())
        }
        fn reporting(&mut self, _: Target, _: Reporting, _: u32) -> AnyResult<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemoryStore {
        work: Vec<Work>,
        recorded: Vec<(String, Outcome)>,
    }

    impl Store for MemoryStore {
        fn next(&mut self, recovery: bool) -> Option<Work> {
            let index = self
                .work
                .iter()
                .position(|work| work.recovery == recovery)?;
            Some(self.work.remove(index))
        }

        fn record(&mut self, command_id: &str, outcome: Outcome) -> anyhow::Result<()> {
            self.recorded.push((command_id.to_owned(), outcome));
            Ok(())
        }
    }

    fn source(target: Target, ieee: [u8; 8], tsn: u8) -> Source {
        Source {
            target,
            ieee,
            tsn,
            profile: 0x0104,
            manufacturer: 0xffff,
        }
    }

    fn raw(cluster: u16, value_type: u8, data: &[u8]) -> Attribute {
        let mut bytes = [0; VALUE_CAPACITY];
        bytes[..data.len()].copy_from_slice(data);
        Attribute {
            source: Source {
                target: Target { cluster, ..TARGET },
                ieee: IEEE,
                profile: 0x0104,
                manufacturer: 0xffff,
                tsn: 1,
            },
            id: 0,
            value_type,
            status: 0,
            is_report: true,
            payload: Payload::Complete {
                bytes,
                len: data.len() as u8,
            },
        }
    }

    fn attribute(target: Target, ieee: [u8; 8], tsn: u8, report: bool) -> Event {
        let mut bytes = [0; VALUE_CAPACITY];
        bytes[0] = 1;
        Event::Attribute(Attribute {
            source: source(target, ieee, tsn),
            id: 0,
            value_type: 0x10,
            status: 0,
            is_report: report,
            payload: Payload::Complete { bytes, len: 1 },
        })
    }

    fn sent(id: u32, tsn: u8) -> Event {
        Event::Transmitted {
            target: TARGET,
            request_id: id,
            tsn,
            status: 0,
        }
    }

    fn work(id: &str, on: bool) -> Work {
        Work {
            command: Command {
                command_id: id.to_owned(),
                device: DeviceId::from_ieee(IEEE).unwrap(),
                endpoint: TARGET.endpoint,
                action: Action::SetPower(on),
                expires_at_ms: None,
            },
            local_deadline: Some(Instant::now() + Duration::from_secs(5)),
            recovery: false,
            was_accepted: false,
        }
    }

    fn outcome(service: &Service<MemoryStore>, id: &str) -> Outcome {
        service
            .store
            .recorded
            .iter()
            .rev()
            .find(|(command, _)| command == id)
            .unwrap()
            .1
    }

    fn add_node(service: &mut Service<MemoryStore>, target: Target, ieee: [u8; 8]) {
        service.event(Event::Join {
            address: target.address,
            ieee,
        });
        service.event(Event::Endpoint(source(target, ieee, 0)));
    }

    #[test]
    fn set_power_requires_fresh_matching_readback_and_survives_faults() {
        let _lock = bus::TEST_LOCK.lock().unwrap();
        let mut radio = FakeRadio::default();
        let mut service = Service::new(MemoryStore::default());
        service.status(HEALTHY, &mut radio);
        add_node(&mut service, TARGET, IEEE);
        add_node(
            &mut service,
            Target {
                address: 0x1235,
                ..TARGET
            },
            [2; 8],
        );

        service.store.work.push(work("on", true));
        radio.onoff_error = Some(OnOffError::RouteUnknown);
        service.tick(Some(&mut radio));
        assert!(radio.writes.is_empty());
        assert_eq!(radio.resolutions, [TARGET.address]);
        assert_eq!(outcome(&service, "on"), Outcome::Accepted);

        service.event(Event::Identity {
            address: TARGET.address,
            ieee: IEEE,
            status: 0,
        });
        service.tick(Some(&mut radio));
        let (target, ieee, on, write_id) = radio.writes[0];
        assert_eq!((target, ieee, on), (TARGET, IEEE, true));
        assert_ne!(write_id, 0);

        service.event(sent(write_id, 1));
        service.tick(Some(&mut radio));
        let (_, _, read_id) = radio.reads[0];
        assert_ne!(read_id, write_id);

        // Same value from the wrong peer or an unsolicited report cannot
        // complete the command.
        service.event(attribute(
            Target {
                address: 0x1235,
                ..TARGET
            },
            [2; 8],
            2,
            false,
        ));
        service.event(attribute(TARGET, IEEE, 2, true));
        service.event(sent(read_id, 2));
        assert_eq!(outcome(&service, "on"), Outcome::Accepted);
        service.event(attribute(TARGET, IEEE, 2, false));
        service.tick(Some(&mut radio));
        assert_eq!(outcome(&service, "on"), Outcome::Succeeded);

        service.store.work.push(work("reject", false));
        service.tick(Some(&mut radio));
        let reject_id = radio.writes[1].3;
        service.event(Event::DefaultResponse {
            source: source(TARGET, IEEE, 3),
            command: 0,
            status: 1,
        });
        service.event(sent(reject_id, 3));
        service.tick(Some(&mut radio));
        assert_eq!(
            outcome(&service, "reject"),
            Outcome::Failed(Failure::Rejected)
        );

        service.store.work.push(work("late", true));
        service.tick(Some(&mut radio));
        let late_id = radio.writes[2].3;
        let too_late = Instant::now() + Duration::from_secs(6);
        service.command_event(sent(late_id, 4), too_late);
        service.tick(Some(&mut radio));
        assert_eq!(outcome(&service, "late"), Outcome::Expired);
        service.event(attribute(TARGET, IEEE, 4, false));
        assert_eq!(outcome(&service, "late"), Outcome::Expired);

        service.store.work.push(work("overflow", false));
        service.tick(Some(&mut radio));
        service.status(
            Status {
                dropped_events: 1,
                ..HEALTHY
            },
            &mut radio,
        );
        service.tick(Some(&mut radio));
        assert_eq!(
            outcome(&service, "overflow"),
            Outcome::Failed(Failure::ExecutionUncertain)
        );

        radio.onoff_error = Some(OnOffError::RouteChanged);
        service.store.work.push(work("route-conflict", true));
        service.tick(Some(&mut radio));
        service.tick(Some(&mut radio));
        assert_eq!(
            outcome(&service, "route-conflict"),
            Outcome::Failed(Failure::DeviceOffline)
        );
        assert_eq!(radio.writes.len(), 4);

        let new_target = Target {
            address: 0x1236,
            ..TARGET
        };
        add_node(&mut service, new_target, IEEE);
        service.store.work.push(work("rejoin", true));
        service.tick(Some(&mut radio));
        assert_eq!(radio.writes.last().unwrap().0, new_target);
    }

    #[test]
    fn decode_accepts_only_standard_attributes_with_valid_values() {
        let temperature = raw(0x0402, 0x29, &(-1250i16).to_le_bytes());
        let power = raw(0x0006, 0x10, &[1]);
        assert_eq!(
            decode(&temperature),
            Some((
                TEMPERATURE,
                crate::model::Value::Number(-12.5)
            ))
        );
        assert_eq!(
            decode(&power),
            Some((
                POWER,
                crate::model::Value::Bool(true)
            ))
        );
        assert_eq!(decode(&Attribute { status: 1, ..power }), None);
        assert_eq!(decode(&raw(0x0006, 0x10, &[2])), None);
        assert_eq!(decode(&raw(0x0402, 0x29, &i16::MIN.to_le_bytes())), None);
        assert_eq!(
            decode(&raw(0x0405, 0x21, &5000u16.to_le_bytes())),
            Some((HUMIDITY, Value::Number(50.0)))
        );
        assert_eq!(decode(&raw(0x0405, 0x21, &u16::MAX.to_le_bytes())), None);
    }

    #[test]
    fn pending_matches_an_early_read_by_identity_endpoint_and_tsn() {
        let mut pending = Pending::new(42, TARGET, IEEE, Op::Read(0), Instant::now());
        let source = source(TARGET, IEEE, 8);
        let attribute = Attribute {
            source,
            id: 0,
            value_type: 0x10,
            status: 0,
            is_report: false,
            payload: Payload::Unavailable,
        };
        assert_eq!(pending.feed(Event::Attribute(attribute)), None);
        assert_eq!(
            pending.feed(Event::Transmitted {
                target: TARGET,
                request_id: 42,
                tsn: 8,
                status: 0
            }),
            Some(Receipt::Attribute(attribute))
        );
    }

    #[test]
    fn pending_accepts_the_all_records_configuration_ack() {
        let mut pending = Pending::new(43, TARGET, IEEE, Op::Configure(0), Instant::now());
        let source = source(TARGET, IEEE, 9);
        assert_eq!(
            pending.feed(Event::Transmitted {
                target: TARGET,
                request_id: 43,
                tsn: 9,
                status: 0
            }),
            None
        );
        assert_eq!(
            pending.feed(Event::ReportingConfigured {
                source,
                attribute: u16::MAX,
                status: 0
            }),
            Some(Receipt::Configured)
        );
    }

    #[test]
    fn recovers_a_local_command_by_readback_without_requiring_a_deadline() {
        let _lock = bus::TEST_LOCK.lock().unwrap();
        let mut radio = FakeRadio::default();
        let mut service = Service::new(MemoryStore::default());
        service.status(HEALTHY, &mut radio);
        add_node(&mut service, TARGET, IEEE);

        let mut recovery = work("recover", true);
        recovery.local_deadline = None;
        recovery.recovery = true;
        recovery.was_accepted = true;
        service.store.work.push(recovery);
        service.tick(Some(&mut radio));

        // The old code refused to read back because a rebooted local command
        // has no deadline; it waited out the grace window instead.
        let (_, _, read_id) = radio.reads[0];
        service.event(sent(read_id, 7));
        service.event(attribute(TARGET, IEEE, 7, false));
        service.tick(Some(&mut radio));
        assert_eq!(outcome(&service, "recover"), Outcome::Succeeded);
    }

    #[test]
    fn keeps_a_single_setup_request_in_flight() {
        let _lock = bus::TEST_LOCK.lock().unwrap();
        let mut radio = FakeRadio::default();
        let mut service = Service::new(MemoryStore::default());
        service.status(HEALTHY, &mut radio);
        add_node(&mut service, TARGET, IEEE);

        let now = Instant::now();
        service.maintain(&mut radio, now); // peer discovery slot
        service.maintain(&mut radio, now); // first setup request
        let first = service.setup.as_ref().unwrap().id;
        let reads = radio.reads.len();

        // The endpoint stays "due" until the response or the setup timeout
        // arrives; that must not reissue (and replace) the pending request.
        service.maintain(&mut radio, now);
        assert_eq!(service.setup.as_ref().unwrap().id, first);
        assert_eq!(radio.reads.len(), reads);
    }

    #[test]
    fn marks_reporting_subscribed_only_after_bind_and_configuration_ack() {
        let _lock = bus::TEST_LOCK.lock().unwrap();
        let mut radio = FakeRadio::default();
        let mut service = Service::new(MemoryStore::default());
        service.status(HEALTHY, &mut radio);
        add_node(&mut service, TARGET, IEEE);

        let now = Instant::now();
        service.maintain(&mut radio, now);
        service.maintain(&mut radio, now);
        let read = service.setup.as_ref().unwrap();
        assert_eq!(read.phase, Phase::Read);
        let read_id = read.id;
        service.event(sent(read_id, 1));
        service.event(attribute(TARGET, IEEE, 1, false));

        let later = now + Duration::from_secs(1);
        service.maintain(&mut radio, later);
        let bind = service.setup.as_ref().unwrap();
        assert_eq!(bind.phase, Phase::Bind);
        let bind_id = bind.id;
        service.event(Event::Bound {
            target: TARGET,
            ieee: [2; 8],
            request_id: bind_id,
            status: 0,
        });
        assert_eq!(service.setup.as_ref().unwrap().phase, Phase::Bind);
        service.event(Event::Bound {
            target: Target {
                endpoint: TARGET.endpoint + 1,
                ..TARGET
            },
            ieee: IEEE,
            request_id: bind_id,
            status: 0,
        });
        assert_eq!(service.setup.as_ref().unwrap().phase, Phase::Bind);
        service.event(Event::Bound {
            target: TARGET,
            ieee: IEEE,
            request_id: bind_id,
            status: 0,
        });

        service.maintain(&mut radio, later);
        let config = service.setup.as_ref().unwrap();
        assert_eq!(config.phase, Phase::Configure);
        let config_id = config.id;
        service.event(sent(config_id, 2));
        let device = DeviceId::from_ieee(IEEE).unwrap();
        assert_eq!(service.peers[&device].endpoints[0].phase, Phase::Configure);
        service.event(Event::ReportingConfigured {
            source: source(TARGET, IEEE, 2),
            attribute: u16::MAX,
            status: 0,
        });
        assert_eq!(service.peers[&device].endpoints[0].phase, Phase::Subscribed);
    }

    #[test]
    fn illuminance_attribute_decodes_to_lux_and_sets_up_the_ep() {
        let _lock = bus::TEST_LOCK.lock().unwrap();

        // 0x0400 MeasuredValue: lux = 10^((measured - 1) / 10000).
        assert_eq!(
            decode(&raw(0x0400, 0x21, &1u16.to_le_bytes())),
            Some((ILLUMINANCE, Value::Number(1.0)))
        );
        assert_eq!(
            decode(&raw(0x0400, 0x21, &10001u16.to_le_bytes())),
            Some((ILLUMINANCE, Value::Number(10.0)))
        );
        // 0x0000 and 0xFFFF are reserved as "invalid".
        assert!(decode(&raw(0x0400, 0x21, &0u16.to_le_bytes())).is_none());
        assert!(decode(&raw(0x0400, 0x21, &u16::MAX.to_le_bytes())).is_none());
        // An int16 payload on the illuminance cluster is not a measurement.
        assert!(decode(&raw(0x0400, 0x29, &1u16.to_le_bytes())).is_none());

        assert!(supported(0x0400));
        let reporting = reporting(0x0400);
        assert_eq!(reporting.value_type, 0x21);
        assert_eq!(reporting.change, 8u16.to_le_bytes());

        // A reporting endpoint on 0x0400 must enter the setup pipeline, unlike
        // clusters the gateway has no semantics for.
        let mut radio = FakeRadio::default();
        let mut service = Service::new(MemoryStore::default());
        service.status(HEALTHY, &mut radio);
        let light = Target {
            cluster: 0x0400,
            ..TARGET
        };
        add_node(&mut service, light, IEEE);
        let unknown = Target {
            cluster: 0x0b05,
            ..TARGET
        };
        add_node(&mut service, unknown, IEEE);
        let device = DeviceId::from_ieee(IEEE).unwrap();
        let endpoints = &service.peers[&device].endpoints;
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].target.cluster, 0x0400);
    }

    #[test]
    fn humidity_attribute_decodes_to_percent_rh_and_registers_reporting() {
        // Relative Humidity Measurement 0x0405: uint16 in 0.01 %RH.
        assert_eq!(
            decode(&raw(0x0405, 0x21, &4800u16.to_le_bytes())),
            Some((HUMIDITY, Value::Number(48.0)))
        );
        // 0xFFFF is the ZCL "invalid" value and 0x29 is the wrong type.
        assert!(decode(&raw(0x0405, 0x21, &u16::MAX.to_le_bytes())).is_none());
        assert!(decode(&raw(0x0405, 0x29, &4800u16.to_le_bytes())).is_none());

        assert!(supported(0x0405));
        let reporting = reporting(0x0405);
        assert_eq!(reporting.value_type, 0x21);
        assert_eq!(reporting.change, 100u16.to_le_bytes());
    }
}

#[cfg(test)]
mod local_net_tests {
    use super::management::{GatewayInfo, ManagementState, SnapshotValue};
    use super::mdns::{MdnsAdvert, build_announcement, build_response};
    use super::model::{DeviceId, GatewayEvent, HUMIDITY, ILLUMINANCE, TEMPERATURE, Value};

    fn info() -> GatewayInfo {
        GatewayInfo {
            gateway_id: "tinygate-dev".to_string(),
            hostname: "tinygate-fe0b".to_string(),
            instance_name: "TinyGate-fe0b".to_string(),
            boot_id: "boot_7".to_string(),
            boot_counter: 7,
            port: 8080,
        }
    }

    fn advert() -> MdnsAdvert {
        MdnsAdvert {
            instance_name: "TinyGate-fe0b".to_string(),
            hostname: "tinygate-fe0b".to_string(),
            port: 8080,
            txt: vec![
                ("gw".to_string(), "tinygate-dev".to_string()),
                ("proto".to_string(), "1".to_string()),
                ("path".to_string(), "/api/v1".to_string()),
            ],
        }
    }

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut packet = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.trim_end_matches('.').split('.') {
            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }
        packet.push(0);
        packet.extend_from_slice(&qtype.to_be_bytes());
        packet.extend_from_slice(&1u16.to_be_bytes());
        packet
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|window| window == needle)
    }

    #[test]
    fn management_state_collects_dynamic_properties_and_presence() {
        let device = DeviceId::from_ieee([1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let mut state = ManagementState::new(info());
        state.set_network(true, [192, 168, 5, 227]);
        state.apply_event(GatewayEvent::RadioZigbee { ready: true });
        state.apply_event(GatewayEvent::PeerPresence {
            device,
            address: 0x1234,
            online: true,
        });
        state.apply_event(GatewayEvent::Property {
            device,
            endpoint: 1,
            property: TEMPERATURE,
            value: Value::Number(23.5),
        });
        state.apply_event(GatewayEvent::Property {
            device,
            endpoint: 1,
            property: HUMIDITY,
            value: Value::Number(48.0),
        });
        state.apply_event(GatewayEvent::Property {
            device,
            endpoint: 1,
            property: ILLUMINANCE,
            value: Value::Number(912.5),
        });

        let info = state.info_json();
        assert_eq!(info["gateway_id"], "tinygate-dev");
        assert_eq!(info["ip"], "192.168.5.227");
        assert_eq!(info["port"], 8080);
        assert_eq!(info["zigbee_ready"], true);
        assert_eq!(info["device_count"], 1);

        let devices = state.devices_json();
        let list = devices["devices"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["device_id"], device.to_string());
        assert_eq!(list[0]["online"], true);
        let props = &list[0]["endpoints"]["1"]["properties"];
        assert_eq!(props["temperature"]["value"], 23.5);
        assert_eq!(props["temperature"]["unit"], "degC");
        assert_eq!(props["humidity"]["unit"], "%RH");
        assert_eq!(props["illuminance"]["value"], 912.5);
        assert_eq!(
            state.devices_json()["devices"][0]["endpoints"]["1"]["properties"]["temperature"]
                ["value"],
            serde_json::json!(23.5)
        );
        let _ = SnapshotValue::Bool(true);

        state.apply_event(GatewayEvent::PeerPresence {
            device,
            address: 0x1234,
            online: false,
        });
        let devices = state.devices_json();
        assert_eq!(devices["devices"][0]["online"], false);
    }

    #[test]
    fn mdns_responds_to_ptr_query_with_srv_txt_and_a() {
        let packet = build_response(
            &query("_tinygate._tcp.local", 12),
            &advert(),
            [192, 168, 5, 227],
        )
        .expect("PTR query should be answered");
        assert_eq!(u16::from_be_bytes([packet[6], packet[7]]), 4);
        assert!(contains_bytes(&packet, b"TinyGate-fe0b"));
        assert!(contains_bytes(&packet, b"_tinygate"));
        assert!(contains_bytes(&packet, b"gw=tinygate-dev"));
        assert!(contains_bytes(&packet, &[192, 168, 5, 227]));
    }

    #[test]
    fn mdns_answers_host_lookup_and_ignores_other_names() {
        let packet = build_response(
            &query("TINYGATE-FE0B.local", 1),
            &advert(),
            [10, 0, 0, 9],
        )
        .expect("case-insensitive A lookup");
        assert_eq!(u16::from_be_bytes([packet[6], packet[7]]), 1);
        assert!(contains_bytes(&packet, &[10, 0, 0, 9]));

        assert!(build_response(&query("_http._tcp.local", 12), &advert(), [10, 0, 0, 9]).is_none());
        // A response packet must never be answered again.
        let mut response = build_announcement(&advert(), [10, 0, 0, 9]);
        response[2] |= 0x80;
        assert!(build_response(&response, &advert(), [10, 0, 0, 9]).is_none());
    }
}

#[cfg(test)]
mod uplink_tests {
    use super::command::{Action, Command, Failure, Outcome, ResultEvent};
    use super::model::{DeviceId, GatewayEvent, HUMIDITY, TEMPERATURE, Value};
    use super::uplink::translate::{
        CommandDecision, EventIdentity, command_result_json, parse_gateway_command, status_json,
        translate_event,
    };
    use serde_json::json;

    fn identity() -> EventIdentity {
        EventIdentity {
            gateway_id: "tinygate-dev".to_string(),
            boot_id: "boot_7".to_string(),
            boot_counter: 7,
        }
    }

    #[test]
    fn property_event_matches_tinygate_mqtt_contract() {
        let device = DeviceId::from_ieee([0xc8, 0xda, 0x29, 0xff, 0xfe, 0x0b, 0x5a, 0x64]).unwrap();
        let event = translate_event(
            &identity(),
            3,
            Some(1_797_000_000_123),
            12_345,
            GatewayEvent::Property {
                device,
                endpoint: 1,
                property: TEMPERATURE,
                value: Value::Number(21.5),
            },
        )
        .expect("finite property");
        assert_eq!(event["schema_version"], 1);
        assert_eq!(event["event_id"], "tinygate-dev:boot_7:3");
        assert_eq!(event["gateway_id"], "tinygate-dev");
        assert_eq!(event["device_id"], device.to_string());
        assert_eq!(event["boot_id"], "boot_7");
        assert_eq!(event["boot_counter"], 7);
        assert_eq!(event["seq"], 3);
        assert_eq!(event["type"], "property_reported");
        assert_eq!(event["occurred_at_ms"], 1_797_000_000_123u64);
        assert_eq!(event["uptime_ms"], 12_345);
        assert_eq!(event["replayed"], false);
        assert_eq!(event["data"]["endpoint"], "1");
        assert_eq!(event["data"]["property"], "temperature");
        assert_eq!(event["data"]["value"], 21.5);
    }

    #[test]
    fn presence_radio_and_non_finite_numbers_are_handled() {
        let device = DeviceId::from_ieee([1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let presence = translate_event(
            &identity(),
            4,
            None,
            99,
            GatewayEvent::PeerPresence {
                device,
                address: 0x1234,
                online: false,
            },
        )
        .expect("presence event");
        assert_eq!(presence["type"], "device_presence");
        assert_eq!(presence["occurred_at_ms"], serde_json::Value::Null);
        assert_eq!(presence["data"], json!({"online": false}));

        assert!(
            translate_event(
                &identity(),
                5,
                None,
                0,
                GatewayEvent::RadioZigbee { ready: true }
            )
            .is_none()
        );
        assert!(
            translate_event(
                &identity(),
                6,
                None,
                0,
                GatewayEvent::Property {
                    device,
                    endpoint: 1,
                    property: HUMIDITY,
                    value: Value::Number(f32::NAN),
                }
            )
            .is_none()
        );
    }

    #[test]
    fn status_and_command_results_match_contract() {
        let status = status_json(&identity(), "conn_7_1", 1, false, None, "0.1.0");
        assert_eq!(status["online"], false);
        assert_eq!(status["reported_at_ms"], serde_json::Value::Null);
        assert_eq!(status["connection_id"], "conn_7_1");
        assert_eq!(status["connection_seq"], 1);

        let command = Command {
            command_id: "cmd_1".to_string(),
            device: DeviceId::from_ieee([1; 8]).unwrap(),
            endpoint: 1,
            action: Action::SetPower(true),
            expires_at_ms: Some(1_797_000_010_000),
        };
        let accepted = command_result_json(
            "tinygate-dev",
            &ResultEvent {
                command: command.clone(),
                outcome: Outcome::Accepted,
            },
        );
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["result_seq"], 1);
        assert_eq!(accepted["reported_state"], serde_json::Value::Null);
        assert_eq!(accepted["error"], serde_json::Value::Null);

        let succeeded = command_result_json(
            "tinygate-dev",
            &ResultEvent {
                command: command.clone(),
                outcome: Outcome::Succeeded,
            },
        );
        assert_eq!(succeeded["status"], "succeeded");
        assert_eq!(succeeded["result_seq"], 2);
        assert_eq!(succeeded["reported_state"], json!({"power": true}));
        assert_eq!(succeeded["error"], serde_json::Value::Null);

        let failed = command_result_json(
            "tinygate-dev",
            &ResultEvent {
                command: command.clone(),
                outcome: Outcome::Failed(Failure::DeviceTimeout),
            },
        );
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"]["code"], "DEVICE_TIMEOUT");

        let expired = command_result_json(
            "tinygate-dev",
            &ResultEvent {
                command,
                outcome: Outcome::Expired,
            },
        );
        assert_eq!(expired["status"], "expired");
        assert_eq!(expired["error"]["code"], "COMMAND_EXPIRED");
    }

    #[test]
    fn inbound_command_is_validated_before_the_journal() {
        let device = "zb_0102030405060708";
        let payload = json!({
            "schema_version": 1,
            "command_id": "cmd_9",
            "gateway_id": "tinygate-dev",
            "device_id": device,
            "endpoint": "1",
            "action": "set_power",
            "params": {"power": true},
            "issued_at_ms": 1_797_000_000_000u64,
            "expires_at_ms": 1_797_000_005_000u64
        });
        match parse_gateway_command(
            payload.to_string().as_bytes(),
            "tinygate-dev",
            Some(1_797_000_001_000),
        ) {
            Ok(CommandDecision::Submit(command)) => {
                assert_eq!(command.command_id, "cmd_9");
                assert_eq!(command.action, Action::SetPower(true));
                assert_eq!(command.endpoint, 1);
                assert_eq!(command.expires_at_ms, Some(1_797_000_005_000));
            }
            _ => panic!("valid command should submit"),
        }

        let mut unsupported = payload.clone();
        unsupported["action"] = json!("reboot");
        match parse_gateway_command(
            unsupported.to_string().as_bytes(),
            "tinygate-dev",
            Some(1_797_000_001_000),
        ) {
            Ok(CommandDecision::Reject {
                command_id,
                device_id,
                endpoint,
                status,
                code,
                ..
            }) => {
                assert_eq!(status, "failed");
                assert_eq!(code, "UNSUPPORTED_ACTION");
                assert_eq!(command_id, "cmd_9");
                assert_eq!(device_id, device);
                assert_eq!(endpoint, "1");
            }
            _ => panic!("unsupported action should reject"),
        }

        match parse_gateway_command(
            payload.to_string().as_bytes(),
            "tinygate-dev",
            Some(1_797_000_006_000),
        ) {
            Ok(CommandDecision::Reject { status, code, .. }) => {
                assert_eq!(status, "expired");
                assert_eq!(code, "COMMAND_EXPIRED");
            }
            _ => panic!("expired command should reject"),
        }

        match parse_gateway_command(payload.to_string().as_bytes(), "tinygate-dev", None) {
            Ok(CommandDecision::Reject { code, .. }) => assert_eq!(code, "CLOCK_UNSYNCED"),
            _ => panic!("unsynced clock should reject"),
        }

        let mut bad_device = payload.clone();
        bad_device["device_id"] = json!("not-a-device");
        match parse_gateway_command(
            bad_device.to_string().as_bytes(),
            "tinygate-dev",
            Some(1_797_000_001_000),
        ) {
            Ok(CommandDecision::Reject { code, .. }) => assert_eq!(code, "INVALID_ARGUMENT"),
            _ => panic!("bad device should reject"),
        }

        assert!(parse_gateway_command(b"not json", "tinygate-dev", None).is_err());
        assert!(
            parse_gateway_command(
                payload.to_string().as_bytes(),
                "another-gateway",
                Some(1_797_000_001_000)
            )
            .is_err()
        );
    }

    #[test]
    fn mqtt_client_round_trip_against_mock_broker() {
        use super::uplink::client::{MqttClient, PlainTcp};
        use super::uplink::mqtt::{ConnectConfig, Packet, Will};
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        fn read_frame(stream: &mut std::net::TcpStream) -> Vec<u8> {
            let mut header = [0u8; 2];
            stream.read_exact(&mut header).unwrap();
            let mut length = usize::from(header[1] & 0x7f);
            let mut shift = 128;
            let mut last = header[1];
            let mut bytes = vec![header[0], header[1]];
            while last & 0x80 != 0 {
                let mut next = [0u8; 1];
                stream.read_exact(&mut next).unwrap();
                bytes.push(next[0]);
                last = next[0];
                length += usize::from(next[0] & 0x7f) * shift;
                shift *= 128;
            }
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).unwrap();
            bytes.extend_from_slice(&body);
            bytes
        }

        fn frame(header: u8, body: &[u8]) -> Vec<u8> {
            let mut out = vec![header];
            let mut length = body.len();
            loop {
                let mut digit = (length % 128) as u8;
                length /= 128;
                if length > 0 {
                    digit |= 0x80;
                }
                out.push(digit);
                if length == 0 {
                    break;
                }
            }
            out.extend_from_slice(body);
            out
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let broker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let connect = read_frame(&mut stream);
            assert_eq!(connect[0] >> 4, 1);
            assert!(connect.windows(16).any(|w| w == b"tinygate-cmdtest"));
            stream.write_all(&[0x20, 0x02, 0x00, 0x00]).unwrap();

            let subscribe = read_frame(&mut stream);
            assert_eq!(subscribe[0] >> 4, 8);
            // SUBSCRIBE: header+len(2), packet id(2), topic...
            let suback = frame(0x90, &[subscribe[2], subscribe[3], 0x01]);
            stream.write_all(&suback).unwrap();

            let publish = read_frame(&mut stream);
            assert_eq!(publish[0] >> 4, 3);
            let topic_len = usize::from(u16::from_be_bytes([publish[2], publish[3]]));
            let packet_id = [
                publish[4 + topic_len],
                publish[5 + topic_len],
            ];
            stream
                .write_all(&frame(0x40, &packet_id))
                .unwrap();

            let topic = b"tinygate/v1/gateways/tinygate-dev/commands";
            let payload = br#"{"command_id":"cmd_x"}"#;
            let mut body = Vec::new();
            body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
            body.extend_from_slice(topic);
            body.extend_from_slice(&9u16.to_be_bytes());
            body.extend_from_slice(payload);
            stream.write_all(&frame(0x32, &body)).unwrap();
            let puback = read_frame(&mut stream);
            assert_eq!(puback, vec![0x40, 0x02, 0x00, 0x09]);

            let ping = read_frame(&mut stream);
            assert_eq!(ping, vec![0xC0, 0x00]);
            stream.write_all(&[0xD0, 0x00]).unwrap();

            // Keep the socket open until the client drops it.
            let mut sink = [0u8; 16];
            let _ = stream.read(&mut sink);
        });

        let transport = PlainTcp::connect("127.0.0.1", address.port(), Duration::from_secs(2))
            .expect("connect mock broker");
        let will_payload = br#"{"online":false}"#;
        let config = ConnectConfig {
            client_id: "tinygate-cmdtest",
            keep_alive_secs: 30,
            username: Some("gw"),
            password: Some("secret"),
            will: Some(Will {
                topic: "tinygate/v1/gateways/tinygate-dev/status",
                payload: will_payload,
                qos: 1,
                retain: true,
            }),
        };
        let mut client = MqttClient::connect(transport, &config).expect("CONNACK");
        client
            .subscribe("tinygate/v1/gateways/tinygate-dev/commands", 1)
            .expect("SUBACK");
        client
            .publish(
                "tinygate/v1/gateways/tinygate-dev/events",
                b"{\"event_id\":\"e\"}",
                1,
                false,
            )
            .expect("PUBACK");
        let message = client
            .poll(Duration::from_millis(500))
            .expect("poll")
            .expect("command message");
        assert_eq!(message.topic, "tinygate/v1/gateways/tinygate-dev/commands");
        assert_eq!(message.payload, b"{\"command_id\":\"cmd_x\"}");
        client.ping().expect("PINGRESP");
        // Verify the packet type decoder still recognizes the control packets.
        assert_eq!(
            super::uplink::mqtt::decode_packet(0xD0, &[]).unwrap(),
            Packet::PingResp
        );
        broker.join().unwrap();
    }

    #[test]
    fn brightness_commands_and_result_state_are_protocol_specific() {
        let payload = json!({"schema_version":1,"command_id":"ble_1","gateway_id":"tinygate-dev","device_id":"ble_010203040506","endpoint":"1","action":"set_brightness","params":{"brightness":50},"issued_at_ms":1,"expires_at_ms":1_797_000_005_000u64});
        let CommandDecision::Submit(command) = parse_gateway_command(
            payload.to_string().as_bytes(),
            "tinygate-dev",
            Some(1_797_000_001_000),
        )
        .unwrap() else {
            panic!("brightness should submit");
        };
        assert_eq!(command.action, Action::SetBrightness(50));
        let result = command_result_json(
            "tinygate-dev",
            &ResultEvent {
                command: command.clone(),
                outcome: Outcome::Succeeded,
            },
        );
        assert_eq!(result["reported_state"], json!({"brightness":50}));
        let mut bad = payload.clone();
        bad["device_id"] = json!("zb_0102030405060708");
        assert!(matches!(
            parse_gateway_command(
                bad.to_string().as_bytes(),
                "tinygate-dev",
                Some(1_797_000_001_000)
            )
            .unwrap(),
            CommandDecision::Reject {
                code: "UNSUPPORTED_ACTION",
                ..
            }
        ));
        let mut bad = payload;
        bad["params"]["brightness"] = json!(100.5);
        assert!(matches!(
            parse_gateway_command(
                bad.to_string().as_bytes(),
                "tinygate-dev",
                Some(1_797_000_001_000)
            )
            .unwrap(),
            CommandDecision::Reject {
                code: "INVALID_ARGUMENT",
                ..
            }
        ));
    }
}

#[cfg(test)]
mod ble_command_tests {
    use super::ble_command::{BleAction, BleCommandRunner, LinkState};
    use super::command::{Action, Command, Failure, Outcome, Store, Work};
    use super::model::DeviceId;
    use anyhow::Result;
    use embassy_time::{Duration, Instant};
    use std::collections::VecDeque;

    #[derive(Default)]
    struct MemoryStore {
        queue: VecDeque<Work>,
        results: Vec<(String, Outcome)>,
        fail_records: usize,
    }
    impl Store for MemoryStore {
        fn next(&mut self, recovery: bool) -> Option<Work> {
            let index = self.queue.iter().position(|w| w.recovery == recovery)?;
            self.queue.remove(index)
        }
        fn record(&mut self, id: &str, outcome: Outcome) -> Result<()> {
            if self.fail_records > 0 {
                self.fail_records -= 1;
                anyhow::bail!("injected store failure");
            }
            self.results.push((id.to_owned(), outcome));
            Ok(())
        }
    }
    fn work(id: &str, recovery: bool, cloud: bool, deadline: Instant) -> Work {
        Work {
            command: Command::set_brightness(
                id.into(),
                DeviceId::from_ble([1, 2, 3, 4, 5, 6]).unwrap(),
                1,
                50,
                cloud.then_some(1_797_000_005_000),
            ),
            local_deadline: Some(deadline),
            recovery,
            was_accepted: recovery,
        }
    }
    fn link(ready: bool, brightness: Option<u8>, busy: bool) -> LinkState {
        LinkState {
            connected_device: Some(DeviceId::from_ble([1, 2, 3, 4, 5, 6]).unwrap()),
            ready,
            current_brightness: brightness,
            phone_write_busy: busy,
            ..LinkState::default()
        }
    }

    #[test]
    fn normal_write_waits_for_phone_lane_and_requires_matching_indication() {
        let now = Instant::now();
        let mut store = MemoryStore::default();
        store
            .queue
            .push_back(work("normal", false, false, now + Duration::from_secs(8)));
        let mut runner = BleCommandRunner::new();
        assert_eq!(
            runner.poll(now, &mut store, link(true, Some(0), true)),
            None
        );
        assert!(!runner.is_owning_write_lane());
        assert_eq!(
            runner.poll(now, &mut store, link(true, Some(0), false)),
            Some(BleAction::WriteBrightness { value: 50 })
        );
        assert!(runner.is_owning_write_lane());
        runner.on_write_ack(now, 0, &mut store);
        runner.on_indicated(49, &mut store);
        assert!(!store.results.iter().any(|r| r.1.terminal()));
        runner.on_indicated(50, &mut store);
        assert_eq!(store.results.last().map(|r| r.1), Some(Outcome::Succeeded));
    }

    #[test]
    fn offline_expiry_ack_disconnect_and_local_timeout_are_terminal() {
        let now = Instant::now();
        let mut runner = BleCommandRunner::new();
        let mut store = MemoryStore::default();
        store
            .queue
            .push_back(work("offline", false, false, now + Duration::from_secs(4)));
        runner.poll(now, &mut store, LinkState::default());
        assert_eq!(
            store.results.last().map(|r| r.1),
            Some(Outcome::Failed(Failure::DeviceOffline))
        );
        store.queue.push_back(work("expired", false, false, now));
        runner.poll(now, &mut store, link(true, None, false));
        assert_eq!(
            store.results.last().map(|r| r.1),
            Some(Outcome::Failed(Failure::DeviceTimeout))
        );
        store
            .queue
            .push_back(work("ack", false, false, now + Duration::from_secs(8)));
        assert!(
            runner
                .poll(now, &mut store, link(true, None, false))
                .is_some()
        );
        runner.on_write_ack(now, 1, &mut store);
        assert_eq!(
            store.results.last().map(|r| r.1),
            Some(Outcome::Failed(Failure::ExecutionUncertain))
        );
        store.queue.push_back(work(
            "disconnect",
            false,
            false,
            now + Duration::from_secs(8),
        ));
        assert!(
            runner
                .poll(now, &mut store, link(true, None, false))
                .is_some()
        );
        runner.on_disconnected(&mut store);
        assert_eq!(
            store.results.last().map(|r| r.1),
            Some(Outcome::Failed(Failure::ExecutionUncertain))
        );
    }

    #[test]
    fn recovery_readback_skips_or_replays_and_terminal_persist_retries() {
        let now = Instant::now();
        let mut runner = BleCommandRunner::new();
        let mut store = MemoryStore::default();
        store
            .queue
            .push_back(work("match", true, false, now + Duration::from_secs(8)));
        runner.poll(now, &mut store, link(true, Some(50), false));
        assert_eq!(store.results.last().map(|r| r.1), Some(Outcome::Succeeded));
        store
            .queue
            .push_back(work("replay", true, false, now + Duration::from_secs(8)));
        assert_eq!(
            runner.poll(now, &mut store, link(true, Some(12), false)),
            Some(BleAction::WriteBrightness { value: 50 })
        );
        runner.on_write_ack(now, 0, &mut store);
        runner.on_indicated(50, &mut store);
        assert_eq!(store.results.last().map(|r| r.1), Some(Outcome::Succeeded));
        store
            .queue
            .push_back(work("retry", false, false, now + Duration::from_secs(8)));
        store.fail_records = 1;
        assert_eq!(runner.poll(now, &mut store, link(true, None, false)), None);
        assert_eq!(
            runner.poll(now, &mut store, link(true, None, false)),
            Some(BleAction::WriteBrightness { value: 50 })
        );
        assert!(
            store
                .results
                .iter()
                .any(|r| r.0 == "retry" && r.1 == Outcome::Accepted)
        );
        let _ = Action::SetBrightness(0);
    }

    #[test]
    fn confirmation_and_recovery_deadlines_have_distinct_terminal_results() {
        let now = Instant::now();
        let mut runner = BleCommandRunner::new();
        let mut store = MemoryStore::default();
        store.queue.push_back(work(
            "local-confirm",
            false,
            false,
            now + Duration::from_secs(10),
        ));
        assert!(
            runner
                .poll(now, &mut store, link(true, None, false))
                .is_some()
        );
        runner.on_write_ack(now, 0, &mut store);
        runner.on_tick(
            now + Duration::from_secs(6),
            &mut store,
            link(true, None, false),
        );
        assert_eq!(
            store.results.last().map(|r| r.1),
            Some(Outcome::Failed(Failure::ExecutionUncertain))
        );

        super::command::set_network_time(Some(1_797_000_000_000));
        store.queue.push_back(work(
            "cloud-expired-before",
            false,
            true,
            now + Duration::from_secs(10),
        ));
        runner.poll(
            now + Duration::from_secs(6),
            &mut store,
            link(true, None, false),
        );
        assert_eq!(store.results.last().map(|r| r.1), Some(Outcome::Expired));
        store.queue.push_back(work(
            "cloud-confirm",
            false,
            true,
            now + Duration::from_secs(10),
        ));
        assert!(
            runner
                .poll(now, &mut store, link(true, None, false))
                .is_some()
        );
        runner.on_write_ack(now, 0, &mut store);
        runner.on_tick(
            now + Duration::from_secs(6),
            &mut store,
            link(true, None, false),
        );
        assert_eq!(store.results.last().map(|r| r.1), Some(Outcome::Expired));
        super::command::set_network_time(None);

        store.queue.push_back(work(
            "recovery-offline",
            true,
            false,
            now + Duration::from_secs(30),
        ));
        runner.poll(now, &mut store, LinkState::default());
        runner.on_tick(
            now + Duration::from_secs(16),
            &mut store,
            LinkState::default(),
        );
        assert_eq!(
            store.results.last().map(|r| r.1),
            Some(Outcome::Failed(Failure::ExecutionUncertain))
        );
    }
}

#[cfg(test)]
mod rule_test_helpers {
    use crate::command::Action;
    use crate::model::{DeviceId, ILLUMINANCE};
    use crate::rules::vm::{ConstValue, Instr, Program, PropRef};
    use crate::rules::{CompareOp, Rule, RuleSet, TriggerDevice};

    pub fn exact(device: &str, endpoint: u8, property: &'static str) -> PropRef {
        PropRef {
            device: TriggerDevice::Exact(device.parse::<DeviceId>().unwrap()),
            endpoint,
            property,
        }
    }

    pub fn any(endpoint: u8, property: &'static str) -> PropRef {
        PropRef {
            device: TriggerDevice::Any,
            endpoint,
            property,
        }
    }

    pub fn compare_program(prop: PropRef, op: CompareOp, threshold: f32) -> Program {
        Program {
            code: vec![
                Instr::LoadProp(0),
                Instr::LoadConst(0),
                Instr::Compare(op),
            ],
            consts: vec![ConstValue::Number(threshold)],
            props: vec![prop],
        }
    }

    pub fn not_program(mut program: Program) -> Program {
        program.code.push(Instr::Not);
        program
    }

    pub fn dark_on_rule() -> Rule {
        let prop = exact("zb_c8da29fffe0b5a64", 1, ILLUMINANCE.name());
        Rule {
            id: "dark_on".to_string(),
            enabled: true,
            expression: "illuminance(zb_c8da29fffe0b5a64:1) < 500".to_string(),
            trigger: compare_program(prop, CompareOp::Lt, 500.0),
            rearm: compare_program(prop, CompareOp::Ge, 580.0),
            cooldown_s: 10,
            action_device: "ble_3cdc75723ee6".parse().unwrap(),
            action_endpoint: 1,
            action: Action::SetBrightness(80),
        }
    }

    pub fn composite_climate_rule() -> Rule {
        use crate::model::{HUMIDITY, POWER, TEMPERATURE};
        let temp = exact("zb_c8da29fffe0b5a64", 1, TEMPERATURE.name());
        let humidity = exact("zb_c8da29fffe0b5a64", 1, HUMIDITY.name());
        let power = exact("ble_3cdc75723ee6", 2, POWER.name());
        let trigger = Program {
            code: vec![
                Instr::LoadProp(0),
                Instr::LoadConst(0),
                Instr::Compare(CompareOp::Ge),
                Instr::LoadProp(1),
                Instr::LoadConst(1),
                Instr::Compare(CompareOp::Lt),
                Instr::And,
                Instr::LoadProp(2),
                Instr::LoadConst(2),
                Instr::Compare(CompareOp::Eq),
                Instr::Or,
            ],
            consts: vec![
                ConstValue::Number(28.0),
                ConstValue::Number(80.0),
                ConstValue::Bool(true),
            ],
            props: vec![temp, humidity, power],
        };
        let rearm = not_program(trigger.clone());
        Rule {
            id: "composite".to_string(),
            enabled: true,
            expression: "(temperature >= 28 and humidity < 80) or power == true".to_string(),
            trigger,
            rearm,
            cooldown_s: 0,
            action_device: "ble_3cdc75723ee6".parse().unwrap(),
            action_endpoint: 1,
            action: Action::SetBrightness(80),
        }
    }

    pub fn sample_ruleset() -> RuleSet {
        RuleSet {
            version: 1,
            rules: vec![dark_on_rule(), composite_climate_rule()],
        }
    }
}

#[cfg(test)]
mod lan_command_tests {
    use super::command::Action;
    use super::management::{LanCommandError, parse_lan_command};
    use super::rule_test_helpers::*;
    use crate::model;
    #[test]
    fn decodes_chunked_http_bodies_for_lan_commands() {
        use crate::management::{ChunkedBody, decode_chunked_body};
        let payload = br#"{"device_id":"ble_3cdc75723ee6","endpoint":1,"action":"set_brightness","brightness":75}"#;
        let framed = format!("{:x}\r\n{}\r\n0\r\n\r\n", payload.len(), std::str::from_utf8(payload).unwrap());
        assert_eq!(
            decode_chunked_body(framed.as_bytes()),
            ChunkedBody::Complete(payload.to_vec())
        );
        assert_eq!(decode_chunked_body(&framed.as_bytes()[..12]), ChunkedBody::Incomplete);
        assert_eq!(decode_chunked_body(b"zz\r\nhi\r\n0\r\n\r\n"), ChunkedBody::Invalid);
    }

    #[test]
    fn parses_both_lan_actions_and_rejects_invalid_inputs() {
        let (power, _) = parse_lan_command(br#"{"device_id":"zb_0102030405060708","endpoint":1,"action":"set_power","power":true}"#).unwrap();
        assert_eq!(power.action, Action::SetPower(true));
        let (brightness, _) = parse_lan_command(br#"{"device_id":"ble_010203040506","endpoint":1,"action":"set_brightness","brightness":50}"#).unwrap();
        assert_eq!(brightness.action, Action::SetBrightness(50));
        assert!(matches!(parse_lan_command(br#"{"device_id":"ble_010203040506","endpoint":1,"action":"set_brightness","brightness":101}"#), Err(LanCommandError::InvalidArgument)));
        assert!(matches!(
            parse_lan_command(br#"{"device_id":"ble_010203040506","endpoint":2,"action":"set_brightness","brightness":50}"#),
            Err(LanCommandError::InvalidArgument)
        ));
        assert!(matches!(
            parse_lan_command(
                br#"{"device_id":"zb_0102030405060708","endpoint":1,"action":"set_power"}"#
            ),
            Err(LanCommandError::InvalidArgument)
        ));
        assert!(matches!(
            parse_lan_command(br#"{"device_id":"zb_0102030405060708","endpoint":1,"action":"set_power","power":true,"timeout_ms":50}"#),
            Err(LanCommandError::InvalidArgument)
        ));
        assert!(matches!(parse_lan_command(br#"{"device_id":"zb_0102030405060708","endpoint":1,"action":"set_brightness","brightness":50}"#), Err(LanCommandError::UnsupportedAction)));
        assert!(matches!(
            parse_lan_command(b"no json"),
            Err(LanCommandError::InvalidArgument)
        ));
    }


    #[test]
    fn compiled_tgc_round_trips_and_rejects_corruption() {
        let ruleset = sample_ruleset();
        let bytes = crate::rules::tgc::encode_ruleset(&ruleset).expect("encode");
        assert!(bytes.starts_with(b"TGC1"));
        assert_eq!(crate::rules::tgc::decode_ruleset(&bytes).unwrap(), ruleset);

        // Corrupted checksum is rejected instead of running partial rules.
        let mut bad_crc = bytes.clone();
        *bad_crc.last_mut().unwrap() ^= 0x5a;
        assert!(crate::rules::tgc::decode_ruleset(&bad_crc).is_err());

        // Truncated / wrong magic artifacts are rejected.
        assert!(crate::rules::tgc::decode_ruleset(&bytes[..bytes.len() - 1]).is_err());
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(crate::rules::tgc::decode_ruleset(&bad_magic).is_err());

        // Base64 helpers used by the MQTT tgc-v1 payload round-trip exactly.
        let encoded = crate::rules::tgc::base64_encode(&bytes);
        let decoded = crate::rules::tgc::base64_decode(&encoded, bytes.len()).unwrap();
        assert_eq!(decoded, bytes);
        assert!(crate::rules::tgc::base64_decode("not base64!", 64).is_err());

        // Rule count limit is enforced by the encoder too.
        let too_many = crate::rules::RuleSet {
            version: 1,
            rules: (0..=crate::rules::MAX_RULES)
                .map(|i| {
                    let mut rule = dark_on_rule();
                    rule.id = format!("r{i}");
                    rule
                })
                .collect(),
        };
        assert!(crate::rules::tgc::encode_ruleset(&too_many).is_err());
    }

    #[test]
    fn condition_vm_evaluates_boolean_expressions_with_bounded_stack() {
        use crate::rules::vm::{ConstValue, Instr, Program, PropRef};
        use crate::rules::{CompareOp, TriggerDevice};

        let ruleset = sample_ruleset();
        let program = &ruleset.rules[1].trigger;
        assert_eq!(program.props.len(), 3);
        let sensor =
            model::DeviceId::from_ieee([0x64, 0x5a, 0x0b, 0xfe, 0xff, 0x29, 0xda, 0xc8]).unwrap();
        let lamp =
            model::DeviceId::from_ble([0x3c, 0xdc, 0x75, 0x72, 0x3e, 0xe6]).unwrap();
        let temp = PropRef {
            device: TriggerDevice::Exact(sensor),
            endpoint: 1,
            property: model::TEMPERATURE.name(),
        };
        let humidity = PropRef {
            device: TriggerDevice::Exact(sensor),
            endpoint: 1,
            property: model::HUMIDITY.name(),
        };
        let power = PropRef {
            device: TriggerDevice::Exact(lamp),
            endpoint: 2,
            property: model::POWER.name(),
        };
        let eval = |values: &[(PropRef, model::Value)]| {
            program.eval(|needle| {
                values
                    .iter()
                    .rev()
                    .find(|(prop, _)| prop == needle)
                    .map(|(_, value)| *value)
            })
        };

        // Missing power still allows the left `and` branch to satisfy `or`.
        assert!(!eval(&[(temp, model::Value::Number(29.0))]));
        assert!(eval(&[
            (temp, model::Value::Number(29.0)),
            (humidity, model::Value::Number(70.0)),
        ]));
        assert!(!eval(&[
            (temp, model::Value::Number(27.0)),
            (humidity, model::Value::Number(70.0)),
        ]));
        assert!(eval(&[
            (temp, model::Value::Number(27.0)),
            (humidity, model::Value::Number(70.0)),
            (power, model::Value::Bool(true)),
        ]));
        assert!(eval(&[
            (temp, model::Value::Number(29.0)),
            (humidity, model::Value::Number(90.0)),
            (power, model::Value::Bool(true)),
        ]));
        // Wrong runtime type (text) fails closed instead of panicking.
        assert!(!eval(&[(temp, model::Value::Text("hot"))]));

        // `not` and parentheses precedence.
        let temp_any = PropRef {
            device: TriggerDevice::Any,
            endpoint: 1,
            property: model::TEMPERATURE.name(),
        };
        let negated = Program {
            code: vec![
                Instr::LoadProp(0),
                Instr::LoadConst(0),
                Instr::Compare(CompareOp::Gt),
                Instr::LoadProp(0),
                Instr::LoadConst(1),
                Instr::Compare(CompareOp::Lt),
                Instr::Or,
                Instr::Not,
            ],
            consts: vec![ConstValue::Number(20.0), ConstValue::Number(5.0)],
            props: vec![temp_any],
        };
        assert!(negated.eval(|_| Some(model::Value::Number(15.0))));
        assert!(!negated.eval(|_| Some(model::Value::Number(25.0))));
        assert!(!negated.eval(|_| Some(model::Value::Number(2.0))));
        assert!(!negated.eval(|_| None));
    }

    #[test]
    fn rule_engine_enforces_hysteresis_cooldown_and_target_dedup() {
        let ruleset = crate::rules::RuleSet {
            version: 1,
            rules: vec![dark_on_rule()],
        };
        let mut engine = crate::rules::RuleEngine::new(ruleset);
        let sensor: crate::model::DeviceId = "zb_c8da29fffe0b5a64".parse().unwrap();
        let lamp: crate::model::DeviceId = "ble_3cdc75723ee6".parse().unwrap();

        let lux_ev = |v: f32| crate::model::GatewayEvent::Property {
            device: sensor,
            endpoint: 1,
            property: crate::model::ILLUMINANCE,
            value: crate::model::Value::Number(v),
        };

        // Drops below 500 while target lamp is still offline -> stays armed, does not fire
        assert!(engine.on_event(lux_ev(450.0), 500).is_empty());
        assert_eq!(engine.total_fired(), 0);

        // Above threshold -> no action; bring lamp online
        assert!(engine.on_event(lux_ev(700.0), 1_000).is_empty());
        assert!(
            engine
                .on_event(
                    crate::model::GatewayEvent::PeerPresence {
                        device: lamp,
                        address: 0,
                        online: true,
                    },
                    1_500,
                )
                .is_empty()
        );

        // Drops below 500 while lamp online -> fires once
        let fired = engine.on_event(lux_ev(450.0), 2_000);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].rule_id, "dark_on");
        assert_eq!(fired[0].action, crate::command::Action::SetBrightness(80));

        // Still below threshold -> disarmed, no repeat
        assert!(engine.on_event(lux_ev(400.0), 3_000).is_empty());

        // Inside hysteresis deadband (540 < 500 + 80) -> NOT re-armed
        assert!(engine.on_event(lux_ev(540.0), 4_000).is_empty());
        assert!(engine.on_event(lux_ev(450.0), 20_000).is_empty());

        // Above threshold + hysteresis (600 >= 580) -> re-arms, but cooldown check:
        assert!(engine.on_event(lux_ev(600.0), 5_000).is_empty());
        // Within cooldown (5s < 10s since last fired at 2_000 -> wait at 8_000, diff = 6s < 10s)
        assert!(engine.on_event(lux_ev(450.0), 8_000).is_empty());

        // Target already at brightness 80 -> dedup skips firing even after cooldown
        assert!(
            engine
                .on_event(
                    crate::model::GatewayEvent::Property {
                        device: lamp,
                        endpoint: 1,
                        property: crate::model::BRIGHTNESS,
                        value: crate::model::Value::Number(80.0),
                    },
                    13_000,
                )
                .is_empty()
        );
        assert!(engine.on_event(lux_ev(600.0), 14_000).is_empty());
        assert!(engine.on_event(lux_ev(450.0), 15_000).is_empty());

        // Target turned off (brightness 0) -> re-arm & drop below 500 fires again
        assert!(
            engine
                .on_event(
                    crate::model::GatewayEvent::Property {
                        device: lamp,
                        endpoint: 1,
                        property: crate::model::BRIGHTNESS,
                        value: crate::model::Value::Number(0.0),
                    },
                    16_000,
                )
                .is_empty()
        );
        assert!(engine.on_event(lux_ev(600.0), 17_000).is_empty());
        let fired2 = engine.on_event(lux_ev(450.0), 18_000);
        assert_eq!(fired2.len(), 1);
        assert_eq!(engine.total_fired(), 2);
    }

    #[test]
    fn rule_engine_evaluates_composite_conditions_on_dependency_events() {
        let temp = exact("zb_c8da29fffe0b5a64", 1, model::TEMPERATURE.name());
        let humidity = exact("zb_c8da29fffe0b5a64", 1, model::HUMIDITY.name());
        let trigger = crate::rules::vm::Program {
            code: vec![
                crate::rules::vm::Instr::LoadProp(0),
                crate::rules::vm::Instr::LoadConst(0),
                crate::rules::vm::Instr::Compare(crate::rules::CompareOp::Ge),
                crate::rules::vm::Instr::LoadProp(1),
                crate::rules::vm::Instr::LoadConst(1),
                crate::rules::vm::Instr::Compare(crate::rules::CompareOp::Lt),
                crate::rules::vm::Instr::And,
            ],
            consts: vec![
                crate::rules::vm::ConstValue::Number(28.0),
                crate::rules::vm::ConstValue::Number(80.0),
            ],
            props: vec![temp, humidity],
        };
        let rule = crate::rules::Rule {
            id: "climate_buzzer".to_string(),
            enabled: true,
            expression: "temperature >= 28 and humidity < 80".to_string(),
            rearm: not_program(trigger.clone()),
            trigger,
            cooldown_s: 5,
            action_device: "ble_3cdc75723ee6".parse().unwrap(),
            action_endpoint: 2,
            action: Action::SetPower(true),
        };
        let ruleset = crate::rules::RuleSet {
            version: 1,
            rules: vec![rule],
        };
        let mut engine = crate::rules::RuleEngine::new(ruleset);
        let sensor: crate::model::DeviceId = "zb_c8da29fffe0b5a64".parse().unwrap();
        let buzzer: crate::model::DeviceId = "ble_3cdc75723ee6".parse().unwrap();
        let temp = |v: f32| crate::model::GatewayEvent::Property {
            device: sensor,
            endpoint: 1,
            property: crate::model::TEMPERATURE,
            value: crate::model::Value::Number(v),
        };
        let humidity = |v: f32| crate::model::GatewayEvent::Property {
            device: sensor,
            endpoint: 1,
            property: crate::model::HUMIDITY,
            value: crate::model::Value::Number(v),
        };

        // Buzzer online; temperature alone is not enough until humidity is known.
        assert!(engine
            .on_event(
                crate::model::GatewayEvent::PeerPresence {
                    device: buzzer,
                    address: 0,
                    online: true,
                },
                1_000,
            )
            .is_empty());
        assert!(engine.on_event(temp(29.0), 2_000).is_empty());
        let fired = engine.on_event(humidity(70.0), 3_000);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].rule_id, "climate_buzzer");
        assert_eq!(fired[0].device, buzzer);
        assert_eq!(fired[0].endpoint, 2);
        assert_eq!(fired[0].action, crate::command::Action::SetPower(true));

        // Humidity too high breaks the condition; lowering it again must wait for cooldown.
        assert!(engine.on_event(humidity(90.0), 4_000).is_empty());
        assert!(engine.on_event(humidity(70.0), 5_000).is_empty());
        // After cooldown expires, the rearmed rule fires on the humidity update.
        let fired2 = engine.on_event(humidity(60.0), 9_000);
        assert_eq!(fired2.len(), 1);
        assert_eq!(engine.total_fired(), 2);
    }

    #[test]
    fn verified_rules_file_writes_replaces_and_recovers_backup() {
        let dir = std::env::temp_dir().join(format!("tg-rules-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(crate::storage_files::load_rules_file(&dir).unwrap().is_none());

        let v1 = b"TGC1 first";
        crate::storage_files::write_rules_verified(&dir, v1).unwrap();
        assert_eq!(
            crate::storage_files::load_rules_file(&dir).unwrap(),
            Some(v1.to_vec())
        );

        let v2 = b"TGC1 second updated";
        crate::storage_files::write_rules_verified(&dir, v2).unwrap();
        assert_eq!(
            crate::storage_files::load_rules_file(&dir).unwrap(),
            Some(v2.to_vec())
        );
        assert!(!dir.join("rules.tmp").exists());
        assert!(!dir.join("rules.bak").exists());
        assert!(dir.join("rules.tgc").exists());

        // Simulate power loss after rename rules.tgc -> rules.bak before rules.tmp -> rules.tgc
        std::fs::rename(dir.join("rules.tgc"), dir.join("rules.bak")).unwrap();
        assert_eq!(
            crate::storage_files::load_rules_file(&dir).unwrap(),
            Some(v2.to_vec())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn offline_spool_appends_replays_skips_corrupt_tail_and_compacts() {
        let dir = std::env::temp_dir().join(format!("tg-spool-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(crate::storage_spool::inspect(&dir).pending_bytes, 0);
        assert!(crate::storage_spool::peek_next(&dir).unwrap().is_none());

        let ev1 = br#"{"schema_version":1,"event_id":"gw:b1:1","replayed":false,"type":"property_reported","data":{"endpoint":"1","property":"humidity","value":48}}"#;
        let ev2 = br#"{"schema_version":1,"event_id":"gw:b1:2","replayed":false,"type":"property_reported","data":{"endpoint":"1","property":"temperature","value":25.1}}"#;
        assert!(crate::storage_spool::append_event(&dir, ev1).unwrap());
        assert!(crate::storage_spool::append_event(&dir, ev2).unwrap());
        assert!(crate::storage_spool::inspect(&dir).pending_bytes > 0);

        // Append a simulated power-loss truncated line at tail
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join(crate::storage_spool::SPOOL_FILE))
                .unwrap();
            f.write_all(b"{\"schema_version\":1,\"broken_tail").unwrap();
        }

        // First peek returns ev1 rewritten with replayed: true
        let (p1, off1) = crate::storage_spool::peek_next(&dir).unwrap().unwrap();
        let v1: serde_json::Value = serde_json::from_slice(&p1).unwrap();
        assert_eq!(v1["event_id"], "gw:b1:1");
        assert_eq!(v1["replayed"], true);
        // Without ack, peek returns same item again (crash-safe at-least-once)
        let (p1_again, _) = crate::storage_spool::peek_next(&dir).unwrap().unwrap();
        assert_eq!(p1, p1_again);
        crate::storage_spool::ack_offset(&dir, off1).unwrap();

        // Second peek returns ev2 with replayed: true
        let (p2, off2) = crate::storage_spool::peek_next(&dir).unwrap().unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&p2).unwrap();
        assert_eq!(v2["event_id"], "gw:b1:2");
        assert_eq!(v2["replayed"], true);
        crate::storage_spool::ack_offset(&dir, off2).unwrap();

        // Third peek skips corrupt truncated tail and compacts both files
        assert!(crate::storage_spool::peek_next(&dir).unwrap().is_none());
        assert!(!dir.join(crate::storage_spool::SPOOL_FILE).exists());
        assert!(!dir.join(crate::storage_spool::POS_FILE).exists());

        // Stale pos > file_len self-heals on next append
        std::fs::write(dir.join(crate::storage_spool::SPOOL_FILE), b"old").unwrap();
        std::fs::write(dir.join(crate::storage_spool::POS_FILE), b"9999").unwrap();
        assert!(crate::storage_spool::append_event(&dir, ev1).unwrap());
        assert!(crate::storage_spool::inspect(&dir).pending_bytes > 0);
        let (p3, off3) = crate::storage_spool::peek_next(&dir).unwrap().unwrap();
        let v3: serde_json::Value = serde_json::from_slice(&p3).unwrap();
        assert_eq!(v3["event_id"], "gw:b1:1");
        assert_eq!(v3["replayed"], true);
        crate::storage_spool::ack_offset(&dir, off3).unwrap();
        assert_eq!(crate::storage_spool::inspect(&dir).pending_bytes, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn power_monitor_disarms_on_floating_boot_and_debounces_mains_loss() {
        use crate::power_policy::{PowerAction, PowerMonitor, PowerPhase};

        // Bare devkit / floating HIGH at boot must stay Unarmed and never false-trigger
        let mut bare = PowerMonitor::new(true);
        assert_eq!(bare.phase(), PowerPhase::Unarmed);
        assert_eq!(bare.sample(true), PowerAction::None);
        assert_eq!(bare.sample(true), PowerAction::None);
        assert_eq!(bare.phase(), PowerPhase::Unarmed);

        // Once external supply LOW is observed, it arms
        assert_eq!(bare.sample(false), PowerAction::ArmedNow);
        assert_eq!(bare.phase(), PowerPhase::Armed);

        // Single glitch HIGH -> Confirming(1), then LOW recovers back to Armed
        assert_eq!(bare.sample(true), PowerAction::None);
        assert_eq!(bare.phase(), PowerPhase::Confirming(1));
        assert_eq!(bare.sample(false), PowerAction::None);
        assert_eq!(bare.phase(), PowerPhase::Armed);

        // Two consecutive HIGH samples confirm mains loss -> BeginShutdown once
        assert_eq!(bare.sample(true), PowerAction::None);
        assert_eq!(bare.sample(true), PowerAction::BeginShutdown);
        assert_eq!(bare.phase(), PowerPhase::ShuttingDown);
        assert_eq!(bare.sample(true), PowerAction::None);
    }

    #[test]
    fn ui_page_cycles_and_qr_toggles_cleanly() {
        let _lock = crate::bus::TEST_LOCK.lock().unwrap();
        crate::bus::set_provisioning_active(false);
        // Normalize to HOME first.
        while crate::bus::ui_snapshot().page != crate::bus::UiPage::Home {
            crate::bus::next_ui_page();
        }
        assert_eq!(crate::bus::next_ui_page(), crate::bus::UiPage::Overview);
        assert!(crate::bus::return_home());
        assert_eq!(crate::bus::ui_snapshot().page, crate::bus::UiPage::Home);
        assert_eq!(crate::bus::next_ui_page(), crate::bus::UiPage::Overview);
        assert_eq!(crate::bus::next_ui_page(), crate::bus::UiPage::Network);
        assert_eq!(crate::bus::next_ui_page(), crate::bus::UiPage::Storage);
        assert_eq!(crate::bus::next_ui_page(), crate::bus::UiPage::Home);

        crate::bus::note_ui_activity();
        let seq = crate::bus::ui_snapshot().activity_seq;
        crate::bus::note_ui_activity();
        assert_eq!(crate::bus::ui_snapshot().activity_seq, seq + 1);

        assert!(crate::bus::toggle_provisioning_qr());
        assert!(crate::bus::ui_snapshot().provisioning_active);
        assert!(!crate::bus::ui_snapshot().provisioning_code_view);
        // Short press on the full-screen QR switches to the provisioning code page.
        crate::bus::next_ui_page();
        assert!(crate::bus::ui_snapshot().provisioning_active);
        assert!(crate::bus::ui_snapshot().provisioning_code_view);
        // Next short press exits provisioning and enters page 1.
        assert_eq!(crate::bus::next_ui_page(), crate::bus::UiPage::Overview);
        assert!(!crate::bus::ui_snapshot().provisioning_active);
        assert!(!crate::bus::ui_snapshot().provisioning_code_view);
    }

    #[test]
    fn ui_render_home_clock_layout_and_wall_clock_format() {
        use crate::ui_render::{RenderContext, Screen, format_wall_clock, render_screen};
        let (date, time) = format_wall_clock(Some(1_798_430_700), true);
        assert_eq!(date, "2026-12-28");
        assert_eq!(time, "12:05");
        let (date, time) = format_wall_clock(Some(1_798_430_700), false);
        assert_eq!(date, "----------");
        assert_eq!(time, "--:--");

        let snap = crate::bus::UiSnapshot::default();
        let ctx = RenderContext {
            snapshot: &snap,
            time: "12:05",
            date: "2026-12-28",
            banner: None,
            provisioning_payload: None,
        };
        let home = render_screen(Screen::Home, &ctx);
        // No topbar on HOME: page 0 and the first two pixels of page 1 are blank.
        assert!(home.data[0].iter().all(|b| *b == 0));
        assert!(home.data[1].iter().all(|b| (b & 0b11) == 0));
        let time_pixels: u32 = home.data[1..5]
            .iter()
            .flatten()
            .map(|b| b.count_ones())
            .sum();
        let date_pixels: u32 = home.data[5..8]
            .iter()
            .flatten()
            .map(|b| b.count_ones())
            .sum();
        assert!(time_pixels > 80, "big time should be visible, got {time_pixels}");
        assert!(date_pixels > 20, "big date should be visible, got {date_pixels}");
    }

    #[test]
    fn ui_render_page_transitions_slide_and_home_morph() {
        use crate::ui_render::{RenderContext, Screen, render_screen, transition_frame};
        let snap = crate::bus::UiSnapshot {
            wifi_ready: true,
            zigbee_ready: true,
            mqtt_ready: true,
            ..crate::bus::UiSnapshot::default()
        };
        let ctx = RenderContext {
            snapshot: &snap,
            time: "20:37",
            date: "2026-12-28",
            banner: None,
            provisioning_payload: None,
        };
        let home = render_screen(Screen::Home, &ctx);
        let overview = render_screen(Screen::Overview, &ctx);
        let network = render_screen(Screen::Network, &ctx);

        assert_eq!(transition_frame(Screen::Home, Screen::Overview, 0.0, &ctx), home);
        assert_eq!(transition_frame(Screen::Home, Screen::Overview, 1.0, &ctx), overview);
        assert_eq!(transition_frame(Screen::Overview, Screen::Home, 0.0, &ctx), overview);
        assert_eq!(transition_frame(Screen::Overview, Screen::Home, 1.0, &ctx), home);
        assert_eq!(transition_frame(Screen::Overview, Screen::Network, 0.0, &ctx), overview);
        assert_eq!(transition_frame(Screen::Overview, Screen::Network, 1.0, &ctx), network);

        let mid = transition_frame(Screen::Overview, Screen::Network, 0.5, &ctx);
        assert_ne!(mid, overview);
        assert_ne!(mid, network);
        // Info-to-info slide keeps the topbar fixed.
        assert_eq!(mid.data[0], overview.data[0]);

        let mid_home = transition_frame(Screen::Home, Screen::Overview, 0.5, &ctx);
        assert_ne!(mid_home, home);
        assert_ne!(mid_home, overview);
        let icon_pixels: u32 = mid_home.data[0].iter().map(|b| b.count_ones() as u32).sum();
        assert!(icon_pixels > 0, "topbar icons should have dropped in");

        // Topbar icon state changes the page frame.
        let snap_wifi_off = crate::bus::UiSnapshot {
            wifi_ready: false,
            zigbee_ready: true,
            mqtt_ready: true,
            ..crate::bus::UiSnapshot::default()
        };
        let ctx_off = RenderContext {
            snapshot: &snap_wifi_off,
            time: "20:37",
            date: "2026-12-28",
            banner: None,
            provisioning_payload: None,
        };
        assert_ne!(render_screen(Screen::Overview, &ctx_off), overview);
    }

    #[test]
    fn ui_render_provisioning_code_banner_and_power_alert() {
        use crate::ui_render::{RenderContext, Screen, render_screen, transition_frame};
        let snap = crate::bus::UiSnapshot::default();
        let payload = "tg://prov?v=1&gw=tinygate-dev&t=fe0b-99";
        let ctx = RenderContext {
            snapshot: &snap,
            time: "20:37",
            date: "2026-12-28",
            banner: None,
            provisioning_payload: Some(payload),
        };
        let qr = render_screen(Screen::ProvQr, &ctx);
        let code = render_screen(Screen::ProvCode, &ctx);
        let qr_pixels: u32 = qr.data.iter().flatten().map(|b| b.count_ones()).sum();
        let code_pixels: u32 = code.data.iter().flatten().map(|b| b.count_ones()).sum();
        assert!(qr_pixels > 100);
        assert!(code_pixels > 50);
        assert_ne!(qr, code);
        // Provisioning code page keeps the topbar and carries payload text.
        assert!(code.data[0].iter().any(|b| *b != 0));
        assert_eq!(transition_frame(Screen::ProvQr, Screen::ProvCode, 0.0, &ctx), qr);
        assert_eq!(transition_frame(Screen::ProvQr, Screen::ProvCode, 1.0, &ctx), code);
        assert_ne!(
            transition_frame(Screen::ProvQr, Screen::ProvCode, 0.5, &ctx),
            qr
        );

        let ctx_banner = RenderContext {
            banner: Some("ZB PAIRING OPEN 60S"),
            ..RenderContext {
                snapshot: &snap,
                time: "20:37",
                date: "2026-12-28",
                banner: None,
                provisioning_payload: Some(payload),
            }
        };
        assert_ne!(
            render_screen(Screen::Overview, &ctx_banner),
            render_screen(Screen::Overview, &ctx)
        );

        let unsafe_power = render_screen(Screen::PowerAlert(false), &ctx);
        let safe_power = render_screen(Screen::PowerAlert(true), &ctx);
        assert_ne!(unsafe_power, safe_power);
        let power_pixels: u32 = unsafe_power
            .data
            .iter()
            .flatten()
            .map(|b| b.count_ones())
            .sum();
        assert!(power_pixels > 50);
    }
}


#[test]
fn info_json_exposes_board_health_and_power_state() {
    let info = management::GatewayInfo {
        gateway_id: "tinygate-dev".to_string(),
        hostname: "tinygate-fe0b".to_string(),
        instance_name: "TinyGate-fe0b".to_string(),
        boot_id: "boot_1".to_string(),
        boot_counter: 1,
        port: 8080,
    };
    let mut state = management::ManagementState::new(info);
    state.set_mqtt_connected(true);
    state.set_power_state("armed");
    state.set_board_health(Some(38.46), Some(96_256));
    let json = state.info_json();
    assert_eq!(json["mqtt_connected"], true);
    assert_eq!(json["power_state"], "armed");
    assert_eq!(json["soc_temp_c"], 38.5);
    assert_eq!(json["free_heap_bytes"], 96_256);
}

#[test]
fn bus_retains_all_five_properties_without_eviction() {
    let _guard = bus::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dev = model::DeviceId::Zigbee([1, 2, 3, 4, 5, 6, 7, 8]);
    let ble = model::DeviceId::Ble([0x3c, 0xdc, 0x75, 0x72, 0x3e, 0xe6]);
    bus::publish(model::GatewayEvent::Property {
        device: dev,
        endpoint: 1,
        property: model::TEMPERATURE,
        value: model::Value::Number(25.0),
    });
    bus::publish(model::GatewayEvent::Property {
        device: dev,
        endpoint: 1,
        property: model::HUMIDITY,
        value: model::Value::Number(45.0),
    });
    bus::publish(model::GatewayEvent::Property {
        device: dev,
        endpoint: 1,
        property: model::ILLUMINANCE,
        value: model::Value::Number(120.0),
    });
    bus::publish(model::GatewayEvent::Property {
        device: ble,
        endpoint: 1,
        property: model::BRIGHTNESS,
        value: model::Value::Number(60.0),
    });
    bus::publish(model::GatewayEvent::Property {
        device: dev,
        endpoint: 1,
        property: model::POWER,
        value: model::Value::Bool(true),
    });
    let snap = bus::ui_snapshot();
    let names: Vec<&str> = snap.latest.iter().flatten().map(|(p, _)| p.name()).collect();
    assert!(names.contains(&"temperature"));
    assert!(names.contains(&"humidity"));
    assert!(names.contains(&"illuminance"));
    assert!(names.contains(&"brightness"));
    assert!(names.contains(&"power"));
}


#[test]
fn ble_set_power_ep2_supported_across_journal_runner_lan_mqtt_and_rules() {
    let ble = model::DeviceId::from_ble([0x3c, 0xdc, 0x75, 0x72, 0x3e, 0xe6]).unwrap();

    // 1. Command validity: EP2 allowed, EP1 rejected for BLE set_power
    let ok_cmd = command::Command::set_power("c-ble-bz".into(), ble, 2, true, Some(2000));
    assert!(ok_cmd.is_valid());
    let bad_ep = command::Command::set_power("c-ble-bad".into(), ble, 1, true, Some(2000));
    assert!(!bad_ep.is_valid());

    // 2. LAN HTTP parse
    let lan_ok = br#"{"device_id":"ble_3cdc75723ee6","endpoint":2,"action":"set_power","power":true}"#;
    let (parsed_lan, _) = management::parse_lan_command(lan_ok).unwrap();
    assert_eq!(parsed_lan.endpoint, 2);
    assert_eq!(parsed_lan.action, command::Action::SetPower(true));
    let lan_bad = br#"{"device_id":"ble_3cdc75723ee6","endpoint":1,"action":"set_power","power":true}"#;
    assert!(management::parse_lan_command(lan_bad).is_err());

    // 3. MQTT parse
    let mqtt_ok = br#"{"schema_version":1,"command_id":"cmd-bz-1","gateway_id":"gw-1","device_id":"ble_3cdc75723ee6","endpoint":"2","action":"set_power","params":{"power":true},"issued_at_ms":1000,"expires_at_ms":10000}"#;
    let dec = uplink::translate::parse_gateway_command(mqtt_ok, "gw-1", Some(2000)).unwrap();
    assert!(matches!(dec, uplink::translate::CommandDecision::Submit(ref c) if c.endpoint == 2 && c.action == command::Action::SetPower(true)));

    // 4. Compiled tgc supports BLE EP2 set_power and round-trips through the artifact
    let rule = rules::Rule {
        id: "high_temp_buzzer".to_string(),
        enabled: true,
        expression: "temperature(zb_c8da29fffe0b5a64:1) > 30".to_string(),
        trigger: rule_test_helpers::compare_program(
            rule_test_helpers::exact(
                "zb_c8da29fffe0b5a64",
                1,
                model::TEMPERATURE.name(),
            ),
            rules::CompareOp::Gt,
            30.0,
        ),
        rearm: rules::vm::Program {
            code: vec![
                rules::vm::Instr::LoadProp(0),
                rules::vm::Instr::LoadConst(0),
                rules::vm::Instr::Compare(rules::CompareOp::Le),
            ],
            consts: vec![rules::vm::ConstValue::Number(30.0)],
            props: vec![rule_test_helpers::exact(
                "zb_c8da29fffe0b5a64",
                1,
                model::TEMPERATURE.name(),
            )],
        },
        cooldown_s: 30,
        action_device: ble,
        action_endpoint: 2,
        action: command::Action::SetPower(true),
    };
    let ruleset = rules::RuleSet {
        version: 1,
        rules: vec![rule],
    };
    let encoded = rules::tgc::encode_ruleset(&ruleset).unwrap();
    let decoded = rules::tgc::decode_ruleset(&encoded).unwrap();
    assert_eq!(decoded, ruleset);
    assert_eq!(decoded.rules[0].action_endpoint, 2);
    assert_eq!(decoded.rules[0].action, command::Action::SetPower(true));
}

#[test]
fn decodes_go_compiled_lighting_fixture() {
    let bytes = include_bytes!("../fixtures/lighting_rules.tgc");
    let ruleset = crate::rules::tgc::decode_ruleset(bytes).unwrap();
    assert_eq!(ruleset.rules.len(), 2);
    assert_eq!(ruleset.rules[0].id, "dark_auto_light");
    assert_eq!(
        ruleset.rules[0].expression,
        "illuminance(zb_c8da29fffe0b5a64:1) < 500"
    );
    assert_eq!(ruleset.rules[0].action, command::Action::SetBrightness(80));
    assert_eq!(ruleset.rules[0].cooldown_s, 10);
    assert_eq!(
        ruleset.rules[0].rearm.consts[0],
        rules::vm::ConstValue::Number(580.0)
    );
    assert_eq!(ruleset.rules[1].id, "bright_auto_off");
    assert_eq!(ruleset.rules[1].action, command::Action::SetBrightness(0));
    assert_eq!(
        ruleset.rules[1].rearm.consts[0],
        rules::vm::ConstValue::Number(1100.0)
    );
    // Both encoders are deterministic and must produce byte-identical artifacts.
    assert_eq!(rules::tgc::encode_ruleset(&ruleset).unwrap(), bytes);
}

#[test]
fn rules_update_messages_validate_and_build_results() {
    use crate::uplink::translate::{RulesDecision, parse_rules_update, rules_result_json};

    let ruleset = crate::rule_test_helpers::sample_ruleset();
    let tgc = crate::rules::tgc::encode_ruleset(&ruleset).unwrap();
    let content = crate::rules::tgc::base64_encode(&tgc);
    let payload = serde_json::json!({
        "schema_version": 1,
        "gateway_id": "gw-1",
        "ruleset_id": "rules-1",
        "revision": 3,
        "format": "tgc-v1",
        "content": content,
    });
    let bytes = serde_json::to_vec(&payload).unwrap();
    match parse_rules_update(&bytes, "gw-1").unwrap() {
        RulesDecision::Apply {
            ruleset_id,
            revision,
            tgc: applied,
        } => {
            assert_eq!(ruleset_id, "rules-1");
            assert_eq!(revision, 3);
            assert_eq!(applied, tgc);
            assert_eq!(crate::rules::tgc::decode_ruleset(&applied).unwrap(), ruleset);
        }
        _ => panic!("expected Apply"),
    }

    // Wrong gateway / unsupported format / invalid base64 / oversized content are rejects.
    let mismatch = serde_json::json!({
        "schema_version": 1,
        "gateway_id": "gw-2",
        "ruleset_id": "rules-1",
        "revision": 4,
        "format": "tgc-v1",
        "content": content,
    });
    assert!(matches!(
        parse_rules_update(&serde_json::to_vec(&mismatch).unwrap(), "gw-1").unwrap(),
        RulesDecision::Reject { code: "INVALID_ARGUMENT", .. }
    ));
    let bad_format = serde_json::json!({
        "schema_version": 1,
        "gateway_id": "gw-1",
        "ruleset_id": "rules-1",
        "revision": 5,
        "format": "tgscript-v1",
        "content": "version 1\n",
    });
    assert!(matches!(
        parse_rules_update(&serde_json::to_vec(&bad_format).unwrap(), "gw-1").unwrap(),
        RulesDecision::Reject { code: "INVALID_ARGUMENT", .. }
    ));
    let bad_base64 = serde_json::json!({
        "schema_version": 1,
        "gateway_id": "gw-1",
        "ruleset_id": "rules-1",
        "revision": 5,
        "format": "tgc-v1",
        "content": "not base64!",
    });
    assert!(matches!(
        parse_rules_update(&serde_json::to_vec(&bad_base64).unwrap(), "gw-1").unwrap(),
        RulesDecision::Reject { code: "INVALID_ARGUMENT", .. }
    ));
    let too_large = serde_json::json!({
        "schema_version": 1,
        "gateway_id": "gw-1",
        "ruleset_id": "rules-1",
        "revision": 6,
        "format": "tgc-v1",
        "content": "A".repeat(crate::rules::tgc::MAX_REMOTE_TGC_BYTES.div_ceil(3) * 4 + 4),
    });
    assert!(matches!(
        parse_rules_update(&serde_json::to_vec(&too_large).unwrap(), "gw-1").unwrap(),
        RulesDecision::Reject { code: "PAYLOAD_TOO_LARGE", .. }
    ));
    assert!(parse_rules_update(b"not json", "gw-1").is_err());

    let applied = rules_result_json("gw-1", "rules-1", 3, "applied", true, 1, None);
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["persisted"], true);
    assert_eq!(applied["rule_count"], 1);
    assert_eq!(applied["error"], serde_json::Value::Null);
    let rejected = rules_result_json(
        "gw-1",
        "rules-1",
        4,
        "rejected",
        false,
        0,
        Some(("INVALID_RULES", "line 2: bad")),
    );
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["persisted"], false);
    assert_eq!(rejected["error"]["code"], "INVALID_RULES");
}


#[test]
fn ble_command_runner_handles_ep2_power_write_and_unsupported_fallback() {
    use ble_command::{BleAction, BleCommandRunner, LinkState};
    use command::{Command, Failure, Outcome, Store, Work};
    use embassy_time::{Duration, Instant};

    struct OneShotStore {
        work: Option<Work>,
        outcomes: Vec<(String, Outcome)>,
    }
    impl Store for OneShotStore {
        fn next(&mut self, recovery: bool) -> Option<Work> {
            if recovery { return None; }
            self.work.take()
        }
        fn record(&mut self, command_id: &str, outcome: Outcome) -> anyhow::Result<()> {
            self.outcomes.push((command_id.to_string(), outcome));
            Ok(())
        }
    }

    let ble = model::DeviceId::from_ble([0x3c, 0xdc, 0x75, 0x72, 0x3e, 0xe6]).unwrap();
    let now = Instant::now();

    // Case A: S3 without 6f1a1003 buzzer characteristic -> fails cleanly with UnsupportedAction
    let mut store = OneShotStore {
        work: Some(Work {
            command: Command::set_power("bz-unsup".into(), ble, 2, true, None),
            local_deadline: Some(now + Duration::from_secs(5)),
            recovery: false,
            was_accepted: false,
        }),
        outcomes: Vec::new(),
    };
    let mut runner = BleCommandRunner::new();
    let link_no_power = LinkState {
        connected_device: Some(ble),
        ready: true,
        current_brightness: Some(50),
        power_ready: false,
        current_power: None,
        phone_write_busy: false,
    };
    assert_eq!(runner.poll(now, &mut store, link_no_power), None);
    assert_eq!(
        store.outcomes,
        vec![("bz-unsup".to_string(), Outcome::Failed(Failure::UnsupportedAction))]
    );

    // Case B: S3 with 6f1a1003 ready -> WritePower(true) -> ACK -> Indicate(true) -> Succeeded
    let mut store = OneShotStore {
        work: Some(Work {
            command: Command::set_power("bz-ok".into(), ble, 2, true, None),
            local_deadline: Some(now + Duration::from_secs(5)),
            recovery: false,
            was_accepted: false,
        }),
        outcomes: Vec::new(),
    };
    let mut runner = BleCommandRunner::new();
    let link_with_power = LinkState {
        connected_device: Some(ble),
        ready: true,
        current_brightness: Some(50),
        power_ready: true,
        current_power: Some(false),
        phone_write_busy: false,
    };
    assert_eq!(
        runner.poll(now, &mut store, link_with_power),
        Some(BleAction::WritePower { on: true })
    );
    runner.on_write_ack(now, 0, &mut store);
    runner.on_power_indicated(true, &mut store);
    assert_eq!(
        store.outcomes,
        vec![
            ("bz-ok".to_string(), Outcome::Accepted),
            ("bz-ok".to_string(), Outcome::Succeeded),
        ]
    );
}
