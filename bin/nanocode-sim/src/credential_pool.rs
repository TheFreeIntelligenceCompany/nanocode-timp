use std::{
    future::Future,
    ops::Range,
    pin::pin,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use nanocode::claude::{
    ClaudeAuthFuture, ClaudeAuthPool, ClaudeAuthProvider, ClaudeAuthUnavailable, ClaudeClient,
    ClaudeError, Message, MessagesRequest, Role,
    transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_backend_claude_client::sim::{self as client_sim, Mutation as ClientRule};
use nanocode_credential_pool::{
    Credential, CredentialFuture, Pool, UNHINTED_COOLDOWN,
    sim::{self as pool_sim, Mutation as Rule},
};
use nanocode_http::types::{
    StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER},
};
use nanocode_sync::Atom;

use crate::{
    executor::{Clock, Ended},
    rng::{FNV_OFFSET, Rng, fnv},
    steercarry::epoch,
};

const MEMBERS: (u64, u64) = (1, 5);
const OPS: (u64, u64) = (1, 96);
const REQUESTS: (u64, u64) = (1, 32);
const WAITS_SECS: [u64; 4] = [0, 1, 30, 600];
const SKIPS_MS: [u64; 5] = [0, 500, 30_000, 120_000, 900_000];
const ENDPOINT: &str = "http://model.sim/v1/messages";
const MODEL: &str = "claude-opus-5-5";
const UNAUTHORIZED_RETRIES: usize = 1;
const REFRESHES: usize = 1;
const STORM_PPM: u64 = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialPoolMutation {
    None,
    CoolKeepsActive,
    CoolingFirst,
    FailedIssueNotCooled,
    ForgetsIssuer,
    RetriesThrottled,
}

impl CredentialPoolMutation {
    const ALL: [Self; 6] = [
        Self::None,
        Self::CoolKeepsActive,
        Self::CoolingFirst,
        Self::FailedIssueNotCooled,
        Self::ForgetsIssuer,
        Self::RetriesThrottled,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CoolKeepsActive => "cool_keeps_active",
            Self::CoolingFirst => "cooling_first",
            Self::FailedIssueNotCooled => "failed_issue_not_cooled",
            Self::ForgetsIssuer => "forgets_issuer",
            Self::RetriesThrottled => "retries_throttled",
        }
    }

    pub fn names() -> String {
        Self::ALL[1..]
            .iter()
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }

    const fn rule(self) -> Rule {
        match self {
            Self::None | Self::RetriesThrottled => Rule::None,
            Self::CoolKeepsActive => Rule::CoolKeepsActive,
            Self::CoolingFirst => Rule::CoolingFirst,
            Self::FailedIssueNotCooled => Rule::FailedIssueNotCooled,
            Self::ForgetsIssuer => Rule::ForgetsIssuer,
        }
    }

    const fn client_rule(self) -> ClientRule {
        match self {
            Self::RetriesThrottled => ClientRule::RetriesThrottled,
            _ => ClientRule::None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CredentialPoolStats {
    pub seeds: u64,
    pub members: u64,
    pub issued: u64,
    pub exhausted: u64,
    pub rotated: u64,
    pub surfaced: u64,
    pub recovered: u64,
    pub stale: u64,
    pub expired: u64,
    pub requests: u64,
    pub posts: u64,
    pub served: u64,
    pub storms: u64,
}

impl CredentialPoolStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.members += other.members;
        self.issued += other.issued;
        self.exhausted += other.exhausted;
        self.rotated += other.rotated;
        self.surfaced += other.surfaced;
        self.recovered += other.recovered;
        self.stale += other.stale;
        self.expired += other.expired;
        self.requests += other.requests;
        self.posts += other.posts;
        self.served += other.served;
        self.storms += other.storms;
    }
}

struct Outcome {
    digest: u64,
    wrong: Option<String>,
    stats: CredentialPoolStats,
    shape: String,
}

struct Model {
    cooling_until_ms: Vec<u64>,
    active: usize,
}

impl Model {
    fn new(len: usize) -> Self {
        Self {
            cooling_until_ms: vec![0; len],
            active: 0,
        }
    }

    fn cooling(&self, member: usize, now_ms: u64) -> bool {
        self.cooling_until_ms[member] > now_ms
    }

    fn order(&self, now_ms: u64) -> Vec<usize> {
        let len = self.cooling_until_ms.len();
        let mut order = (0..len)
            .map(|offset| {
                let member = (self.active + offset) % len;
                let cooling = self.cooling(member, now_ms);
                (
                    cooling,
                    cooling.then_some(self.cooling_until_ms[member]),
                    offset,
                    member,
                )
            })
            .collect::<Vec<_>>();
        order.sort_unstable();
        order.into_iter().map(|(_, _, _, member)| member).collect()
    }

    fn cool(&mut self, member: usize, wait: Duration, now_ms: u64) -> bool {
        let until_ms = now_ms.saturating_add(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
        self.cooling_until_ms[member] = self.cooling_until_ms[member].max(until_ms);
        let len = self.cooling_until_ms.len();
        let next = (1..len)
            .map(|offset| (member + offset) % len)
            .find(|&other| !self.cooling(other, now_ms));
        if let Some(next) = next
            && self.active == member
        {
            self.active = next;
        }
        next.is_some()
    }
}

struct Fake {
    member: usize,
    generation: AtomicU64,
    failing: AtomicBool,
    recoverable: AtomicBool,
}

impl Fake {
    const fn new(member: usize) -> Self {
        Self {
            member,
            generation: AtomicU64::new(0),
            failing: AtomicBool::new(false),
            recoverable: AtomicBool::new(false),
        }
    }

    fn token(&self) -> Vec<u8> {
        format!(
            "m{}-{}",
            self.member,
            self.generation.load(Ordering::Acquire)
        )
        .into_bytes()
    }
}

impl Credential for Fake {
    type Issued = Vec<u8>;
    type Error = String;

    fn issue(&self) -> CredentialFuture<'_, Result<Vec<u8>, String>> {
        let issued = if self.failing.load(Ordering::Acquire) {
            Err(format!("member {} refused", self.member))
        } else {
            Ok(self.token())
        };
        Box::pin(std::future::ready(issued))
    }

    fn fingerprint(issued: &Vec<u8>) -> Result<&[u8], String> {
        Ok(issued)
    }

    fn recover_unauthorized<'a>(
        &'a self,
        _rejected: &'a Vec<u8>,
    ) -> CredentialFuture<'a, Result<bool, String>> {
        let recovered = if self.failing.load(Ordering::Acquire) {
            Err(format!("member {} cannot refresh", self.member))
        } else if self.recoverable.load(Ordering::Acquire) {
            self.generation.fetch_add(1, Ordering::AcqRel);
            Ok(true)
        } else {
            Ok(false)
        };
        Box::pin(std::future::ready(recovered))
    }
}

