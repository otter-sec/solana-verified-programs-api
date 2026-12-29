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

New hosted verifies accept PDA `--base-image` / `-b` from `solanafoundation/*` or `quay.io/ottersec/anchor`. `solana-verifiable-build` refs must match the pinned verifier `IMAGE_MAP` (known tag and/or approved digest) and are stored as `@sha256:…`; unknown tags, unknown digests, and tag/digest mismatches are rejected. Other trusted org images are accepted as given. The optional `docker.io/` prefix is supported for Hub images. Other registries/images are rejected before insert; omitting the image keeps the verifier's default. Existing verification status is left unchanged — historical rows are not untrusted by image.

The digest allowlist is generated from the `IMAGE_MAP` in the release pinned by `install-verify.sh`. Run `python3 scripts/update_build_images.py` when updating that release, and review the resulting digest changes. CI runs `python3 scripts/update_build_images.py --check`. The sweep skips PDAs that still request a disallowed image.

Each verification build retains at most 10 MB of stdout/stderr combined, keeping the tail so failure logs still include the usual cause of a failed build. After the cap, the API keeps draining both pipes and discards earlier output so the child cannot block on a full buffer. Discarding any output fails the build (even on exit 0). Failure logs redact the configured RPC URL, and log persistence is capped at 30 seconds.

Each `solana-verify` run (clone, image pull, dependency fetch and compilation) has a wall-clock limit of `BUILD_TIMEOUT_SECONDS` (default 45 minutes). It runs in its own process group in `/tmp/solana-verify/jobs/<build id>` (`--current-dir`). On timeout or cancellation the whole group is killed with SIGKILL, and the build fails with partial logs even if they contain matching hashes. After every build (and after its failure logs are saved), containers that mount its directory are removed with `docker rm -f` and the directory is deleted, within 2 minutes; anything left is removed by the periodic cleanup. Every 5 minutes the API also removes build directories older than the timeout plus 5 minutes, containers that mount a missing or expired build directory, and failed-build logs (files and `build_logs` rows) older than `LOG_RETENTION_DAYS` (default 30). `/tmp/solana-verify` must be visible to the Docker daemon at the same path.

Build containers get CPU and memory limits from `SVB_DOCKER_CPU_LIMIT` and `SVB_DOCKER_MEMORY_LIMIT`. PID limits and disk quotas for `/tmp/solana-verify`, `/logs` and the Docker data root are deployment controls.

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
