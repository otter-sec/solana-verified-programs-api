//! Program authority + on-chain snapshot retrieval.
//!
//! `snapshot_programs` is the batched (getMultipleAccounts) workhorse used
//! by the sweep; `get_program_state` is the single-program wrapper with
//! Squads/burned-authority recovery via transaction history.

use crate::{
    errors::{ApiError, Result},
    types::Address,
};
use sha2::{Digest, Sha256};
use solana_account_decoder::parse_bpf_loader::{
    parse_bpf_upgradeable_loader, BpfUpgradeableLoaderAccountType, UiBuffer, UiProgram,
    UiProgramData,
};
use solana_client::{
    nonblocking::rpc_client::RpcClient, rpc_client::GetConfirmedSignaturesForAddress2Config,
    rpc_config::RpcTransactionConfig,
};
use solana_pubkey::Pubkey;
use solana_sdk_ids::{bpf_loader, bpf_loader_deprecated, bpf_loader_upgradeable};
use solana_signature::Signature;
use solana_transaction_status::{
    option_serializer::OptionSerializer, EncodedTransaction, EncodedTransactionWithStatusMeta,
    UiCompiledInstruction, UiInstruction, UiMessage, UiTransactionEncoding,
};
use std::{collections::HashMap, str::FromStr};
use tracing::warn;

// Stable per the BPF loader v3 spec:
// bincode(UpgradeableLoaderState::ProgramData{slot, Some(Pubkey)}) =
//   4-byte enum tag + 8-byte slot + 1-byte option discriminator + 32-byte pubkey.
pub(super) const PROGRAM_DATA_HEADER_SIZE: usize = 45;

// Solana RPC servers cap getMultipleAccounts at 100.
const GMA_CHUNK: usize = 100;

// getSignaturesForAddress returns at most 1000 entries per page.
const BURN_SIG_PAGE_SIZE: usize = 1000;
const BURN_SIG_MAX_PAGES: usize = 20;
const BURN_TX_FETCH_CAP: usize = 100;
const SET_AUTHORITY_TAG: [u8; 4] = 4u32.to_le_bytes();

/// Snapshot of the on-chain side of a program -- what gets written to `program_state`.
#[derive(Debug, Clone)]
pub struct ProgramOnchainState {
    pub authority: Option<String>,
    pub is_frozen: bool,
    pub is_closed: bool,
    pub executable_hash: Option<String>,
}

impl ProgramOnchainState {
    fn closed() -> Self {
        Self {
            authority: None,
            is_frozen: false,
            is_closed: true,
            executable_hash: None,
        }
    }

    fn empty() -> Self {
        Self {
            authority: None,
            is_frozen: false,
            is_closed: false,
            executable_hash: None,
        }
    }
}

/// Batched on-chain snapshot for many programs at once.
///
/// Two `getMultipleAccounts` calls per chunk of 100: one for the program
/// accounts (to extract program-data PDAs and handle legacy loaders), one
/// for the program-data accounts. Executable hash is computed inline from
/// the bytes -- no `solana-verify` subprocess.
///
/// For programs frozen with no authority on the program-data account,
/// `authority` is left `None` and `is_frozen` is `true`. The Squads
/// transaction-history recovery only runs from [`get_program_state`].
pub async fn snapshot_programs(
    rpc: &RpcClient,
    ids: &[Pubkey],
) -> Result<HashMap<Pubkey, ProgramOnchainState>> {
    let mut out = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(GMA_CHUNK) {
        snapshot_chunk(rpc, chunk, &mut out).await?;
    }
    Ok(out)
}

async fn snapshot_chunk(
    rpc: &RpcClient,
    ids: &[Pubkey],
    out: &mut HashMap<Pubkey, ProgramOnchainState>,
) -> Result<()> {
    let accounts = rpc
        .get_multiple_accounts(ids)
        .await
        .map_err(|e| ApiError::Custom(format!("getMultipleAccounts: {e}")))?;

    let mut to_fetch: Vec<(Pubkey, Pubkey)> = Vec::new();
    for (id, maybe_acc) in ids.iter().zip(accounts.into_iter()) {
        let Some(acc) = maybe_acc else {
            out.insert(*id, ProgramOnchainState::closed());
            continue;
        };
        if acc.owner == bpf_loader_upgradeable::ID {
            match extract_program_data_pda(&acc.data) {
                Ok(pda) => to_fetch.push((*id, pda)),
                Err(e) => {
                    warn!("program {} unparseable: {}", id, e);
                    out.insert(*id, ProgramOnchainState::closed());
                }
            }
        } else if acc.owner == bpf_loader::ID || acc.owner == bpf_loader_deprecated::ID {
            // Legacy loaders: the account data IS the executable; immutable.
            out.insert(
                *id,
                ProgramOnchainState {
                    authority: None,
                    is_frozen: true,
                    is_closed: false,
                    executable_hash: Some(compute_program_hash(&acc.data)),
                },
            );
        } else {
            warn!("program {} has unsupported owner {}", id, acc.owner);
            out.insert(*id, ProgramOnchainState::closed());
        }
    }

    if to_fetch.is_empty() {
        return Ok(());
    }

    let pdas: Vec<Pubkey> = to_fetch.iter().map(|(_, p)| *p).collect();
    let pda_accounts = rpc
        .get_multiple_accounts(&pdas)
        .await
        .map_err(|e| ApiError::Custom(format!("getMultipleAccounts(program_data): {e}")))?;

    for ((program_id, _), maybe_acc) in to_fetch.iter().zip(pda_accounts.into_iter()) {
        match maybe_acc {
            None => {
                out.insert(*program_id, ProgramOnchainState::closed());
            }
            Some(acc) => {
                // If we can't parse the program-data account at all (corrupt
                // bytes, unexpected loader account type), skip this program
                // rather than overwriting its cached state with a guess.
                let authority = match parse_program_data_authority(&acc.data) {
                    Ok(a) => a,
                    Err(e) => {
                        warn!("program {} program_data unparseable: {}", program_id, e);
                        continue;
                    }
                };
                let hash = if acc.data.len() >= PROGRAM_DATA_HEADER_SIZE {
                    Some(compute_program_hash(&acc.data[PROGRAM_DATA_HEADER_SIZE..]))
                } else {
                    None
                };
                out.insert(
                    *program_id,
                    ProgramOnchainState {
                        is_frozen: authority.is_none(),
                        authority,
                        is_closed: false,
                        executable_hash: hash,
                    },
                );
            }
        }
    }
    Ok(())
}

