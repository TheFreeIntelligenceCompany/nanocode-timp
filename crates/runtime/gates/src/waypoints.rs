use std::hash::{DefaultHasher, Hash, Hasher};

use nanocode_durability_core::{Fact, Input, Intent, Marker, ModelOut};
use serde_json::value::RawValue;

pub const WAYPOINTS: u64 = 1_024;

pub(crate) type Ungated = Vec<((u64, u64), Intent<Box<RawValue>>)>;

pub(crate) struct Waypoint {
    pub(crate) seq: u64,
    pub(crate) reach: u64,
    pub(crate) entries: usize,
    pub(crate) ungated: Ungated,
    closed: u64,
}

pub(crate) struct Waypoints {
    stride: u64,
    closed: u64,
    held: Vec<Waypoint>,
    starts: Vec<(u64, u64)>,
}

impl Default for Waypoints {
    fn default() -> Self {
        Self {
            stride: 1,
            closed: 0,
            held: Vec::new(),
            starts: Vec::new(),
        }
    }
}

impl Waypoints {
    pub(crate) fn passed(
        &mut self,
        seq: u64,
        reach: u64,
        entries: usize,
        ungated: impl FnOnce() -> Ungated,
    ) {
        assert!(self.stride > 0, "a waypoint stride counts closed turns");
        assert!(reach >= seq, "a waypoint reaches at least its own fact");
        self.closed += 1;
        if !self.closed.is_multiple_of(self.stride) {
            return;
        }
        if self.held.len() as u64 >= crate::sim::waypoints() {
            self.stride *= 2;
            let stride = self.stride;
            self.held.retain(|held| held.closed.is_multiple_of(stride));
            if !self.closed.is_multiple_of(stride) {
                return;
            }
        }
        if let Some(last) = self.held.last() {
            assert!(last.entries < entries, "waypoints follow the live entries");
            assert!(last.reach <= reach, "waypoints reach further in order");
        }
        let (seq, reach) = if crate::sim::mutated(crate::sim::Mutation::WaypointSkipped) {
            (seq + 1, reach + 1)
        } else {
            (seq, reach)
        };
        self.held.push(Waypoint {
            seq,
            reach,
            entries,
            ungated: ungated(),
            closed: self.closed,
        });
    }

    pub(crate) fn made<V, D>(&mut self, seq: u64, fact: &Fact<V, D>) {
        let Some(turn) = turn_of(fact) else {
            return;
        };
        let turn = hashed(turn);
        if let Some((last_turn, last)) = self.starts.last() {
            assert!(*last < seq, "turn facts are made in sequence");
            if *last_turn == turn {
                return;
            }
        }
        self.starts.push((turn, seq));
        if self.starts.len() > 128 {
            let drop = self.starts.len() - 64;
            self.starts.drain(..drop);
            if self.starts.capacity() > 256 {
                self.starts.shrink_to(128);
            }
        }
    }

    pub(crate) fn before(&self, through: u64, entries: usize) -> Option<&Waypoint> {
        let at = self
            .held
            .partition_point(|held| held.reach <= through && held.entries <= entries);
        at.checked_sub(1).and_then(|at| self.held.get(at))
    }

    pub(crate) fn from(
        &self,
        through: u64,
        turn: Option<&str>,
        entries: usize,
    ) -> Option<&Waypoint> {
        let after = self.before(through, entries);
        let Some(turn) = turn else {
            return after;
        };
        let turn = hashed(turn);
        let Some((_, first)) = self.starts.iter().find(|(held, _)| *held == turn) else {
            return after;
        };
        let first = *first;
        let at = self
            .held
            .partition_point(|held| held.seq < first && held.entries <= entries);
        let at = if crate::sim::mutated(crate::sim::Mutation::TurnStartPast) {
            (at + 1).min(self.held.len())
        } else {
            at
        };
        let start = at.checked_sub(1).and_then(|at| self.held.get(at));
        match (after, start) {
            (Some(after), Some(start)) if after.seq >= start.seq => Some(after),
            (_, Some(start)) => Some(start),
            (after, None) => after,
        }
    }
}

pub(crate) fn turn_of<V, D>(fact: &Fact<V, D>) -> Option<&str> {
    match fact {
        Fact::Input(Input { turn, .. })
        | Fact::ModelOut(ModelOut { turn, .. })
        | Fact::Marker(
            Marker::Status { turn, .. }
            | Marker::ContextNotice { turn, .. }
            | Marker::RunConfig { turn, .. },
        ) => Some(turn),
        Fact::Intent(Intent { turn, .. }) => turn.as_deref(),
        Fact::EffectResult(_) | Fact::Decision(_) | Fact::Base(_) | Fact::Marker(_) => None,
    }
}

fn hashed(turn: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    turn.hash(&mut hasher);
    hasher.finish()
}
