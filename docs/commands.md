# Account, PDA, Program ELF, IDL, Send, Write Buffer

## Account

Fetch and decode a Solana account (`account` or alias `acc`):

```bash
sonar account <PUBKEY> --rpc-url https://api.mainnet-beta.solana.com
sonar acc <PUBKEY> --rpc-url <RPC_URL>

# Output raw account data as base64 JSON (skip all decoding)
sonar account <PUBKEY> --rpc-url <RPC_URL> --raw

# Load local IDLs first, then fallback to on-chain fetch.
# Files are matched by name (<PROGRAM_ID>.json) or by the `address` field
# declared inside them, so arbitrarily-named IDL files work too.
sonar account <PUBKEY> --rpc-url <RPC_URL> --idl-dir /path/to/idls
```

Decoded types: BPF upgradeable, Address Lookup Table, SPL Token/Token-2022, Anchor IDL; optional Metaplex metadata enrichment.

## Historical Account Queries

Use `--at-slot <SLOT>` with a Helius RPC endpoint that supports Historical Accounts:

```bash
sonar account <PUBKEY> --at-slot 469732029 --rpc-url <HELIUS_RPC_URL>
sonar account <PUBKEY> --at-slot 469732029 --rpc-url <HELIUS_RPC_URL> --raw
sonar program-elf <PROGRAM_ID> --at-slot 469732029 --rpc-url <HELIUS_RPC_URL> -o old.so
sonar idl fetch <PROGRAM_ID> --at-slot 469732029 --rpc-url <HELIUS_RPC_URL> -o ./old-idls
```

- Queries return account state at the **end of the slot**.
- Historical reads use `clamp(logical cores × 2, 4, 16)` concurrent requests
  and at most 80 requests/second, shared across historical providers and batches
  in one process. Fallback and retry requests count toward the same limits.
  `RUST_LOG=debug` shows the selected concurrency.
- `account` requires a pubkey in historical mode; file/stdin input is rejected.
  Metadata and on-chain IDL requests use the same slot. Explicit local IDLs
  remain user overrides.
- `program-elf` reads both Program and ProgramData at the selected slot.
  Direct ProgramData/Buffer input and hash verification also support this option.
- `idl fetch` reads the historical on-chain IDL, not a historical off-chain IDL.
  A missing account remains not found; no current IDL is substituted.
  Without `-o`, output goes under `historical/<SLOT>/` within the normal
  output directory, so current IDLs are not overwritten.
- An endpoint that does not implement Historical Accounts returns a concise
  error explaining that `--at-slot` needs a Helius endpoint with this feature.
  This does not trigger current-state fallback.
- When the API explicitly reports that account history is not tracked,
  Sonar reads current state and warns. Other RPC failures remain errors.
  A historical `null` is not replaced with current state.
- Unlike simulation, account inspection does not construct Clock or use VM
  SlotHashes defaults: unsupported Sysvars use current-state fallback.
- `idl sync`, `idl address`, `replay`, and `send` do not accept this option.

## PDA

Derive a Program Derived Address from seeds:

Seed types: `string` (`str`), `pubkey` (`pk`), `bool`, `u8`, `u16`, `u32`, `u64`, `u128`, `i8`, `i16`, `i32`, `i64`, `i128`, `bytes` (`hex`).

```bash
sonar pda <PROGRAM_ID> string:hello pubkey:<PUBKEY>

# Numeric seeds (little-endian)
sonar pda <PROGRAM_ID> string:position u64:42 u8:7

# Bool, signed integers, and raw bytes
sonar pda <PROGRAM_ID> bool:true i64:-1 bytes:deadbeef
```

## Program ELF

Get raw program data (ELF bytecode) from an upgradeable Program / ProgramData / Buffer account.
You must explicitly choose one output mode: `-o` (use `-o -` for stdout) or `--verify-sha256`.

```bash
# Save to file
sonar program-elf <PROGRAM_ID> --rpc-url <RPC_URL> -o program.so

# Stream raw bytes to stdout with Unix-style dash output target
sonar program-elf <PROGRAM_ID> --rpc-url <RPC_URL> -o - | shasum -a 256

# Verify SHA256 hash
sonar program-elf <PROGRAM_ID> --rpc-url <RPC_URL> --verify-sha256 <HEX_HASH>

# Fetch from a ProgramData account directly
sonar program-elf <PROGRAM_DATA_ADDRESS> --rpc-url <RPC_URL> -o program.so

# Fetch from a Buffer account directly (auto-detected)
sonar program-elf <BUFFER_ADDRESS> --rpc-url <RPC_URL> -o buffer.so
```

## IDL

Manage Anchor IDLs (fetch/sync/address). `idl fetch` and `idl sync` always exit 0, even when some programs fail. stdout contains only successfully written file paths; failure details and a summary go to stderr. Use `--json` to get per-program status for programmatic consumption.

