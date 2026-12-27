#![cfg(test)]

extern crate std;

use super::*;
use crate::types::ContractStatus;
use soroban_sdk::testutils::{Address as _, Events as _, Ledger as _};
use soroban_sdk::{symbol_short, token, Address, Env, IntoVal, String};

#[test]
fn test_full_ndf_lifecycle() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let importer = Address::generate(&env);
    let desk = Address::generate(&env);
    let oracle = Address::generate(&env);

    // Register mock SAC token
    let sac = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let token_admin_client = token::StellarAssetClient::new(&env, &sac);
    let token_client = token::Client::new(&env, &sac);

    // Deploy the escrow; the constructor stores admin, token and oracle.
    let contract_id = env.register(EquatorEscrowContract, (&admin, &sac, &oracle));
    let client = EquatorEscrowContractClient::new(&env, &contract_id);

    let currency_pair = String::from_str(&env, "NGN/USD");
    client.set_currency_pair(&currency_pair, &true);

    // Mint initial balances (10,000 USDC each with 7 decimals)
    let initial_balance = 100_000_000_000_i128;
    token_admin_client.mint(&importer, &initial_balance);
    token_admin_client.mint(&desk, &initial_balance);

    let notional = 1_000_000_000_000_i128; // $100,000 notional
    let strike_rate = 1500_0000u128; // 1500 NGN/USD
    let importer_margin = 10_000_000_000_i128; // $1,000 collateral
    let desk_margin = 10_000_000_000_i128; // $1,000 collateral
    let maturity_time = env.ledger().timestamp() + 86400 * 90; // 90 days

    // 1. Importer creates forward contract
    let id = client.create_forward(
        &importer,
        &currency_pair,
        &notional,
        &strike_rate,
        &importer_margin,
        &maturity_time,
    );

    assert_eq!(id, 1u64);
    assert_eq!(
        token_client.balance(&importer),
        initial_balance - importer_margin
    );
    assert_eq!(token_client.balance(&contract_id), importer_margin);

    // 2. OTC Desk funds margin
    client.fund_desk_margin(&id, &desk, &desk_margin);
    // `events().all()` only holds the events of the last call, so read them first.
    let activated_events = env.events().all();
    assert_eq!(token_client.balance(&desk), initial_balance - desk_margin);
    assert_eq!(
        token_client.balance(&contract_id),
        importer_margin + desk_margin
    );

    let fwd = client.get_forward(&id).unwrap();
    assert_eq!(fwd.status, ContractStatus::Active);

    // Assert `activated` event was emitted for off-chain indexers
    let (activated_contract_id, activated_topics, _) = activated_events.last().unwrap();
    assert_eq!(activated_contract_id, contract_id);
    assert_eq!(
        activated_topics,
        (symbol_short!("activated"), id).into_val(&env)
    );

    // 3. Fast-forward ledger time to maturity
    env.ledger().with_mut(|li| li.timestamp = maturity_time + 1);

    // 4. Settle forward at maturity rate of 1650 NGN/USD (Naira depreciated -> Importer payout)
    let settlement_rate = 1650_0000u128;
    client.settle_forward(&id, &settlement_rate);
    let settled_events = env.events().all();

    let settled_fwd = client.get_forward(&id).unwrap();
    assert_eq!(settled_fwd.status, ContractStatus::Settled);
    assert_eq!(settled_fwd.settlement_rate, settlement_rate);

    // Assert that contract balance is drained back to parties
    assert_eq!(token_client.balance(&contract_id), 0);
    assert!(token_client.balance(&importer) > initial_balance - importer_margin);

    // Assert `settled` event was emitted for off-chain indexers
    let (settled_contract_id, settled_topics, _) = settled_events.last().unwrap();
    assert_eq!(settled_contract_id, contract_id);
    assert_eq!(
        settled_topics,
        (symbol_short!("settled"), id).into_val(&env)
    );
}

// ---- Shared setup for the #5, #7 and #9 tests ----

struct Setup {
    env: Env,
    escrow: Address,
    client: EquatorEscrowContractClient<'static>,
    token: token::Client<'static>,
    sac: Address,
    admin: Address,
    importer: Address,
    desk: Address,
    oracle: Address,
}

