use std::{
    cell::{Cell, RefCell},
    ops::Range,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use nanocode_bytes::Bytes;
use nanocode_http::{
    Method, Request, Response, StatusCode, Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue, WWW_AUTHENTICATE},
};
use nanocode_mpp::{
    error::Fault,
    events::Events,
    flow::{Exchange, FlowError, Policy, send_with_exchange},
    protocol::{Challenge, Credential, INTENT_CHARGE, INTENT_SESSION, METHOD_NAME, Receipt},
    provider::{ManagementTransport, PaymentContext, PaymentEventFuture, PaymentProvider},
    sim::{
        Address, Mutation as StoreMutation, cap_deposit, cumulative, match_session_refresh, mutate,
        open_channel, record_session_spend, required_top_up, reserve, resolve_deposit,
        save_server_spent, select_for_currency, server_spent,
    },
    store::ChannelStore,
    tx::{CHAIN_ID, OUSD, USDC, machine_token},
};
use nanocode_sync::Atom;
use nanocode_sys::base64::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Ended, Executor, Task},
    rng::{FNV_OFFSET, Rng, fnv},
};

const RETRIES_MAX: u64 = 4;
const CHALLENGES_MAX: u64 = 3;
const AMOUNT_MAX: u64 = 1000;
const BODY_BYTES_MAX: u64 = 64;
const FREE_PPM: u64 = 100_000;
const POST_PPM: u64 = 300_000;
const FOREIGN_METHOD_PPM: u64 = 200_000;
const EXPIRED_PPM: u64 = 100_000;
const PROOF_PPM: u64 = 50_000;
const RECEIPT_PPM: u64 = 500_000;
const PAY_FAILS_PPM: u64 = 50_000;
const REUSE_ID_PPM: u64 = 100_000;
const BYTE_VALUES: u64 = 256;
const REALM: &str = "pay.sim";
const FOREIGN_REALM: &str = "other.sim";
const URL: &str = "https://pay.sim/resource";
const METHOD: &str = "tempo";
const FOREIGN_METHOD: &str = "card";
const INTENT: &str = "charge";
const EXPIRED: &str = "2001-01-01T00:00:00Z";
const RECEIPT_TIME: &str = "2026-11-14T00:00:00Z";
const RECEIPT_HEADER: &str = "payment-receipt";
const SCHEME: &str = "Payment ";
const TOOK_STATUSES: [u16; 2] = [200, 201];
const REFUSED_STATUSES: [u16; 3] = [400, 403, 409];
const SERVER_STATUSES: [u16; 3] = [500, 502, 503];
const PAYMENT_REQUIRED: u16 = 402;
const SPENT_SAVERS_MAX: u64 = 6;
const SPENT_STEP_MAX: u64 = 100;
const SPENT_DELAY_US_MAX: u64 = 1000;
const PAYERS_MAX: u64 = 5;
const PAYER_ROUNDS_MAX: u64 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MppMutation {
    None,
    DropAbandon,
    ReceiptOnRefusal,
    ExchangeReplays,
    PayRecordsTwice,
    PaysUnoffered,
    RetryBudgetOffByOne,
    RetryDropsBody,
    SettlesStale,
    StatusRewritten,
    SupportsAny,
    SpentSaveRegresses,
    ReserveSkipsCompare,
    SkipOfferFallback,
    DepositIgnoresCap,
    SpendBooksQuoted,
    RefreshPicksFirstOffer,
    InvalidReceiptCommits,
}

impl MppMutation {
    const ALL: [Self; 18] = [
        Self::None,
        Self::DropAbandon,
        Self::ReceiptOnRefusal,
        Self::ExchangeReplays,
        Self::PayRecordsTwice,
        Self::PaysUnoffered,
        Self::RetryBudgetOffByOne,
        Self::RetryDropsBody,
        Self::SettlesStale,
        Self::StatusRewritten,
        Self::SupportsAny,
        Self::SpentSaveRegresses,
        Self::ReserveSkipsCompare,
        Self::SkipOfferFallback,
        Self::DepositIgnoresCap,
        Self::SpendBooksQuoted,
        Self::RefreshPicksFirstOffer,
        Self::InvalidReceiptCommits,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::DropAbandon => "drop_abandon",
            Self::ReceiptOnRefusal => "receipt_on_refusal",
            Self::ExchangeReplays => "exchange_replays",
            Self::PayRecordsTwice => "pay_records_twice",
            Self::PaysUnoffered => "pays_unoffered",
            Self::RetryBudgetOffByOne => "retry_budget_off_by_one",
            Self::RetryDropsBody => "retry_drops_body",
            Self::SettlesStale => "settles_stale",
            Self::StatusRewritten => "status_rewritten",
            Self::SupportsAny => "supports_any",
            Self::SpentSaveRegresses => "spent_save_regresses",
            Self::ReserveSkipsCompare => "reserve_skips_compare",
            Self::SkipOfferFallback => "skip_offer_fallback",
            Self::DepositIgnoresCap => "deposit_ignores_cap",
            Self::SpendBooksQuoted => "spend_books_quoted",
            Self::RefreshPicksFirstOffer => "refresh_picks_first_offer",
            Self::InvalidReceiptCommits => "invalid_receipt_commits",
        }
    }

    pub fn names() -> String {
        Self::ALL.map(Self::name).join("|")
    }
}

#[derive(Clone, Debug)]
struct Offer {
    id: String,
    method: &'static str,
    realm: &'static str,
    amount: u64,
    expired: bool,
}

impl Offer {
    fn payable(&self) -> bool {
        self.method == METHOD && !self.expired && !self.proof()
    }

    fn proof(&self) -> bool {
        self.amount == 0 && self.realm != REALM
    }

    fn request(&self) -> String {
        let request =
            json!({"amount": self.amount.to_string(), "currency": "usd", "nonce": self.id});
        URL_SAFE_NO_PAD.encode(request.to_string())
    }

    fn header(&self) -> String {
        let mut value = format!(
            "Payment id=\"{}\", realm=\"{}\", method=\"{}\", intent=\"{INTENT}\", request=\"{}\"",
            self.id,
            self.realm,
            self.method,
            self.request()
        );
        if self.expired {
            value.push_str(&format!(", expires=\"{EXPIRED}\""));
        }
        value
    }
}

