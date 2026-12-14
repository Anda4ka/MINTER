# Thirdweb fixtures — provenance format (Phase 3B)

Status: **deterministic local fixtures only**. No verified production
fixture has been provided, so Thirdweb LIVE execution stays disabled with
the typed blocker `MissingVerifiedFixture` (prompt §5 fixture gate).

## What a fixture file contains

Each `*.json` fixture describes ONE deterministic detection case:

| Field | Meaning |
|---|---|
| `name` | Human label for test output |
| `kind` | `erc721` / `erc1155` / `erc20` drop flavor |
| `claimSignature` | Canonical claim function signature the table knows |
| `claimSelectorHex` | `0x` + first 4 bytes of keccak(claimSignature) |
| `bytecodeSelectorsHex` | Selector set a matching contract must embed (PUSH4) |
| `claimCondition` | Sanitized claim-condition shape: price/currency/limits/merkle root kind |
| `allowlist` | `none` / `merkle` (proof type the condition implies) |
| `currencyZero` | Whether claims price in native coin |

## Provenance rules

- Fixtures are **redacted**: no private keys, no wallet-bound proofs, no
  full production calldata, no endpoint URLs beyond public chain reads.
- A fixture may be promoted to "verified" only with ALL of: verified ABI
  subset or bytecode hash from an explorer, read responses for claim
  conditions, a redacted successful tx + receipt, an exact
  calldata/value parity test, and a failure fixture (inactive / invalid
  proof / schema mismatch). Until then every LIVE path fails closed.

## Current fixtures

- `drop_erc721_local.json` — locally generated selector table for the
  canonical `claim(address,uint256,uint256,address,uint256,((address,uint256)[],bytes32[]),bytes32)`
  shape; numbers are deterministic placeholders, not from a live drop.
- `drop_erc1155_local.json` — same for the ERC-1155 claim shape.