const MARGIN: i128 = 10_000_000_000;
const NOTIONAL: i128 = 1_000_000_000_000;
const STRIKE: u128 = 1500_0000;
const NINETY_DAYS: u64 = 86400 * 90;

fn setup() -> Setup {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let importer = Address::generate(&env);
    let desk = Address::generate(&env);
    let oracle = Address::generate(&env);
    let sac = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let escrow = env.register(EquatorEscrowContract, (&admin, &sac, &oracle));
    let client = EquatorEscrowContractClient::new(&env, &escrow);
    client.set_currency_pair(&String::from_str(&env, "NGN/USD"), &true);
    let minter = token::StellarAssetClient::new(&env, &sac);
    minter.mint(&importer, &(10 * MARGIN));
    minter.mint(&desk, &(10 * MARGIN));
    let token = token::Client::new(&env, &sac);
    Setup {
        env,
        escrow,
        client,
        token,
        sac,
        admin,
        importer,
        desk,
        oracle,
    }
}

fn create(s: &Setup, notional: i128, strike: u128, maturity_in: u64) -> u64 {
    s.client.create_forward(
        &s.importer,
        &String::from_str(&s.env, "NGN/USD"),
        &notional,
        &strike,
        &MARGIN,
        &(s.env.ledger().timestamp() + maturity_in),
    )
}

/// Forward lifecycle events published by the escrow contract in the last
/// contract call (token transfers and config events excluded). Since
/// soroban-sdk 22, `events().all()` only holds the last top-level call's
/// events, so read them straight after the call under test.
fn escrow_events(
    s: &Setup,
) -> std::vec::Vec<(
    soroban_sdk::Vec<soroban_sdk::Val>,
    crate::types::ForwardContract,
)> {
    s.env
        .events()
        .all()
        .iter()
        .filter(|(contract, _, _)| *contract == s.escrow)
        // Forward lifecycle events only; config events (init, pair, ...) carry other data.
        .filter_map(|(_, topics, data)| {
            <crate::types::ForwardContract as soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>::try_from_val(&s.env, &data)
                .ok()
                .map(|fwd| (topics, fwd))
        })
        .collect()
}

// ---- #7: events for every state transition ----

#[test]
fn test_events_for_each_state_transition() {
    let s = setup();
    let id = create(&s, NOTIONAL, STRIKE, NINETY_DAYS);
    let events = escrow_events(&s);
    assert_eq!(events.len(), 1, "create_forward emits exactly one event");
    assert_eq!(events[0].0, (symbol_short!("created"), id).into_val(&s.env));
    assert_eq!(events[0].1.status, ContractStatus::Created);
    assert_eq!(events[0].1.importer_margin, MARGIN);

    s.client.fund_desk_margin(&id, &s.desk, &MARGIN);
    let events = escrow_events(&s);
    assert_eq!(events.len(), 1, "fund_desk_margin emits exactly one event");
    assert_eq!(
        events[0].0,
        (symbol_short!("activated"), id).into_val(&s.env)
    );
    assert_eq!(events[0].1.status, ContractStatus::Active);

    s.env.ledger().with_mut(|li| li.timestamp += NINETY_DAYS);
    s.client.settle_forward(&id, &STRIKE);
    let events = escrow_events(&s);
    assert_eq!(events.len(), 1, "settle_forward emits exactly one event");
    assert_eq!(events[0].0, (symbol_short!("settled"), id).into_val(&s.env));
    assert_eq!(events[0].1.status, ContractStatus::Settled);
}

#[test]
fn test_cancel_emits_cancelled_event_and_refunds() {
    let s = setup();
    let id = create(&s, NOTIONAL, STRIKE, NINETY_DAYS);
    let events = escrow_events(&s);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, (symbol_short!("created"), id).into_val(&s.env));

    s.client.cancel_forward(&id);
    let events = escrow_events(&s);
    assert_eq!(events.len(), 1, "cancel_forward emits exactly one event");
    assert_eq!(
        events[0].0,
        (symbol_short!("cancelled"), id).into_val(&s.env)
    );
    assert_eq!(events[0].1.status, ContractStatus::Cancelled);
    assert_eq!(events[0].1.importer_margin, MARGIN);
    assert_eq!(s.token.balance(&s.importer), 10 * MARGIN);
    assert_eq!(s.token.balance(&s.escrow), 0);
}