fn settle<F: Future>(future: F) -> Result<F::Output, String> {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => Ok(output),
        Poll::Pending => Err("a pool future over ready credentials stayed pending".to_owned()),
    }
}

fn draw_wait(rng: &mut Rng) -> Option<u64> {
    let at = rng.pick(WAITS_SECS.len() + 1);
    WAITS_SECS.get(at).copied()
}

fn check_pool(pool: &Pool<Fake>, model: &Model, issued: &[Option<Vec<u8>>]) -> Result<(), String> {
    let now_ms = nanocode_platform::unix_millis();
    let (order, expected) = (pool.order(), model.order(now_ms));
    if order != expected {
        return Err(format!("the pool tries {order:?}, the model {expected:?}"));
    }
    if pool.active() != model.active {
        return Err(format!(
            "the active member is {}, the model's {}",
            pool.active(),
            model.active
        ));
    }
    for member in 0..model.cooling_until_ms.len() {
        let expected = model
            .cooling(member, now_ms)
            .then_some(model.cooling_until_ms[member]);
        if pool.cooling_until_ms(member) != expected {
            return Err(format!(
                "member {member} cools until {:?}, the model says {expected:?}",
                pool.cooling_until_ms(member)
            ));
        }
    }
    for (member, token) in issued.iter().enumerate() {
        if let Some(token) = token
            && pool.member_of(token) != Some(member)
        {
            return Err(format!(
                "the credential member {member} issued last resolves to {:?}",
                pool.member_of(token)
            ));
        }
    }
    Ok(())
}

