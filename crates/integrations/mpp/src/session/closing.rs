use super::*;
use crate::provider::Boxed;

async fn probe_session_challenge(
    this: &SessionProvider,
    client: &nanocode_http::Client,
    url: &str,
    expected_key: &str,
    expected_chain_id: u64,
) -> Result<Option<Challenge>, Fault> {
    let response = with_management_timeout(this.management_timeout, "close probe failed", async {
        client
            .post(url)
            .header(protocol::ACCEPT_PAYMENT_HEADER, SESSION_ACCEPT_PAYMENT)
            .send()
            .await
            .map(nanocode_http::decode_flate_response)
            .map_err(http("close probe failed"))
    })
    .await?;
    Ok(this.refreshed_challenge_for(&response, expected_key, expected_chain_id))
}

async fn close_entry(
    this: &SessionProvider,
    client: &nanocode_http::Client,
    url: &str,
    expected_key: &str,
    entry: &ChannelEntry,
) -> Result<Option<Receipt>, Fault> {
    let cached = this.channel_challenge(expected_key).or_else(|| {
        this.shared
            .last_challenge
            .read(Clone::clone)
            .filter(|challenge| {
                this.expected_channel_key(challenge)
                    .is_ok_and(|(key, chain_id)| key == expected_key && chain_id == entry.chain_id)
            })
    });
    let Some(challenge) = (match cached {
        Some(challenge) => Some(challenge),
        None => probe_session_challenge(this, client, url, expected_key, entry.chain_id).await?,
    }) else {
        return Ok(None);
    };
    ensure_redirect_safe_credential_header(&challenge)?;
    let channel_id = entry.id();
    let credential = this
        .close_credential_for_challenge(&challenge, &channel_id)
        .await?;
    let mut response = this
        .post_credential(client, url, &challenge, &credential, "close request failed")
        .await?;
    if let Some(refreshed) = this.refreshed_challenge_for(&response, expected_key, entry.chain_id) {
        ensure_redirect_safe_credential_header(&refreshed)?;
        let credential = this
            .close_credential_for_challenge(&refreshed, &channel_id)
            .await?;
        response = this
            .post_credential(client, url, &refreshed, &credential, "close request failed")
            .await?;
    } else if response.status() == nanocode_http::StatusCode::BAD_REQUEST
        && challenge.digest.is_some()
        && let Some(refreshed) =
            probe_session_challenge(this, client, url, expected_key, entry.chain_id).await?
    {
        ensure_redirect_safe_credential_header(&refreshed)?;
        let credential = this
            .close_credential_for_challenge(&refreshed, &channel_id)
            .await?;
        response = this
            .post_credential(client, url, &refreshed, &credential, "close request failed")
            .await?;
    }
    let status = response.status();
    let receipt = response_receipt(&response);
    let native_gone =
        status == nanocode_http::StatusCode::GONE && is_precompile_escrow(entry.escrow_contract);
    if !status.is_success() && !native_gone {
        let body = this.management_body(response).await;
        return Err(Fault::http(format!(
            "close request returned {status}: {body}"
        )));
    }
    this.forget_closed_channel(entry, expected_key).await?;
    Ok(receipt)
}

#[inline(never)]
pub(super) fn close<'a>(
    this: &'a SessionProvider,
    client: &'a nanocode_http::Client,
    url: &'a str,
) -> Boxed<'a, Result<Option<Receipt>, Fault>> {
    Box::pin(async move {
        this.bind_origin(url)?;
        let mut opened: Vec<(String, ChannelEntry)> = this.shared.channels.read(|channels| {
            channels
                .iter()
                .filter(|(_, entry)| entry.opened)
                .map(|(key, entry)| (key.clone(), entry.clone()))
                .collect()
        });
        if opened.is_empty() {
            return Ok(None);
        }
        opened.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut last_receipt = None;
        for (key, entry) in opened {
            if let Some(receipt) = close_entry(this, client, url, &key, &entry).await? {
                last_receipt = Some(receipt);
            }
        }
        Ok(last_receipt)
    })
}