```bash
# Fetch one IDL
sonar idl fetch <PROGRAM_ID> --rpc-url <RPC_URL>

# Fetch multiple IDLs
sonar idl fetch <PROGRAM_ID_1> <PROGRAM_ID_2> --rpc-url <RPC_URL> -o ./idls/

# Sync using an existing IDL directory (scan `<PUBKEY>.json` names)
sonar idl sync ./idls/ --rpc-url <RPC_URL>

# Sync one IDL by filename
sonar idl sync ./idls/<PROGRAM_ID>.json --rpc-url <RPC_URL>

# Derive Anchor IDL account address for a program
sonar idl address <PROGRAM_ID>
```

## Send

Send a signed transaction to the network. Outputs the transaction signature and an explorer URL. The explorer URL infers the cluster from `--rpc-url` (devnet/testnet get `?cluster=devnet` or `?cluster=testnet`; mainnet and unrecognized RPCs use the default mainnet view):

```bash
sonar send <SIGNED_TX> --rpc-url <RPC_URL>

# Devnet / testnet: explorer link includes cluster param
sonar send <SIGNED_TX> --rpc-url https://api.devnet.solana.com

# Skip preflight checks
sonar send <SIGNED_TX> --rpc-url <RPC_URL> --skip-preflight

# Wait for confirmation (default: confirmed, 30s timeout)
sonar send <SIGNED_TX> --rpc-url <RPC_URL> --wait

# Wait with custom commitment/timeout
sonar send <SIGNED_TX> --rpc-url <RPC_URL> --wait --wait-commitment finalized --wait-timeout-secs 60
```

## Write Buffer

Upload a program ELF into a BPF Loader Upgradeable buffer account, ready for a
later deploy or upgrade. Behaves like `solana program write-buffer`, but every
transaction uses the [v1 format](transaction-formats.md#v1-simd-0385) (SIMD-0385).

```bash
# Create a buffer (fresh keypair) and write the program; prints `Buffer: <ADDRESS>`
sonar write-buffer target/deploy/my_program.so --rpc-url https://api.devnet.solana.com

# Choose the buffer keypair and a separate buffer authority
sonar write-buffer program.so --buffer buffer-keypair.json --buffer-authority authority.json

# Resume an interrupted write: only chunks that differ on-chain are rewritten
sonar write-buffer program.so --buffer <BUFFER_ADDRESS>

# Reserve room for a larger future program, and pay a priority fee
sonar write-buffer program.so --max-len 400000 --priority-fee 10000
```

Why v1 is faster: a v1 transaction may be 4096 bytes instead of legacy's 1232.
The loader still caps each instruction's data at 1232 bytes, so one `Write`
carries at most 1216 program bytes in either format, but a v1 transaction holds
three full `Write` instructions (about 3.6 KB) where a legacy transaction holds
one (about 1 KB). A program therefore needs roughly a quarter of the
transactions, which are sent in parallel and confirmed together.

| Option | Default | Meaning |
|--------|---------|---------|
| `-k, --keypair` | `~/.config/solana/id.json` (`SONAR_KEYPAIR`) | Default signer: fee payer and buffer authority unless overridden |
| `--fee-payer` | `--keypair` | Fee payer keypair file |
| `--buffer` | new keypair | Buffer keypair file, or the address of an existing buffer to resume |
| `--buffer-authority` | `--keypair` | Buffer authority keypair file |
| `--max-len` | program size | Program data capacity of a new buffer |
| `--priority-fee` | none | Total priority fee per transaction, in lamports (v1 header field) |
| `--with-compute-unit-price` | none | Compute unit price in micro-lamports, converted to the v1 total priority fee |
| `--compute-unit-limit` | `10000` | Compute unit limit per transaction (each `Write` costs 2,370) |
| `--max-sign-attempts` | `5` | Times unconfirmed transactions are re-signed after their blockhash expires |
| `--use-rpc` | off | Skip TPU QUIC and send writes via RPC |
| `--skip-fee-check` | off | Send even if the fee payer balance looks too low |

Notes:

- The buffer is created and initialized first; writes start only once that
  transaction is confirmed. An existing buffer must be owned by the loader, have
  the given authority, and be large enough for the program; its rent is topped up
  if it fell below the rent-exempt minimum.
- If a run fails part-way, the error names the buffer address; rerun with
  `--buffer <ADDRESS>` and the authority to finish (the buffer keypair is not
  needed once the account exists).
- v1 header fields default to their minimum, so every transaction sets the
  compute unit limit and a loaded accounts data size limit sized to the buffer.
- By default, Sonar polls RPC for current and upcoming leaders during upload.
  It sends writes to their TPU addresses in parallel and reuses QUIC connections
  while the addresses are in the leader window. Like the Solana CLI, Sonar
  checks the TLS handshake signature but does not match the server certificate
  to a leader identity from RPC. Sonar uses RPC to create or fund the buffer,
  check confirmation, and send writes that no TPU acknowledged. A QUIC
  acknowledgment does not mean the transaction landed. Sonar resends
  unconfirmed writes via RPC.
- The cluster must support v1 transactions (SIMD-0385), including the RPC
  endpoint used to submit fallback transactions.
- The file must start with the ELF magic; full SBF verification is left to the
  deploy step, which the loader performs on-chain.
- `--json` prints `buffer`, `buffer_authority`, `program_len`, `max_len`,
  `created`, `chunk_size`, `write_instructions`, `write_transactions`, and
  `skipped_chunks`, and `elapsed_secs`.
