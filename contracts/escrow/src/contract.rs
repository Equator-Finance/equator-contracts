use crate::types::{ContractStatus, DataKey, ForwardContract};
use soroban_sdk::{contract, contractimpl, symbol_short, token, Address, Env, String, Symbol};

const COUNTER_KEY: Symbol = symbol_short!("COUNTER");

// ---- Storage TTL (#5) ----
// Persistent entries are archived once their TTL lapses. Each forward is kept
// live until its maturity plus a buffer, so it can always be settled (or read
// by indexers) without a restore first.

/// Approximate ledger close time used to convert seconds to ledgers.
const LEDGER_SECONDS: u64 = 5;
const DAY_IN_LEDGERS: u32 = 17_280;
/// Kept after maturity (and after a terminal state) for settlement delays and indexers.
const TTL_BUFFER_LEDGERS: u32 = 30 * DAY_IN_LEDGERS;
/// Entries are only topped up when they have less than this left, so repeated
/// calls do not pay rent every time.
const TTL_TOP_UP_WINDOW: u32 = DAY_IN_LEDGERS;
const INSTANCE_TTL_THRESHOLD: u32 = 7 * DAY_IN_LEDGERS;
const INSTANCE_TTL_EXTEND_TO: u32 = 30 * DAY_IN_LEDGERS;

// ---- Settlement bounds (#9) ----
// These bounds make `notional * (settlement - strike)` impossible to overflow
// an i128: |product| <= MAX_NOTIONAL * (MAX_RATE_FACTOR - 1) * MAX_STRIKE_RATE
// = 9e36 < i128::MAX (~1.7e38). Checked arithmetic is still used as a backstop.

/// 10^18 stroops = 100 billion USD at 7 decimals.
pub const MAX_NOTIONAL: i128 = 1_000_000_000_000_000_000;
pub const MAX_STRIKE_RATE: u128 = 1_000_000_000_000_000_000;
/// The settlement rate must be within [strike / 10, strike * 10].
pub const MAX_RATE_FACTOR: u128 = 10;

#[contract]
pub struct EquatorEscrowContract;

#[contractimpl]
impl EquatorEscrowContract {
    /// Constructor: runs exactly once, atomically with deployment, and stores
    /// the admin, the allowlisted USDC token and the oracle. Because it is part
    /// of the deploy transaction, nobody can front-run the setup, and the host
    /// rejects any later call to `__constructor`.
    pub fn __constructor(env: Env, admin: Address, usdc_token: Address, oracle: Address) {
        let storage = env.storage().instance();
        assert!(!storage.has(&DataKey::Admin), "Already initialized");

        storage.set(&DataKey::Admin, &admin);
        storage.set(&DataKey::UsdcToken, &usdc_token);
        storage.set(&DataKey::Oracle, &oracle);
        extend_instance_ttl(&env);

        env.events()
            .publish((symbol_short!("init"),), (admin, usdc_token, oracle));
    }

    /// Admin-only: replace the oracle that is allowed to settle forwards.
    pub fn set_oracle(env: Env, oracle: Address) {
        require_admin(&env);
        env.storage().instance().set(&DataKey::Oracle, &oracle);
        extend_instance_ttl(&env);
        env.events().publish((symbol_short!("oracle"),), oracle);
    }

    /// Admin-only: add (`supported = true`) or remove a currency pair from the allowlist.
    pub fn set_currency_pair(env: Env, currency_pair: String, supported: bool) {
        require_admin(&env);
        let key = DataKey::Pair(currency_pair.clone());
        if supported {
            env.storage().instance().set(&key, &true);
        } else {
            env.storage().instance().remove(&key);
        }
        extend_instance_ttl(&env);
        env.events()
            .publish((symbol_short!("pair"), currency_pair), supported);
    }

    /// Admin-only: hand the admin role to a new address.
    pub fn set_admin(env: Env, new_admin: Address) {
        require_admin(&env);
        env.storage().instance().set(&DataKey::Admin, &new_admin);
        extend_instance_ttl(&env);
        env.events().publish((symbol_short!("admin"),), new_admin);
    }