/// Account type for errors, without the executable bytes
fn describe_bpf_loader_account(account: &BpfUpgradeableLoaderAccountType) -> String {
    match account {
        BpfUpgradeableLoaderAccountType::Uninitialized => "Uninitialized".to_string(),
        BpfUpgradeableLoaderAccountType::Buffer(UiBuffer { authority, .. }) => {
            format!("Buffer(authority: {authority:?})")
        }
        BpfUpgradeableLoaderAccountType::Program(UiProgram { program_data }) => {
            format!("Program(program_data: {program_data})")
        }
        BpfUpgradeableLoaderAccountType::ProgramData(UiProgramData {
            slot, authority, ..
        }) => {
            format!("ProgramData(slot: {slot}, authority: {authority:?})")
        }
    }
}

/// `Ok(Some(_))` -- has authority. `Ok(None)` -- frozen (no authority).
/// `Err(_)` -- parse failure, caller should not interpret either way.
fn parse_program_data_authority(data: &[u8]) -> Result<Option<String>> {
    match parse_bpf_upgradeable_loader(data)? {
        BpfUpgradeableLoaderAccountType::ProgramData(UiProgramData { authority, .. }) => {
            Ok(authority)
        }
        other => Err(ApiError::Custom(format!(
            "expected ProgramData account, got: {}",
            describe_bpf_loader_account(&other)
        ))),
    }
}

/// Single-program snapshot, with Squads/burned-authority recovery via tx
/// history when the program looks frozen but has no on-chain authority.
/// Used by the verify path where the authority drives Otter Verify PDA lookup.
pub async fn get_program_state(
    rpc: &RpcClient,
    program_id: &Pubkey,
) -> Result<ProgramOnchainState> {
    let mut state = snapshot_programs(rpc, &[*program_id])
        .await?
        .remove(program_id)
        .unwrap_or_else(ProgramOnchainState::empty);
    if state.is_frozen && state.authority.is_none() && !state.is_closed {
        if let Ok(Some(auth)) = recover_burned_authority(rpc, program_id).await {
            state.authority = Some(auth);
        }
    }
    Ok(state)
}

async fn recover_burned_authority(rpc: &RpcClient, program_id: &Pubkey) -> Result<Option<String>> {
    let program_data_pda =
        Pubkey::find_program_address(&[program_id.as_ref()], &bpf_loader_upgradeable::id()).0;
    let pda_account = rpc
        .get_account(&program_data_pda)
        .await
        .map_err(|e| ApiError::Custom(e.to_string()))?;
    let header_slot = match parse_bpf_upgradeable_loader(&pda_account.data)? {
        BpfUpgradeableLoaderAccountType::ProgramData(UiProgramData { slot, .. }) => slot,
        _ => return Ok(None),
    };

    // Signatures are newest-first. Collect successful ones back to the header slot,
    // then fetch oldest-first: a burn is never older than the header slot, and spam
    // sent after the burn is newer, so it cannot push the burn past the fetch cap.
    let mut candidates: Vec<String> = Vec::new();
    let mut before: Option<Signature> = None;
    let mut reached_header_slot = false;
    let mut exhausted_pages = true;
    for _ in 0..BURN_SIG_MAX_PAGES {
        let cfg = GetConfirmedSignaturesForAddress2Config {
            limit: Some(BURN_SIG_PAGE_SIZE),
            before,
            until: None,
            commitment: None,
        };
        let page = rpc
            .get_signatures_for_address_with_config(&program_data_pda, cfg)
            .await
            .map_err(|e| ApiError::Custom(e.to_string()))?;
        for entry in &page {
            if entry.slot < header_slot {
                reached_header_slot = true;
                break;
            }
            if entry.err.is_none() {
                candidates.push(entry.signature.clone());
            }
        }
        if reached_header_slot || page.len() < BURN_SIG_PAGE_SIZE {
            exhausted_pages = false;
            break;
        }
        let Some(last) = page.last() else {
            exhausted_pages = false;
            break;
        };
        before = Some(
            Signature::from_str(&last.signature)
                .map_err(|e| ApiError::Custom(format!("parse signature: {e}")))?,
        );
    }
    if exhausted_pages {
        warn!(
            "burn scan stopped before ProgramData slot for {}",
            program_id
        );
    }
    if candidates.len() > BURN_TX_FETCH_CAP {
        warn!("burn scan fetch cap reached for {}", program_id);
    }

    for signature in candidates.iter().rev().take(BURN_TX_FETCH_CAP) {
        let sig = Signature::from_str(signature)
            .map_err(|e| ApiError::Custom(format!("parse signature: {e}")))?;
        let tx = match rpc
            .get_transaction_with_config(
                &sig,
                RpcTransactionConfig {
                    encoding: Some(UiTransactionEncoding::Json),
                    commitment: None,
                    max_supported_transaction_version: Some(1),
                },
            )
            .await
        {
            Ok(tx) => tx,
            Err(e) => {
                warn!("skipping unreadable tx {} for {}: {}", sig, program_id, e);
                continue;
            }
        };
        if let Some(auth) = extract_burned_authority(&tx.transaction, &program_data_pda) {
            return Ok(Some(auth));
        }
    }
    Ok(None)
}