#[derive(Clone, Debug)]
enum Fate {
    Took { status: u16, receipt: bool },
    Again { receipt: bool, offers: Vec<Offer> },
    Refused { status: u16, receipt: bool },
    Server { status: u16, receipt: bool },
    Network,
}

impl Fate {
    const fn settlement(&self, receipt_on_refusal: bool) -> Settled {
        match self {
            Self::Took { .. }
            | Self::Again { receipt: true, .. }
            | Self::Server { receipt: true, .. } => Settled::Commit,
            Self::Refused { receipt, .. } => {
                if *receipt && !receipt_on_refusal {
                    Settled::Commit
                } else {
                    Settled::Rollback
                }
            }
            Self::Again { receipt: false, .. } => Settled::Rollback,
            Self::Server { receipt: false, .. } | Self::Network => Settled::Abandon,
        }
    }
}

struct Script {
    post: bool,
    body: Vec<u8>,
    retries: usize,
    first: Option<Vec<Offer>>,
    fates: Vec<Fate>,
    pay_fails: Option<usize>,
}

fn offers(rng: &mut Rng, next: &mut u64, last: &[Offer]) -> Vec<Offer> {
    (0..rng.range(1, CHALLENGES_MAX))
        .map(|_| {
            if let Some(reused) = (!last.is_empty() && rng.chance(REUSE_ID_PPM))
                .then(|| last[rng.pick(last.len())].clone())
            {
                return reused;
            }
            *next += 1;
            let proof = rng.chance(PROOF_PPM);
            Offer {
                id: format!("c{next}"),
                method: if rng.chance(FOREIGN_METHOD_PPM) {
                    FOREIGN_METHOD
                } else {
                    METHOD
                },
                realm: if proof { FOREIGN_REALM } else { REALM },
                amount: if proof { 0 } else { rng.range(1, AMOUNT_MAX) },
                expired: rng.chance(EXPIRED_PPM),
            }
        })
        .collect()
}

impl Script {
    fn of(seed: u64) -> Self {
        let mut rng = Rng::derive(seed, "mpp-script");
        let mut next = 0;
        let post = rng.chance(POST_PPM);
        let body = if post {
            let length = rng.range(0, BODY_BYTES_MAX);
            (0..length)
                .map(|_| u8::try_from(rng.below(BYTE_VALUES)).expect("a byte value fits in u8"))
                .collect()
        } else {
            Vec::new()
        };
        let retries = usize::try_from(rng.range(1, RETRIES_MAX)).expect("a small count fits");
        let first = (!rng.chance(FREE_PPM)).then(|| offers(&mut rng, &mut next, &[]));
        let mut last = first.clone().unwrap_or_default();
        let fates = (0..retries)
            .map(|_| {
                let receipt = rng.chance(RECEIPT_PPM);
                match rng.below(5) {
                    0 => Fate::Took {
                        status: TOOK_STATUSES[rng.pick(TOOK_STATUSES.len())],
                        receipt,
                    },
                    1 => {
                        let fresh = offers(&mut rng, &mut next, &last);
                        last.clone_from(&fresh);
                        Fate::Again {
                            receipt,
                            offers: fresh,
                        }
                    }
                    2 => Fate::Refused {
                        status: REFUSED_STATUSES[rng.pick(REFUSED_STATUSES.len())],
                        receipt,
                    },
                    3 => Fate::Server {
                        status: SERVER_STATUSES[rng.pick(SERVER_STATUSES.len())],
                        receipt,
                    },
                    _ => Fate::Network,
                }
            })
            .collect();
        let pay_fails = rng.chance(PAY_FAILS_PPM).then(|| rng.pick(retries));
        Self {
            post,
            body,
            retries,
            first,
            fates,
            pay_fails,
        }
    }