// ---- #5: storage TTL ----

/// Advances the ledger in 5-day steps. Each step reads token balances, as
/// ordinary USDC activity on the network would, which keeps the token
/// contract's own entries live. The escrow contract is never called, so its
/// forward and instance must stay live on their own TTL.
fn advance_days_with_token_activity(s: &Setup, days: u64) {
    for _ in 0..days / 5 {
        s.env.ledger().with_mut(|li| {
            li.sequence_number += 5 * 17_280;
            li.timestamp += 5 * 86400;
        });
        for holder in [&s.escrow, &s.importer, &s.desk] {
            s.token.balance(holder);
        }
    }
}

#[test]
fn test_forward_survives_past_default_ttl_and_settles() {
    let s = setup();
    let id = create(&s, NOTIONAL, STRIKE, NINETY_DAYS);
    s.client.fund_desk_margin(&id, &s.desk, &MARGIN);

    // 90 days of 5-second ledgers is far beyond the default persistent TTL
    // (4,096 ledgers in the test environment, about 5.7 hours).
    assert!((NINETY_DAYS / 5) as u32 > s.env.ledger().get().min_persistent_entry_ttl);
    advance_days_with_token_activity(&s, 90);

    s.client.settle_forward(&id, &1650_0000u128);
    assert_eq!(
        s.client.get_forward(&id).unwrap().status,
        ContractStatus::Settled
    );
    assert_eq!(s.token.balance(&s.escrow), 0);

    // The counter is kept live too, so new forwards keep unique IDs.
    assert_eq!(create(&s, NOTIONAL, STRIKE, NINETY_DAYS), id + 1);
}

#[test]
fn test_settled_forward_stays_readable_for_the_buffer() {
    let s = setup();
    let id = create(&s, NOTIONAL, STRIKE, 86400);
    s.client.fund_desk_margin(&id, &s.desk, &MARGIN);
    advance_days_with_token_activity(&s, 5);
    s.client.settle_forward(&id, &STRIKE);

    // 25 days later the settled record can still be read by indexers.
    advance_days_with_token_activity(&s, 25);
    assert_eq!(
        s.client.get_forward(&id).unwrap().status,
        ContractStatus::Settled
    );
}

// ---- #9: overflow-safe settlement math and rounding ----

use crate::contract::{
    check_forward_terms, settlement_payouts, MAX_NOTIONAL, MAX_RATE_FACTOR, MAX_STRIKE_RATE,
};

#[test]
fn test_payouts_at_max_notional_and_strike_with_extreme_rates() {
    let margin = MAX_NOTIONAL / 2;
    // Highest allowed rate: the importer takes all collateral.
    let up = settlement_payouts(
        MAX_NOTIONAL,
        MAX_STRIKE_RATE,
        MAX_STRIKE_RATE * MAX_RATE_FACTOR,
        margin,
        margin,
    );
    assert_eq!(up, (2 * margin, 0));
    // Lowest allowed rate: the desk takes all collateral.
    let down = settlement_payouts(
        MAX_NOTIONAL,
        MAX_STRIKE_RATE,
        MAX_STRIKE_RATE / MAX_RATE_FACTOR,
        margin,
        margin,
    );
    assert_eq!(down, (0, 2 * margin));
    // Unchanged rate: each party gets its margin back.
    assert_eq!(
        settlement_payouts(
            MAX_NOTIONAL,
            MAX_STRIKE_RATE,
            MAX_STRIKE_RATE,
            margin,
            margin
        ),
        (margin, margin)
    );
}

#[test]
fn test_payouts_always_sum_to_total_collateral() {
    for rate in [
        150_0000u128,
        1000_0000,
        1499_9999,
        1500_0000,
        1500_0001,
        1650_0000,
        150_000_000,
    ] {
        let (importer, desk) = settlement_payouts(NOTIONAL, STRIKE, rate, MARGIN, 3 * MARGIN);
        assert!(importer >= 0 && desk >= 0);
        assert_eq!(importer + desk, 4 * MARGIN, "rate {rate}");
    }
}

