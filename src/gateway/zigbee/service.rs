//! Zigbee access state machine: presence, discovery, reporting and set_power.
//!
//! The service talks only to the [`Radio`] seam and the [`Store`] seam, so the
//! whole policy runs on the host with a fake radio and an in-memory store.
use crate::drivers::radio::zigbee_event::{
    Attribute, Event, OnOffError, Radio, Reporting, Status, Target,
};
use crate::gateway::bus;
use crate::gateway::command::{self, Failure, Outcome, Store, Work};
use crate::gateway::model::{DeviceId, GatewayEvent, Property, Value};
use embassy_time::{Duration, Instant};
use log::{info, warn};
use std::collections::HashMap;

pub(super) const TICK: Duration = Duration::from_millis(20);
const ROUTE_RETRY: Duration = Duration::from_secs(1);
const SEND_RETRY: Duration = Duration::from_millis(100);
const DISCOVERY_RETRY: Duration = Duration::from_secs(5);
const RESOLVE_TRIES: u8 = 3;
const SETUP_TIMEOUT: Duration = Duration::from_secs(4);
const RECOVERY_GRACE: Duration = Duration::from_secs(45);
const RESULT_RETRY_LIMIT: u8 = 30;
const JOIN_WINDOW: u8 = 60;
const JOIN_RETRY: Duration = Duration::from_secs(1);
const JOIN_ATTEMPTS: u8 = 5;
const MAX_PEERS: usize = 16;
const MAX_ENDPOINTS_PER_PEER: usize = 16;
pub(super) const EVENTS_PER_TICK: usize = 16;

const PROFILE_HA: u16 = 0x0104;
const CLUSTER_TEMPERATURE: u16 = 0x0402;
const CLUSTER_ONOFF: u16 = 0x0006;
const ATTRIBUTE_VALUE: u16 = 0x0000;
const ZCL_BOOLEAN: u8 = 0x10;
const ZCL_INT16: u8 = 0x29;
const TEMPERATURE_CHANGE: [u8; 2] = 50i16.to_le_bytes();
const REPORT_INTERVAL_S: u16 = 60;
const PRESENCE_TIMEOUT: Duration = Duration::from_secs(REPORT_INTERVAL_S as u64 * 3);
const POLL_INTERVAL: Duration = Duration::from_secs(REPORT_INTERVAL_S as u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    Read,
    Bind,
    Configure,
    Poll,
    Subscribed,
}

pub(crate) struct Endpoint {
    pub(crate) target: Target,
    pub(crate) phase: Phase,
    pub(crate) next_at: Instant,
}

pub(crate) struct Peer {
    pub(crate) address: u16,
    pub(crate) online: bool,
    pub(crate) seen: Instant,
    pub(crate) discover_at: Instant,
    pub(crate) endpoints: Vec<Endpoint>,
}

impl Peer {
    fn new(address: u16, now: Instant) -> Self {
        Self {
            address,
            online: false,
            seen: now,
            discover_at: now,
            endpoints: Vec::new(),
        }
    }

    fn add_endpoint(&mut self, target: Target, now: Instant) {
        if self.endpoints.len() >= MAX_ENDPOINTS_PER_PEER {
            warn!("Zigbee endpoint table full; ignoring {target:?}");
            return;
        }
        if supported(target.cluster) && self.endpoint_mut(target).is_none() {
            self.endpoints.push(Endpoint {
                target,
                phase: Phase::Read,
                next_at: now,
            });
        }
    }

    fn endpoint_mut(&mut self, target: Target) -> Option<&mut Endpoint> {
        self.endpoints
            .iter_mut()
            .find(|endpoint| endpoint.target == target)
    }