    fn describe(&self) -> String {
        let show = |offers: &[Offer]| {
            offers
                .iter()
                .map(|offer| {
                    format!(
                        "{}:{}:{}{}{}",
                        offer.id,
                        offer.method,
                        offer.amount,
                        if offer.expired { ":expired" } else { "" },
                        if offer.proof() { ":proof" } else { "" }
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        let fates = self
            .fates
            .iter()
            .map(|fate| match fate {
                Fate::Again { receipt, offers } => {
                    format!("Again{{receipt:{receipt},[{}]}}", show(offers))
                }
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "scenario=mpp {} retries={} first={} pay_fails={:?} fates=[{fates}]",
            if self.post { "POST" } else { "GET" },
            self.retries,
            self.first
                .as_deref()
                .map_or_else(|| "free".to_owned(), show),
            self.pay_fails
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    Commit,
    Rollback,
    Invalidate,
    Abandon,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Paid(String),
    Settled(String, Settled),
}

#[derive(Clone)]
struct SimProvider {
    ledger: Arc<Atom<Vec<Entry>>>,
    pays: Arc<Atom<usize>>,
    pay_fails: Option<usize>,
    drop_abandon: bool,
    mutation: MppMutation,
}

fn credential_id(credential: &Credential) -> String {
    serde_json::to_value(credential)
        .ok()
        .and_then(|value| value["challenge"]["id"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn nonce(challenge: &Challenge) -> String {
    challenge
        .request
        .decode::<Value>()
        .ok()
        .and_then(|value| value["nonce"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

impl SimProvider {
    fn settle(&self, credential: &Credential, settled: Settled) {
        let id = credential_id(credential);
        self.ledger
            .update(|ledger| ledger.push(Entry::Settled(id.clone(), settled)));
    }
}

impl PaymentProvider for SimProvider {
    fn supports(&self, method: &str, intent: &str) -> bool {
        self.mutation == MppMutation::SupportsAny || (method == METHOD && intent == INTENT)
    }

    fn select_challenge<'a>(&self, challenges: &[&'a Challenge]) -> Option<&'a Challenge> {
        challenges.first().copied()
    }

    async fn pay_with_context(
        &self,
        challenge: &Challenge,
        _context: PaymentContext,
    ) -> Result<Credential, Fault> {
        let attempt = self.pays.update(|pays| {
            *pays += 1;
            *pays - 1
        });
        if self.pay_fails == Some(attempt) {
            return Err(Fault::InsufficientBalance(None));
        }
        let id = if self.mutation == MppMutation::PaysUnoffered {
            format!("{}-unoffered", nonce(challenge))
        } else {
            nonce(challenge)
        };
        let offer_json = json!({
            "challenge": {
                "id": id,
                "realm": REALM,
                "method": METHOD,
                "intent": challenge.intent,
                "request": URL_SAFE_NO_PAD.encode(challenge.request.decode::<Value>().unwrap_or_default().to_string()),
            },
            "payload": {"type": "transaction", "signature": format!("0xsim{id}")},
        });
        let credential: Credential = serde_json::from_value(offer_json)
            .map_err(|error| Fault::Config(format!("sim credential: {error}")))?;
        let records = if self.mutation == MppMutation::PayRecordsTwice {
            2
        } else {
            1
        };
        for _ in 0..records {
            self.ledger
                .update(|ledger| ledger.push(Entry::Paid(id.clone())));
        }
        Ok(credential)
    }

    async fn pay_with_management(
        &self,
        _challenge: &Challenge,
        _context: PaymentContext,
        _management: &dyn ManagementTransport,
    ) -> Result<Credential, Fault> {
        Err(Fault::Unsupported(
            "the simulator pays only by credential".to_owned(),
        ))
    }

    async fn commit_payment(
        &self,
        _challenge: &Challenge,
        credential: &Credential,
    ) -> Result<(), Fault> {
        self.settle(credential, Settled::Commit);
        if self.mutation == MppMutation::SettlesStale {
            let stale = format!("{}-stale", credential_id(credential));
            self.ledger
                .update(|ledger| ledger.push(Entry::Settled(stale.clone(), Settled::Commit)));
        }
        Ok(())
    }

    async fn rollback_payment(
        &self,
        _challenge: &Challenge,
        credential: &Credential,
    ) -> Result<(), Fault> {
        self.settle(credential, Settled::Rollback);
        Ok(())
    }

    async fn invalidate_payment(
        &self,
        _challenge: &Challenge,
        credential: &Credential,
    ) -> Result<(), Fault> {
        self.settle(credential, Settled::Invalidate);
        Ok(())
    }

    fn abandon_payment(&self, _challenge: &Challenge, credential: &Credential) {
        if !self.drop_abandon {
            self.settle(credential, Settled::Abandon);
        }
    }

    async fn prepaid_credential(
        &self,
        _context: PaymentContext,
    ) -> Option<(Challenge, Credential)> {
        None
    }

    fn record_receipt(
        &self,
        _context: &PaymentContext,
        challenge: &Challenge,
        _receipt: &Receipt,
    ) -> Option<u128> {
        challenge.amount()
    }

    fn funding_currency(&self, _challenge: &Challenge) -> Option<String> {
        None
    }

    fn stream_event(
        &self,
        _client: &nanocode_http::Client,
        _url: &str,
        _name: &str,
        _data: &str,
    ) -> Option<PaymentEventFuture> {
        None
    }

    fn accept_payment_header(&self) -> Option<String> {
        None
    }
}

#[derive(Clone, Debug)]
struct Sent {
    credential: Option<String>,
    body: Vec<u8>,
    answered: Option<u16>,
}

struct SimExchange<'a> {
    script: &'a Script,
    sent: Vec<Sent>,
    paid: usize,
    receipt_on_refusal: bool,
    mutation: MppMutation,
}

fn receipt(id: &str) -> String {
    let receipt = json!({"status": "success", "method": METHOD, "timestamp": RECEIPT_TIME, "reference": format!("0xref{id}")});
    URL_SAFE_NO_PAD.encode(receipt.to_string())
}

fn response(url: &Url, status: u16, offers: &[Offer], receipt_for: Option<&str>) -> Response {
    let mut headers = HeaderMap::new();
    for offer in offers {
        if let Ok(value) = HeaderValue::from_str(&offer.header()) {
            headers.append(WWW_AUTHENTICATE, value);
        }
    }
    if let Some(id) = receipt_for
        && let Ok(value) = HeaderValue::from_str(&receipt(id))
    {
        headers.insert(RECEIPT_HEADER, value);
    }
    let status = StatusCode::from_u16(status).expect("the scripted statuses are valid");
    let body = nanocode_sync::stream::iter(Vec::<nanocode_http::Result<Bytes>>::new());
    Response::from_stream(status, headers, url.clone(), body)
}

impl Exchange for SimExchange<'_> {
    type Error = String;

    fn http_client(&self) -> Option<nanocode_http::Client> {
        None
    }

    async fn send(&mut self, request: Request) -> Result<Response, String> {
        let credential = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix(SCHEME))
            .and_then(|encoded| URL_SAFE_NO_PAD.decode(encoded).ok())
            .and_then(|json| serde_json::from_slice::<Value>(&json).ok())
            .map(|value| {
                value["challenge"]["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            });
        let body = request
            .body()
            .and_then(nanocode_http::Body::as_bytes)
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        let url = request.url().clone();
        let (answered, reply) = match &credential {
            None => match &self.script.first {
                None => (Some(200), Ok(response(&url, 200, &[], None))),
                Some(offers) => (
                    Some(PAYMENT_REQUIRED),
                    Ok(response(&url, PAYMENT_REQUIRED, offers, None)),
                ),
            },
            Some(id) => {
                let fate = self
                    .script
                    .fates
                    .get(self.paid)
                    .cloned()
                    .unwrap_or(Fate::Network);
                self.paid += 1;
                let with = |receipt: bool| receipt.then_some(id.as_str());
                match fate {
                    Fate::Took { status, receipt } => {
                        let returned = if self.mutation == MppMutation::StatusRewritten {
                            200
                        } else {
                            status
                        };
                        (
                            Some(status),
                            Ok(response(&url, returned, &[], with(receipt))),
                        )
                    }
                    Fate::Again { receipt, offers } => (
                        Some(PAYMENT_REQUIRED),
                        Ok(response(&url, PAYMENT_REQUIRED, &offers, with(receipt))),
                    ),
                    Fate::Refused { status, receipt } => {
                        let receipt = receipt || self.receipt_on_refusal;
                        (Some(status), Ok(response(&url, status, &[], with(receipt))))
                    }
                    Fate::Server { status, receipt } => {
                        (Some(status), Ok(response(&url, status, &[], with(receipt))))
                    }
                    Fate::Network => (
                        None,
                        Err("sim: connection reset after the request was sent".to_owned()),
                    ),
                }
            }
        };
        let body = if credential.is_some() && self.mutation == MppMutation::RetryDropsBody {
            Vec::new()
        } else {
            body
        };
        let sent = Sent {
            credential,
            body,
            answered,
        };
        if sent.credential.is_some() && self.mutation == MppMutation::ExchangeReplays {
            self.sent.push(sent.clone());
        }
        self.sent.push(sent);
        reply
    }
}

fn judge(
    script: &Script,
    sent: &[Sent],
    ledger: &[Entry],
    result: &Result<u16, String>,
    mutation: MppMutation,
) -> Result<(), String> {
    let paid: Vec<&str> = ledger
        .iter()
        .filter_map(|entry| match entry {
            Entry::Paid(id) => Some(id.as_str()),
            Entry::Settled(..) => None,
        })
        .collect();
    if paid.len() > script.retries {
        return Err(format!(
            "the client paid {} times where it may retry {} times",
            paid.len(),
            script.retries
        ));
    }
    let all_offers: Vec<&Offer> = script
        .first
        .iter()
        .flatten()
        .chain(script.fates.iter().flat_map(|fate| match fate {
            Fate::Again { offers, .. } => offers.as_slice(),
            _ => &[],
        }))
        .collect();
    for (index, id) in paid.iter().enumerate() {
        if paid[..index].contains(id) {
            return Err(format!("the client paid challenge {id} twice"));
        }
        let Some(offer) = all_offers.iter().find(|offer| offer.id == *id) else {
            return Err(format!("the client paid {id}, which no server offered"));
        };
        if !offer.payable() {
            return Err(format!(
                "the client paid challenge {id}, which it must not pay (method {}, expired {}, proof {})",
                offer.method,
                offer.expired,
                offer.proof()
            ));
        }
        let settlements: Vec<Settled> = ledger
            .iter()
            .filter_map(|entry| match entry {
                Entry::Settled(settled_id, settled) if settled_id == id => Some(*settled),
                _ => None,
            })
            .collect();
        if settlements.len() != 1 {
            return Err(format!(
                "payment for {id} was settled {} times ({settlements:?}) where it must be settled once",
                settlements.len()
            ));
        }
        let presented: Vec<(usize, &Sent)> = sent
            .iter()
            .filter(|sent| sent.credential.as_deref() == Some(*id))
            .enumerate()
            .collect();
        if presented.len() != 1 {
            return Err(format!(
                "the credential for {id} was presented {} times where it was paid once",
                presented.len()
            ));
        }
        let attempt = sent
            .iter()
            .filter(|sent| sent.credential.is_some())
            .position(|sent| sent.credential.as_deref() == Some(*id))
            .expect("a presented credential has a position");
        let fate = script.fates.get(attempt).cloned().unwrap_or(Fate::Network);
        let wanted = fate.settlement(mutation == MppMutation::ReceiptOnRefusal);
        if settlements[0] != wanted {
            return Err(format!(
                "payment for {id} was settled {:?} after the server answered {fate:?}, where it must be {wanted:?}",
                settlements[0]
            ));
        }
    }
    for entry in ledger {
        if let Entry::Settled(id, settled) = entry
            && !paid.contains(&id.as_str())
        {
            return Err(format!(
                "the client settled {settled:?} {id}, which it never paid"
            ));
        }
    }
    for sent in sent {
        if sent.body != script.body {
            return Err(format!(
                "a request carried a body of {} bytes where the caller sent {}",
                sent.body.len(),
                script.body.len()
            ));
        }
    }
    if let Ok(status) = result
        && sent.last().and_then(|sent| sent.answered) != Some(*status)
    {
        return Err(format!(
            "the client returned status {status} where the last answer was {:?}",
            sent.last().and_then(|sent| sent.answered)
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MppStats {
    pub seeds: u64,
    pub pays: u64,
    pub commits: u64,
    pub rollbacks: u64,
    pub abandons: u64,
    pub errors: u64,
}

impl MppStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.pays += other.pays;
        self.commits += other.commits;
        self.rollbacks += other.rollbacks;
        self.abandons += other.abandons;
        self.errors += other.errors;
    }
}

pub struct MppOutcome {
    pub digest: u64,
    pub wrong: Option<String>,
    pub stats: MppStats,
    pub shape: String,
}

fn spent_saves(seed: u64, clock: &Arc<Clock>) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "server spent");
    let savers: Vec<(u64, u64, u64)> = (0..rng.range(2, SPENT_SAVERS_MAX))
        .map(|_| {
            (
                rng.below(SPENT_DELAY_US_MAX),
                rng.range(1, SPENT_STEP_MAX),
                rng.below(SPENT_DELAY_US_MAX),
            )
        })
        .collect();
    let store = ChannelStore::default();
    let channel = [u8::try_from(seed % 256).expect("below 256"); 32];
    let cumulative = u128::from(SPENT_STEP_MAX * SPENT_SAVERS_MAX);
    let key = nanocode_sync::block_on(open_channel(&store, channel, cumulative))
        .map_err(|error| format!("opening the channel failed: {error}"))?;
    let ledger = Cell::new(0_u128);
    let seen = Cell::new(0_u128);
    let wrong = RefCell::new(None);
    let tasks: Vec<Task<'_>> = savers
        .iter()
        .map(|&(before, step, after)| {
            let (store, key, ledger, seen, wrong) = (&store, &key, &ledger, &seen, &wrong);
            Box::pin(async move {
                clock.sleep(Duration::from_micros(before)).await;
                let spent = ledger.get() + u128::from(step);
                ledger.set(spent);
                clock.sleep(Duration::from_micros(after)).await;
                let stored = match save_server_spent(store, key, &channel, spent).await {
                    Ok(_) => server_spent(store, key, &channel).await,
                    Err(error) => Err(error),
                };
                match stored {
                    Ok(stored) => {
                        let stored = stored.unwrap_or_default();
                        if stored < seen.get() {
                            wrong.replace(Some(format!(
                                "the persisted server spent went back from {} to {stored}",
                                seen.get()
                            )));
                        }
                        seen.set(seen.get().max(stored));
                    }
                    Err(error) => {
                        wrong.replace(Some(format!("a server spent save failed: {error}")));
                    }
                }
            }) as Task<'_>
        })
        .collect();
    if let Ended::Stuck =
        Executor::new(Arc::clone(clock), Rng::derive(seed, "spent scheduler")).run(tasks, None)
    {
        return Err("stuck: the server spent savers never finished".to_owned());
    }
    if let Some(wrong) = wrong.take() {
        return Err(wrong);
    }
    let stored = nanocode_sync::block_on(server_spent(&store, &key, &channel))
        .map_err(|error| format!("reading the server spent failed: {error}"))?;
    if stored != Some(ledger.get()) {
        return Err(format!(
            "the persisted server spent is {stored:?} after saves up to {}",
            ledger.get()
        ));
    }
    Ok(())
}

fn reservations(seed: u64, clock: &Arc<Clock>) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "reservations");
    let payers: Vec<Vec<(u64, u64)>> = (0..rng.range(2, PAYERS_MAX))
        .map(|_| {
            (0..rng.range(1, PAYER_ROUNDS_MAX))
                .map(|_| (rng.range(1, SPENT_STEP_MAX), rng.below(SPENT_DELAY_US_MAX)))
                .collect()
        })
        .collect();
    let store = ChannelStore::default();
    let channel = [u8::try_from(seed % 256).expect("below 256"); 32];
    let key = nanocode_sync::block_on(open_channel(&store, channel, 0))
        .map_err(|error| format!("opening the channel failed: {error}"))?;
    let landed = RefCell::new(Vec::new());
    let wrong = RefCell::new(None);
    let tasks: Vec<Task<'_>> = payers
        .iter()
        .map(|rounds| {
            let (store, key, landed, wrong) = (&store, &key, &landed, &wrong);
            Box::pin(async move {
                for &(price, delay) in rounds {
                    loop {
                        let base = match cumulative(store, key).await {
                            Ok(base) => base.unwrap_or_default(),
                            Err(error) => {
                                wrong.replace(Some(format!("reading the channel failed: {error}")));
                                return;
                            }
                        };
                        clock.sleep(Duration::from_micros(delay)).await;
                        let next = base + u128::from(price);
                        match reserve(store, channel, base, next).await {
                            Ok(true) => {
                                landed.borrow_mut().push((next, u128::from(price)));
                                break;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                wrong.replace(Some(format!("a reservation failed: {error}")));
                                return;
                            }
                        }
                    }
                }
            }) as Task<'_>
        })
        .collect();
    if let Ended::Stuck =
        Executor::new(Arc::clone(clock), Rng::derive(seed, "payer scheduler")).run(tasks, None)
    {
        return Err("stuck: the payers never finished".to_owned());
    }
    if let Some(wrong) = wrong.take() {
        return Err(wrong);
    }
    let mut landed = landed.take();
    landed.sort_unstable();
    if let Some(pair) = landed.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(format!(
            "two payments reserved the same cumulative amount {}",
            pair[0].0
        ));
    }
    let paid: u128 = landed.iter().map(|(_, price)| price).sum();
    let stored = nanocode_sync::block_on(cumulative(&store, &key))
        .map_err(|error| format!("reading the channel failed: {error}"))?
        .unwrap_or_default();
    if stored != paid {
        return Err(format!(
            "the channel's cumulative amount is {stored} after reservations paying {paid}"
        ));
    }
    Ok(())
}

fn sim_challenge(id: &str, intent: &str, request: Value) -> Result<Challenge, String> {
    serde_json::from_value(json!({
        "id": id,
        "realm": REALM,
        "method": METHOD_NAME,
        "intent": intent,
        "request": URL_SAFE_NO_PAD.encode(request.to_string()),
    }))
    .map_err(|error| format!("sim challenge {id}: {error}"))
}

struct BadReceiptExchange {
    offers: Vec<Offer>,
    status: u16,
    paid_calls: usize,
}

impl Exchange for BadReceiptExchange {
    type Error = String;

    fn http_client(&self) -> Option<nanocode_http::Client> {
        None
    }

    async fn send(&mut self, request: Request) -> Result<Response, String> {
        let url = request.url().clone();
        if request.headers().get(AUTHORIZATION).is_none() {
            return Ok(response(&url, PAYMENT_REQUIRED, &self.offers, None));
        }
        self.paid_calls += 1;
        let mut reply = response(&url, self.status, &[], None);
        reply.headers_mut().insert(
            RECEIPT_HEADER,
            HeaderValue::from_static("not-valid-base64-receipt"),
        );
        Ok(reply)
    }
}

#[derive(Clone)]
struct OutcomeUnknownProvider {
    ledger: Arc<Atom<Vec<Entry>>>,
}

impl PaymentProvider for OutcomeUnknownProvider {
    fn supports(&self, method: &str, intent: &str) -> bool {
        method == METHOD && intent == INTENT
    }

    fn select_challenge<'a>(&self, challenges: &[&'a Challenge]) -> Option<&'a Challenge> {
        challenges.first().copied()
    }

    async fn pay_with_context(
        &self,
        challenge: &Challenge,
        _context: PaymentContext,
    ) -> Result<Credential, Fault> {
        self.ledger
            .update(|ledger| ledger.push(Entry::Paid(nonce(challenge))));
        Err(Fault::OutcomeUnknown {
            transaction_hash: "0xdead".to_owned(),
        })
    }

    async fn pay_with_management(
        &self,
        _challenge: &Challenge,
        _context: PaymentContext,
        _management: &dyn ManagementTransport,
    ) -> Result<Credential, Fault> {
        Err(Fault::Unsupported("sim".to_owned()))
    }

    async fn commit_payment(&self, _: &Challenge, _: &Credential) -> Result<(), Fault> {
        Ok(())
    }

    async fn rollback_payment(&self, _: &Challenge, _: &Credential) -> Result<(), Fault> {
        Ok(())
    }

    async fn invalidate_payment(&self, _: &Challenge, _: &Credential) -> Result<(), Fault> {
        Ok(())
    }

    fn abandon_payment(&self, _: &Challenge, _: &Credential) {}

    async fn prepaid_credential(&self, _: PaymentContext) -> Option<(Challenge, Credential)> {
        None
    }

    fn record_receipt(&self, _: &PaymentContext, _: &Challenge, _: &Receipt) -> Option<u128> {
        None
    }

    fn funding_currency(&self, _: &Challenge) -> Option<String> {
        None
    }

    fn stream_event(
        &self,
        _: &nanocode_http::Client,
        _: &str,
        _: &str,
        _: &str,
    ) -> Option<PaymentEventFuture> {
        None
    }

    fn accept_payment_header(&self) -> Option<String> {
        None
    }
}

fn offer_fallback(seed: u64, clock: &Arc<Clock>) -> Result<(), String> {
    let offers = vec![
        Offer {
            id: "o1".to_owned(),
            method: METHOD,
            realm: REALM,
            amount: 100,
            expired: false,
        },
        Offer {
            id: "o2".to_owned(),
            method: METHOD,
            realm: REALM,
            amount: 100,
            expired: false,
        },
    ];
    let script = Script {
        post: false,
        body: Vec::new(),
        retries: 2,
        first: Some(offers),
        fates: vec![Fate::Took {
            status: 200,
            receipt: true,
        }],
        pay_fails: Some(0),
    };
    let ledger = Arc::new(Atom::new(Vec::new()));
    let provider = SimProvider {
        ledger: Arc::clone(&ledger),
        pays: Arc::new(Atom::new(0)),
        pay_fails: Some(0),
        drop_abandon: false,
        mutation: MppMutation::None,
    };
    let mut exchange = SimExchange {
        script: &script,
        sent: Vec::new(),
        paid: 0,
        receipt_on_refusal: false,
        mutation: MppMutation::None,
    };
    let url = Url::parse(URL).expect("the simulated URL parses");
    let events = Events::default();
    let outcome = Cell::new(None);
    let run = async {
        let response = send_with_exchange(
            &mut exchange,
            Request::new(Method::GET, url.clone()),
            &provider,
            &Policy::Always,
            &events,
            2,
        )
        .await;
        outcome.set(Some(response.map(|response| response.status().as_u16())));
    };
    if let Ended::Stuck = Executor::new(Arc::clone(clock), Rng::derive(seed, "fallback"))
        .run(vec![Box::pin(run)], None)
    {
        return Err("stuck in offer_fallback".to_owned());
    }
    let status = outcome
        .take()
        .ok_or("offer_fallback never finished")?
        .map_err(|error| format!("multi-offer fallback failed: {error:?}"))?;
    if status != 200 {
        return Err(format!(
            "multi-offer fallback returned {status}, expected 200"
        ));
    }
    let entries = ledger.get().as_ref().clone();
    if entries
        != vec![
            Entry::Paid("o2".to_owned()),
            Entry::Settled("o2".to_owned(), Settled::Commit),
        ]
    {
        return Err(format!(
            "multi-offer fallback recorded unexpected ledger {entries:?}"
        ));
    }
    let unknown_ledger = Arc::new(Atom::new(Vec::new()));
    let unknown = OutcomeUnknownProvider {
        ledger: Arc::clone(&unknown_ledger),
    };
    let mut unknown_exchange = SimExchange {
        script: &script,
        sent: Vec::new(),
        paid: 0,
        receipt_on_refusal: false,
        mutation: MppMutation::None,
    };
    let unknown_outcome = Cell::new(None);
    let unknown_run = async {
        let response = send_with_exchange(
            &mut unknown_exchange,
            Request::new(Method::GET, url),
            &unknown,
            &Policy::Always,
            &events,
            2,
        )
        .await;
        unknown_outcome.set(Some(response.is_err()));
    };
    if let Ended::Stuck = Executor::new(Arc::clone(clock), Rng::derive(seed, "unknown-fallback"))
        .run(vec![Box::pin(unknown_run)], None)
    {
        return Err("stuck in outcome_unknown fallback".to_owned());
    }
    if unknown_outcome.take() != Some(true) || unknown_ledger.get().len() != 1 {
        return Err("OutcomeUnknown must stop without trying subsequent offers".to_owned());
    }
    Ok(())
}

fn invalid_receipt_on_error(seed: u64, clock: &Arc<Clock>) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "bad-receipt");
    let status = [502_u16, 503, 400][rng.pick(3)];
    let ledger = Arc::new(Atom::new(Vec::new()));
    let provider = SimProvider {
        ledger: Arc::clone(&ledger),
        pays: Arc::new(Atom::new(0)),
        pay_fails: None,
        drop_abandon: false,
        mutation: MppMutation::None,
    };
    let mut exchange = BadReceiptExchange {
        offers: vec![Offer {
            id: "bad-r".to_owned(),
            method: METHOD,
            realm: REALM,
            amount: 500,
            expired: false,
        }],
        status,
        paid_calls: 0,
    };
    let events = Events::default();
    let seen = Arc::new(Atom::new(0_usize));
    let seen_events = Arc::clone(&seen);
    events.on_payment_response(move |_| {
        seen_events.update(|count| *count += 1);
    });
    let url = Url::parse(URL).expect("the simulated URL parses");
    let outcome = Cell::new(None);
    let run = async {
        let reply = send_with_exchange(
            &mut exchange,
            Request::new(Method::GET, url),
            &provider,
            &Policy::Always,
            &events,
            2,
        )
        .await;
        outcome.set(Some(reply.map(|response| response.status().as_u16())));
    };
    if let Ended::Stuck = Executor::new(Arc::clone(clock), Rng::derive(seed, "bad-receipt-run"))
        .run(vec![Box::pin(run)], None)
    {
        return Err("stuck in invalid_receipt_on_error".to_owned());
    }
    let returned = outcome
        .take()
        .ok_or("invalid_receipt_on_error never finished")?
        .map_err(|error| format!("invalid_receipt_on_error failed: {error:?}"))?;
    if returned != status {
        return Err(format!("expected status {status}, got {returned}"));
    }
    if *seen.get() != 0 {
        return Err("phantom spend emitted on error response with malformed receipt".to_owned());
    }
    let entries = ledger.get().as_ref().clone();
    if entries
        != vec![
            Entry::Paid("bad-r".to_owned()),
            Entry::Settled("bad-r".to_owned(), Settled::Abandon),
        ]
    {
        return Err(format!(
            "malformed receipt on {status} settled as {entries:?}, expected Abandon"
        ));
    }
    Ok(())
}

fn deposit_caps(seed: u64) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "deposit-caps");
    let max_deposit = u128::from(rng.range(100_000, 1_000_000));
    let suggested = max_deposit + u128::from(rng.range(1_000_000, 5_000_000));
    let suggested_text = suggested.to_string();
    let resolved = resolve_deposit(Some(&suggested_text), Some(50_000), Some(max_deposit), None)
        .map_err(|error| format!("resolve_deposit failed: {error}"))?;
    if resolved != max_deposit {
        return Err(format!(
            "resolve_deposit returned {resolved}, expected max_deposit cap {max_deposit}"
        ));
    }
    let key_limit = max_deposit / 2;
    let limited = resolve_deposit(
        Some(&suggested_text),
        None,
        Some(max_deposit),
        Some(key_limit),
    )
    .map_err(|error| format!("resolve_deposit key_limit failed: {error}"))?;
    if limited != key_limit {
        return Err(format!(
            "resolve_deposit returned {limited}, expected key_limit {key_limit}"
        ));
    }
    if cap_deposit(suggested, Some(max_deposit), Some(key_limit)) != key_limit {
        return Err("cap_deposit did not apply key_limit".to_owned());
    }
    let shortfall = 50_000_u128;
    let deposit = 200_000_u128;
    let required = deposit + shortfall;
    let (chunk, floor) = required_top_up(
        required,
        deposit,
        Some(&suggested_text),
        Some(max_deposit),
        Some(max_deposit),
        Some(key_limit),
    )
    .map_err(|error| format!("required_top_up failed: {error}"))?
    .ok_or("required_top_up returned None for positive shortfall")?;
    if chunk > key_limit.max(shortfall) || floor != shortfall {
        return Err(format!(
            "required_top_up returned chunk={chunk} floor={floor}, expected chunk<={} floor={shortfall}",
            key_limit.max(shortfall)
        ));
    }
    if required_top_up(
        deposit + max_deposit + 1,
        deposit,
        Some(&suggested_text),
        None,
        Some(max_deposit),
        None,
    )
    .is_ok()
    {
        return Err("required_top_up accepted shortfall exceeding max_deposit".to_owned());
    }
    Ok(())
}

