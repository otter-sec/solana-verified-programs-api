//! Wiremock-backed Solana JSON-RPC harness for tests that exercise
//! code paths reaching the RPC layer (`get_multiple_accounts`,
//! `get_account_info`, `get_account_data`).
//!
//! Matchers key on the JSON-RPC `method` field, so the order of
//! registration doesn't matter across distinct methods. Within a single
//! method, the most-recently-mounted mock wins -- handy for re-arming
//! a method between calls in a single test.

#![allow(dead_code)]

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use solana_pubkey::Pubkey;
use solana_sdk_ids::bpf_loader_upgradeable;
use verified_programs_api::onchain::{OtterBuildParams, OTTER_VERIFY_PROGRAM_ID};
use wiremock::matchers::{body_partial_json, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub struct MockRpc {
    pub server: MockServer,
}

impl MockRpc {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        Self { server }
    }

    pub fn uri(&self) -> String {
        self.server.uri()
    }

    /// Stand-in for `getMultipleAccounts`. `values` lines up with the
    /// request's pubkey order; `None` means "account doesn't exist".
    pub async fn expect_get_multiple_accounts(&self, values: Vec<Option<Value>>) {
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getMultipleAccounts"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "context": {"apiVersion": "2.0.0", "slot": 0},
                    "value": values,
                }
            })))
            .mount(&self.server)
            .await;
    }

    /// Like [`expect_get_multiple_accounts`] but only matches calls
    /// whose `params[0]` array contains exactly `pubkeys` (in order).
    /// Use this to discriminate between the two `getMultipleAccounts`
    /// calls made by `snapshot_programs` (one for program accounts, one
    /// for program-data PDAs).
    pub async fn expect_get_multiple_accounts_for(
        &self,
        pubkeys: &[Pubkey],
        values: Vec<Option<Value>>,
    ) {
        let pubkey_strs: Vec<String> = pubkeys.iter().map(|p| p.to_string()).collect();
        Mock::given(method("POST"))
            .and(body_partial_json(json!({
                "method": "getMultipleAccounts",
                "params": [pubkey_strs],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "context": {"apiVersion": "2.0.0", "slot": 0},
                    "value": values,
                }
            })))
            .mount(&self.server)
            .await;
    }

    /// Like [`expect_get_account_info`] but only matches calls whose
    /// `params[0]` is the given pubkey. Use this when you have several
    /// `getAccountInfo` mocks active at once.
    pub async fn expect_get_account_info_for(&self, pubkey: &Pubkey, account: Option<Value>) {
        Mock::given(method("POST"))
            .and(body_partial_json(json!({
                "method": "getAccountInfo",
                "params": [pubkey.to_string()],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "context": {"apiVersion": "2.0.0", "slot": 0},
                    "value": account,
                }
            })))
            .mount(&self.server)
            .await;
    }

    /// Stand-in for `getAccountInfo`. `account` is the value object
    /// (built with [`account_value`]), or `None` for a missing account.
    pub async fn expect_get_account_info(&self, account: Option<Value>) {
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "getAccountInfo"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "context": {"apiVersion": "2.0.0", "slot": 0},
                    "value": account,
                }
            })))
            .mount(&self.server)
            .await;
    }

    /// Number of HTTP requests the mock server has received so far.
    pub async fn request_count(&self) -> usize {
        self.server
            .received_requests()
            .await
            .map(|r| r.len())
            .unwrap_or(0)
    }

    /// Count requests whose body's `method` field equals `name`. Useful
    /// for asserting things like "we made exactly N getMultipleAccounts
    /// calls".
    pub async fn method_call_count(&self, name: &str) -> usize {
        self.server
            .received_requests()
            .await
            .map(|reqs| {
                reqs.iter()
                    .filter(|r| {
                        serde_json::from_slice::<Value>(&r.body)
                            .ok()
                            .and_then(|v| {
                                v.get("method").and_then(|m| m.as_str()).map(String::from)
                            })
                            .as_deref()
                            == Some(name)
                    })
                    .count()
            })
            .unwrap_or(0)
    }
}

/// A single account-info value as the RPC client expects, with `data`
/// base64-encoded.
pub fn account_value(owner: &Pubkey, data: &[u8], lamports: u64) -> Value {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    json!({
        "data": [encoded, "base64"],
        "executable": false,
        "lamports": lamports,
        "owner": owner.to_string(),
        "rentEpoch": 18446744073709551615u64,
        "space": data.len(),
    })
}

/// Bincode-serialized `UpgradeableLoaderState::Program { programdata_address }`.
/// 4-byte enum tag (2) + 32-byte pubkey = 36 bytes.
pub fn program_account_bytes(program_data_pda: &Pubkey) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&program_data_pda.to_bytes());
    out
}

