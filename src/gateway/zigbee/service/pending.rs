//! Request/response matching for one in-flight Zigbee operation.
use crate::drivers::radio::zigbee_event::{Attribute, Event, Target};
use embassy_time::Instant;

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

    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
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
