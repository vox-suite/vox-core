# Kram storage and deployment

## Enable writes

The API needs a public ML-KEM-768 key. Keep the raw private key in protected recovery storage outside the repository, database, CI and API host. Back it up before accepting live entries. Losing the private key loses recovery of the corresponding entries. Use the existing public key when one has already been issued.

For a **new** installation, run the generator on a trusted offline machine with dependencies already available. It creates a new file exclusively and uses mode 0600 on Unix. Standard output contains only a public configuration assignment.

```sh
umask 077
cargo run --offline --locked --example kram_keygen -- /path/to/new/recovery.mlkem768 > public.env
```

Use the base64 value as the deployment variable `VOX_KRAM_PUBLIC_KEY` for the Oracle workflow, or add the assignment to the service's `core.env` and restart Core. Only the public value goes to Core. A missing key disables Kram writes with HTTP 503. Invalid configured keys fail startup. Core provisions the encrypted resource through StorageHost at startup. A new public key applies to subsequent entries. Retain previous recovery keys indexed by SHA-256 of their raw public key bytes.

## Record one action

Send an authenticated POST to `/v1/connector-accounts/kram`. Derive identity from the authenticated session. Example request

```json
{
  "operation_id": "87d259bf-8b61-48f1-8f6c-beaae56af093",
  "occurred_at": "2027-01-01T16:20:00Z",
  "time_zone": "Asia/Kolkata",
  "source": "android_widget",
  "kind": "reading.pages",
  "book": "Siddhartha",
  "amount": 12,
  "unit": "page",
  "why": "A quieter end to the day"
}
```

Sources are android, android_widget, mac and mac_widget. Allowed kinds are pushups (rep), reading.pages (page), reading.finished (required book), reading.day, custom.once, custom.amount (unit required) and custom.duration (minute). All custom kinds require activity. All reading kinds accept book. Every kind accepts why. Counts are positive whole numbers except custom amounts, which accept up to three decimal places. Core derives local_date from the supplied instant and IANA zone. Distinct local reading dates preserve the information needed for consecutive days. No total or streak is returned.

HTTP 200 with `{"ok":true}` confirms storage. Replay a lost acknowledgment with the exact same payload. Reusing an operation UUID with different content returns 409. The receipt stores a keyed fingerprint of the normalized request scoped to the owner and operation. Its key derives from the existing connector secret, independently of the ML-KEM public key. Keep the connector secret stable during retries. GET is unavailable.

## Storage boundary

The client sends the request over the configured HTTPS connection. Core sees the plaintext for validation, then encrypts before storage. This protection covers the database payload. Account and operation IDs, storage timestamps, key IDs, ciphertext lengths and receipts remain metadata. Pending jobs use the device's separate local encryption until acknowledgment.

Schema v1 uses an independent random 32-byte data key for each AES-256-GCM entry. AWS-LC encapsulates a new shared secret under the ML-KEM-768 public key. HKDF-SHA256 derives a wrapping key using the authenticated context as salt and `vox.kram.wrap.v1` as info. A second AES-256-GCM operation wraps the data key. Both use the UTF-8 context `vox.kram.v1:{tenant_uuid}:{operation_uuid}:{key_id}` as associated data. The key ID is lowercase hex SHA-256 of the raw public key. The kem field is standard base64 of the encapsulation. The wrapped_key and ciphertext fields are standard base64 of a 12-byte nonce, sealed bytes and 16-byte tag. The test-only recovery routine in src/kram/envelope.rs verifies key serialization and round trips. There is no decryption endpoint.

## Verification

Run `cargo test --locked --lib --bin connector-api` for normal tests. Against isolated migrated PostgreSQL, set VOX_TEST_ADMIN_URL and VOX_TEST_RUNTIME_URL, then run `cargo test --locked --lib --bin connector-api kram -- --include-ignored`. The tests use disposable keys and accounts. They cover duplicate requests, mismatched requests, cross-account binding, revoked access, storage confidentiality, recovery, missing authentication and the absence of a history endpoint.