/// Bincode-serialized `UpgradeableLoaderState::ProgramData { slot, authority }`
/// followed by the executable bytecode. 4 + 8 + 1 + 32 byte header (45)
/// when authority is `Some`, plus `bytecode`.
pub fn program_data_account_bytes(
    slot: u64,
    authority: Option<&Pubkey>,
    bytecode: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(45 + bytecode.len());
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&slot.to_le_bytes());
    match authority {
        Some(a) => {
            out.push(1);
            out.extend_from_slice(&a.to_bytes());
        }
        None => out.push(0),
    }
    out.extend_from_slice(bytecode);
    out
}

/// Mirror of `onchain::state::compute_program_hash`: sha256 of the
/// bytes with trailing zeros stripped, hex-encoded. Tests use this to
/// predict what the sweep will write to `program_state.on_chain_hash`.
pub fn compute_program_hash(data: &[u8]) -> String {
    let trimmed = match data.iter().rposition(|&b| b != 0) {
        Some(i) => &data[..=i],
        None => &[][..],
    };
    let mut hasher = Sha256::new();
    hasher.update(trimmed);
    hex::encode(hasher.finalize())
}

/// Derives the program-data PDA for a given program (mirrors what the
/// BPF loader does).
pub fn program_data_pda(program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[program.as_ref()], &bpf_loader_upgradeable::id()).0
}

/// Hand-rolled Borsh encoding of `OtterBuildParams` with an 8-byte
/// Anchor discriminator prefix. We can't use `borsh::to_vec` because
/// the struct's `bump` field is private to the crate.
///
/// Layout (after the 8 discriminator bytes):
///   address: 32 bytes
///   signer:  32 bytes
///   version: u32(len, LE) + utf8
///   git_url: u32(len, LE) + utf8
///   commit:  u32(len, LE) + utf8
///   args:    u32(len, LE) + (u32(len) + utf8) per element
///   deployed_slot: u64 LE
///   bump:    u8
pub fn encode_otter_pda(
    address: &Pubkey,
    signer: &Pubkey,
    version: &str,
    git_url: &str,
    commit: &str,
    args: &[&str],
    deployed_slot: u64,
) -> Vec<u8> {
    let mut out = vec![0u8; 8];
    out.extend_from_slice(&address.to_bytes());
    out.extend_from_slice(&signer.to_bytes());
    write_str(&mut out, version);
    write_str(&mut out, git_url);
    write_str(&mut out, commit);
    out.extend_from_slice(&(args.len() as u32).to_le_bytes());
    for a in args {
        write_str(&mut out, a);
    }
    out.extend_from_slice(&deployed_slot.to_le_bytes());
    out.push(255); // bump
    out
}

pub fn otter_verify_pda(signer: &Pubkey, program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[b"otter_verify", signer.as_ref(), program.as_ref()],
        &OTTER_VERIFY_PROGRAM_ID,
    )
    .0
}

/// Mocks a deployed program with an Otter Verify PDA signed by its authority.
pub async fn build_pda(rpc: &MockRpc, args: &[&str]) -> OtterBuildParams {
    let program = Pubkey::new_unique();
    let authority = Pubkey::new_unique();
    let program_data = program_data_pda(&program);
    rpc.expect_get_multiple_accounts_for(
        &[program],
        vec![Some(account_value(
            &bpf_loader_upgradeable::ID,
            &program_account_bytes(&program_data),
            1_000_000,
        ))],
    )
    .await;
    rpc.expect_get_multiple_accounts_for(
        &[program_data],
        vec![Some(account_value(
            &bpf_loader_upgradeable::ID,
            &program_data_account_bytes(0, Some(&authority), b"deployed program"),
            1_000_000,
        ))],
    )
    .await;
    rpc.expect_get_account_info_for(
        &program_data,
        Some(account_value(
            &bpf_loader_upgradeable::ID,
            &program_data_account_bytes(0, Some(&authority), b"deployed program"),
            1_000_000,
        )),
    )
    .await;
    let pda = otter_verify_pda(&authority, &program);
    let bytes = encode_otter_pda(
        &program,
        &authority,
        "",
        "https://github.com/example/program",
        "0123456789012345678901234567890123456789",
        args,
        0,
    );
    rpc.expect_get_account_info_for(
        &pda,
        Some(account_value(&OTTER_VERIFY_PROGRAM_ID, &bytes, 1_000_000)),
    )
    .await;
    borsh::from_slice(&bytes[8..]).unwrap()
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}