    pub fn get_admin(env: Env) -> Address {
        read_config(&env, &DataKey::Admin)
    }

    pub fn get_usdc_token(env: Env) -> Address {
        read_config(&env, &DataKey::UsdcToken)
    }

    pub fn get_oracle(env: Env) -> Address {
        read_config(&env, &DataKey::Oracle)
    }

    pub fn is_supported_pair(env: Env, currency_pair: String) -> bool {
        env.storage().instance().has(&DataKey::Pair(currency_pair))
    }

    /// Initialize a new NDF forward contract and deposit Importer margin.
    /// The USDC token and oracle come from the contract configuration.
    pub fn create_forward(
        env: Env,
        importer: Address,
        currency_pair: String,
        notional_usd: i128,
        strike_rate: u128,
        importer_margin: i128,
        maturity_timestamp: u64,
    ) -> u64 {
        importer.require_auth();
        extend_instance_ttl(&env);

        let usdc_token: Address = read_config(&env, &DataKey::UsdcToken);
        let oracle_address: Address = read_config(&env, &DataKey::Oracle);

        // Parameter & Sanity Validations
        assert!(
            env.storage()
                .instance()
                .has(&DataKey::Pair(currency_pair.clone())),
            "Unsupported currency pair"
        );
        check_forward_terms(notional_usd, strike_rate);
        assert!(importer_margin > 0, "Importer margin must be positive");
        assert!(
            maturity_timestamp > env.ledger().timestamp(),
            "Maturity timestamp must be in the future"
        );

        // Increment & fetch contract ID
        let mut contract_id: u64 = env.storage().persistent().get(&COUNTER_KEY).unwrap_or(0);
        contract_id = contract_id.checked_add(1).expect("Contract ID overflow");
        env.storage().persistent().set(&COUNTER_KEY, &contract_id);
        // Keep the counter live long after the newest forward (capped at the network maximum).
        let counter_ttl = capped_ttl(&env, TTL_BUFFER_LEDGERS * 12);
        env.storage().persistent().extend_ttl(
            &COUNTER_KEY,
            counter_ttl.saturating_sub(TTL_TOP_UP_WINDOW),
            counter_ttl,
        );

        // Lock importer's USDC margin in escrow contract
        let token_client = token::Client::new(&env, &usdc_token);
        token_client.transfer(&importer, &env.current_contract_address(), &importer_margin);

        let current_time = env.ledger().timestamp();

        let forward = ForwardContract {
            contract_id,
            importer: importer.clone(),
            market_maker: importer.clone(), // Placeholder until funded by desk
            usdc_token,
            oracle_address,
            currency_pair,
            notional_usd,
            strike_rate,
            settlement_rate: 0,
            importer_margin,
            market_maker_margin: 0,
            creation_timestamp: current_time,
            maturity_timestamp,
            payout_importer: 0,
            payout_desk: 0,
            status: ContractStatus::Created,
            rehypothecation_enabled: false,
        };

        save_forward(&env, &forward);

        // Notify off-chain indexers that the forward was Created (#7)
        env.events()
            .publish((symbol_short!("created"), contract_id), forward);
        contract_id
    }

    /// OTC Desk accepts quote and deposits matching USDC margin to activate the forward
    pub fn fund_desk_margin(
        env: Env,
        contract_id: u64,
        market_maker: Address,
        market_maker_margin: i128,
    ) {
        market_maker.require_auth();

        extend_instance_ttl(&env);
        let mut forward = load_forward(&env, contract_id);

        assert_eq!(
            forward.status,
            ContractStatus::Created,
            "Contract is not in Created state"
        );
        assert!(
            market_maker_margin > 0,
            "Market maker margin must be positive"
        );
        assert!(
            market_maker != forward.importer,
            "Market maker cannot be the importer"
        );

        // Update state before token transfer (Checks-Effects-Interactions)
        forward.market_maker = market_maker.clone();
        forward.market_maker_margin = market_maker_margin;
        forward.status = ContractStatus::Active;
        // Overflow-safe total collateral, so settlement can always sum it (#9).
        forward
            .importer_margin
            .checked_add(market_maker_margin)
            .expect("Total collateral overflow");

        save_forward(&env, &forward);

        // Lock desk's USDC margin
        let token_client = token::Client::new(&env, &forward.usdc_token);
        token_client.transfer(
            &market_maker,
            &env.current_contract_address(),
            &market_maker_margin,
        );

        // Notify off-chain indexers that the forward is now Active
        env.events()
            .publish((symbol_short!("activated"), contract_id), forward);
    }