fn extract_burned_authority(
    tx: &EncodedTransactionWithStatusMeta,
    program_data_pda: &Pubkey,
) -> Option<String> {
    let meta = tx.meta.as_ref()?;
    if meta.err.is_some() {
        return None;
    }
    let EncodedTransaction::Json(ui) = &tx.transaction else {
        return None;
    };
    let UiMessage::Raw(raw) = &ui.message else {
        return None;
    };

    let mut account_keys: Vec<&str> = raw.account_keys.iter().map(String::as_str).collect();
    if let OptionSerializer::Some(loaded) = &meta.loaded_addresses {
        account_keys.extend(loaded.writable.iter().map(String::as_str));
        account_keys.extend(loaded.readonly.iter().map(String::as_str));
    }

    let loader_id = bpf_loader_upgradeable::ID.to_string();
    let target_pda = program_data_pda.to_string();

    for ix in &raw.instructions {
        if let Some(auth) = match_burn_authority_ix(ix, &account_keys, &loader_id, &target_pda) {
            return Some(auth);
        }
    }
    if let OptionSerializer::Some(groups) = &meta.inner_instructions {
        for group in groups {
            for ix in &group.instructions {
                if let UiInstruction::Compiled(compiled) = ix {
                    if let Some(auth) =
                        match_burn_authority_ix(compiled, &account_keys, &loader_id, &target_pda)
                    {
                        return Some(auth);
                    }
                }
            }
        }
    }
    None
}

fn match_burn_authority_ix(
    ix: &UiCompiledInstruction,
    account_keys: &[&str],
    loader_id: &str,
    program_data_pda: &str,
) -> Option<String> {
    let program = *account_keys.get(ix.program_id_index as usize)?;
    if program != loader_id || ix.accounts.len() != 2 || !is_set_authority_ix_data(&ix.data) {
        return None;
    }
    let target = *account_keys.get(*ix.accounts.first()? as usize)?;
    if target != program_data_pda {
        return None;
    }
    let authority = *account_keys.get(*ix.accounts.get(1)? as usize)?;
    Some(authority.to_string())
}

fn is_set_authority_ix_data(data: &str) -> bool {
    decode_base58(data).is_some_and(|bytes| bytes.get(..4) == Some(&SET_AUTHORITY_TAG))
}