fn currency_and_refresh(_seed: u64) -> Result<(), String> {
    let payee = Address([0x11; 20]);
    let escrow = Address([
        0x4d, 0x50, 0x50, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    let mach = machine_token(CHAIN_ID).ok_or("mainnet MACH missing")?;
    let ousd_charge = sim_challenge(
        "ousd-c",
        INTENT_CHARGE,
        json!({"amount": "1000", "currency": format!("{OUSD:#x}"), "recipient": format!("{payee:#x}")}),
    )?;
    let usdc_mach_charge = sim_challenge(
        "usdc-mach-c",
        INTENT_CHARGE,
        json!({
            "amount": "1000",
            "currency": format!("{USDC:#x}"),
            "recipient": format!("{payee:#x}"),
            "methodDetails": {"machineTokenEnabled": true}
        }),
    )?;
    let charge_offers = vec![ousd_charge, usdc_mach_charge];
    if select_for_currency(&charge_offers, Some(USDC)).as_deref() != Some("usdc-mach-c") {
        return Err("select_for_currency did not pick USDC.e offer".to_owned());
    }
    if select_for_currency(&charge_offers, Some(mach)).as_deref() != Some("usdc-mach-c") {
        return Err("select_for_currency did not match MACH with omitted chainId".to_owned());
    }
    let ousd_session = sim_challenge(
        "ousd-s",
        INTENT_SESSION,
        json!({
            "amount": "1000",
            "currency": format!("{OUSD:#x}"),
            "recipient": format!("{payee:#x}"),
            "methodDetails": {"chainId": CHAIN_ID, "sessionProtocol": "v2", "escrowContract": format!("{escrow:#x}")}
        }),
    )?;
    let usdc_session = sim_challenge(
        "usdc-s",
        INTENT_SESSION,
        json!({
            "amount": "1000",
            "currency": format!("{USDC:#x}"),
            "recipient": format!("{payee:#x}"),
            "methodDetails": {"chainId": CHAIN_ID, "sessionProtocol": "v2", "escrowContract": format!("{escrow:#x}")}
        }),
    )?;
    let session_offers = vec![ousd_session, usdc_session];
    if match_session_refresh(&session_offers, payee, USDC, escrow, CHAIN_ID).as_deref()
        != Some("usdc-s")
    {
        return Err("match_session_refresh picked wrong session currency offer".to_owned());
    }
    Ok(())
}

fn spend_ledger_accuracy(seed: u64) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "spend-ledger");
    let actual = u128::from(rng.range(1, 20_000));
    let quoted = actual + u128::from(rng.range(50_000, 100_000));
    let second = actual + u128::from(rng.range(1, 20_000));
    let third = second + u128::from(rng.range(1, 20_000));
    let (total, last) = record_session_spend(&[
        ("ch1", actual, Some(quoted), true),
        ("ch1", second, Some(quoted), false),
        ("ch1", actual, Some(quoted), false),
        ("ch1", third, Some(quoted), false),
    ]);
    if total != third || last != Some(third - second) {
        return Err(format!(
            "fresh/out-of-order spend recorded total={total} last={last:?}, expected total={third} last={}",
            third - second
        ));
    }
    let (zero_total, zero_last) = record_session_spend(&[("ch2", 0, Some(quoted), false)]);
    if zero_total != 0 || zero_last != Some(0) {
        return Err(format!(
            "zero-spent restored receipt booked total={zero_total} last={zero_last:?}"
        ));
    }
    Ok(())
}