struct PoolRun<'a> {
    pool: &'a Pool<Fake>,
    model: Model,
    issued: Vec<Option<Vec<u8>>>,
    clock: &'a Arc<Clock>,
}

impl PoolRun<'_> {
    fn issue(&mut self, stats: &mut CredentialPoolStats) -> Result<u64, String> {
        let now_ms = nanocode_platform::unix_millis();
        let mut expected = None;
        for member in self.model.order(now_ms) {
            let fake = &self.pool.members()[member];
            if fake.failing.load(Ordering::Acquire) {
                self.model.cool(member, UNHINTED_COOLDOWN, now_ms);
                continue;
            }
            self.model.active = member;
            expected = Some((member, fake.token()));
            break;
        }
        match (settle(self.pool.issue())?, expected) {
            (Ok(token), Some((member, expected))) if token == expected => {
                stats.issued += 1;
                self.issued[member] = Some(token);
                Ok(member as u64)
            }
            (Err(failures), None) if failures.0.len() == self.issued.len() => {
                stats.exhausted += 1;
                Ok(u64::MAX)
            }
            (Ok(token), expected) => Err(format!(
                "the pool issued {:?}, the model expected {expected:?}",
                String::from_utf8_lossy(&token)
            )),
            (Err(failures), expected) => Err(format!(
                "the pool failed to issue ({failures}), the model expected {expected:?}"
            )),
        }
    }

    fn rejected(
        &self,
        rng: &mut Rng,
        stats: &mut CredentialPoolStats,
    ) -> Option<(Option<usize>, Vec<u8>)> {
        let members = (0..self.issued.len())
            .filter(|&member| self.issued[member].is_some())
            .collect::<Vec<_>>();
        let member = *members.get(rng.pick(members.len().max(1)))?;
        let token = self.issued[member].clone()?;
        if rng.chance(100_000) {
            stats.stale += 1;
            let stale = format!("stale-{member}").into_bytes();
            let owner = (self.issued.len() == 1).then_some(0);
            return Some((owner, stale));
        }
        Some((Some(member), token))
    }

    fn throttle(&mut self, rng: &mut Rng, stats: &mut CredentialPoolStats) -> Result<u64, String> {
        let Some((owner, token)) = self.rejected(rng, stats) else {
            return Ok(0);
        };
        let wait = draw_wait(rng).map(Duration::from_secs);
        let now_ms = nanocode_platform::unix_millis();
        let expected = owner.is_none_or(|member| {
            self.model
                .cool(member, wait.unwrap_or(UNHINTED_COOLDOWN), now_ms)
        });
        let rotated = self.pool.throttled(&token, wait);
        if rotated != expected {
            return Err(format!(
                "a throttle on {owner:?} returned {rotated}, the model expected {expected}"
            ));
        }
        if rotated {
            stats.rotated += 1;
        } else {
            stats.surfaced += 1;
        }
        Ok(u64::from(rotated))
    }

    fn unauthorized(
        &mut self,
        rng: &mut Rng,
        stats: &mut CredentialPoolStats,
    ) -> Result<u64, String> {
        let Some((owner, token)) = self.rejected(rng, stats) else {
            return Ok(0);
        };
        let now_ms = nanocode_platform::unix_millis();
        let expected = match owner {
            None => Ok(true),
            Some(member) => {
                let fake = &self.pool.members()[member];
                if fake.failing.load(Ordering::Acquire) {
                    if self.model.cool(member, UNHINTED_COOLDOWN, now_ms) {
                        Ok(true)
                    } else {
                        Err(())
                    }
                } else if fake.recoverable.load(Ordering::Acquire) {
                    stats.recovered += 1;
                    Ok(true)
                } else {
                    Ok(self.model.cool(member, UNHINTED_COOLDOWN, now_ms))
                }
            }
        };
        let recovered = settle(self.pool.recover_unauthorized(&token))?;
        match (&recovered, expected) {
            (Ok(recovered), Ok(expected)) if *recovered == expected => Ok(u64::from(expected)),
            (Err(_), Err(())) => Ok(2),
            _ => Err(format!(
                "a rejected login on {owner:?} recovered as {recovered:?}, the model expected {expected:?}"
            )),
        }
    }

    fn op(&mut self, rng: &mut Rng, stats: &mut CredentialPoolStats) -> Result<u64, String> {
        match rng.below(6) {
            0 | 1 => self.issue(stats),
            2 => self.throttle(rng, stats),
            3 => self.unauthorized(rng, stats),
            4 => {
                let fake = &self.pool.members()[rng.pick(self.issued.len())];
                let failing = rng.chance(250_000);
                fake.failing.store(failing, Ordering::Release);
                fake.recoverable
                    .store(rng.chance(500_000), Ordering::Release);
                Ok(u64::from(failing))
            }
            _ => {
                let skip_ms = SKIPS_MS[rng.pick(SKIPS_MS.len())];
                stats.expired += 1;
                self.clock.skip(Duration::from_millis(skip_ms));
                Ok(skip_ms)
            }
        }
    }
}