fn decode_base58(input: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut bytes = Vec::new();
    for b in input.bytes() {
        let mut carry = ALPHABET.iter().position(|&c| c == b)? as u32;
        for out in &mut bytes {
            carry += (*out as u32) * 58;
            *out = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    for b in input.bytes() {
        if b == b'1' {
            bytes.push(0);
        } else {
            break;
        }
    }
    bytes.reverse();
    Some(bytes)
}

fn extract_program_data_pda(data: &[u8]) -> Result<Pubkey> {
    match parse_bpf_upgradeable_loader(data)? {
        BpfUpgradeableLoaderAccountType::Program(UiProgram { program_data }) => {
            Pubkey::from_str(&program_data).map_err(Into::into)
        }
        other => Err(ApiError::Custom(format!(
            "expected Program account, got: {}",
            describe_bpf_loader_account(&other)
        ))),
    }
}

/// `sha256(data with trailing zeros stripped)`, hex-encoded. Matches
/// `solana-verify get-program-hash`'s output byte-for-byte.
//
// TODO: solana-verify is binary-only today. If it ships a library crate
// we can drop this function and the PROGRAM_DATA_HEADER_SIZE constant in
// favour of their `get_binary_hash` /
// `UpgradeableLoaderState::size_of_programdata_metadata()`.
fn compute_program_hash(data: &[u8]) -> String {
    let trimmed = match data.iter().rposition(|&b| b != 0) {
        Some(i) => &data[..=i],
        None => &[][..],
    };
    let mut hasher = Sha256::new();
    hasher.update(trimmed);
    hex::encode(hasher.finalize())
}

/// Retrieves the on-chain hash for a Solana program by fetching the
/// program-data account and hashing the bytes inline.
///
/// Returns `Err` with `"Program appears to be closed"` when the program
/// has no on-chain bytes -- callers pattern-match on that message.
pub async fn get_on_chain_hash(rpc: &RpcClient, program_id: &Address) -> Result<String> {
    let state = snapshot_programs(rpc, std::slice::from_ref(program_id.as_pubkey()))
        .await?
        .remove(program_id.as_pubkey())
        .unwrap_or_else(ProgramOnchainState::empty);
    if state.is_closed {
        return Err(ApiError::NotFound(
            "Program appears to be closed".to_string(),
        ));
    }
    state
        .executable_hash
        .ok_or_else(|| ApiError::Custom("Failed to extract on-chain program hash".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use wiremock::MockServer;

    fn rpc() -> RpcClient {
        RpcClient::new("https://api.mainnet-beta.solana.com".to_string())
    }

    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn test_get_program_state_active() {
        let pid = Pubkey::from_str("verifycLy8mB96wd9wqq3WDXQwM4oU6r42Th37Db9fC").unwrap();
        let state = get_program_state(&rpc(), &pid).await.expect("state");
        assert!(!state.is_closed);
        assert_eq!(
            state.authority.as_deref(),
            Some("9VWiUUhgNoRwTH5NVehYJEDwcotwYX3VgW4MChiHPAqU")
        );
    }

    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn test_get_program_state_frozen() {
        let pid = Pubkey::from_str("333UA891CYPpAJAthphPT3hg1EkUBLhNFoP9HoWW3nug").unwrap();
        let state = get_program_state(&rpc(), &pid).await.expect("state");
        assert!(state.is_frozen);
        assert_eq!(
            state.authority.as_deref(),
            Some("FHKkBao61GZt3bkKbfMmd4GmDqQyYudyWQc5RUk4PKuZ")
        );
    }

    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn test_get_program_state_squads_frozen() {
        let pid = Pubkey::from_str("paxosVkYuJBKUQoZGAidRA47Qt4uidqG5fAt5kmr1nR").unwrap();
        let state = get_program_state(&rpc(), &pid).await.expect("state");
        assert!(state.is_frozen);
        assert_eq!(
            state.authority.as_deref(),
            Some("6EqYa8BxABzh5qHXYGw3nAoAueCyZG6KMG7K9WTA23sD")
        );
    }

    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn test_get_program_state_closed() {
        let pid = Pubkey::from_str("woRrXQHeAi9R5oUcKJb7pkqC3GrQMabKWPBYHAN1ufY").unwrap();
        let state = get_program_state(&rpc(), &pid).await.expect("state");
        assert!(state.is_closed);
        assert!(state.authority.is_none());
    }

    #[test]
    fn hash_strips_trailing_zeros() {
        // Empty payload (all zeros) hashes the empty string.
        let h = compute_program_hash(&[0u8; 16]);
        assert_eq!(
            h,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn hash_known_bytes() {
        // sha256("hello") = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
        let mut data = b"hello".to_vec();
        data.extend_from_slice(&[0u8; 8]);
        assert_eq!(
            compute_program_hash(&data),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn describe_bpf_loader_account_omits_executable_bytes() {
        use solana_account_decoder::{UiAccountData, UiAccountEncoding};

        let huge = "abcdefghijklmnopqrstuvwxyz".to_string() + &"A".repeat(10_000);
        let program_data = BpfUpgradeableLoaderAccountType::ProgramData(UiProgramData {
            slot: 42,
            authority: Some("Auth111111111111111111111111111111111111111".into()),
            data: UiAccountData::Binary(huge.clone(), UiAccountEncoding::Base64),
        });
        let described = describe_bpf_loader_account(&program_data);
        assert!(described.contains("ProgramData"));
        assert!(described.contains("42"));
        assert!(
            !described.contains(&huge),
            "must not dump executable base64 into logs"
        );
        assert!(!described.contains("Binary"));

        let buffer = BpfUpgradeableLoaderAccountType::Buffer(UiBuffer {
            authority: None,
            data: UiAccountData::Binary(huge.clone(), UiAccountEncoding::Base64),
        });
        let described = describe_bpf_loader_account(&buffer);
        assert!(described.starts_with("Buffer("));
        assert!(!described.contains(&huge));
    }

    async fn frozen_program_server(program_id: Pubkey, latest_tx: Option<Value>) -> MockServer {
        use base64::Engine as _;
        use wiremock::{
            matchers::{body_partial_json, body_string_contains, method},
            Mock, ResponseTemplate,
        };

        let server = MockServer::start().await;
        let program_data_pda =
            Pubkey::find_program_address(&[program_id.as_ref()], &bpf_loader_upgradeable::id()).0;
        let b64 = base64::engine::general_purpose::STANDARD;
        let owner = bpf_loader_upgradeable::ID.to_string();

        let mut program_bytes = 2u32.to_le_bytes().to_vec();
        program_bytes.extend_from_slice(program_data_pda.as_ref());
        let mut program_data_bytes = vec![0u8; PROGRAM_DATA_HEADER_SIZE];
        program_data_bytes[0..4].copy_from_slice(&3u32.to_le_bytes());
        program_data_bytes[4..12].copy_from_slice(&100u64.to_le_bytes());
        program_data_bytes.extend_from_slice(b"hello");

        let account = |data: &[u8], executable: bool| {
            json!({
                "data": [b64.encode(data), "base64"],
                "executable": executable,
                "lamports": 1,
                "owner": owner,
                "rentEpoch": 0,
            })
        };
        let gma = |key: &Pubkey, data: &[u8], executable: bool| {
            Mock::given(method("POST"))
                .and(body_partial_json(json!({
                    "method": "getMultipleAccounts",
                    "params": [[key.to_string()]],
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {"context": {"slot": 100}, "value": [account(data, executable)]},
                })))
                .mount(&server)
        };
        gma(&program_id, &program_bytes, true).await;
        gma(&program_data_pda, &program_data_bytes, false).await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getAccountInfo"})))
            .and(body_string_contains(program_data_pda.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"context": {"slot": 100}, "value": account(&program_data_bytes, false)},
            })))
            .mount(&server)
            .await;

        let sigs = if latest_tx.is_some() {
            json!([{
                "signature": Signature::default().to_string(),
                "slot": 100,
                "err": null,
                "memo": null,
                "blockTime": null,
                "confirmationStatus": "finalized",
            }])
        } else {
            json!([])
        };
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method": "getSignaturesForAddress"}),
            ))
            .and(body_string_contains(program_data_pda.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": sigs,
            })))
            .mount(&server)
            .await;

        if let Some(tx) = latest_tx {
            Mock::given(method("POST"))
                .and(body_partial_json(json!({"method": "getTransaction"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": tx,
                })))
                .mount(&server)
                .await;
        }

        server
    }

    fn raw_tx(
        keys: &[&str],
        instructions: Value,
        inner_instructions: Option<Value>,
        err: Option<Value>,
    ) -> Value {
        let status = match &err {
            None => json!({"Ok": null}),
            Some(e) => json!({"Err": e}),
        };
        json!({
            "slot": 100,
            "blockTime": null,
            "transaction": {
                "signatures": [Signature::default().to_string()],
                "message": {
                    "accountKeys": keys,
                    "header": {
                        "numRequiredSignatures": 1,
                        "numReadonlySignedAccounts": 0,
                        "numReadonlyUnsignedAccounts": 1,
                    },
                    "recentBlockhash": "11111111111111111111111111111111",
                    "instructions": instructions,
                },
            },
            "meta": {
                "err": err,
                "status": status,
                "fee": 5000,
                "preBalances": [],
                "postBalances": [],
                "innerInstructions": inner_instructions,
                "logMessages": null,
                "preTokenBalances": null,
                "postTokenBalances": null,
                "rewards": null,
                "loadedAddresses": null,
                "returnData": null,
                "computeUnitsConsumed": null,
            },
        })
    }

    const FEE_PAYER: &str = "9VWiUUhgNoRwTH5NVehYJEDwcotwYX3VgW4MChiHPAqU";
    const AUTHORITY: &str = "6EqYa8BxABzh5qHXYGw3nAoAueCyZG6KMG7K9WTA23sD";
    const SQUADS_V4: &str = "SQDS4ep65T869zMMBKyuUq6aD6EgTu8psMjkvj52pCf";
    const SET_AUTHORITY_IX_DATA: &str = "6vx8P";
    const SET_AUTHORITY_PADDED_IX_DATA: &str = "foh4EGyS55";

    fn program_data_pda_str(pid: &Pubkey) -> String {
        Pubkey::find_program_address(&[pid.as_ref()], &bpf_loader_upgradeable::id())
            .0
            .to_string()
    }

    #[tokio::test]
    async fn frozen_program_without_history_has_no_authority() {
        let pid = Pubkey::new_unique();
        let server = frozen_program_server(pid, None).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.is_frozen);
        assert!(state.authority.is_none());
        assert!(state.executable_hash.is_some());
    }

    #[tokio::test]
    async fn frozen_program_recovers_authority_from_direct_set_authority_burn() {
        let pid = Pubkey::new_unique();
        let pda = program_data_pda_str(&pid);
        let loader = bpf_loader_upgradeable::ID.to_string();
        let keys = [FEE_PAYER, pda.as_str(), AUTHORITY, loader.as_str()];
        let ixs = json!([{"programIdIndex": 3, "accounts": [1, 2], "data": SET_AUTHORITY_IX_DATA}]);
        let server = frozen_program_server(pid, Some(raw_tx(&keys, ixs, None, None))).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert_eq!(state.authority.as_deref(), Some(AUTHORITY));
    }

    #[tokio::test]
    async fn frozen_program_recovers_authority_from_squads_cpi_set_authority_burn() {
        let pid = Pubkey::new_unique();
        let pda = program_data_pda_str(&pid);
        let loader = bpf_loader_upgradeable::ID.to_string();
        let keys = [
            FEE_PAYER,
            SQUADS_V4,
            pda.as_str(),
            AUTHORITY,
            loader.as_str(),
        ];
        let outer = json!([{"programIdIndex": 1, "accounts": [0, 2, 3, 4], "data": "ZTNTtVtnvbC"}]);
        let inner = json!([{
            "index": 0,
            "instructions": [{
                "programIdIndex": 4,
                "accounts": [2, 3],
                "data": SET_AUTHORITY_PADDED_IX_DATA,
            }],
        }]);
        let server =
            frozen_program_server(pid, Some(raw_tx(&keys, outer, Some(inner), None))).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert_eq!(state.authority.as_deref(), Some(AUTHORITY));
    }

    #[tokio::test]
    async fn frozen_program_rejects_attacker_squads_tx_referencing_victim_pda() {
        let pid = Pubkey::new_unique();
        let pda = program_data_pda_str(&pid);
        let keys = [
            FEE_PAYER,
            SQUADS_V4,
            pda.as_str(),
            "11111111111111111111111111111111",
            AUTHORITY,
            "FHKkBao61GZt3bkKbfMmd4GmDqQyYudyWQc5RUk4PKuZ",
        ];
        let outer = json!([{
            "programIdIndex": 1,
            "accounts": [0, 2, 3, 4, 5],
            "data": "ZTNTtVtnvbC",
        }]);
        let inner = json!([{
            "index": 0,
            "instructions": [{"programIdIndex": 3, "accounts": [0, 2], "data": "3Bxs4h24hBtQy9rw"}],
        }]);
        let server =
            frozen_program_server(pid, Some(raw_tx(&keys, outer, Some(inner), None))).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.authority.is_none());
    }

    #[tokio::test]
    async fn frozen_program_ignores_fee_payer_of_non_loader_latest_tx() {
        let pid = Pubkey::new_unique();
        let keys = [FEE_PAYER, "11111111111111111111111111111111"];
        let ixs = json!([{"programIdIndex": 1, "accounts": [0, 0], "data": "3Bxs4h24hBtQy9rw"}]);
        let server = frozen_program_server(pid, Some(raw_tx(&keys, ixs, None, None))).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.authority.is_none());
    }

    #[tokio::test]
    async fn frozen_program_ignores_transfer_or_other_pda_set_authority() {
        let pid = Pubkey::new_unique();
        let pda = program_data_pda_str(&pid);
        let other_pda = Pubkey::new_unique().to_string();
        let loader = bpf_loader_upgradeable::ID.to_string();
        let keys = [
            FEE_PAYER,
            pda.as_str(),
            other_pda.as_str(),
            AUTHORITY,
            loader.as_str(),
        ];
        let ixs = json!([
            {"programIdIndex": 4, "accounts": [1, 3, 0], "data": SET_AUTHORITY_IX_DATA},
            {"programIdIndex": 4, "accounts": [2, 3], "data": SET_AUTHORITY_IX_DATA},
        ]);
        let server = frozen_program_server(pid, Some(raw_tx(&keys, ixs, None, None))).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.authority.is_none());
    }

    #[tokio::test]
    async fn frozen_program_malformed_instruction_indices_do_not_panic() {
        let pid = Pubkey::new_unique();
        let pda = program_data_pda_str(&pid);
        let loader = bpf_loader_upgradeable::ID.to_string();
        let keys = [FEE_PAYER, pda.as_str(), loader.as_str()];
        let ixs = json!([
            {"programIdIndex": 2, "accounts": [], "data": SET_AUTHORITY_IX_DATA},
            {"programIdIndex": 2, "accounts": [1], "data": SET_AUTHORITY_IX_DATA},
            {"programIdIndex": 2, "accounts": [1, 99], "data": SET_AUTHORITY_IX_DATA},
            {"programIdIndex": 99, "accounts": [1, 0], "data": SET_AUTHORITY_IX_DATA},
        ]);
        let server = frozen_program_server(pid, Some(raw_tx(&keys, ixs, None, None))).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.authority.is_none());
    }

    #[tokio::test]
    async fn frozen_program_ignores_failed_set_authority_tx() {
        let pid = Pubkey::new_unique();
        let pda = program_data_pda_str(&pid);
        let loader = bpf_loader_upgradeable::ID.to_string();
        let keys = [FEE_PAYER, pda.as_str(), AUTHORITY, loader.as_str()];
        let ixs = json!([{"programIdIndex": 3, "accounts": [1, 2], "data": SET_AUTHORITY_IX_DATA}]);
        let err = json!({"InstructionError": [0, {"Custom": 1}]});
        let server = frozen_program_server(pid, Some(raw_tx(&keys, ixs, None, Some(err)))).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.authority.is_none());
    }

    #[tokio::test]
    async fn frozen_program_scans_past_newer_unrelated_and_failed_txs() {
        use base64::Engine as _;
        use wiremock::{
            matchers::{body_partial_json, body_string_contains, method},
            Mock, ResponseTemplate,
        };

        let server = MockServer::start().await;
        let pid = Pubkey::new_unique();
        let pda = Pubkey::find_program_address(&[pid.as_ref()], &bpf_loader_upgradeable::id()).0;
        let b64 = base64::engine::general_purpose::STANDARD;
        let owner = bpf_loader_upgradeable::ID.to_string();

        let mut program_bytes = 2u32.to_le_bytes().to_vec();
        program_bytes.extend_from_slice(pda.as_ref());
        let mut program_data_bytes = vec![0u8; PROGRAM_DATA_HEADER_SIZE];
        program_data_bytes[0..4].copy_from_slice(&3u32.to_le_bytes());
        program_data_bytes[4..12].copy_from_slice(&100u64.to_le_bytes());
        program_data_bytes.extend_from_slice(b"hello");

        for (key, data, executable) in [
            (&pid, program_bytes.as_slice(), true),
            (&pda, program_data_bytes.as_slice(), false),
        ] {
            Mock::given(method("POST"))
                .and(body_partial_json(json!({
                    "method": "getMultipleAccounts",
                    "params": [[key.to_string()]],
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "context": {"slot": 100},
                        "value": [{
                            "data": [b64.encode(data), "base64"],
                            "executable": executable,
                            "lamports": 1,
                            "owner": owner,
                            "rentEpoch": 0,
                        }]
                    }
                })))
                .mount(&server)
                .await;
        }

        let failed_sig = Signature::from([1u8; 64]).to_string();
        let unavailable_sig = Signature::from([4u8; 64]).to_string();
        let unrelated_sig = Signature::from([2u8; 64]).to_string();
        let burn_sig = Signature::from([3u8; 64]).to_string();

        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getAccountInfo"})))
            .and(body_string_contains(pda.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "context": {"slot": 100},
                    "value": {
                        "data": [b64.encode(&program_data_bytes), "base64"],
                        "executable": false,
                        "lamports": 1,
                        "owner": owner,
                        "rentEpoch": 0,
                    }
                },
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method": "getSignaturesForAddress"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": [
                    {
                        "signature": failed_sig,
                        "slot": 104,
                        "err": {"InstructionError": [0, {"Custom": 1}]},
                        "memo": null,
                        "blockTime": null,
                        "confirmationStatus": "finalized",
                    },
                    {
                        "signature": unrelated_sig,
                        "slot": 103,
                        "err": null,
                        "memo": null,
                        "blockTime": null,
                        "confirmationStatus": "finalized",
                    },
                    {
                        "signature": burn_sig,
                        "slot": 102,
                        "err": null,
                        "memo": null,
                        "blockTime": null,
                        "confirmationStatus": "finalized",
                    },
                    {
                        "signature": unavailable_sig,
                        "slot": 101,
                        "err": null,
                        "memo": null,
                        "blockTime": null,
                        "confirmationStatus": "finalized",
                    },
                ],
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getTransaction"})))
            .and(body_string_contains(unavailable_sig))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32015, "message": "Transaction version is not supported"},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let unrelated_tx = raw_tx(
            &[FEE_PAYER, "11111111111111111111111111111111"],
            json!([{"programIdIndex": 1, "accounts": [0, 0], "data": "3Bxs4h24hBtQy9rw"}]),
            None,
            None,
        );
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getTransaction"})))
            .and(body_string_contains(unrelated_sig))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": unrelated_tx,
            })))
            .expect(0)
            .mount(&server)
            .await;

        let pda_str = pda.to_string();
        let burn_tx = raw_tx(
            &[FEE_PAYER, pda_str.as_str(), AUTHORITY, owner.as_str()],
            json!([{"programIdIndex": 3, "accounts": [1, 2], "data": SET_AUTHORITY_IX_DATA}]),
            None,
            None,
        );
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getTransaction"})))
            .and(body_string_contains(burn_sig))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": burn_tx,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert_eq!(state.authority.as_deref(), Some(AUTHORITY));
    }

    #[tokio::test]
    async fn frozen_program_finds_burn_beyond_first_signature_page() {
        use base64::Engine as _;
        use wiremock::{
            matchers::{body_partial_json, body_string_contains, method},
            Mock, ResponseTemplate,
        };

        let server = MockServer::start().await;
        let pid = Pubkey::new_unique();
        let pda = Pubkey::find_program_address(&[pid.as_ref()], &bpf_loader_upgradeable::id()).0;
        let b64 = base64::engine::general_purpose::STANDARD;
        let owner = bpf_loader_upgradeable::ID.to_string();

        let mut program_bytes = 2u32.to_le_bytes().to_vec();
        program_bytes.extend_from_slice(pda.as_ref());
        let mut program_data_bytes = vec![0u8; PROGRAM_DATA_HEADER_SIZE];
        program_data_bytes[0..4].copy_from_slice(&3u32.to_le_bytes());
        program_data_bytes[4..12].copy_from_slice(&100u64.to_le_bytes());
        program_data_bytes.extend_from_slice(b"hello");

        for (key, data, executable) in [
            (&pid, program_bytes.as_slice(), true),
            (&pda, program_data_bytes.as_slice(), false),
        ] {
            let account = json!({
                "data": [b64.encode(data), "base64"],
                "executable": executable,
                "lamports": 1,
                "owner": owner,
                "rentEpoch": 0,
            });
            Mock::given(method("POST"))
                .and(body_partial_json(json!({
                    "method": "getMultipleAccounts",
                    "params": [[key.to_string()]],
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {"context": {"slot": 100}, "value": [account]},
                })))
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getAccountInfo"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "context": {"slot": 100},
                    "value": {
                        "data": [b64.encode(&program_data_bytes), "base64"],
                        "executable": false,
                        "lamports": 1,
                        "owner": owner,
                        "rentEpoch": 0,
                    }
                },
            })))
            .mount(&server)
            .await;

        let failed_sig_entry = |i: usize| {
            let bytes = (i as u32).to_le_bytes();
            let mut raw = [0u8; 64];
            raw[..4].copy_from_slice(&bytes);
            json!({
                "signature": Signature::from(raw).to_string(),
                "slot": 105,
                "err": {"InstructionError": [0, {"Custom": 1}]},
                "memo": null,
                "blockTime": null,
                "confirmationStatus": "finalized",
            })
        };
        let first_page: Vec<Value> = (1..=1000).map(failed_sig_entry).collect();
        let last_of_first_page = first_page
            .last()
            .and_then(|e| e["signature"].as_str())
            .expect("last signature")
            .to_string();
        let burn_sig = Signature::from([0xAAu8; 64]).to_string();

        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method": "getSignaturesForAddress"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": first_page,
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method": "getSignaturesForAddress"}),
            ))
            .and(body_string_contains(last_of_first_page))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": [{
                    "signature": burn_sig,
                    "slot": 101,
                    "err": null,
                    "memo": null,
                    "blockTime": null,
                    "confirmationStatus": "finalized",
                }],
            })))
            .mount(&server)
            .await;

        let burn_tx = raw_tx(
            &[
                FEE_PAYER,
                pda.to_string().as_str(),
                AUTHORITY,
                owner.as_str(),
            ],
            json!([{"programIdIndex": 3, "accounts": [1, 2], "data": SET_AUTHORITY_IX_DATA}]),
            None,
            None,
        );
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getTransaction"})))
            .and(body_string_contains(burn_sig))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": burn_tx,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert_eq!(state.authority.as_deref(), Some(AUTHORITY));
    }

    fn sig_at(i: u32) -> String {
        let mut raw = [0u8; 64];
        raw[..4].copy_from_slice(&i.to_le_bytes());
        raw[4] = 1;
        Signature::from(raw).to_string()
    }

    fn ok_entry(sig: &str, slot: u64) -> Value {
        json!({
            "signature": sig,
            "slot": slot,
            "err": null,
            "memo": null,
            "blockTime": null,
            "confirmationStatus": "finalized",
        })
    }

    fn burn_tx_json(pid: &Pubkey) -> Value {
        let pda = program_data_pda_str(pid);
        let owner = bpf_loader_upgradeable::ID.to_string();
        raw_tx(
            &[FEE_PAYER, pda.as_str(), AUTHORITY, owner.as_str()],
            json!([{"programIdIndex": 3, "accounts": [1, 2], "data": SET_AUTHORITY_IX_DATA}]),
            None,
            None,
        )
    }

    /// Serves one signature page (newest-first) and `(signature, tx, expected_fetches)` triples.
    async fn burn_scan_server(
        pid: Pubkey,
        entries: Vec<Value>,
        txs: Vec<(String, Value, u64)>,
    ) -> MockServer {
        use base64::Engine as _;
        use wiremock::{
            matchers::{body_partial_json, body_string_contains, method},
            Mock, ResponseTemplate,
        };

        let server = MockServer::start().await;
        let pda = Pubkey::find_program_address(&[pid.as_ref()], &bpf_loader_upgradeable::id()).0;
        let b64 = base64::engine::general_purpose::STANDARD;
        let owner = bpf_loader_upgradeable::ID.to_string();

        let mut program_bytes = 2u32.to_le_bytes().to_vec();
        program_bytes.extend_from_slice(pda.as_ref());
        let mut program_data_bytes = vec![0u8; PROGRAM_DATA_HEADER_SIZE];
        program_data_bytes[0..4].copy_from_slice(&3u32.to_le_bytes());
        program_data_bytes[4..12].copy_from_slice(&100u64.to_le_bytes());
        program_data_bytes.extend_from_slice(b"hello");

        let account = |data: &[u8], executable: bool| {
            json!({
                "data": [b64.encode(data), "base64"],
                "executable": executable,
                "lamports": 1,
                "owner": owner,
                "rentEpoch": 0,
            })
        };
        for (key, data, executable) in [
            (&pid, program_bytes.as_slice(), true),
            (&pda, program_data_bytes.as_slice(), false),
        ] {
            Mock::given(method("POST"))
                .and(body_partial_json(json!({
                    "method": "getMultipleAccounts",
                    "params": [[key.to_string()]],
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {"context": {"slot": 100}, "value": [account(data, executable)]},
                })))
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getAccountInfo"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "context": {"slot": 100},
                    "value": account(&program_data_bytes, false),
                },
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method": "getSignaturesForAddress"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": entries,
            })))
            .mount(&server)
            .await;
        for (sig, tx, expected) in txs {
            Mock::given(method("POST"))
                .and(body_partial_json(json!({"method": "getTransaction"})))
                .and(body_string_contains(sig))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": tx,
                })))
                .expect(expected)
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn frozen_program_finds_old_burn_behind_newer_spam() {
        let pid = Pubkey::new_unique();
        let burn_sig = sig_at(9_999);
        let mut entries: Vec<Value> = (1..=150u32)
            .rev()
            .map(|i| ok_entry(&sig_at(i), 100 + u64::from(i)))
            .collect();
        entries.push(ok_entry(&burn_sig, 100));
        let server = burn_scan_server(pid, entries, vec![(burn_sig, burn_tx_json(&pid), 1)]).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert_eq!(state.authority.as_deref(), Some(AUTHORITY));
    }

    #[tokio::test]
    async fn frozen_program_does_not_fetch_entries_older_than_header_slot() {
        let pid = Pubkey::new_unique();
        let burn_sig = sig_at(1);
        let entries = vec![ok_entry(&burn_sig, 99)];
        let server = burn_scan_server(pid, entries, vec![(burn_sig, burn_tx_json(&pid), 0)]).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.authority.is_none());
    }

    #[tokio::test]
    async fn frozen_program_fetch_cap_limits_transactions_per_scan() {
        let pid = Pubkey::new_unique();
        let burn_sig = sig_at(9_999);
        let mut entries = vec![ok_entry(&burn_sig, 300)];
        entries.extend(
            (1..=100u32)
                .rev()
                .map(|i| ok_entry(&sig_at(i), 100 + u64::from(i))),
        );
        let server = burn_scan_server(pid, entries, vec![(burn_sig, burn_tx_json(&pid), 0)]).await;
        let state = get_program_state(&RpcClient::new(server.uri()), &pid)
            .await
            .expect("state");
        assert!(state.authority.is_none());
    }

    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn test_get_on_chain_hash() {
        let program_id = Address::from_str("verifycLy8mB96wd9wqq3WDXQwM4oU6r42Th37Db9fC").unwrap();
        let hash = get_on_chain_hash(&rpc(), &program_id).await.expect("hash");
        assert_eq!(
            hash,
            "c117c3610fca94c5be64eed41e4f2f6783a38b493b245207f3d7e3d7a63ae8e0"
        );
    }

    #[tokio::test]
    #[ignore = "hits mainnet RPC"]
    async fn test_get_on_chain_hash_closed_program() {
        let program_id = Address::from_str("2gFsaXeN9jngaKbQvZsLwxqfUrT2n4WRMraMpeL8NwZM").unwrap();
        let err = get_on_chain_hash(&rpc(), &program_id).await.unwrap_err();
        assert!(
            err.to_string().contains("Program appears to be closed"),
            "Error should indicate program is closed: {err}"
        );
    }
}