    /// Settle forward contract at maturity using the oracle exchange rate
    pub fn settle_forward(env: Env, contract_id: u64, settlement_rate: u128) {
        extend_instance_ttl(&env);
        let mut forward = load_forward(&env, contract_id);

        // Require the currently configured oracle, so the admin can rotate a
        // compromised oracle without stranding live forwards.
        let oracle: Address = read_config(&env, &DataKey::Oracle);
        oracle.require_auth();

        assert_eq!(
            forward.status,
            ContractStatus::Active,
            "Contract is not Active"
        );
        assert!(
            env.ledger().timestamp() >= forward.maturity_timestamp,
            "Maturity timestamp not yet reached"
        );
        let (payout_importer, payout_desk) = settlement_payouts(
            forward.notional_usd,
            forward.strike_rate,
            settlement_rate,
            forward.importer_margin,
            forward.market_maker_margin,
        );

        // Update state BEFORE external transfers (Checks-Effects-Interactions)
        forward.settlement_rate = settlement_rate;
        forward.payout_importer = payout_importer;
        forward.payout_desk = payout_desk;
        forward.status = ContractStatus::Settled;

        save_forward(&env, &forward);

        // Execute token disbursements
        let token_client = token::Client::new(&env, &forward.usdc_token);

        if payout_importer > 0 {
            token_client.transfer(
                &env.current_contract_address(),
                &forward.importer,
                &payout_importer,
            );
        }
        if payout_desk > 0 {
            token_client.transfer(
                &env.current_contract_address(),
                &forward.market_maker,
                &payout_desk,
            );
        }

        // Notify off-chain indexers that the forward has Settled
        env.events()
            .publish((symbol_short!("settled"), contract_id), forward);
    }

    /// Cancel un-matched contract before funding and refund Importer margin
    pub fn cancel_forward(env: Env, contract_id: u64) {
        extend_instance_ttl(&env);
        let mut forward = load_forward(&env, contract_id);

        forward.importer.require_auth();
        assert_eq!(
            forward.status,
            ContractStatus::Created,
            "Cannot cancel non-Created contract"
        );

        // Update state BEFORE external transfer
        forward.status = ContractStatus::Cancelled;
        save_forward(&env, &forward);

        let token_client = token::Client::new(&env, &forward.usdc_token);
        token_client.transfer(
            &env.current_contract_address(),
            &forward.importer,
            &forward.importer_margin,
        );

        // Notify off-chain indexers that the forward was Cancelled (#7)
        env.events()
            .publish((symbol_short!("cancelled"), contract_id), forward);
    }

    /// Retrieve an existing forward contract by ID
    pub fn get_forward(env: Env, contract_id: u64) -> Option<ForwardContract> {
        extend_instance_ttl(&env);
        let forward: Option<ForwardContract> = env.storage().persistent().get(&contract_id);
        if let Some(forward) = &forward {
            extend_forward_ttl(&env, forward);
        }
        forward
    }
}

/// Bounds on the terms of a new forward, so settlement can never overflow (#9).
pub fn check_forward_terms(notional_usd: i128, strike_rate: u128) {
    assert!(notional_usd > 0, "Notional must be positive");
    assert!(notional_usd <= MAX_NOTIONAL, "Notional exceeds the maximum");
    assert!(strike_rate > 0, "Strike rate must be positive");
    assert!(
        strike_rate <= MAX_STRIKE_RATE,
        "Strike rate exceeds the maximum"
    );
}