fn run_pool(
    seed: u64,
    clock: &Arc<Clock>,
    stats: &mut CredentialPoolStats,
    shape: &mut String,
) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, "credential_pool");
    let members = rng.range(MEMBERS.0, MEMBERS.1) as usize;
    let ops = rng.range(OPS.0, OPS.1);
    stats.members += members as u64;
    shape.push_str(&format!("members={members} ops={ops}"));
    let pool = Pool::new((0..members).map(Fake::new).collect(), UNHINTED_COOLDOWN)
        .map_err(|error| error.to_string())?;
    let mut run = PoolRun {
        pool: &pool,
        model: Model::new(members),
        issued: vec![None; members],
        clock,
    };
    let mut digest = fnv(FNV_OFFSET, shape.as_bytes());
    check_pool(&pool, &run.model, &run.issued)?;
    for op in 0..ops {
        let result = run
            .op(&mut rng, stats)
            .and_then(|result| check_pool(&pool, &run.model, &run.issued).map(|()| result))
            .map_err(|message| format!("pool op {op}: {message}"))?;
        digest = fnv(digest, &result.to_le_bytes());
    }
    Ok(digest)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Serve,
    Throttle(Option<u64>),
    Revoke,
}

#[derive(Clone, Debug)]
struct Post {
    member: usize,
    credential: String,
    verdict: Verdict,
    at_ms: u64,
}

struct Wire {
    verdicts: Atom<Vec<Verdict>>,
    posts: Atom<Vec<Post>>,
    cap: usize,
}

struct SimTransport(Arc<Wire>);

impl HttpTransport for SimTransport {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let credential = request
                .headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let member = credential
                .strip_prefix("Bearer c")
                .and_then(|rest| rest.split_once('-'))
                .and_then(|(member, _)| member.parse::<usize>().ok());
            let verdicts = self.0.verdicts.get();
            let (member, verdict) =
                match member.and_then(|member| Some((member, *verdicts.get(member)?))) {
                    Some(found) => found,
                    None => (usize::MAX, Verdict::Revoke),
                };
            let posted = self.0.posts.update(|posts| {
                posts.push(Post {
                    member,
                    credential: credential.clone(),
                    verdict,
                    at_ms: nanocode_platform::unix_millis(),
                });
                posts.len()
            });
            let verdict = if posted > self.0.cap {
                Verdict::Serve
            } else {
                verdict
            };
            Ok(respond(verdict))
        })
    }
}

fn respond(verdict: Verdict) -> HttpResponse {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let (status, body) = match verdict {
        Verdict::Serve => (
            StatusCode::OK,
            format!(
                "{{\"id\":\"msg_sim\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"{MODEL}\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}],\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}"
            ),
        ),
        Verdict::Throttle(wait) => {
            if let Some(wait) = wait {
                headers.insert(RETRY_AFTER, HeaderValue::from(wait));
            }
            (
                StatusCode::TOO_MANY_REQUESTS,
                "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"throttled\"}}".to_owned(),
            )
        }
        Verdict::Revoke => (
            StatusCode::UNAUTHORIZED,
            "{\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"revoked\"}}".to_owned(),
        ),
    };
    HttpResponse::new(
        status,
        headers,
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(body.into_bytes()) },
        )),
    )
}

