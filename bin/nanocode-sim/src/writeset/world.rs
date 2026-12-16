use std::collections::{BTreeMap, BTreeSet};

use super::{
    Invariant, Run,
    record::ID_BYTES,
    render,
    store::{Crashed, Store},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {}

pub const ALL: [Mutation; 0] = [];

pub const COVERAGE: &[&str] = &[
    "recover_recovered",
    "recover_not_dispatched",
    "recover_unknown",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {}
    }

    pub const fn target(self) -> Invariant {
        match self {}
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    Recovered(Vec<u8>),
    NotDispatched,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owed {
    Ack([u8; ID_BYTES]),
    Reply { id: [u8; ID_BYTES], seq: u64 },
    Effect { seq: u64, tool: Vec<u8> },
}

#[derive(Clone, Debug, Default)]
pub struct World {
    pub acked: BTreeSet<[u8; ID_BYTES]>,
    pub replied: BTreeMap<[u8; ID_BYTES], u64>,
    pub effects: BTreeMap<[u8; ID_BYTES], u64>,
    pub receipts: BTreeMap<[u8; ID_BYTES], Vec<u8>>,
    pub owed: Vec<Owed>,
    pub durable: BTreeMap<[u8; ID_BYTES], u64>,
    pub armed: Option<u64>,
    pub lost: Option<u64>,
    pub crash: Option<u64>,
    pub touched: BTreeSet<u64>,
    pub workspace: render::Workspace,
}

impl World {
    pub fn due(&mut self, store: &dyn Store) -> bool {
        let due = self.crash == Some(store.meter().ops + 1);
        if due {
            self.crash = None;
        }
        due
    }

    pub fn dispatch(
        &mut self,
        run: &mut Run,
        key: [u8; ID_BYTES],
        seq: u64,
        tool: &[u8],
        output: &[u8],
        receipt: bool,
    ) -> Result<Vec<u8>, Crashed> {
        if let Some(left) = self.armed {
            if left <= 1 {
                self.armed = None;
                return Err(Crashed);
            }
            self.armed = Some(left - 1);
        }
        let count = self.effects.entry(key).or_default();
        *count += 1;
        let count = *count;
        run.checked(Invariant::D3);
        if count > 1 {
            run.fail(
                Invariant::D3,
                format!("external effect at seq {seq} ran {count} times under one key"),
            );
        }
        if receipt {
            self.receipts.insert(key, output.to_vec());
        }
        self.owed.push(Owed::Effect {
            seq,
            tool: tool.to_vec(),
        });
        Ok(output.to_vec())
    }

    pub fn lose(&mut self) -> bool {
        match self.lost {
            Some(left) if left > 1 => {
                self.lost = Some(left - 1);
                false
            }
            Some(_) => {
                self.lost = None;
                true
            }
            None => false,
        }
    }

    pub fn recover(&mut self, run: &mut Run, key: &[u8; ID_BYTES]) -> Recovery {
        if !self.effects.contains_key(key) {
            run.cover("recover_not_dispatched");
            return Recovery::NotDispatched;
        }
        match self.receipts.get(key) {
            Some(bytes) => {
                run.cover("recover_recovered");
                Recovery::Recovered(bytes.clone())
            }
            None => {
                run.cover("recover_unknown");
                Recovery::Unknown
            }
        }
    }

    pub fn reply(&mut self, id: [u8; ID_BYTES], seq: u64) {
        self.replied.insert(id, seq);
        self.owed.push(Owed::Reply { id, seq });
    }

    pub fn ack(&mut self, id: [u8; ID_BYTES]) {
        if self.acked.insert(id) {
            self.owed.push(Owed::Ack(id));
        }
    }
}