#[test]
fn test_rounding_floors_the_delta_for_gains_and_losses() {
    // Gain: 10 * (4 - 3) / 3 = 3.33.. -> 3
    assert_eq!(settlement_payouts(10, 3, 4, 100, 100), (103, 97));
    // Loss: 10 * (2 - 3) / 3 = -3.33.. -> -4 (truncation would give -3)
    assert_eq!(settlement_payouts(10, 3, 2, 100, 100), (96, 104));
    // Exact deltas are not rounded.
    assert_eq!(settlement_payouts(9, 3, 4, 100, 100), (103, 97));
    assert_eq!(settlement_payouts(9, 3, 2, 100, 100), (97, 103));
}

#[test]
#[should_panic(expected = "Settlement rate must be positive")]
fn test_zero_settlement_rate_is_rejected() {
    settlement_payouts(NOTIONAL, STRIKE, 0, MARGIN, MARGIN);
}

#[test]
#[should_panic(expected = "Settlement rate is outside the allowed range of the strike")]
fn test_huge_settlement_rate_is_rejected() {
    settlement_payouts(NOTIONAL, STRIKE, u128::MAX, MARGIN, MARGIN);
}

#[test]
#[should_panic(expected = "Settlement rate is outside the allowed range of the strike")]
fn test_tiny_settlement_rate_is_rejected() {
    settlement_payouts(
        NOTIONAL,
        STRIKE,
        STRIKE / MAX_RATE_FACTOR - 1,
        MARGIN,
        MARGIN,
    );
}

// Bounds are checked on the pure function here; contract-level rejections
// are covered by the #2 tests below.

#[test]
#[should_panic(expected = "Notional exceeds the maximum")]
fn test_notional_above_max_is_rejected() {
    check_forward_terms(MAX_NOTIONAL + 1, STRIKE);
}

#[test]
#[should_panic(expected = "Strike rate exceeds the maximum")]
fn test_strike_above_max_is_rejected() {
    check_forward_terms(NOTIONAL, MAX_STRIKE_RATE + 1);
}

#[test]
fn test_max_terms_are_accepted() {
    check_forward_terms(MAX_NOTIONAL, MAX_STRIKE_RATE);
}

#[test]
fn test_settle_at_max_notional_does_not_overflow() {
    let s = setup();
    let id = create(&s, MAX_NOTIONAL, STRIKE, 86400);
    s.client.fund_desk_margin(&id, &s.desk, &MARGIN);
    s.env.ledger().with_mut(|li| li.timestamp += 86400);
    s.client.settle_forward(&id, &(STRIKE * MAX_RATE_FACTOR));
    let fwd = s.client.get_forward(&id).unwrap();
    assert_eq!((fwd.payout_importer, fwd.payout_desk), (2 * MARGIN, 0));
}

/// Ledger sequence until which the escrow's entry under `key` stays live, read
/// from the ledger snapshot, so TTLs are asserted directly as well as by
/// letting time pass.
fn escrow_live_until(s: &Setup, key: &soroban_sdk::xdr::ScVal) -> u32 {
    use soroban_sdk::xdr::{LedgerKey, ScAddress};
    let escrow = ScAddress::from(&s.escrow);
    s.env
        .to_snapshot()
        .ledger
        .ledger_entries
        .into_iter()
        .find_map(|(k, (_, live_until))| match *k {
            LedgerKey::ContractData(cd) if cd.contract == escrow && &cd.key == key => live_until,
            _ => None,
        })
        .expect("escrow ledger entry not found")
}