struct Account {
    member: usize,
    generation: AtomicU64,
    refreshable: AtomicBool,
}

impl ClaudeAuthProvider for Account {
    fn headers(&self) -> ClaudeAuthFuture<'_, Result<HeaderMap, ClaudeAuthUnavailable>> {
        let mut headers = HeaderMap::new();
        let token = format!(
            "Bearer c{}-{}",
            self.member,
            self.generation.load(Ordering::Acquire)
        );
        let issued = HeaderValue::from_str(&token)
            .map(|value| {
                headers.insert(AUTHORIZATION, value);
                headers
            })
            .map_err(|_| ClaudeAuthUnavailable::new("the sim token is not a header value"));
        Box::pin(std::future::ready(issued))
    }

    fn recover_unauthorized<'a>(
        &'a self,
        _rejected: &'a HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        let refreshed = self.refreshable.load(Ordering::Acquire);
        if refreshed {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        Box::pin(std::future::ready(Ok(refreshed)))
    }
}

fn draw_verdict(rng: &mut Rng) -> Verdict {
    match rng.below(20) {
        0..=9 => Verdict::Serve,
        10..=16 => Verdict::Throttle(draw_wait(rng)),
        _ => Verdict::Revoke,
    }
}

fn expect_request(
    model: &mut Model,
    posts: &[Post],
    refreshable: &[bool],
) -> Result<Option<u16>, String> {
    let mut throttled = Vec::new();
    let mut unauthorized = 0;
    for (at, post) in posts.iter().enumerate() {
        let expected = model.order(post.at_ms).first().copied();
        if expected != Some(post.member) {
            return Err(format!(
                "post {at} used member {}, the model expected {expected:?}",
                post.member
            ));
        }
        model.active = post.member;
        let more = at + 1 < posts.len();
        let next = match post.verdict {
            Verdict::Serve => None,
            Verdict::Throttle(wait) => {
                let rotated = !throttled.contains(&post.credential)
                    && model.cool(
                        post.member,
                        wait.map_or(UNHINTED_COOLDOWN, Duration::from_secs),
                        post.at_ms,
                    );
                throttled.push(post.credential.clone());
                (!rotated).then_some(429)
            }
            Verdict::Revoke if unauthorized == UNAUTHORIZED_RETRIES => Some(401),
            Verdict::Revoke => {
                unauthorized += 1;
                if refreshable[post.member]
                    || model.cool(post.member, UNHINTED_COOLDOWN, post.at_ms)
                {
                    None
                } else {
                    Some(401)
                }
            }
        };
        let stops = match post.verdict {
            Verdict::Serve => true,
            _ => next.is_some(),
        };
        if stops && more {
            return Err(format!(
                "the client posted again after post {at} ({:?}) should have ended the request",
                post.verdict
            ));
        }
        if !stops && !more {
            return Err(format!(
                "the request ended after post {at} ({:?}), the model expected another post",
                post.verdict
            ));
        }
        if !more {
            return Ok(next);
        }
    }
    Err("the request made no post".to_owned())
}

fn request() -> MessagesRequest {
    MessagesRequest {
        model: MODEL.to_owned(),
        max_tokens: 16,
        cache_control: None,
        output_config: None,
        speed: None,
        tool_choice: None,
        thinking: None,
        context_management: None,
        compaction: None,
        diagnostics: None,
        system: None,
        messages: vec![Message::text(Role::User, "ping")],
        container: None,
        tools: Vec::new(),
        effort_updates: false,
    }
}