/// NDF settlement payouts `(importer, desk)` for a settlement rate (#9).
///
/// `P&L delta = notional * (settlement_rate - strike_rate) / strike_rate`, and
/// the importer receives `importer_margin + delta`, clamped to
/// `[0, importer_margin + desk_margin]`. The desk receives the rest, so the two
/// payouts always add up to the total collateral.
///
/// Rounding: the delta is rounded toward negative infinity (floor), for gains
/// and losses alike. The importer's share is therefore never rounded up, and
/// the at most 1-stroop remainder always goes to the desk. Plain integer
/// division would round toward zero, favouring the importer on a loss and the
/// desk on a gain.
///
/// Panics if the settlement rate is 0 or outside `[strike / 10, strike * 10]`,
/// or if an input is outside the bounds `create_forward` enforces.
pub fn settlement_payouts(
    notional_usd: i128,
    strike_rate: u128,
    settlement_rate: u128,
    importer_margin: i128,
    desk_margin: i128,
) -> (i128, i128) {
    assert!(strike_rate > 0, "Invalid zero strike rate");
    assert!(settlement_rate > 0, "Settlement rate must be positive");
    // settlement * 10 >= strike  <=>  settlement >= ceil(strike / 10); no product can overflow.
    let below_max = strike_rate
        .checked_mul(MAX_RATE_FACTOR)
        .is_none_or(|max| settlement_rate <= max);
    assert!(
        below_max && settlement_rate >= strike_rate.div_ceil(MAX_RATE_FACTOR),
        "Settlement rate is outside the allowed range of the strike"
    );

    let strike = i128::try_from(strike_rate).expect("Strike rate exceeds i128");
    let settlement = i128::try_from(settlement_rate).expect("Settlement rate exceeds i128");
    let diff = settlement
        .checked_sub(strike)
        .expect("Rate difference overflow");
    let payout_delta = notional_usd
        .checked_mul(diff)
        .expect("Settlement amount overflow")
        .div_euclid(strike); // strike > 0, so this is floor division

    let total_collateral = importer_margin
        .checked_add(desk_margin)
        .expect("Total collateral overflow");
    let payout_importer = importer_margin.checked_add(payout_delta).map_or(
        if payout_delta < 0 {
            0
        } else {
            total_collateral
        },
        |r| r.clamp(0, total_collateral),
    );
    (payout_importer, total_collateral - payout_importer)
}

fn read_config<V: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(env: &Env, key: &DataKey) -> V {
    env.storage().instance().get(key).expect("Not initialized")
}

fn require_admin(env: &Env) {
    let admin: Address = read_config(env, &DataKey::Admin);
    admin.require_auth();
}

fn extend_instance_ttl(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
}

/// A TTL no longer than the network allows for one extension.
fn capped_ttl(env: &Env, ledgers: u32) -> u32 {
    ledgers.min(env.storage().max_ttl().saturating_sub(1))
}

/// Keeps a forward, and the contract instance, live until maturity plus a
/// buffer; terminal forwards keep only the buffer, for indexers and audits.
fn extend_forward_ttl(env: &Env, forward: &ForwardContract) {
    let live = matches!(
        forward.status,
        ContractStatus::Created | ContractStatus::Funded | ContractStatus::Active
    );
    let mut ledgers = TTL_BUFFER_LEDGERS as u64;
    if live {
        let seconds = forward
            .maturity_timestamp
            .saturating_sub(env.ledger().timestamp());
        ledgers += seconds.div_ceil(LEDGER_SECONDS);
    }
    let extend_to = capped_ttl(env, u32::try_from(ledgers).unwrap_or(u32::MAX));
    let threshold = extend_to.saturating_sub(TTL_TOP_UP_WINDOW);
    env.storage()
        .persistent()
        .extend_ttl(&forward.contract_id, threshold, extend_to);
    // The contract instance (and its code) must outlive the forward too, or
    // settlement would fail on an archived contract after a quiet period.
    env.storage().instance().extend_ttl(threshold, extend_to);
}

fn save_forward(env: &Env, forward: &ForwardContract) {
    env.storage()
        .persistent()
        .set(&forward.contract_id, forward);
    extend_forward_ttl(env, forward);
}

fn load_forward(env: &Env, contract_id: u64) -> ForwardContract {
    let forward: ForwardContract = env
        .storage()
        .persistent()
        .get(&contract_id)
        .expect("Contract not found");
    extend_forward_ttl(env, &forward);
    forward
}
