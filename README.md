# Solana Verified Programs API

This is a hosted wrapper over [solana-verifiable-build](https://github.com/solana-foundation/solana-verifiable-build/).

## API Endpoints

### Verification

#### Asynchronous Verification
Submit a program for asynchronous verification:

```bash
curl -X POST https://verify.osec.io/verify \
  -H "Content-Type: application/json" \
  -d '{
    "repository": "https://github.com/your-org/your-program",
    "program_id": "PhoeNiXZ8ByJGLkxNfZRnkUfjvmuYqLR89jjFHGqdXY",
    "commit_hash": "abc123...",
    "lib_name": "your_program"
  }'
```

#### Synchronous Verification (Legacy)
To verify a program, simply  add `--remote` to your verification arguments:

```bash
solana-verify verify-from-repo --remote -um --program-id PhoeNiXZ8ByJGLkxNfZRnkUfjvmuYqLR89jjFHGqdXY https://github.com/Ellipsis-Labs/phoenix-v1
```

#### Verification with Specific Signer
Submit verification with a specific signer:

```bash
curl -X POST https://verify.osec.io/verify-with-signer \
  -H "Content-Type: application/json" \
  -d '{
    "signer": "9VWiUUhgNoRwTH5NVehYJEDwcotwYX3VgW4MChiHPAqU",
    "program_id": "PhoeNiXZ8ByJGLkxNfZRnkUfjvmuYqLR89jjFHGqdXY"
  }'
```

### Status Checking

#### Program Verification Status
Check the verification status of a specific program:

```bash
curl https://verify.osec.io/status/PhoeNiXZ8ByJGLkxNfZRnkUfjvmuYqLR89jjFHGqdXY | jq
```

Response format:
```json
{
  "is_verified": true,
  "message": "On chain program verified",
  "on_chain_hash": "5bdb733d10c170fbe08912d258bca0bd15dc52ae4919b7db162f44fa0608516b",
  "executable_hash": "5bdb733d10c170fbe08912d258bca0bd15dc52ae4919b7db162f44fa0608516b",
  "last_verified_at": "2024-02-06T11:36:03.547955",
  "repo_url": "https://github.com/Squads-Protocol/v4/commit/3742e5521a3e833f24a4c6bc024dd1aa5385d010"
}
```

#### Job Status
Check the status of an asynchronous verification job:

```bash
curl https://verify.osec.io/job/f65e0e70-d258-4091-94c1-c039de3734fc | jq
```

#### Build Logs
Retrieve build logs for a program verification:

```bash
curl https://verify.osec.io/logs/f65e0e70-d258-4091-94c1-c039de3734fc | jq
```

### Verified Programs Lists

#### Get All Verified Programs
```bash
curl https://verify.osec.io/verified-programs | jq
```

#### Get Verified Programs (Paginated)
```bash
curl https://verify.osec.io/verified-programs/1 | jq
```

#### Get Verified Programs Status
```bash
curl https://verify.osec.io/verified-programs-status | jq
```

#### Resolve Executable Hash
Content-addressed lookup. Given an executable hash, returns every completed build that produced it, with a `matches_deployed` flag indicating whether that hash is what's currently deployed on its program.
```bash
curl https://verify.osec.io/resolve-hash/29e7713aa3c48e242e2847bc031fe2a03eb61aae5ecaec8728131e16934de465 | jq
```

### Rate Limits

- **Verification endpoints**: 5 requests/second globally, 1 request per 30 seconds per IP
- **Status/query endpoints**: 10,000 requests/second globally, ~100 requests/second per IP (burst 200)
- **Webhook endpoints** (`/pda`, `/unverify`): not rate limited; require a valid `AUTHORIZATION` header instead

### Security

Each verification build retains at most 10 MiB of stdout/stderr combined. After the cap, the API keeps draining both pipes and discards the rest. Discarding any output fails the build, even on exit 0. Failure logs redact the configured RPC URL, and saving those logs has a 30-second timeout.

Each API instance admits at most two verification jobs across synchronous requests, asynchronous requests, PDA events, and sweep re-verification. Verification requests that need a new build receive HTTP 503 when capacity is full; there is no in-memory waiting queue. PDA and sweep re-verification stays pending for a later sweep when capacity is unavailable. Admitted jobs own their slot through insertion, execution, and finalization, so disconnecting an HTTP client does not cancel the job or free its slot. Successful and failed jobs both release their slot when finished.

Each `solana-verify` run has a 30-minute wall-clock limit. `solana-verify` runs in its own process group; when the limit is reached, or the build is abandoned for any other reason, the whole group (including `git` and the `docker` client) is killed with SIGKILL. Processes left in the group when `solana-verify` itself exits are killed the same way. A timed-out build then fails, even if partial output contains matching hashes. Partial logs are kept, with the RPC URL redacted, and the slot is released.

Killing the `docker` client does not stop a container that the Docker daemon has already started, so a timed-out build container can keep running after its slot is released. Build-container memory, CPU, disk quotas, container cleanup, and cleanup across API restarts require separate worker/deployment controls.

To mitigate against false verification results (`matches_deployed` being incorrect), program upgrades are listened for via a Helius webhook to keep `on_chain_hash` in sync. All programs are also fetched every ~5 minutes in case a webhook is missed or a program is closed.

## Otter Verify PDA Worker

The Otter Verify PDA Worker is a service that monitors and processes Program Derived Address (PDA) updates and creations from the Otter Verify program. It automatically updates the database with new PDAs and initiates verification jobs if needed.

### Setup Requirements

1. **Helius Webhook Configuration**
   - Set up a enhanced Helius webhook to monitor all transactions (Select Any in the transaction type filter).
   - Configure the webhook to listen to the Otter Verify program address: `verifycLy8mB96wd9wqq3WDXQwM4oU6r42Th37Db9fC`
   - The webhook should forward transactions to: `https://verify.osec.io/pda`

## Monitor Program upgrades

Monitor program upgrades, and unverify the program if it is upgraded.

### Setup

1. **Helius Webhook Configuration**
   - Set up a enhanced Helius webhook to monitor transactions of type `UPGRADE_PROGRAM_INSTRUCTION`.
   - Configure the webhook to listen to the BPF Loader program address: `BPFLoaderUpgradeab1e11111111111111111111111`
   - The webhook should forward transactions to: `https://verify.osec.io/unverify`

### Security

To ensure that only legitimate requests from our Helius webhook are processed, we add a secret key (defined in `.env`) as a authentication header in the webhook requests.

## Deployment

```bash
cp .env.example .env
# update values in .env
docker compose up --build
```

## Contact

For responsible disclosure of security issues or any other questions, please reach out to <contact@osec.io>