fn run_client(
    seed: u64,
    clock: &Arc<Clock>,
    stats: &mut CredentialPoolStats,
    shape: &mut String,
    digest: u64,
) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, "credential_pool_client");
    let members = rng.range(MEMBERS.0, MEMBERS.1) as usize;
    let requests = rng.range(REQUESTS.0, REQUESTS.1);
    stats.members += members as u64;
    shape.push_str(&format!(" client_members={members} requests={requests}"));
    let accounts = (0..members)
        .map(|member| {
            Arc::new(Account {
                member,
                generation: AtomicU64::new(0),
                refreshable: AtomicBool::new(false),
            })
        })
        .collect::<Vec<_>>();
    let pool = Arc::new(
        ClaudeAuthPool::new(
            accounts
                .iter()
                .map(|account| Arc::clone(account) as Arc<dyn ClaudeAuthProvider>)
                .collect(),
            UNHINTED_COOLDOWN,
        )
        .map_err(|error| error.to_string())?,
    );
    let wire = Arc::new(Wire {
        verdicts: Atom::new(vec![Verdict::Serve; members]),
        posts: Atom::new(Vec::new()),
        cap: members + UNAUTHORIZED_RETRIES + REFRESHES + 1,
    });
    let client = ClaudeClient::with_auth_provider(
        ClaudeClient::http_client(),
        ENDPOINT,
        Arc::clone(&pool) as Arc<dyn ClaudeAuthProvider>,
    )
    .with_transport(SimTransport(Arc::clone(&wire)));
    let mut model = Model::new(members);
    let mut digest = digest;
    for index in 0..requests {
        let verdicts = if rng.chance(STORM_PPM) {
            stats.storms += 1;
            vec![Verdict::Throttle(draw_wait(&mut rng)); members]
        } else {
            (0..members).map(|_| draw_verdict(&mut rng)).collect()
        };
        let refreshable = (0..members)
            .map(|_| rng.chance(300_000))
            .collect::<Vec<_>>();
        for (account, &refreshable) in accounts.iter().zip(&refreshable) {
            account.refreshable.store(refreshable, Ordering::Release);
        }
        wire.verdicts.set(verdicts.clone());
        wire.posts.set(Vec::new());
        let label = format!("credential_pool request {index}");
        let (ended, result) = epoch(seed ^ index, clock, &label, async {
            Ok(client.create(&request()).await)
        });
        let posts = wire.posts.get();
        stats.requests += 1;
        stats.posts += posts.len() as u64;
        let fail = |message: String| {
            format!(
                "request {index} verdicts={verdicts:?} posts={:?}: {message}",
                posts
                    .iter()
                    .map(|post| (post.member, post.verdict))
                    .collect::<Vec<_>>()
            )
        };
        if posts.len() > wire.cap {
            return Err(fail(format!(
                "the request made {} posts, past its bound of {}",
                posts.len(),
                wire.cap
            )));
        }
        let expected = expect_request(&mut model, &posts, &refreshable).map_err(&fail)?;
        let status = match (ended, result) {
            (Ended::Finished, Some(Ok(Ok(_)))) => None,
            (Ended::Finished, Some(Ok(Err(ClaudeError::Http { status, .. })))) => Some(status),
            (ended, result) => {
                return Err(fail(format!(
                    "the request ended {ended:?} with {:?}",
                    result.map(|result| result.map(|response| response.map(|_| ())))
                )));
            }
        };
        if status != expected {
            return Err(fail(format!(
                "the request ended with {status:?}, the model expected {expected:?}"
            )));
        }
        if status.is_none() {
            stats.served += 1;
        }
        for post in posts.iter() {
            digest = fnv(digest, &post.member.to_le_bytes());
        }
        digest = fnv(digest, &status.unwrap_or(200).to_le_bytes());
        clock.skip(Duration::from_millis(SKIPS_MS[rng.pick(SKIPS_MS.len())]));
    }
    Ok(digest)
}