#[test]
fn test_forward_and_instance_ttl_cover_maturity_plus_buffer() {
    use soroban_sdk::xdr::ScVal;
    let s = setup();
    let id = create(&s, NOTIONAL, STRIKE, NINETY_DAYS);
    s.client.fund_desk_margin(&id, &s.desk, &MARGIN);

    let seq = s.env.ledger().sequence();
    let maturity_ledgers = (NINETY_DAYS / 5) as u32;
    let buffer = 30 * 17_280;
    let max_ttl = s.env.ledger().get().max_entry_ttl - 1;
    let expected = seq + (maturity_ledgers + buffer).min(max_ttl);

    assert!(escrow_live_until(&s, &ScVal::U64(id)) >= expected);
    assert!(escrow_live_until(&s, &ScVal::LedgerKeyContractInstance) >= expected);
}

// ---- #2 (contracts): initialize / admin configuration ----

use soroban_sdk::testutils::{AuthorizedFunction, AuthorizedInvocation, MockAuth, MockAuthInvoke};
use soroban_sdk::{Symbol, Val, Vec as SorobanVec};

/// Asserts the last call required exactly the admin's auth for `function(args)`.
fn assert_admin_auth(s: &Setup, function: &str, args: SorobanVec<Val>) {
    assert_eq!(
        s.env.auths(),
        std::vec![(
            s.admin.clone(),
            AuthorizedInvocation {
                function: AuthorizedFunction::Contract((
                    s.escrow.clone(),
                    Symbol::new(&s.env, function),
                    args,
                )),
                sub_invocations: std::vec![],
            }
        )]
    );
}

#[test]
fn test_initialize_stores_config() {
    let s = setup();
    assert_eq!(s.client.get_admin(), s.admin);
    assert_eq!(s.client.get_usdc_token(), s.sac);
    assert_eq!(s.client.get_oracle(), s.oracle);
    assert!(s
        .client
        .is_supported_pair(&String::from_str(&s.env, "NGN/USD")));
    assert!(!s
        .client
        .is_supported_pair(&String::from_str(&s.env, "ARS/USD")));
}

#[test]
fn test_constructor_emits_init_event() {
    let env = Env::default();
    let (admin, token, oracle) = (
        Address::generate(&env),
        Address::generate(&env),
        Address::generate(&env),
    );
    let escrow = env.register(EquatorEscrowContract, (&admin, &token, &oracle));
    let events = env.events().all();
    let (contract, topics, data) = events.last().unwrap();
    assert_eq!(contract, escrow);
    assert_eq!(topics, (symbol_short!("init"),).into_val(&env));
    let data: (Address, Address, Address) = data.into_val(&env);
    assert_eq!(data, (admin, token, oracle));
}

/// The constructor runs only at deployment: calling it afterwards, even as
/// the admin, fails and leaves the configuration unchanged.
#[test]
fn test_constructor_cannot_be_called_again() {
    let s = setup();
    let other = Address::generate(&s.env);
    let args: SorobanVec<Val> = (other.clone(), other.clone(), other.clone()).into_val(&s.env);
    let res = s.env.try_invoke_contract::<(), soroban_sdk::Error>(
        &s.escrow,
        &Symbol::new(&s.env, "__constructor"),
        args,
    );
    assert!(res.is_err());
    assert_eq!(s.client.get_admin(), s.admin);
    assert_eq!(s.client.get_usdc_token(), s.sac);
    assert_eq!(s.client.get_oracle(), s.oracle);
}

#[test]
#[should_panic(expected = "Unsupported currency pair")]
fn test_removed_pair_rejects_new_forwards() {
    let s = setup();
    s.client
        .set_currency_pair(&String::from_str(&s.env, "NGN/USD"), &false);
    create(&s, NOTIONAL, STRIKE, NINETY_DAYS);
}

