# Equator Finance: Smart Contracts (`equator-contracts`)

> **What is Equator Finance?**  
> Equator Finance is a decentralized B2B FX Forward Protocol built on Stellar (Soroban) for emerging markets. It allows corporate importers and OTC liquidity desks to trustlessly lock in future exchange rates using USDC-settled Non-Deliverable Forwards (NDFs), while routing idle collateral into decentralized yield venues to significantly offset hedging costs.
>
> **Role of this repository:** This repository contains the Rust smart contracts that serve as the protocol's core settlement engine, managing collateral escrow, oracle rate evaluation, and automated yield routing on Soroban.

📖 **Central Protocol Overview:** For the master architecture, protocol vision, and multi-repo roadmap, see the [Equator Finance Master Readme](https://github.com/Equator-Finance/.github).

---

## 🎯 Repository Scope & Overview

`equator-contracts` provides a suite of audited, non-custodial WebAssembly (WASM) smart contracts that govern the entire lifecycle of B2B Non-Deliverable Forwards (NDFs).

### Key Responsibilities:
* **Escrow Engine:** Trustless dual-sided margin locking in USDC.
* **NDF Settlement Logic:** Automated P&L calculation based on oracle exchange rates at maturity.
* **Yield Rehypothecation:** Safe routing of idle collateral into approved money market lending pools with a strict settlement-first priority waterfall.
* **Risk Engine:** Automated margin call triggers and liquidation parameters.

---

## 🏗 Smart Contract Architecture

The on-chain contracts are architected using modular Rust crates compiled to WebAssembly target `wasm32-unknown-unknown`.

```mermaid
graph TD
    subgraph Soroban Runtime ["Soroban Smart Contract Environment"]
        Vault["contracts/escrow\n(NDF Escrow State Machine)"]
        Storage["Soroban Storage Layer\n(Instance / Persistent Data)"]
        OracleMod["contracts/oracle_adapter\n(Price Feed Interface)"]
        YieldMod["contracts/yield_adapter\n(Strategy Interface)"]
    end

    subgraph External Protocols ["External On-Chain Contracts"]
        USDC["Circle USDC Contract (Stellar SAC)"]
        Oracles["Pyth / Reflector Oracle Feeds"]
        YieldPools["Money Market Yield Pools"]
    end

    Vault <-->|Read / Write State| Storage
    Vault <-->|Transfer / Lock Collateral| USDC
    Vault <-->|Fetch Maturity FX Rate| OracleMod
    OracleMod <-->|Read Feed Data| Oracles
    Vault <-->|Deposit / Redeem Collateral| YieldMod
    YieldMod <-->|Supply / Withdraw USDC| YieldPools
```

### On-Chain Storage Model (Soroban)
Soroban uses 3 distinct storage lifetimes. `equator-contracts` optimizes gas and state rent by assigning data according to access frequency:
1. **Instance Storage:** Contract config parameters, admin address, oracle feed addresses, allowed yield strategy pointers.
2. **Persistent Storage:** Active `ForwardContract` records and `MarginAccount` balances. Renewed upon interaction to prevent storage expiration.
3. **Temporary Storage:** Short-lived RFQ match nonces and temporary authorization signatures.

---

## 📒 Escrow Contract Reference (`contracts/escrow`)

### Events (for indexers)

Every state transition publishes one event. The topic is `(Symbol, contract_id: u64)` and the data is the full `ForwardContract` after the transition, so one decoder handles all four events.

| Topic symbol | Emitted by | `status` in the data |
| --- | --- | --- |
| `created` | `create_forward` | `Created` |
| `activated` | `fund_desk_margin` | `Active` |
| `settled` | `settle_forward` | `Settled` (with `settlement_rate`, `payout_importer`, `payout_desk`) |
| `cancelled` | `cancel_forward` | `Cancelled` (the importer margin has been refunded) |

### Configuration (admin)

The contract is configured by its constructor, `__constructor(admin, usdc_token, oracle)`, which runs exactly once as part of the deploy transaction and stores the values in instance storage. Because setup is atomic with deployment, it cannot be front-run, and the host rejects any later call to `__constructor`. `create_forward` reads the USDC token and the oracle from this configuration instead of taking them as arguments, and rejects any `currency_pair` that is not allowlisted. `settle_forward` requires the currently configured oracle, so rotating the oracle also applies to forwards created before the rotation.

Deploy with the constructor arguments, then allowlist at least one pair (no pair is allowlisted by default, so `create_forward` fails until one is):

```bash
stellar contract deploy --wasm target/wasm32v1-none/release/equator_escrow.wasm \
  --source <deployer> --network testnet \
  -- --admin <ADMIN> --usdc_token <USDC_SAC> --oracle <ORACLE>
stellar contract invoke --id <ESCROW> --source <ADMIN> --network testnet \
  -- set_currency_pair --currency_pair NGN/USD --supported true
```

| Function | Auth | Event topic | Event data |
| --- | --- | --- | --- |
| `__constructor(admin, usdc_token, oracle)` | none (deploy only) | `(init,)` | `(admin, usdc_token, oracle)` |
| `set_oracle(oracle)` | admin | `(oracle,)` | `oracle` |
| `set_currency_pair(pair, supported)` | admin | `(pair, pair)` | `supported: bool` |
| `set_admin(new_admin)` | admin | `(admin,)` | `new_admin` |

Read-only: `get_admin`, `get_usdc_token`, `get_oracle`, `is_supported_pair(pair)`. Indexers should only decode events whose first topic is one of the four lifecycle symbols above as `ForwardContract`.

### Settlement math and rounding

`P&L delta = notional_usd * (settlement_rate - strike_rate) / strike_rate`. The importer receives `importer_margin + delta`, clamped to `[0, total collateral]`. The desk receives the rest, so the two payouts always add up to the collateral held.

* **Rounding:** the delta is rounded toward negative infinity (floor) for both gains and losses. The importer's share is never rounded up, and the remainder (at most 1 stroop) goes to the desk.
* **Bounds:** `create_forward` requires `0 < notional_usd <= 10^18` stroops and `0 < strike_rate <= 10^18`. `settle_forward` rejects a settlement rate of 0 or outside `[strike / 10, strike * 10]`. Within these bounds the intermediate product cannot overflow an `i128`, and checked arithmetic is used as a backstop.

### Storage TTL and restoring archived entries

Persistent entries are archived when their TTL lapses. The escrow contract extends:

* each forward, and the contract instance, to cover maturity plus 30 days, on every read or write of that forward (settled and cancelled forwards keep 30 days, for indexers);
* the forward counter, on every `create_forward`;
* the contract instance by at least 30 days on every call.

Extensions are capped at the network's maximum TTL. An entry is only topped up when it has less than a day of its target left. A forward whose maturity is further away than the maximum TTL must be touched (for example with `get_forward` in a submitted transaction) before its TTL runs out.

The contract cannot extend entries it does not own, such as the escrow's USDC balance in the token contract (which the token contract keeps for 30 days after each use). If an entry was archived, restore it before invoking. `stellar contract invoke` simulates the call, detects archived entries and submits a `RestoreFootprint` operation first. To restore manually:

```bash
stellar contract restore --id <ESCROW_CONTRACT_ID> --key-xdr <ENTRY_KEY_XDR> --network testnet --source <ACCOUNT>
```

Then retry the call. Restoring only pays rent; it does not change the entry's data.

---

## 🛠 Project Structure (Target)

```text
equator-contracts/
├── contracts/
│   ├── escrow/             # Core NDF state machine & settlement engine
│   ├── yield_adapter/      # Modular deposit/withdrawal yield strategy
│   └── oracle_adapter/    # Interface for Pyth, Reflector, & RedStone feeds
├── Cargo.toml
├── Makefile                # Build, test, and deployment scripts
└── README.md
```

---

## 🚀 Development Phases

### Phase 1: Core NDF Escrow & Settlement Engine
* **Goal:** Deliver a secure, bilateral USDC-settled NDF contract without external protocol dependencies.
* **Key Tasks & Deliverables:**
  * **Data Structures:** ✅ `ForwardContract`, `ContractStatus` and the `DataKey` config keys (admin, USDC token, oracle, allowlisted pairs).
  * **Escrow Methods:** ✅ `create_forward()`, `fund_desk_margin()`, `settle_forward()` and `cancel_forward()`, plus the admin setters `set_currency_pair()`, `set_oracle()` and `set_admin()`. Deployed to testnet as `CASEFKAL7EM4KTACG65TYCSGTZ3X3J7YDZR5J4236DW3BWWGTTSHSFHY`.
  * **Oracle Interface:** Build basic rate-fetching interface connected to Soroban price feeds.
  * **Testing:** 100% test coverage using Cargo unit tests and Soroban environment mock testing.

### Phase 2: Yield Rehypothecation Module (Yield Strategy Adapter)
* **Goal:** Turn idle escrow collateral into a yield-generating asset to offset corporate hedging costs.
* **Key Tasks & Deliverables:**
  * **Yield Strategy Interface:** Create a modular `YieldAdapter` trait for non-custodial deposits.
  * **Money Market Integration:** Implement deposit/withdraw calls to on-chain yield venues.
  * **Capital Reserve Buffer:** Enforce a hardcoded split (e.g. 80% deposited, 20% liquid reserve).
  * **Priority Waterfall:** Ensure contract maturity calls trigger instant recall of funds from yield venues before calculating payouts.

### Phase 3: Risk Parameters & Automated Variation Margin (VM)
* **Goal:** Protect counterparties against extreme market crashes before contract maturity.
* **Key Tasks & Deliverables:**
  * **Variation Margin Engine:** Implement functions to track position health against live oracle feeds.
  * **Liquidation Triggers:** Automated default execution if a party fails to meet a margin call threshold.
  * **Multi-Oracle Aggregator:** Redundant price feed fetching with staleness checks and deviation boundaries.
  * **Protocol Fee Collector:** Deduct basis-point protocol fees on settlement or yield splits.