fn run_invariants(mutation: CredentialPoolMutation, digest: u64) -> Result<u64, String> {
    if mutation == CredentialPoolMutation::None {
        let members = vec![Fake::new(0), Fake::new(1)];
        members[0].recoverable.store(true, Ordering::Release);
        let pool = Pool::new(members, UNHINTED_COOLDOWN)
            .map_err(|error| format!("stale-fingerprint pool init failed: {error}"))?;
        let first = nanocode_sync::block_on(pool.issue())
            .map_err(|error| format!("stale-fingerprint first issue failed: {error}"))?;
        let recovered = nanocode_sync::block_on(pool.recover_unauthorized(&first))
            .map_err(|error| format!("stale-fingerprint recover failed: {error}"))?;
        if !recovered {
            return Err("expected member 0 to refresh on 401".to_owned());
        }
        let refreshed = nanocode_sync::block_on(pool.issue())
            .map_err(|error| format!("stale-fingerprint second issue failed: {error}"))?;
        if refreshed == first {
            return Err("expected refreshed credential to differ from first".to_owned());
        }
        if pool.member_of(&first) != Some(0) {
            return Err(format!(
                "expected stale pre-refresh credential to stay attributed to member 0, got {:?}",
                pool.member_of(&first)
            ));
        }
        if !pool.throttled(&first, Some(Duration::from_secs(30))) {
            return Err("expected stale pre-refresh 429 to cool member 0 and rotate".to_owned());
        }
        if pool.active() != 1 {
            return Err(format!(
                "expected active member to rotate to 1 after stale-fingerprint 429, got {}",
                pool.active()
            ));
        }
        let secret = "sk-ant-super-secret-token-value-123456";
        let pi_anthropic = nanocode_backend_pi::AnthropicEndpoint {
            base_url: "https://api.anthropic.com".to_owned(),
            api_key: Some(secret.to_owned()),
            subscription: false,
        };
        if format!("{pi_anthropic:?}").contains(secret) {
            return Err("Pi AnthropicEndpoint Debug leaked api_key".to_owned());
        }
        let pi_openai = nanocode_backend_pi::OpenAiEndpoint {
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: Some(secret.to_owned()),
            subscription: false,
            model_prefix: None,
        };
        if format!("{pi_openai:?}").contains(secret) {
            return Err("Pi OpenAiEndpoint Debug leaked api_key".to_owned());
        }
        let ag_auth = nanocode::antigravity::Auth::ApiKey(secret.to_owned());
        if format!("{ag_auth:?}").contains(secret) {
            return Err("Antigravity Auth::ApiKey Debug leaked secret".to_owned());
        }
    }
    Ok(digest)
}

fn run_seed(seed: u64, mutation: CredentialPoolMutation) -> Outcome {
    pool_sim::mutate(mutation.rule());
    client_sim::mutate(mutation.client_rule());
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let mut stats = CredentialPoolStats {
        seeds: 1,
        ..CredentialPoolStats::default()
    };
    let mut shape = String::new();
    let verdict = run_pool(seed, &clock, &mut stats, &mut shape)
        .and_then(|digest| run_client(seed, &clock, &mut stats, &mut shape, digest))
        .and_then(|digest| run_invariants(mutation, digest));
    pool_sim::mutate(Rule::None);
    client_sim::mutate(ClientRule::None);
    let (digest, wrong) = match verdict {
        Ok(digest) => (digest, None),
        Err(message) => (0, Some(message)),
    };
    Outcome {
        digest,
        wrong,
        stats,
        shape,
    }
}

pub fn judge(
    seed: u64,
    mutation: CredentialPoolMutation,
    twice: bool,
    verbose: bool,
    totals: &mut CredentialPoolStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} {} stats={:?}",
            first.digest, first.shape, first.stats
        );
    }
    if first.wrong.is_some() || !twice {
        return first
            .wrong
            .map(|message| format!("{} :: {message}", first.shape));
    }
    let second = crate::host::second_pass(|| run_seed(seed, mutation));
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "{} :: nondeterminism: digest {:016x} then {:016x}",
            first.shape, first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: CredentialPoolMutation) -> String {
    let mut command = format!("nanocode-sim --scenario credential_pool --seed {seed}");
    if mutation != CredentialPoolMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: CredentialPoolMutation,
    totals: &CredentialPoolStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=credential_pool mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        CredentialPoolMutation::None if failed == 0 => ExitCode::SUCCESS,
        CredentialPoolMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}