    fn power_target(&self, endpoint: u8) -> Option<Target> {
        self.endpoints
            .iter()
            .map(|endpoint| endpoint.target)
            .find(|target| target.cluster == CLUSTER_ONOFF && target.endpoint == endpoint)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Op {
    Send(bool),
    Read(u16),
    Configure(u16),
    Bind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Receipt {
    Sent,
    Attribute(Attribute),
    Configured,
    Bound(i32),
    Rejected,
    Failed,
}

pub(crate) struct Pending {
    id: u32,
    target: Target,
    ieee: [u8; 8],
    op: Op,
    tsn: Option<u8>,
    early: Option<(u8, Receipt)>,
    deadline: Instant,
}

impl Pending {
    pub(crate) fn new(id: u32, target: Target, ieee: [u8; 8], op: Op, deadline: Instant) -> Self {
        Self {
            id,
            target,
            ieee,
            op,
            tsn: None,
            early: None,
            deadline,
        }
    }

    pub(crate) fn feed(&mut self, event: Event) -> Option<Receipt> {
        if let Event::Transmitted {
            target,
            request_id,
            tsn,
            status,
        } = event
        {
            if target != self.target || request_id != self.id {
                return None;
            }
            if status != 0 {
                return Some(Receipt::Failed);
            }
            self.tsn = Some(tsn);
            let early = self
                .early
                .take()
                .filter(|(seen, _)| *seen == tsn)
                .map(|(_, receipt)| receipt);
            return early.or_else(|| matches!(self.op, Op::Send(_)).then_some(Receipt::Sent));
        }

        if let Event::Bound {
            target,
            ieee,
            request_id,
            status,
        } = event
        {
            return (matches!(self.op, Op::Bind)
                && target == self.target
                && request_id == self.id
                && ieee == self.ieee)
                .then_some(Receipt::Bound(status));
        }

        let (source, receipt) = match event {
            Event::Attribute(attribute)
                if !attribute.is_report
                    && matches!(self.op, Op::Read(id) if id == attribute.id) =>
            {
                (attribute.source, Receipt::Attribute(attribute))
            }
            Event::ReportingConfigured {
                source,
                attribute,
                status,
            } if matches!(self.op, Op::Configure(id)
                    if id == attribute || (status == 0 && attribute == u16::MAX)) =>
            {
                let receipt = if status == 0 {
                    Receipt::Configured
                } else {
                    Receipt::Rejected
                };
                (source, receipt)
            }
            Event::DefaultResponse {
                source,
                command,
                status,
            } if status != 0 && command == self.command_id() => (source, Receipt::Rejected),
            _ => return None,
        };
        if source.target != self.target || source.ieee != self.ieee {
            return None;
        }
        if let Some(expected) = self.tsn {
            return (expected == source.tsn).then_some(receipt);
        }
        // Responses may overtake the transmit confirmation: keep one, match it
        // when the TSN is known.
        self.early = Some((source.tsn, receipt));
        None
    }

    fn command_id(&self) -> u8 {
        match self.op {
            Op::Read(_) => 0x00,
            Op::Configure(_) => 0x06,
            Op::Send(on) => u8::from(on),
            Op::Bind => 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Send,
    Readback,
}

struct CommandJob {
    work: Work,
    target: Target,
    expires: Instant,
    stage: Stage,
    pending: Option<Pending>,
    next_try: Instant,
    route_woken: bool,
}

impl CommandJob {
    fn expired(&self, now: Instant) -> bool {
        now >= self.expires || self.gateway_deadline_passed()
    }

    fn gateway_deadline_passed(&self) -> bool {
        self.work
            .command
            .expires_at_ms
            .zip(command::utc_now())
            .is_some_and(|(expires, now)| now >= expires)
    }

    fn expiration(&self) -> Outcome {
        if self.work.command.expires_at_ms.is_some() && self.gateway_deadline_passed() {
            Outcome::Expired
        } else if self.work.recovery {
            Outcome::Failed(Failure::ExecutionUncertain)
        } else if self.work.command.expires_at_ms.is_none() {
            Outcome::Expired
        } else {
            Outcome::Failed(Failure::DeviceTimeout)
        }
    }

    fn route_lost(&self) -> Outcome {
        if self.stage == Stage::Send && self.pending.is_none() {
            Outcome::Failed(Failure::DeviceOffline)
        } else {
            Outcome::Failed(Failure::ExecutionUncertain)
        }
    }
}

pub(crate) struct SetupJob {
    pub(crate) id: u32,
    pub(crate) device: DeviceId,
    pub(crate) target: Target,
    pub(crate) phase: Phase,
    pending: Pending,
}

struct Resolve {
    due: Instant,
    tries: u8,
}

pub struct Service<S: Store> {
    pub(crate) store: S,
    ready: bool,
    join_opened: bool,
    join_attempts: u8,
    join_retry: Instant,
    dropped: u32,
    pub(crate) peers: HashMap<DeviceId, Peer>,
    unresolved: HashMap<u16, Resolve>,
    ids: u32,
    command: Option<CommandJob>,
    pub(crate) setup: Option<SetupJob>,
    completion: Option<(String, Outcome)>,
    retry_at: Instant,
    result_retries: u8,
    recovery_until: Instant,
    probe_at: Instant,
}

impl<S: Store> Service<S> {
    pub fn new(store: S) -> Self {
        let now = Instant::now();
        Self {
            store,
            ready: false,
            join_opened: false,
            join_attempts: 0,
            join_retry: now,
            dropped: 0,
            peers: HashMap::new(),
            unresolved: HashMap::new(),
            ids: 0,
            command: None,
            setup: None,
            completion: None,
            retry_at: now,
            result_retries: 0,
            recovery_until: now + RECOVERY_GRACE,
            probe_at: now,
        }
    }

    pub fn status(&mut self, status: Status, radio: &mut dyn Radio) {
        if self.ready != status.ready {
            self.ready = status.ready;
            bus::publish(GatewayEvent::RadioZigbee {
                ready: status.ready,
            });
            if status.ready {
                info!(
                    "Zigbee ready PAN={:04X} channel={}",
                    status.pan_id, status.channel
                );
            } else {
                self.resynchronize();
                for (device, peer) in &mut self.peers {
                    mark_offline(*device, peer);
                }
            }
        }
        if status.dropped_events != self.dropped {
            warn!("Zigbee event overflow: {} dropped", status.dropped_events);
            self.dropped = status.dropped_events;
            self.resynchronize();
            self.unresolved(status.last_peer);
        }
        let now = Instant::now();
        if self.ready
            && !self.join_opened
            && self.join_attempts < JOIN_ATTEMPTS
            && now >= self.join_retry
        {
            match radio.permit_join(JOIN_WINDOW) {
                Ok(()) => self.join_opened = true,
                Err(err) => {
                    self.join_attempts += 1;
                    self.join_retry = now + JOIN_RETRY;
                    warn!(
                        "Zigbee join window attempt {}/{}: {err:#}",
                        self.join_attempts, JOIN_ATTEMPTS
                    );
                }
            }
        }
    }

    fn resynchronize(&mut self) {
        self.finish_command(Outcome::Failed(Failure::ExecutionUncertain));
        self.setup = None;
        let now = Instant::now();
        for peer in self.peers.values_mut() {
            peer.discover_at = now;
            for endpoint in &mut peer.endpoints {
                endpoint.phase = Phase::Read;
                endpoint.next_at = now;
            }
        }
    }

    pub fn event(&mut self, event: Event) {
        let now = Instant::now();
        match event {
            Event::Join { address, ieee } => {
                self.observe(address, ieee, now, Sighting::Announced);
            }
            Event::Identity {
                address,
                ieee,
                status: 0,
            } => {
                self.observe(address, ieee, now, Sighting::Resolved);
            }
            Event::Endpoint(source) if source.profile == PROFILE_HA => {
                if let Some(device) =
                    self.observe(source.target.address, source.ieee, now, Sighting::Traffic)
                    && let Some(peer) = self.peers.get_mut(&device)
                {
                    peer.add_endpoint(source.target, now);
                }
            }
            Event::Attribute(attribute) => {
                if let Some((property, value)) = decode(&attribute) {
                    let target = attribute.source.target;
                    if let Some(device) = self.observe(
                        target.address,
                        attribute.source.ieee,
                        now,
                        Sighting::Traffic,
                    ) {
                        bus::publish(GatewayEvent::Property {
                            device,
                            endpoint: target.endpoint,
                            property,
                            value,
                        });
                    }
                } else if !supported(attribute.source.target.cluster) {
                    log::debug!("Unmapped Zigbee attribute: {:?}", attribute);
                }
            }
            Event::Leave { address, ieee } => {
                if let Some(device) = DeviceId::from_ieee(ieee).or_else(|| self.device_at(address))
                    && let Some(peer) = self
                        .peers
                        .get_mut(&device)
                        .filter(|peer| peer.address == address)
                {
                    mark_offline(device, peer);
                    peer.address = 0xffff;
                    peer.endpoints.clear();
                }
            }
            Event::Error { address, status } => warn!("Zigbee error at {address:#06x}: {status}"),
            _ => {}
        }
        self.command_event(event, now);
        self.setup_event(event);
    }

    fn observe(
        &mut self,
        address: u16,
        ieee: [u8; 8],
        now: Instant,
        sighting: Sighting,
    ) -> Option<DeviceId> {
        if !self.ready || !is_peer(address) {
            return None;
        }
        let Some(device) = DeviceId::from_ieee(ieee) else {
            self.unresolved(address);
            return None;
        };
        if let Some(previous) = self
            .device_at(address)
            .filter(|previous| *previous != device)
            && let Some(peer) = self.peers.get_mut(&previous)
        {
            mark_offline(previous, peer);
            peer.address = 0xffff;
            peer.endpoints.clear();
        }
        if let Some(peer) = self.peers.get_mut(&device) {
            if peer.address != address {
                mark_offline(device, peer);
                *peer = Peer::new(address, now);
            }
        } else {
            if self.peers.len() >= MAX_PEERS {
                let oldest = self
                    .peers
                    .iter()
                    .filter(|(_, peer)| !peer.online)
                    .min_by_key(|(_, peer)| peer.seen)
                    .map(|(device, _)| *device);
                let Some(oldest) = oldest else {
                    warn!("Zigbee peer table full; dropping {device}");
                    return None;
                };
                self.peers.remove(&oldest);
            }
            self.peers.insert(device, Peer::new(address, now));
        }
        self.unresolved.remove(&address);
        let peer = self.peers.get_mut(&device)?;
        let live = !matches!(sighting, Sighting::Resolved);
        if live && !peer.online {
            peer.online = true;
            bus::publish(GatewayEvent::PeerPresence {
                device,
                address,
                online: true,
            });
        }
        if live {
            peer.seen = now;
        }
        Some(device)
    }

    fn unresolved(&mut self, address: u16) {
        if !is_peer(address) {
            return;
        }
        if let Some(entry) = self.unresolved.get_mut(&address) {
            entry.due = Instant::now();
            entry.tries = 0;
            return;
        }
        if self.unresolved.len() < MAX_PEERS {
            self.unresolved.insert(
                address,
                Resolve {
                    due: Instant::now(),
                    tries: 0,
                },
            );
        }
    }

    fn device_at(&self, address: u16) -> Option<DeviceId> {
        self.peers
            .iter()
            .find(|(_, peer)| peer.address == address)
            .map(|(device, _)| *device)
    }

    pub fn tick(&mut self, radio: Option<&mut dyn Radio>) {
        let now = Instant::now();
        for (device, peer) in &mut self.peers {
            if peer.online && now - peer.seen >= PRESENCE_TIMEOUT {
                mark_offline(*device, peer);
                for endpoint in &mut peer.endpoints {
                    endpoint.phase = Phase::Poll;
                    endpoint.next_at = now;
                }
            }
        }
        if self
            .setup
            .as_ref()
            .is_some_and(|setup| now >= setup.pending.deadline)
        {
            self.finish_setup(false);
        }
        if let Some(command) = &self.command {
            if command.expired(now) {
                let outcome = command.expiration();
                self.finish_command(outcome);
            } else if self.power_target(&command.work) != Ok(command.target) {
                let outcome = command.route_lost();
                self.finish_command(outcome);
            }
        }
        if let Some((id, outcome)) = &self.completion
            && now >= self.retry_at
            && self.result_retries <= RESULT_RETRY_LIMIT
        {
            match self.store.record(id, *outcome) {
                Ok(()) => {
                    self.completion = None;
                    self.result_retries = 0;
                }
                Err(err) => {
                    self.result_retries = self.result_retries.saturating_add(1);
                    self.retry_at = now + Duration::from_secs(1);
                    if self.result_retries > RESULT_RETRY_LIMIT {
                        warn!(
                            "Giving up persisting command result after {} attempts: {err:#}",
                            RESULT_RETRY_LIMIT
                        );
                    } else {
                        warn!("Could not persist command result: {err:#}");
                    }
                }
            }
        }

        if let Some(radio) = radio {
            if self.ready {
                self.command_tick(&mut *radio, now);
                if self.command.is_none() && self.completion.is_none() {
                    self.start_command(Some(&mut *radio), now);
                }
                if self.command.is_none() {
                    self.maintain(&mut *radio, now);
                }
            } else if self.command.is_none() && self.completion.is_none() {
                self.start_command(None, now);
            }
        } else if self.command.is_none() && self.completion.is_none() {
            self.start_command(None, now);
        }
    }

    fn next_id(&mut self) -> u32 {
        loop {
            self.ids = self.ids.wrapping_add(1);
            if self.ids != 0 && !self.in_use(self.ids) {
                return self.ids;
            }
        }
    }

    fn in_use(&self, id: u32) -> bool {
        self.setup.as_ref().is_some_and(|setup| setup.id == id)
            || self
                .command
                .as_ref()
                .and_then(|command| command.pending.as_ref())
                .is_some_and(|pending| pending.id == id)
    }

    fn power_target(&self, work: &Work) -> Result<Target, Failure> {
        if !self.ready {
            return Err(Failure::DeviceOffline);
        }
        let peer = self
            .peers
            .get(&work.command.device)
            .filter(|peer| peer.online)
            .ok_or(Failure::DeviceOffline)?;
        peer.power_target(work.command.endpoint)
            .ok_or(Failure::UnsupportedAction)
    }

    fn start_command(&mut self, radio: Option<&mut dyn Radio>, now: Instant) {
        let Some(work) = self.store.next(false).or_else(|| self.store.next(true)) else {
            return;
        };
        let target = self.power_target(&work);
        let deadline = work.deadline();

        if work.recovery {
            if !work.was_accepted {
                self.complete(
                    work.command.command_id,
                    Outcome::Failed(Failure::ExecutionUncertain),
                    now,
                );
                return;
            }
            if matches!(deadline, Err(Outcome::Expired)) {
                self.complete(work.command.command_id, Outcome::Expired, now);
                return;
            }
            let (target, radio) = match (target, radio) {
                (Ok(target), Some(radio)) => (target, radio),
                (target, radio) => {
                    self.wait_recovery(&work, target.is_err(), radio, now);
                    return;
                }
            };
            let expires = deadline.ok().map_or(self.recovery_until, |deadline| {
                deadline.min(self.recovery_until)
            });
            self.command = Some(CommandJob {
                work,
                target,
                expires,
                stage: Stage::Readback,
                pending: None,
                next_try: now,
                route_woken: true,
            });
            self.start_read(radio);
            return;
        }

        let deadline = match deadline {
            Ok(deadline) => deadline,
            Err(outcome) => {
                self.complete(work.command.command_id, outcome, now);
                return;
            }
        };
        if now >= deadline {
            self.complete(work.command.command_id, Outcome::Expired, now);
            return;
        }
        let target = match target {
            Ok(target) => target,
            Err(failure) => {
                self.complete(work.command.command_id, Outcome::Failed(failure), now);
                return;
            }
        };
        let Some(radio) = radio else {
            return;
        };
        if let Err(err) = self
            .store
            .record(&work.command.command_id, Outcome::Accepted)
        {
            warn!("Could not persist accepted command: {err:#}");
            self.complete(
                work.command.command_id,
                Outcome::Failed(Failure::ExecutionUncertain),
                now,
            );
            return;
        }
        self.command = Some(CommandJob {
            work,
            target,
            expires: deadline,
            stage: Stage::Send,
            pending: None,
            next_try: now,
            route_woken: false,
        });
        self.start_write(radio, now);
    }

    fn wait_recovery(
        &mut self,
        work: &Work,
        target_missing: bool,
        radio: Option<&mut dyn Radio>,
        now: Instant,
    ) {
        if matches!(self.power_target(work), Err(Failure::UnsupportedAction)) {
            self.complete(
                work.command.command_id.clone(),
                Outcome::Failed(Failure::UnsupportedAction),
                now,
            );
            return;
        }
        if now >= self.recovery_until {
            self.complete(
                work.command.command_id.clone(),
                Outcome::Failed(Failure::ExecutionUncertain),
                now,
            );
            return;
        }
        if target_missing && now >= self.probe_at {
            self.probe_at = now + DISCOVERY_RETRY;
            if let Some(radio) = radio
                && let Ok(address) = radio.address_for(work.command.device.ieee())
            {
                self.observe(address, work.command.device.ieee(), now, Sighting::Resolved);
            }
        }
    }

    fn command_tick(&mut self, radio: &mut dyn Radio, now: Instant) {
        let Some(command) = &self.command else {
            return;
        };
        if command.expired(now) {
            let outcome = command.expiration();
            self.finish_command(outcome);
            return;
        }
        if self.power_target(&command.work) != Ok(command.target) {
            let outcome = command.route_lost();
            self.finish_command(outcome);
            return;
        }
        let (stage, idle, next_try) = (command.stage, command.pending.is_none(), command.next_try);
        match stage {
            Stage::Send if idle && now >= next_try => self.start_write(radio, now),
            Stage::Readback if idle => self.start_read(radio),
            _ => {}
        }
    }

    fn start_write(&mut self, radio: &mut dyn Radio, now: Instant) {
        let id = self.next_id();
        let Some(command) = &self.command else {
            return;
        };
        let target = command.target;
        let ieee = command.work.command.device.ieee();
        let on = command.work.command.on;
        let expires = command.expires;
        match radio.onoff(target, ieee, on, id) {
            Ok(()) => {
                if let Some(command) = &mut self.command {
                    command.pending = Some(Pending::new(id, target, ieee, Op::Send(on), expires));
                }
            }
            Err(OnOffError::RouteUnknown) => {
                if let Some(command) = &mut self.command {
                    command.next_try = now + ROUTE_RETRY;
                }
                if let Err(err) = radio.resolve(target.address) {
                    log::debug!("Resolve command route {target:?}: {err:#}");
                }
            }
            Err(OnOffError::Busy) => {
                if let Some(command) = &mut self.command {
                    command.next_try = now + SEND_RETRY;
                }
            }
            Err(OnOffError::RouteChanged) => {
                self.unresolved(target.address);
                self.finish_command(Outcome::Failed(Failure::DeviceOffline));
            }
            Err(OnOffError::Submit(code)) => {
                warn!("Could not submit Zigbee command to {target:?}: ESP error {code:#x}");
                self.finish_command(Outcome::Failed(Failure::ExecutionUncertain));
            }
        }
    }

    fn start_read(&mut self, radio: &mut dyn Radio) {
        let id = self.next_id();
        let Some(command) = &self.command else {
            return;
        };
        let target = command.target;
        let ieee = command.work.command.device.ieee();
        let expires = command.expires;
        if let Err(err) = radio.read(target, ATTRIBUTE_VALUE, id) {
            warn!("Could not read back Zigbee command: {err:#}");
            self.finish_command(Outcome::Failed(Failure::ExecutionUncertain));
        } else if let Some(command) = &mut self.command {
            command.pending = Some(Pending::new(
                id,
                target,
                ieee,
                Op::Read(ATTRIBUTE_VALUE),
                expires,
            ));
        }
    }

    pub(crate) fn command_event(&mut self, event: Event, now: Instant) {
        let Some(command) = &self.command else {
            return;
        };
        if command.expired(now) {
            let outcome = command.expiration();
            self.finish_command(outcome);
            return;
        }
        if self.power_target(&command.work) != Ok(command.target) {
            let outcome = command.route_lost();
            self.finish_command(outcome);
            return;
        }
        if let Some(command) = &mut self.command
            && command.stage == Stage::Send
            && command.pending.is_none()
            && !command.route_woken
            && matches!(event, Event::Identity { address, ieee, status: 0 }
                    if address == command.target.address
                        && ieee == command.work.command.device.ieee())
        {
            command.next_try = now;
            command.route_woken = true;
        }
        let reply = self
            .command
            .as_mut()
            .and_then(|command| command.pending.as_mut())
            .and_then(|pending| pending.feed(event));
        let Some(reply) = reply else {
            return;
        };
        match reply {
            Receipt::Sent => {
                if let Some(command) = &mut self.command {
                    command.stage = Stage::Readback;
                    command.pending = None;
                }
            }
            Receipt::Attribute(attribute) => {
                let expected = self.command.as_ref().map(|command| command.work.command.on);
                let outcome = match (expected, decode(&attribute)) {
                    (Some(on), Some((Property::Power, Value::Bool(actual)))) if on == actual => {
                        Outcome::Succeeded
                    }
                    _ => Outcome::Failed(Failure::ExecutionUncertain),
                };
                self.finish_command(outcome);
            }
            Receipt::Rejected => {
                self.finish_command(Outcome::Failed(Failure::Rejected));
            }
            Receipt::Failed => {
                self.finish_command(Outcome::Failed(Failure::ExecutionUncertain));
            }
            _ => {}
        }
    }

    fn finish_command(&mut self, outcome: Outcome) {
        if let Some(command) = self.command.take() {
            self.completion = Some((command.work.command.command_id, outcome));
            self.retry_at = Instant::now();
            self.result_retries = 0;
        }
    }

    fn complete(&mut self, id: String, outcome: Outcome, now: Instant) {
        self.completion = Some((id, outcome));
        self.retry_at = now;
        self.result_retries = 0;
    }

    pub(crate) fn maintain(&mut self, radio: &mut dyn Radio, now: Instant) {
        if let Some((address, resolve)) = self
            .unresolved
            .iter_mut()
            .find(|(_, resolve)| resolve.due <= now)
        {
            let address = *address;
            resolve.due = now + DISCOVERY_RETRY;
            resolve.tries += 1;
            let last = resolve.tries >= RESOLVE_TRIES;
            if let Err(err) = radio.resolve(address) {
                log::debug!("Resolve {address:#06x}: {err:#}");
            }
            if last {
                self.unresolved.remove(&address);
            }
            return;
        }
        if let Some(peer) = self.peers.values_mut().find(|peer| {
            is_peer(peer.address)
                && (peer.online || peer.endpoints.is_empty())
                && peer.discover_at <= now
        }) {
            peer.discover_at = now
                + if peer.endpoints.is_empty() {
                    DISCOVERY_RETRY
                } else {
                    POLL_INTERVAL
                };
            if let Err(err) = radio.discover(peer.address) {
                log::debug!("Discover {:#06x}: {err:#}", peer.address);
            }
            return;
        }
        let due = self
            .peers
            .iter()
            .flat_map(|(device, peer)| {
                peer.endpoints
                    .iter()
                    .map(move |endpoint| (*device, endpoint))
            })
            .filter(|(_, endpoint)| endpoint.phase != Phase::Subscribed && endpoint.next_at <= now)
            .min_by_key(|(_, endpoint)| endpoint.next_at)
            .map(|(device, endpoint)| (device, endpoint.target, endpoint.phase));
        let Some((device, target, phase)) = due else {
            return;
        };
        let id = self.next_id();
        let (sent, op) = match phase {
            Phase::Read | Phase::Poll => (
                radio.read(target, ATTRIBUTE_VALUE, id),
                Some(Op::Read(ATTRIBUTE_VALUE)),
            ),
            Phase::Bind => (radio.bind(target, device.ieee(), id), None),
            Phase::Configure => (
                radio.reporting(target, reporting(target.cluster), id),
                Some(Op::Configure(ATTRIBUTE_VALUE)),
            ),
            Phase::Subscribed => return,
        };
        let pending = Pending::new(
            id,
            target,
            device.ieee(),
            op.unwrap_or(Op::Bind),
            now + SETUP_TIMEOUT,
        );
        self.setup = Some(SetupJob {
            id,
            device,
            target,
            phase,
            pending,
        });
        if let Err(err) = sent {
            log::debug!("Zigbee {phase:?} for {target:?}: {err:#}");
            self.finish_setup(false);
        }
    }

    fn setup_event(&mut self, event: Event) {
        let Some(setup) = &mut self.setup else {
            return;
        };
        let success = match (setup.phase, setup.pending.feed(event)) {
            (Phase::Bind, Some(Receipt::Bound(status))) => status == 0,
            (Phase::Read | Phase::Poll, Some(Receipt::Attribute(attribute))) => {
                decode(&attribute).is_some()
            }
            (Phase::Configure, Some(Receipt::Configured)) => true,
            (_, Some(Receipt::Rejected | Receipt::Failed)) => false,
            _ => return,
        };
        self.finish_setup(success);
    }

    fn finish_setup(&mut self, success: bool) {
        let Some(setup) = self.setup.take() else {
            return;
        };
        let Some(endpoint) = self
            .peers
            .get_mut(&setup.device)
            .and_then(|peer| peer.endpoint_mut(setup.target))
            .filter(|endpoint| endpoint.phase == setup.phase)
        else {
            return;
        };
        endpoint.phase = match (setup.phase, success) {
            (Phase::Read, _) => Phase::Bind,
            (Phase::Bind, true) => Phase::Configure,
            (Phase::Configure, true) => Phase::Subscribed,
            _ => Phase::Poll,
        };
        endpoint.next_at = Instant::now()
            + if endpoint.phase == Phase::Poll {
                POLL_INTERVAL
            } else {
                TICK
            };
    }
}

#[derive(Clone, Copy)]
enum Sighting {
    Announced,
    Resolved,
    Traffic,
}

fn mark_offline(device: DeviceId, peer: &mut Peer) {
    if peer.online {
        peer.online = false;
        bus::publish(GatewayEvent::PeerPresence {
            device,
            address: peer.address,
            online: false,
        });
    }
}

fn supported(cluster: u16) -> bool {
    matches!(cluster, CLUSTER_TEMPERATURE | CLUSTER_ONOFF)
}

fn is_peer(address: u16) -> bool {
    (1..0xfff8).contains(&address)
}

pub(crate) fn decode(attribute: &Attribute) -> Option<(Property, Value)> {
    if attribute.id != ATTRIBUTE_VALUE
        || attribute.status != 0
        || attribute.source.profile != PROFILE_HA
        || !matches!(attribute.source.manufacturer, 0 | 0xffff)
    {
        return None;
    }
    match (
        attribute.source.target.cluster,
        attribute.value_type,
        attribute.payload.complete()?,
    ) {
        (CLUSTER_TEMPERATURE, ZCL_INT16, &[low, high]) => {
            let temperature = i16::from_le_bytes([low, high]);
            (temperature != i16::MIN).then_some((
                Property::Temperature,
                Value::Number(f32::from(temperature) / 100.0),
            ))
        }
        (CLUSTER_ONOFF, ZCL_BOOLEAN, &[on @ 0..=1]) => {
            Some((Property::Power, Value::Bool(on == 1)))
        }
        _ => None,
    }
}

fn reporting(cluster: u16) -> Reporting {
    let (value_type, min_interval_s, change): (u8, u16, &[u8]) = match cluster {
        CLUSTER_TEMPERATURE => (ZCL_INT16, 5, &TEMPERATURE_CHANGE),
        _ => (ZCL_BOOLEAN, 1, &[]),
    };
    Reporting {
        attribute: ATTRIBUTE_VALUE,
        value_type,
        min_interval_s,
        max_interval_s: REPORT_INTERVAL_S,
        change,
    }
}