/// After the admin rotates the oracle, only the new oracle can settle, including
/// forwards created before the rotation.
#[test]
fn test_settle_requires_currently_configured_oracle() {
    let s = setup();
    let id = create(&s, NOTIONAL, STRIKE, NINETY_DAYS);
    s.client.fund_desk_margin(&id, &s.desk, &MARGIN);
    let new_oracle = Address::generate(&s.env);
    s.client.set_oracle(&new_oracle);
    s.env.ledger().with_mut(|li| li.timestamp += NINETY_DAYS);

    let settle_as = |signer: &Address| {
        s.env.mock_auths(&[MockAuth {
            address: signer,
            invoke: &MockAuthInvoke {
                contract: &s.escrow,
                fn_name: "settle_forward",
                args: (id, STRIKE).into_val(&s.env),
                sub_invokes: &[],
            },
        }]);
        s.client.try_settle_forward(&id, &STRIKE)
    };

    assert!(
        settle_as(&s.oracle).is_err(),
        "the old oracle can no longer settle"
    );
    assert!(
        settle_as(&s.importer).is_err(),
        "a party to the forward cannot settle"
    );
    assert_eq!(
        s.client.get_forward(&id).unwrap().status,
        ContractStatus::Active
    );

    assert!(settle_as(&new_oracle).is_ok());
    assert_eq!(
        s.client.get_forward(&id).unwrap().status,
        ContractStatus::Settled
    );
}

#[test]
#[should_panic(expected = "Unsupported currency pair")]
fn test_unsupported_currency_pair_is_rejected() {
    let s = setup();
    s.client.create_forward(
        &s.importer,
        &String::from_str(&s.env, "ARS/USD"),
        &NOTIONAL,
        &STRIKE,
        &MARGIN,
        &(s.env.ledger().timestamp() + NINETY_DAYS),
    );
}

#[test]
fn test_forward_uses_configured_token_and_oracle() {
    let s = setup();
    let id = create(&s, NOTIONAL, STRIKE, NINETY_DAYS);
    let fwd = s.client.get_forward(&id).unwrap();
    assert_eq!(fwd.usdc_token, s.sac);
    assert_eq!(fwd.oracle_address, s.oracle);
    assert_eq!(s.token.balance(&s.escrow), MARGIN);
}

#[test]
fn test_removed_pair_is_no_longer_supported() {
    let s = setup();
    let pair = String::from_str(&s.env, "NGN/USD");
    s.client.set_currency_pair(&pair, &false);
    assert!(!s.client.is_supported_pair(&pair));
}

#[test]
fn test_set_oracle_requires_admin() {
    let s = setup();
    let new_oracle = Address::generate(&s.env);
    s.client.set_oracle(&new_oracle);
    assert_admin_auth(&s, "set_oracle", (new_oracle.clone(),).into_val(&s.env));
    assert_eq!(s.client.get_oracle(), new_oracle);
}

#[test]
fn test_set_currency_pair_requires_admin() {
    let s = setup();
    let pair = String::from_str(&s.env, "ARS/USD");
    s.client.set_currency_pair(&pair, &true);
    assert_admin_auth(
        &s,
        "set_currency_pair",
        (pair.clone(), true).into_val(&s.env),
    );
    assert!(s.client.is_supported_pair(&pair));
}

#[test]
fn test_set_admin_requires_admin() {
    let s = setup();
    let new_admin = Address::generate(&s.env);
    s.client.set_admin(&new_admin);
    assert_admin_auth(&s, "set_admin", (new_admin.clone(),).into_val(&s.env));
    assert_eq!(s.client.get_admin(), new_admin);
}

/// Every setter fails when only a non-admin has signed.
#[test]
fn test_setters_reject_non_admin() {
    let s = setup();
    let attacker = Address::generate(&s.env);
    let pair = String::from_str(&s.env, "ARS/USD");

    let mock = |fn_name: &'static str, args: SorobanVec<Val>| {
        s.env.mock_auths(&[MockAuth {
            address: &attacker,
            invoke: &MockAuthInvoke {
                contract: &s.escrow,
                fn_name,
                args,
                sub_invokes: &[],
            },
        }]);
    };

    mock("set_oracle", (attacker.clone(),).into_val(&s.env));
    assert!(s.client.try_set_oracle(&attacker).is_err());

    mock("set_currency_pair", (pair.clone(), true).into_val(&s.env));
    assert!(s.client.try_set_currency_pair(&pair, &true).is_err());

    mock("set_admin", (attacker.clone(),).into_val(&s.env));
    assert!(s.client.try_set_admin(&attacker).is_err());

    assert_eq!(s.client.get_oracle(), s.oracle);
    assert_eq!(s.client.get_admin(), s.admin);
    assert!(!s.client.is_supported_pair(&pair));
}
