//! Peer table: stable devices, routes, endpoints and presence.
use super::{CLUSTER_ONOFF, MAX_ENDPOINTS_PER_PEER, decode};
use crate::drivers::radio::zigbee_event::Target;
use crate::gateway::bus;
use crate::gateway::model::{DeviceId, GatewayEvent};
use embassy_time::Instant;
use log::warn;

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
    pub(crate) fn new(address: u16, now: Instant) -> Self {
        Self {
            address,
            online: false,
            seen: now,
            discover_at: now,
            endpoints: Vec::new(),
        }
    }

    pub(crate) fn add_endpoint(&mut self, target: Target, now: Instant) {
        if self.endpoints.len() >= MAX_ENDPOINTS_PER_PEER {
            warn!("Zigbee endpoint table full; ignoring {target:?}");
            return;
        }
        if decode::supported(target.cluster) && self.endpoint_mut(target).is_none() {
            self.endpoints.push(Endpoint {
                target,
                phase: Phase::Read,
                next_at: now,
            });
        }
    }

    pub(crate) fn endpoint_mut(&mut self, target: Target) -> Option<&mut Endpoint> {
        self.endpoints
            .iter_mut()
            .find(|endpoint| endpoint.target == target)
    }

    pub(crate) fn power_target(&self, endpoint: u8) -> Option<Target> {
        self.endpoints
            .iter()
            .map(|endpoint| endpoint.target)
            .find(|target| target.cluster == CLUSTER_ONOFF && target.endpoint == endpoint)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Sighting {
    Announced,
    Resolved,
    Traffic,
}

pub(crate) fn mark_offline(device: DeviceId, peer: &mut Peer) {
    if peer.online {
        peer.online = false;
        bus::publish(GatewayEvent::PeerPresence {
            device,
            address: peer.address,
            online: false,
        });
    }
}

pub(crate) fn is_peer(address: u16) -> bool {
    (1..0xfff8).contains(&address)
}
