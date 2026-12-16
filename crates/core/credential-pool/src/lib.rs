use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

pub mod sim;

pub const UNHINTED_COOLDOWN: Duration = Duration::from_secs(60);

#[cfg(not(target_family = "wasm"))]
pub type CredentialFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_family = "wasm")]
pub type CredentialFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait Credential: Send + Sync {
    type Issued: Send + Sync;
    type Error: Send + fmt::Display;

    fn issue(&self) -> CredentialFuture<'_, Result<Self::Issued, Self::Error>>;

    fn fingerprint(issued: &Self::Issued) -> Result<&[u8], Self::Error>;

    fn recover_unauthorized<'a>(
        &'a self,
        rejected: &'a Self::Issued,
    ) -> CredentialFuture<'a, Result<bool, Self::Error>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmptyPool;

impl fmt::Display for EmptyPool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a credential pool needs at least one credential")
    }
}

impl std::error::Error for EmptyPool {}

#[derive(Debug)]
pub struct Exhausted<E>(pub Vec<(usize, E)>);

impl<E: fmt::Display> fmt::Display for Exhausted<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (at, (member, error)) in self.0.iter().enumerate() {
            if at > 0 {
                formatter.write_str("; ")?;
            }
            write!(formatter, "credential {member}: {error}")?;
        }
        Ok(())
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for Exhausted<E> {}

#[must_use]
pub fn is_account_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[derive(Default)]
struct Slot {
    cooling_until_ms: AtomicU64,
    issued: AtomicU64,
    previous: AtomicU64,
}

pub struct Pool<C> {
    members: Box<[C]>,
    slots: Box<[Slot]>,
    active: AtomicUsize,
    cooldown: Duration,
}

impl<C: Credential> Pool<C> {
    pub fn new(members: Vec<C>, cooldown: Duration) -> Result<Self, EmptyPool> {
        if members.is_empty() {
            return Err(EmptyPool);
        }
        Ok(Self {
            slots: members.iter().map(|_| Slot::default()).collect(),
            members: members.into_boxed_slice(),
            active: AtomicUsize::new(0),
            cooldown,
        })
    }

    #[must_use]
    pub fn members(&self) -> &[C] {
        &self.members
    }

    #[must_use]
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn cooling_until_ms(&self, member: usize) -> Option<u64> {
        let until_ms = self.slot(member).cooling_until_ms.load(Ordering::Acquire);
        (until_ms > nanocode_platform::unix_millis()).then_some(until_ms)
    }

    #[must_use]
    pub fn order(&self) -> Vec<usize> {
        let len = self.members.len();
        let active = self.active();
        let cooling_first = sim::mutated(sim::Mutation::CoolingFirst);
        let mut order = (0..len)
            .map(|offset| {
                let member = (active + offset) % len;
                (self.cooling_until_ms(member), offset, member)
            })
            .collect::<Vec<_>>();
        order.sort_unstable_by_key(|&(cooling, offset, _)| {
            (cooling.is_some() != cooling_first, cooling, offset)
        });
        order.into_iter().map(|(_, _, member)| member).collect()
    }

    #[must_use]
    pub fn member_of(&self, issued: &C::Issued) -> Option<usize> {
        let fingerprint = fingerprint(C::fingerprint(issued).ok()?);
        self.slots.iter().position(|slot| {
            slot.issued.load(Ordering::Acquire) == fingerprint
                || slot.previous.load(Ordering::Acquire) == fingerprint
        })
    }

    pub async fn issue(&self) -> Result<C::Issued, Exhausted<C::Error>> {
        let mut failures = Vec::new();
        for member in self.order() {
            let before_cool = self.slots[member].cooling_until_ms.load(Ordering::Acquire);
            let issued = self.members[member].issue().await.and_then(|issued| {
                let fingerprint = fingerprint(C::fingerprint(&issued)?);
                if !sim::mutated(sim::Mutation::ForgetsIssuer) {
                    let prev = self.slots[member]
                        .issued
                        .swap(fingerprint, Ordering::AcqRel);
                    if prev != 0 && prev != fingerprint {
                        self.slots[member].previous.store(prev, Ordering::Release);
                    }
                }
                Ok(issued)
            });
            match issued {
                Ok(issued) => {
                    if self.slots[member].cooling_until_ms.load(Ordering::Acquire) == before_cool {
                        self.active.store(member, Ordering::Release);
                    }
                    return Ok(issued);
                }
                Err(error) => {
                    nanocode_trace::warn!(target: "nanocode_credential_pool", member, error = %error, "a pooled credential failed to issue");
                    if !sim::mutated(sim::Mutation::FailedIssueNotCooled) {
                        self.cool(member, self.cooldown);
                    }
                    failures.push((member, error));
                }
            }
        }
        Err(Exhausted(failures))
    }

    pub async fn recover_unauthorized(&self, rejected: &C::Issued) -> Result<bool, C::Error> {
        let Some(member) = self.issuer(rejected) else {
            return Ok(true);
        };
        match self.members[member].recover_unauthorized(rejected).await {
            Ok(true) => Ok(true),
            Ok(false) => Ok(self.cool(member, self.cooldown)),
            Err(error) if self.cool(member, self.cooldown) => {
                nanocode_trace::warn!(target: "nanocode_credential_pool", member, error = %error, "a pooled credential failed to recover");
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    pub fn throttled(&self, rejected: &C::Issued, wait: Option<Duration>) -> bool {
        self.issuer(rejected)
            .is_none_or(|member| self.cool(member, wait.unwrap_or(self.cooldown)))
    }

    fn issuer(&self, rejected: &C::Issued) -> Option<usize> {
        match self.member_of(rejected) {
            Some(member) => Some(member),
            None if self.members.len() == 1 => Some(0),
            None => None,
        }
    }

    fn cool(&self, member: usize, wait: Duration) -> bool {
        let now_ms = nanocode_platform::unix_millis();
        let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        self.slot(member)
            .cooling_until_ms
            .fetch_max(now_ms.saturating_add(wait_ms), Ordering::AcqRel);
        let len = self.members.len();
        let Some(next) = (1..len)
            .map(|offset| (member + offset) % len)
            .find(|&other| self.slots[other].cooling_until_ms.load(Ordering::Acquire) <= now_ms)
        else {
            return false;
        };
        if !sim::mutated(sim::Mutation::CoolKeepsActive) {
            let moved =
                self.active
                    .compare_exchange(member, next, Ordering::AcqRel, Ordering::Acquire);
            if moved.is_ok() {
                nanocode_trace::info!(target: "nanocode_credential_pool", from = member, to = next, "rotating to the next pooled credential");
            }
        }
        true
    }

    fn slot(&self, member: usize) -> &Slot {
        assert!(
            member < self.slots.len(),
            "a pool member index is in the pool"
        );
        &self.slots[member]
    }
}

fn fingerprint(credential: &[u8]) -> u64 {
    nanocode_digest::xxh64(credential, 0).max(1)
}
