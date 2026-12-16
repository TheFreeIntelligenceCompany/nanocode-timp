use std::sync::atomic::{AtomicU8, Ordering};

pub use nanocode_tempo::Address;

use super::error::Fault;
use super::payer::Payer;
use super::protocol::Challenge;
use super::session::wire::ChannelDescriptor;
use super::session::{
    SpendLedger, cap_deposit_amount, compute_required_top_up, resolve_deposit_amount,
    select_session_challenge,
};
use super::store::{ChannelStore, StoreFault, StoredChannelEntry, channel_key};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    SpentSaveRegresses,
    ReserveSkipsCompare,
    SkipOfferFallback,
    DepositIgnoresCap,
    SpendBooksQuoted,
    RefreshPicksFirstOffer,
    InvalidReceiptCommits,
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

pub async fn open_channel(
    store: &ChannelStore,
    channel_id: [u8; 32],
    cumulative_amount: u128,
) -> Result<String, StoreFault> {
    let entry = entry(channel_id, cumulative_amount);
    store.set(&entry).await?;
    Ok(entry.key())
}

const fn entry(channel_id: [u8; 32], cumulative_amount: u128) -> StoredChannelEntry {
    StoredChannelEntry {
        channel_id,
        cumulative_amount,
        deposit: cumulative_amount,
        descriptor: ChannelDescriptor {
            payer: String::new(),
            payee: String::new(),
            operator: String::new(),
            token: String::new(),
            salt: String::new(),
            authorized_signer: String::new(),
            expiring_nonce_hash: String::new(),
        },
        settlement_route: None,
        escrow: Address::ZERO,
        chain_id: 0,
        opened: true,
        pending_open: None,
        origin: None,
    }
}

pub async fn save_server_spent(
    store: &ChannelStore,
    key: &str,
    channel_id: &[u8; 32],
    spent: u128,
) -> Result<bool, StoreFault> {
    store.set_server_spent(key, channel_id, spent).await
}

pub async fn server_spent(
    store: &ChannelStore,
    key: &str,
    channel_id: &[u8; 32],
) -> Result<Option<u128>, StoreFault> {
    store.server_spent(key, channel_id).await
}

pub async fn cumulative(store: &ChannelStore, key: &str) -> Result<Option<u128>, StoreFault> {
    Ok(store.get(key).await?.map(|entry| entry.cumulative_amount))
}

pub async fn reserve(
    store: &ChannelStore,
    channel_id: [u8; 32],
    base: u128,
    cumulative_amount: u128,
) -> Result<bool, StoreFault> {
    store
        .reserve(&entry(channel_id, cumulative_amount), base)
        .await
}

pub fn resolve_deposit(
    suggested: Option<&str>,
    default_deposit: Option<u128>,
    max_deposit: Option<u128>,
    key_limit: Option<u128>,
) -> Result<u128, Fault> {
    resolve_deposit_amount(suggested, default_deposit, max_deposit, key_limit)
}

pub fn cap_deposit(amount: u128, max_deposit: Option<u128>, key_limit: Option<u128>) -> u128 {
    cap_deposit_amount(amount, max_deposit, key_limit)
}

pub fn required_top_up(
    required: u128,
    deposit: u128,
    suggested: Option<&str>,
    top_up_amount: Option<u128>,
    max_deposit: Option<u128>,
    key_limit: Option<u128>,
) -> Result<Option<(u128, u128)>, Fault> {
    compute_required_top_up(
        required,
        deposit,
        suggested,
        top_up_amount,
        max_deposit,
        key_limit,
    )
}

pub fn select_for_currency(challenges: &[Challenge], preferred: Option<Address>) -> Option<String> {
    let refs: Vec<&Challenge> = challenges.iter().collect();
    Payer::select_for_currency(&refs, preferred).map(|challenge| challenge.id.clone())
}

pub fn match_session_refresh(
    challenges: &[Challenge],
    payee: Address,
    token: Address,
    escrow: Address,
    chain_id: u64,
) -> Option<String> {
    let expected_key = channel_key(
        &format!("{payee:#x}"),
        &format!("{token:#x}"),
        escrow,
        chain_id,
    );
    select_session_challenge(challenges, &expected_key, chain_id).map(|challenge| challenge.id)
}

pub fn record_session_spend(entries: &[(&str, u128, Option<u128>, bool)]) -> (u128, Option<u128>) {
    let mut ledger = SpendLedger::default();
    for &(channel_id, spent, quoted, fresh) in entries {
        let _ = ledger.record(channel_id, spent, quoted, fresh);
    }
    (ledger.total(), ledger.last())
}