fn simulate(seed: u64, mutation: MppMutation) -> MppOutcome {
    mutate(match mutation {
        MppMutation::SpentSaveRegresses => StoreMutation::SpentSaveRegresses,
        MppMutation::ReserveSkipsCompare => StoreMutation::ReserveSkipsCompare,
        MppMutation::SkipOfferFallback => StoreMutation::SkipOfferFallback,
        MppMutation::DepositIgnoresCap => StoreMutation::DepositIgnoresCap,
        MppMutation::SpendBooksQuoted => StoreMutation::SpendBooksQuoted,
        MppMutation::RefreshPicksFirstOffer => StoreMutation::RefreshPicksFirstOffer,
        MppMutation::InvalidReceiptCommits => StoreMutation::InvalidReceiptCommits,
        _ => StoreMutation::None,
    });
    let script = Script::of(seed);
    let shape = script.describe();
    let ledger = Arc::new(Atom::new(Vec::new()));
    let provider = SimProvider {
        ledger: Arc::clone(&ledger),
        pays: Arc::new(Atom::new(0)),
        pay_fails: script.pay_fails,
        drop_abandon: mutation == MppMutation::DropAbandon,
        mutation,
    };
    let mut exchange = SimExchange {
        script: &script,
        sent: Vec::new(),
        paid: 0,
        receipt_on_refusal: mutation == MppMutation::ReceiptOnRefusal,
        mutation,
    };
    let url = Url::parse(URL).expect("the simulated URL parses");
    let method = if script.post {
        Method::POST
    } else {
        Method::GET
    };
    let mut request = Request::new(method, url);
    if script.post {
        *request.body_mut() = Some(nanocode_http::Body::from(script.body.clone()));
    }
    let events = Events::default();
    let response_events = Arc::new(Atom::new(0_usize));
    let recorded_events = Arc::clone(&response_events);
    events.on_payment_response(move |_| {
        recorded_events.update(|count| *count += 1);
    });
    let outcome = Cell::new(None);
    let flow = async {
        let result = send_with_exchange(
            &mut exchange,
            request,
            &provider,
            &Policy::Always,
            &events,
            if mutation == MppMutation::RetryBudgetOffByOne {
                script.retries + 1
            } else {
                script.retries
            },
        )
        .await;
        outcome.set(Some(match result {
            Ok(response) => Ok(response.status().as_u16()),
            Err(FlowError::Send(error)) => Err(format!("send: {error}")),
            Err(FlowError::Payment(error)) => Err(format!("payment: {error}")),
        }));
    };
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let tasks: Vec<Task<'_>> = vec![Box::pin(flow)];
    let ended = Executor::new(Arc::clone(&clock), Rng::derive(seed, "scheduler")).run(tasks, None);
    let result = match (ended, outcome.take()) {
        (Ended::Stuck, _) => Err("stuck: every task waits and no timer is set".to_owned()),
        (_, Some(result)) => result,
        (_, None) => Err("the payment flow never finished".to_owned()),
    };
    let entries = ledger.get().as_ref().clone();
    let wrong = judge(&script, &exchange.sent, &entries, &result, mutation)
        .and_then(|()| {
            let successes = exchange
                .sent
                .iter()
                .filter(|sent| {
                    sent.credential.is_some()
                        && sent.answered.is_some_and(|code| (200..300).contains(&code))
                })
                .count();
            let seen = *response_events.get();
            match seen == successes {
                true => Ok(()),
                false => Err(format!(
                    "payment_response emitted {seen} times where {successes} paid requests succeeded"
                )),
            }
        })
        .and_then(|()| spent_saves(seed, &clock))
        .and_then(|()| reservations(seed, &clock))
        .and_then(|()| offer_fallback(seed, &clock))
        .and_then(|()| invalid_receipt_on_error(seed, &clock))
        .and_then(|()| deposit_caps(seed))
        .and_then(|()| currency_and_refresh(seed))
        .and_then(|()| spend_ledger_accuracy(seed))
        .err();
    let count = |wanted: Settled| {
        u64::try_from(
            entries
                .iter()
                .filter(|entry| matches!(entry, Entry::Settled(_, settled) if *settled == wanted))
                .count(),
        )
        .expect("fits")
    };
    let mut digest = fnv(FNV_OFFSET, shape.as_bytes());
    digest = fnv(digest, format!("{entries:?} {result:?}").as_bytes());
    MppOutcome {
        digest,
        wrong,
        stats: MppStats {
            seeds: 1,
            pays: u64::try_from(
                entries
                    .iter()
                    .filter(|entry| matches!(entry, Entry::Paid(_)))
                    .count(),
            )
            .expect("fits"),
            commits: count(Settled::Commit),
            rollbacks: count(Settled::Rollback),
            abandons: count(Settled::Abandon),
            errors: u64::from(result.is_err()),
        },
        shape,
    }
}

pub fn run_seed(seed: u64, mutation: MppMutation) -> MppOutcome {
    std::panic::catch_unwind(|| simulate(seed, mutation)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default();
        MppOutcome {
            digest: 0,
            wrong: Some(format!("panic: {message}")),
            stats: MppStats::default(),
            shape: String::new(),
        }
    })
}

pub fn judge_seed(
    seed: u64,
    mutation: MppMutation,
    twice: bool,
    verbose: bool,
    totals: &mut MppStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!("seed {seed} digest {:016x} {}", first.digest, first.shape);
    }
    if first.wrong.is_some() || !twice {
        return first
            .wrong
            .map(|message| format!("{} :: {message}", first.shape));
    }
    let second = crate::host::second_pass(|| run_seed(seed, mutation));
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "{} :: nondeterminism: trace digest {:016x} then {:016x}",
            first.shape, first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: MppMutation) -> String {
    let mut command = format!("nanocode-sim --scenario mpp --seed {seed}");
    if mutation != MppMutation::None {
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
    mutation: MppMutation,
    totals: &MppStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=mpp mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        MppMutation::None if failed == 0 => ExitCode::SUCCESS,
        MppMutation::None => ExitCode::FAILURE,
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
