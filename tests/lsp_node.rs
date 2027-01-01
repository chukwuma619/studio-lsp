use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap_serde_derive::ClapSerde;
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::network::{AcceptChannelCommand, OpenChannelCommand, PeerDisconnectReason};
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{
    ChannelState, FiberActorCommand, FiberConfig, Hash256, NetworkActorMessage,
    NetworkServiceEvent, Pubkey, PublicNetworkCommand,
};
use fnn::gen_rand_sha256_hash;
use fnn::invoice::CkbInvoice;
use fnn::invoice::InvoiceBuilder;
use fnn::rpc::invoice::{InvoiceRpcServer, InvoiceRpcServerImpl, NewInvoiceParams};
use fnn::tests::{
    init_tracing, wait_for_network_graph_update, wait_until_node_supports_trampoline_routing,
    NetworkNode, NetworkNodeConfigBuilder, HUGE_CKB_AMOUNT,
};
use ractor::call;
use secp256k1::SECP256K1;
use tokio::sync::Mutex;

use studio_lsp::apply;
use studio_lsp::policy::{Policy, CELL_RESERVE_SHANNONS, SHANNONS_PER_CKB};

const TESTNET_TEMPLATE: &str = include_str!("fixtures/testnet.yml");
const MAINNET_TEMPLATE: &str = include_str!("fixtures/mainnet.yml");

/// The Fiber test harness shares one root actor, so the node tests take turns.
static NODE_TESTS: Mutex<()> = Mutex::const_new(());

#[test]
fn shipped_policies_become_fnn_configs() {
    for (policy_toml, template) in [
        (include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE),
        (include_str!("../policy/mainnet.toml"), MAINNET_TEMPLATE),
    ] {
        let (policy, config) = applied_config(policy_toml, template);
        let rendered = apply::render(&policy, &plant_wallet_keys(template)).expect("apply");
        assert!(rendered.contains(&format!(
            "  announced_node_name: \"{}\"",
            policy.announced_node_name
        )));
        assert_eq!(config.chain, policy.chain);
        assert!(config.jit_service_enabled());
        assert!(config.jit_channel_advertised());
        assert!(config.gen_node_features().supports_jit_channel());
        assert_eq!(
            config.jit_open_fee(),
            Some(u128::from(policy.open_fee_shannons))
        );
        assert_eq!(
            config.jit_min_amount(),
            u128::from(policy.min_amount_shannons)
        );
        assert_eq!(
            config.jit_max_funding(),
            u128::from(policy.max_funding_shannons)
        );
        assert_eq!(
            config.jit_inbound_cushion(),
            u128::from(policy.inbound_cushion_shannons())
        );
        assert_eq!(config.jit_max_inflight_opens(), policy.max_inflight_opens);
        assert_eq!(config.max_inbound_peers(), policy.max_inbound_peers);
        assert_eq!(
            config.jit_open_failure_cooldown_seconds(),
            policy.open_failure_cooldown_seconds
        );
        assert_eq!(
            config.jit_offline_hold_seconds(),
            policy.offline_hold_seconds
        );
        assert_eq!(
            config.jit_registration_ttl_seconds(),
            policy.registration_ttl_seconds
        );
        assert_eq!(config.jit_self_funded_reserve(), policy.self_funded_reserve);
        assert_eq!(
            config.auto_accept_channel_ckb_funding_amount(),
            policy.accept_funding_shannons
        );
        assert_eq!(
            config.open_channel_auto_accept_min_ckb_funding_amount(),
            policy.min_wallet_funding_shannons
        );
        assert!(config.jit_lsp_pubkey().is_none());
        assert!(config.jit_max_amount().is_none());
        assert!(config.jit_max_open_fee().is_none());
        assert!(!config.jit_channel_config().open_fee_required());
        assert!(!config.jit_sponsor_receiver_reserve());
    }
}

#[test]
fn sponsored_policy_validates_with_fnn_config() {
    let secret = secp256k1::SecretKey::from_slice(&[5u8; 32]).expect("secret");
    let pk = secp256k1::PublicKey::from_secret_key(SECP256K1, &secret);
    let peer_hex = hex::encode(pk.serialize());
    let mut policy = Policy::from_toml(include_str!("../policy/testnet.toml")).expect("policy");
    policy.self_funded_reserve = false;
    policy.sponsor_receiver_reserve = true;
    policy.sponsor_allowed_peers = vec![peer_hex];
    policy.sponsor_max_total_ckb_shannons = Some(50_000_000_000);
    policy.validate().expect("valid sponsored policy");

    let rendered = apply::render(&policy, &plant_wallet_keys(TESTNET_TEMPLATE)).expect("apply");
    let config = parse_fiber(&rendered);
    config
        .validate()
        .expect("fnn accepts sponsored testnet config");
    assert!(config.jit_sponsor_receiver_reserve());
    let expected_pk = Pubkey::from_slice(&pk.serialize()).expect("pubkey");
    let allowed = config
        .jit_sponsor_allowed_peers()
        .expect("allowed peers should be present");
    assert_eq!(allowed.len(), 1);
    assert!(allowed.contains(&expected_pk));
    assert_eq!(config.jit_sponsor_max_total_ckb(), Some(50_000_000_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn shipped_policy_holds_for_a_normal_fiber_wallet() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    let (payer, mut lsp, mut wallet) = connect_payer_and_wallet(config, &policy).await;

    let below_min = u128::from(policy.min_amount_shannons) - 1;
    let err = try_invoice(&wallet, below_min)
        .await
        .expect_err("a payment under the policy minimum must be rejected");
    assert!(
        err.contains("below the JIT minimum"),
        "unexpected below-min invoice error: {err}"
    );
    assert!(
        channels_with(&wallet, lsp.pubkey).is_empty(),
        "a payment under the policy minimum must not open a channel"
    );

    let quoted = invoice(&wallet, u128::from(policy.min_amount_shannons)).await;
    // Funded CKB receivers without self_funded_reserve fall back to payer-paid open_fee.
    assert_eq!(
        quoted.jit_open_fee(),
        Some(u128::from(policy.open_fee_shannons))
    );
    assert_eq!(
        quoted.trampoline_route_hint().map(|key| key.serialize()),
        Some(lsp.pubkey.serialize())
    );

    let amount = u128::from(policy.min_amount_shannons);
    let open_fee = u128::from(policy.open_fee_shannons);
    let paid = payer
        .send_payment(payment(&quoted, amount + open_fee))
        .await
        .expect("send the minimum payment");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet.pubkey).await;
    payer.wait_until_success(paid.payment_hash).await;

    let state = wallet.get_channel_actor_state(channel_id);
    assert_eq!(state.state, ChannelState::ChannelReady);
    assert!(!state.is_public());
    assert!(!state.is_one_way);
    wait_for_local_balance(&wallet, channel_id, amount).await;
    wait_for_remote_balance(
        &wallet,
        channel_id,
        u128::from(policy.inbound_cushion_shannons()).min(amount),
    )
    .await;

    let again = invoice(&wallet, amount).await;
    assert_eq!(again.jit_open_fee(), None);
    let second = payer
        .send_payment(payment(&again, 20_000_000))
        .await
        .expect("send a second payment through the cushion");
    payer.wait_until_success(second.payment_hash).await;
    assert_eq!(
        channels_with(&wallet, lsp.pubkey),
        vec![channel_id],
        "the cushion should carry another payment on the same channel"
    );
    wait_for_local_balance(&wallet, channel_id, amount * 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn advertised_maximum_opens_and_one_shannon_over_does_not() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let payment_cap = 50_000_u64;
    let policy_toml = format!(
        r#"
        chain = "testnet"
        open_fee_shannons = 1_000
        min_amount_shannons = 1_000
        max_funding_shannons = {}
        accept_funding_shannons = {}
        max_inflight_opens = 1
        "#,
        u128::from(CELL_RESERVE_SHANNONS) + u128::from(payment_cap),
        u128::from(CELL_RESERVE_SHANNONS) + u128::from(payment_cap),
    );
    let (policy, config) = applied_config(&policy_toml, TESTNET_TEMPLATE);
    assert_eq!(policy.receiver_max_amount_shannons(), payment_cap);
    let (payer, mut lsp, mut wallet) = connect_payer_and_wallet(config, &policy).await;

    let err = try_invoice(&wallet, u128::from(payment_cap) + 1)
        .await
        .expect_err("new_invoice must reject one shannon above the advertised cap");
    assert!(
        err.contains("Invoice amount exceeds the JIT maximum"),
        "unexpected error: {err}"
    );

    let preimage = gen_rand_sha256_hash();
    let over = InvoiceBuilder::new(fnn::invoice::Currency::Fibd)
        .amount(Some(u128::from(payment_cap) + 1))
        .payment_preimage(preimage)
        .payee_pub_key(wallet.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .jit_open_fee(u128::from(policy.open_fee_shannons))
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &wallet.private_key.0))
        .expect("build over-cap invoice");
    wallet.insert_invoice(over.clone(), Some(preimage));
    let rejected = payer
        .send_payment(payment(&over, 1_000_000))
        .await
        .expect("over-cap payment was submitted");
    payer.wait_until_failed(rejected.payment_hash).await;
    assert!(
        channels_with(&wallet, lsp.pubkey).is_empty(),
        "one shannon above the advertised cap must not open a channel"
    );

    let exact = invoice(&wallet, u128::from(payment_cap)).await;
    let paid = payer
        .send_payment(payment(&exact, 1_000_000))
        .await
        .expect("payment at the advertised cap");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet.pubkey).await;
    payer.wait_until_success(paid.payment_hash).await;
    assert_eq!(channels_with(&wallet, lsp.pubkey).len(), 1);
    wait_for_local_balance(&wallet, channel_id, u128::from(payment_cap)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_funded_channel_locks_the_accept_amount() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    let mut lsp = start_lsp(config).await;
    let mut wallet = start_wallet(&lsp, &policy).await;
    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;

    // Fiber compares this minimum with the amount left after the cell reserve.
    let minimum = u128::from(
        lsp.fiber_config
            .open_channel_auto_accept_min_ckb_funding_amount(),
    );
    let reserved = u128::from(CELL_RESERVE_SHANNONS);
    open_channel(&mut wallet, lsp.pubkey, minimum + reserved, false, None)
        .await
        .expect("funding that leaves the auto-accept minimum is a valid open");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet.pubkey).await;

    let state = wallet.get_channel_actor_state(channel_id);
    assert_eq!(state.state, ChannelState::ChannelReady);
    assert!(!state.is_public());
    assert_eq!(wallet.get_local_balance_from_channel(channel_id), minimum);
    assert_eq!(
        wallet.get_remote_balance_from_channel(channel_id),
        u128::from(policy.inbound_cushion_shannons()),
        "ckb the wallet can receive, lsp reserve {}",
        lsp.get_channel_actor_state(channel_id)
            .local_reserved_ckb_amount
    );
    assert_eq!(channels_with(&lsp, wallet.pubkey), vec![channel_id]);

    let mut short = start_wallet(&lsp, &policy).await;
    short.connect_to(&mut lsp).await;
    open_channel(&mut short, lsp.pubkey, minimum + reserved - 1, false, None)
        .await
        .expect("one shannon under the minimum is still a fundable cell");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        channels_with(&lsp, short.pubkey).is_empty(),
        "funding under the auto-accept minimum must not become a channel"
    );
    assert!(channels_with(&short, lsp.pubkey)
        .iter()
        .all(|id| { short.get_channel_actor_state(*id).state != ChannelState::ChannelReady }));
}

#[tokio::test(flavor = "multi_thread")]
async fn open_of_only_the_cell_reserve_does_not_become_a_channel() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    let mut lsp = start_lsp(config).await;
    let mut wallet = start_wallet(&lsp, &policy).await;
    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;

    open_channel(
        &mut wallet,
        lsp.pubkey,
        u128::from(CELL_RESERVE_SHANNONS),
        false,
        Some(0),
    )
    .await
    .expect("a 100 CKB cell is fundable");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        channels_with(&lsp, wallet.pubkey).is_empty(),
        "an open with nothing left after the reserve must not be accepted"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_sends_through_the_lsp_and_receives_on_the_same_channel() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    let (payer, mut lsp, mut wallet) = connect_payer_and_wallet(config, &policy).await;

    let minimum = u128::from(
        lsp.fiber_config
            .open_channel_auto_accept_min_ckb_funding_amount(),
    );
    let reserved = u128::from(CELL_RESERVE_SHANNONS);
    open_channel(&mut wallet, lsp.pubkey, minimum + reserved, false, Some(0))
        .await
        .expect("wallet funds a channel it can send from");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet.pubkey).await;

    let send_amount = u128::from(SHANNONS_PER_CKB);
    let payer_channel = channels_with(&payer, lsp.pubkey)[0];
    let payer_before = payer.get_local_balance_from_channel(payer_channel);
    let preimage = gen_rand_sha256_hash();
    let outgoing = InvoiceBuilder::new(fnn::invoice::Currency::Fibd)
        .amount(Some(send_amount))
        .payment_preimage(preimage)
        .payee_pub_key(payer.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &payer.private_key.0))
        .expect("payer invoice");
    payer.insert_invoice(outgoing.clone(), Some(preimage));
    let sent = wallet
        .send_payment(payment(&outgoing, send_amount))
        .await
        .expect("wallet pays the payer through the lsp");
    wallet.wait_until_success(sent.payment_hash).await;
    assert_eq!(channels_with(&wallet, lsp.pubkey), vec![channel_id]);
    wait_for_local_balance(&payer, payer_channel, payer_before + send_amount).await;
    let mut after_send = wallet.get_local_balance_from_channel(channel_id);
    for _ in 0..250 {
        if after_send < minimum {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        after_send = wallet.get_local_balance_from_channel(channel_id);
    }
    assert!(after_send < minimum);

    let receive_amount = 2 * u128::from(SHANNONS_PER_CKB);
    let incoming = invoice(&wallet, receive_amount).await;
    assert_eq!(incoming.jit_open_fee(), None);
    let paid = payer
        .send_payment(payment(&incoming, 20_000_000))
        .await
        .expect("payer pays the wallet on the open channel");
    payer.wait_until_success(paid.payment_hash).await;
    assert_eq!(
        channels_with(&wallet, lsp.pubkey),
        vec![channel_id],
        "inbound on the wallet-funded channel should not open another one"
    );
    wait_for_local_balance(&wallet, channel_id, after_send + receive_amount).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn payment_larger_than_the_cushion_opens_another_channel() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    // Mainnet funds 1,000 CKB and accepts 1,000 CKB, so one maximum payment
    // fills the channel. The next payment has to open another one.
    let (policy, config) = applied_config(include_str!("../policy/mainnet.toml"), MAINNET_TEMPLATE);
    let (payer, lsp, mut wallet) = connect_payer_and_wallet(config, &policy).await;
    let first_amount = u128::from(policy.receiver_max_amount_shannons());
    let second_amount = u128::from(policy.min_amount_shannons);

    let first = invoice(&wallet, first_amount).await;
    let first_payment = payer
        .send_payment(payment(
            &first,
            first_amount + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("payment that fills the channel");
    let first_channel = wait_for_channel(&mut wallet, lsp.pubkey).await;
    payer.wait_until_success(first_payment.payment_hash).await;
    wait_for_local_balance(&wallet, first_channel, first_amount).await;
    wait_for_remote_balance(&wallet, first_channel, 0).await;

    let second = invoice(&wallet, second_amount).await;
    let second_payment = payer
        .send_payment(payment(
            &second,
            second_amount + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("payment larger than the remaining inbound");
    let second_channel = wait_for_channel(&mut wallet, lsp.pubkey).await;
    payer.wait_until_success(second_payment.payment_hash).await;
    let channels = channels_with(&wallet, lsp.pubkey);
    assert_eq!(channels.len(), 2, "the lsp should open a second channel");
    wait_for_total_local_balance(&wallet, &channels, first_amount + second_amount).await;
    assert!(channels.contains(&first_channel));
    assert!(channels.contains(&second_channel));
}

#[tokio::test(flavor = "multi_thread")]
async fn unregistered_node_does_not_get_a_channel() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    let (mut payer, mut lsp, _wallet) = connect_payer_and_wallet(config, &policy).await;
    let payer_channel = channels_with(&payer, lsp.pubkey)[0];
    let mut stranger = NetworkNode::new_with_node_name("stranger").await;
    sync_channel_funding_tx(&mut payer, payer_channel, &mut [&mut stranger]).await;
    stranger.connect_to(&mut lsp).await;

    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(fnn::invoice::Currency::Fibd)
        .amount(Some(u128::from(policy.min_amount_shannons)))
        .payment_preimage(preimage)
        .payee_pub_key(stranger.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &stranger.private_key.0))
        .expect("build invoice");
    stranger.insert_invoice(invoice.clone(), Some(preimage));

    let sent = payer
        .send_payment(payment(
            &invoice,
            u128::from(policy.min_amount_shannons) + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("payment was submitted");
    payer.wait_until_failed(sent.payment_hash).await;
    assert!(channels_with(&stranger, lsp.pubkey).is_empty());
    assert!(channels_with(&lsp, stranger.pubkey).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn payment_above_existing_outbound_and_under_the_funding_cap_opens() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let outbound = 5_000_u64;
    let payment_amount = 20_000_u64;
    let policy_toml = format!(
        r#"
        chain = "testnet"
        open_fee_shannons = 1_000
        min_amount_shannons = 1_000
        max_funding_shannons = {}
        accept_funding_shannons = {}
        max_inflight_opens = 1
        "#,
        u128::from(CELL_RESERVE_SHANNONS) + u128::from(payment_amount) + u128::from(outbound),
        u128::from(CELL_RESERVE_SHANNONS) + u128::from(outbound),
    );
    let (policy, config) = applied_config(&policy_toml, TESTNET_TEMPLATE);
    let (payer, lsp, mut wallet) = connect_payer_and_wallet(config, &policy).await;

    let amount = u128::from(payment_amount);
    let invoice = invoice(&wallet, amount).await;
    let paid = payer
        .send_payment(payment(
            &invoice,
            amount + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("payment under the funding cap");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    payer.wait_until_success(paid.payment_hash).await;
    wait_for_local_balance(&wallet, channel_id, amount).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn payer_reaches_the_lsp_through_another_node() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    let mut lsp = start_lsp(config).await;
    let mut relay = NetworkNode::new_with_node_name("relay").await;
    let mut payer = NetworkNode::new_with_node_name("payer").await;
    let mut wallet = start_wallet(&lsp, &policy).await;

    relay.connect_to(&mut lsp).await;
    open_channel(&mut relay, lsp.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("relay opens to the lsp");
    let relay_channel = wait_for_channel(&mut relay, lsp.pubkey).await;
    wait_for_channel(&mut lsp, relay.pubkey).await;
    // Each test node has its own chain. Peers can accept the public channel
    // announcement only after that funding transaction is on their chain.
    sync_channel_funding_tx(&mut relay, relay_channel, &mut [&mut payer, &mut wallet]).await;

    payer.connect_to(&mut relay).await;
    open_channel(&mut payer, relay.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("payer opens to the relay");
    accept_channel(&mut relay, payer.pubkey, HUGE_CKB_AMOUNT).await;
    let payer_channel = wait_for_channel(&mut payer, relay.pubkey).await;
    wait_for_channel(&mut relay, payer.pubkey).await;
    sync_channel_funding_tx(&mut payer, payer_channel, &mut [&mut lsp, &mut wallet]).await;

    let mut seen = 0;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        seen = payer.get_network_graph_channels().await.len();
        if seen >= 2 {
            break;
        }
    }
    assert!(
        seen >= 2,
        "the payer needs a route across the relay to the lsp, saw {seen}"
    );

    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;
    let amount = u128::from(policy.min_amount_shannons);
    let incoming = invoice(&wallet, amount).await;
    let paid = payer
        .send_payment(payment(
            &incoming,
            amount + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("pay through the relay");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    payer.wait_until_success(paid.payment_hash).await;
    wait_for_local_balance(&wallet, channel_id, amount).await;
    assert!(channels_with(&payer, lsp.pubkey).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn zero_open_fee_still_opens_a_channel() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let policy_toml = format!(
        r#"
        chain = "testnet"
        open_fee_shannons = 0
        min_amount_shannons = 1_000
        max_funding_shannons = {}
        accept_funding_shannons = {}
        max_inflight_opens = 1
        "#,
        u128::from(CELL_RESERVE_SHANNONS) + 50_000,
        u128::from(CELL_RESERVE_SHANNONS) + 50_000,
    );
    let (policy, config) = applied_config(&policy_toml, TESTNET_TEMPLATE);
    let (payer, lsp, mut wallet) = connect_payer_and_wallet(config, &policy).await;
    let amount = u128::from(policy.min_amount_shannons);
    let incoming = invoice(&wallet, amount).await;
    assert_eq!(incoming.jit_open_fee(), None);
    let paid = payer
        .send_payment(payment(&incoming, amount))
        .await
        .expect("a zero open fee is payable");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    payer.wait_until_success(paid.payment_hash).await;
    wait_for_local_balance(&wallet, channel_id, amount).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_receiver_does_not_get_a_channel() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();
    let policy_toml = include_str!("../policy/testnet.toml")
        .replace("offline_hold_seconds = 60", "offline_hold_seconds = 1");
    assert!(
        policy_toml.contains("offline_hold_seconds = 1"),
        "expected testnet policy to contain offline_hold_seconds = 60"
    );
    let (policy, config) = applied_config(&policy_toml, TESTNET_TEMPLATE);
    let (payer, mut lsp, wallet) = connect_payer_and_wallet(config, &policy).await;
    let amount = u128::from(policy.min_amount_shannons);
    let incoming = invoice(&wallet, amount).await;

    lsp.network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(
                wallet.pubkey,
                PeerDisconnectReason::Requested,
                None,
            ),
        ))
        .expect("lsp alive");
    lsp.expect_debug_event("JitChannelUnregistered").await;

    let sent = payer
        .send_payment(payment(
            &incoming,
            amount + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("payment was submitted");
    payer.wait_until_failed(sent.payment_hash).await;
    assert!(channels_with(&wallet, lsp.pubkey).is_empty());
    assert!(channels_with(&lsp, wallet.pubkey).is_empty());
}

#[derive(Clone, Debug)]
struct ZeroBalanceWalletMiddleware {
    fund_calls: Arc<AtomicUsize>,
}

impl ZeroBalanceWalletMiddleware {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let fund_calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                fund_calls: fund_calls.clone(),
            },
            fund_calls,
        )
    }
}

#[ractor::async_trait]
impl fnn::ckb::tests::test_utils::MockChainActorMiddleware for ZeroBalanceWalletMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ractor::ActorRef<fnn::ckb::CkbChainMessage>,
        message: fnn::ckb::CkbChainMessage,
        _state: &mut fnn::ckb::tests::test_utils::MockChainActorState,
    ) -> Result<Option<fnn::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
        match message {
            fnn::ckb::CkbChainMessage::Fund(_tx, _request, reply) => {
                self.fund_calls.fetch_add(1, Ordering::SeqCst);
                let _ = reply.send(Err(fnn::ckb::FundingError::DeadCell));
                return Ok(None);
            }
            fnn::ckb::CkbChainMessage::GetSpendableCkbBalance { reply, .. } => {
                let _ = reply.send(Ok(0));
                return Ok(None);
            }
            _ => {}
        }
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn fnn::ckb::tests::test_utils::MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sponsored_policy_opens_for_zero_ckb_wallet_and_enforces_allowlist_and_budget() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();

    let lsp_dir = Arc::new(fnn::tests::TempDir::new("studio-lsp-sponsored"));
    let lsp_pubkey =
        fnn::tests::get_fiber_config(lsp_dir.as_ref(), Some("Studio LSP")).public_key();
    let lsp_pubkey_hex = hex::encode(lsp_pubkey.inner_ref());
    let payment_cap = 100_000_u64;

    let spawn_zero_wallet = |name: &'static str, pubkey_hex: String| async move {
        let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
        let wallet = NetworkNode::new_with_config(
            NetworkNodeConfigBuilder::new()
                .node_name(Some(name.to_string()))
                .mock_chain_actor_middleware(Box::new(middleware))
                .fiber_config_updater(move |config| {
                    config.jit.lsp_pubkey = Some(pubkey_hex);
                    config.jit.max_amount = Some(u128::from(payment_cap));
                    config.jit.max_open_fee = Some(1_000);
                })
                .build(),
        )
        .await;
        (wallet, fund_calls)
    };

    let (mut wallet_1, wallet_1_fund_calls) =
        spawn_zero_wallet("sponsored-wallet-1", lsp_pubkey_hex.clone()).await;
    let (mut wallet_2, _wallet_2_fund_calls) =
        spawn_zero_wallet("sponsored-wallet-2", lsp_pubkey_hex.clone()).await;
    let (mut stranger, _stranger_fund_calls) =
        spawn_zero_wallet("unsponsored-stranger", lsp_pubkey_hex).await;

    let policy_toml = format!(
        r#"
        chain = "testnet"
        open_fee_shannons = 1_000
        min_amount_shannons = 1_000
        max_funding_shannons = {}
        accept_funding_shannons = {}
        max_inflight_opens = 4
        open_failure_cooldown_seconds = 0
        sponsor_receiver_reserve = true
        sponsor_allowed_peers = ["{}", "{}"]
        sponsor_max_total_ckb_shannons = {}
        "#,
        2 * u128::from(CELL_RESERVE_SHANNONS) + u128::from(payment_cap),
        u128::from(CELL_RESERVE_SHANNONS) + 50_000,
        hex::encode(wallet_1.pubkey.serialize()),
        hex::encode(wallet_2.pubkey.serialize()),
        CELL_RESERVE_SHANNONS,
    );
    let (policy, parsed) = applied_config(&policy_toml, TESTNET_TEMPLATE);
    assert_eq!(policy.receiver_max_amount_shannons(), payment_cap);

    let mut lsp = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .base_dir(lsp_dir)
            .node_name(Some("Studio LSP".to_string()))
            .fiber_config_updater(move |config| {
                copy_lsp_config(config, &parsed);
            })
            .build(),
    )
    .await;
    let mut payer = NetworkNode::new_with_node_name("sponsored-payer").await;

    payer.connect_to(&mut lsp).await;
    open_channel(&mut payer, lsp.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("payer opens a public channel");
    let payer_channel = wait_for_channel(&mut payer, lsp.pubkey).await;
    wait_for_channel(&mut lsp, payer.pubkey).await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    sync_channel_funding_tx(
        &mut payer,
        payer_channel,
        &mut [&mut stranger, &mut wallet_1, &mut wallet_2],
    )
    .await;
    stranger.connect_to(&mut lsp).await;
    wait_for_registration(&mut stranger, &mut lsp).await;
    wallet_1.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet_1, &mut lsp).await;
    wallet_2.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet_2, &mut lsp).await;

    // 1. Non-allowlisted 0-CKB wallet is not sponsored and fails.
    let denied_invoice = invoice(&stranger, u128::from(policy.min_amount_shannons)).await;
    let denied = payer
        .send_payment(payment(
            &denied_invoice,
            u128::from(policy.min_amount_shannons) + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("send payment to non-allowlisted wallet");
    payer.wait_until_failed(denied.payment_hash).await;
    assert!(channels_with(&stranger, lsp.pubkey).is_empty());

    // 2. Allowlisted 0-CKB wallet succeeds at the exact sponsored cap without local funding.
    let first_amount = u128::from(policy.receiver_max_amount_shannons());
    let first_invoice = invoice(&wallet_1, first_amount).await;
    let first = payer
        .send_payment(payment(
            &first_invoice,
            first_amount + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("send payment to sponsored allowlisted wallet");
    let channel_id = wait_for_channel(&mut wallet_1, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet_1.pubkey).await;
    payer.wait_until_success(first.payment_hash).await;
    assert_eq!(channels_with(&wallet_1, lsp.pubkey), vec![channel_id]);
    wait_for_local_balance(&wallet_1, channel_id, first_amount).await;
    assert_eq!(
        wallet_1_fund_calls.load(Ordering::SeqCst),
        0,
        "sponsored 0-CKB wallet must not attempt local reserve funding"
    );

    // 3. Second allowlisted 0-CKB wallet is rejected once global sponsor budget is spent.
    let second_invoice = invoice(&wallet_2, u128::from(policy.min_amount_shannons)).await;
    let second = payer
        .send_payment(payment(
            &second_invoice,
            u128::from(policy.min_amount_shannons) + u128::from(policy.open_fee_shannons),
        ))
        .await
        .expect("send payment after sponsor budget exhaustion");
    payer.wait_until_failed(second.payment_hash).await;
    assert!(channels_with(&wallet_2, lsp.pubkey).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn shipped_testnet_policy_opens_self_funded_reserve_for_zero_ckb_wallet() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();

    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    assert!(policy.self_funded_reserve);

    let mut lsp = start_lsp(config).await;
    let mut payer = NetworkNode::new_with_node_name("self-funded-payer").await;
    let lsp_pubkey_hex = hex::encode(lsp.pubkey.serialize());
    let max_amount = u128::from(policy.receiver_max_amount_shannons());
    let max_fee = u128::from(policy.open_fee_shannons);
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let mut wallet = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("self-funded-wallet".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |cfg| {
                cfg.jit.lsp_pubkey = Some(lsp_pubkey_hex);
                cfg.jit.max_amount = Some(max_amount);
                cfg.jit.max_open_fee = Some(max_fee);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    open_channel(&mut payer, lsp.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("payer opens a public channel");
    let payer_channel = wait_for_channel(&mut payer, lsp.pubkey).await;
    wait_for_channel(&mut lsp, payer.pubkey).await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    sync_channel_funding_tx(&mut payer, payer_channel, &mut [&mut wallet]).await;
    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;

    // Below min_amount is rejected.
    let below_min = u128::from(policy.min_amount_shannons) - 1;
    let err = try_invoice(&wallet, below_min)
        .await
        .expect_err("payment below self-funded minimum must be rejected");
    assert!(err.contains("below the JIT minimum"), "{err}");

    // Hold invoices are rejected for self-funded reserve channels.
    let hold_rpc = InvoiceRpcServerImpl::new(
        wallet.store.clone(),
        Some(wallet.network_actor.clone()),
        Some(wallet.fiber_config.clone()),
    );
    let hold_err = hold_rpc
        .new_invoice(
            &http::Extensions::new(),
            NewInvoiceParams {
                amount: 150 * u128::from(SHANNONS_PER_CKB),
                description: Some("hold".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(gen_rand_sha256_hash().into()),
                expiry: None,
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: None,
            },
        )
        .await
        .expect_err("hold invoice must be rejected for self-funded reserve");
    assert!(
        hold_err.message().contains("hold invoices"),
        "unexpected hold invoice error: {}",
        hold_err.message()
    );

    // Valid invoice omits JitOpenFee and succeeds with a payer fee cap far below open_fee.
    let amount = 150 * u128::from(SHANNONS_PER_CKB);
    let open_fee = u128::from(policy.open_fee_shannons);
    let quoted = invoice(&wallet, amount).await;
    assert_eq!(quoted.jit_open_fee(), None);
    let payer_max_fee = 20_000_000u128; // 0.2 CKB << 10 CKB open_fee
    let paid = payer
        .send_payment(payment(&quoted, payer_max_fee))
        .await
        .expect("send self-funded payment");
    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet.pubkey).await;
    payer.wait_until_success(paid.payment_hash).await;

    let reserve = u128::from(
        wallet
            .get_channel_actor_state(channel_id)
            .local_reserved_ckb_amount,
    );
    let expected_balance = amount - reserve - open_fee;
    wait_for_local_balance(&wallet, channel_id, expected_balance).await;
    wait_for_remote_balance(&wallet, channel_id, expected_balance).await;
    assert_eq!(fund_calls.load(Ordering::SeqCst), 0);

    // Second payment fits inside the inbound cushion and deducts no second open_fee.
    let second_amount = 20 * u128::from(SHANNONS_PER_CKB);
    let second_invoice = invoice(&wallet, second_amount).await;
    assert_eq!(second_invoice.jit_open_fee(), None);
    let second_paid = payer
        .send_payment(payment(&second_invoice, payer_max_fee))
        .await
        .expect("send second payment through self-funded cushion");
    payer.wait_until_success(second_paid.payment_hash).await;
    assert_eq!(channels_with(&wallet, lsp.pubkey), vec![channel_id]);
    let after_second = expected_balance + second_amount;
    wait_for_local_balance(&wallet, channel_id, after_second).await;
    assert_eq!(fund_calls.load(Ordering::SeqCst), 0);

    // 0-CKB wallet spends out of its received balance through the LSP.
    let spend_amount = 5 * u128::from(SHANNONS_PER_CKB);
    let payer_channel = channels_with(&payer, lsp.pubkey)[0];
    // Wait until second_paid finishes settling on payer_channel before snapshotting balance.
    for _ in 0..250 {
        let offered = payer
            .get_channel_actor_state(payer_channel)
            .get_offered_tlc_balance()
            .unwrap_or(0);
        if offered == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let payer_before = payer.get_local_balance_from_channel(payer_channel);
    let preimage = gen_rand_sha256_hash();
    let outgoing = InvoiceBuilder::new(fnn::invoice::Currency::Fibd)
        .amount(Some(spend_amount))
        .payment_preimage(preimage)
        .payee_pub_key(payer.pubkey.into())
        .trampoline_route_hint(lsp.pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &payer.private_key.0))
        .expect("payer invoice");
    payer.insert_invoice(outgoing.clone(), Some(preimage));
    let sent = wallet
        .send_payment(payment(&outgoing, spend_amount))
        .await
        .expect("0-CKB wallet spends through the lsp");
    wallet.wait_until_success(sent.payment_hash).await;
    wait_for_local_balance(&payer, payer_channel, payer_before + spend_amount).await;
    let mut balance_after_spend = wallet.get_local_balance_from_channel(channel_id);
    for _ in 0..250 {
        if balance_after_spend < after_second {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        balance_after_spend = wallet.get_local_balance_from_channel(channel_id);
    }
    assert!(balance_after_spend < after_second);
    assert_eq!(channels_with(&wallet, lsp.pubkey), vec![channel_id]);
    assert_eq!(fund_calls.load(Ordering::SeqCst), 0);

    // Overflow payment larger than the remaining cushion opens a second self-funded channel.
    let overflow_amount = 150 * u128::from(SHANNONS_PER_CKB);
    let overflow_invoice = invoice(&wallet, overflow_amount).await;
    assert_eq!(overflow_invoice.jit_open_fee(), None);
    let overflow_paid = payer
        .send_payment(payment(&overflow_invoice, payer_max_fee))
        .await
        .expect("send overflow self-funded payment");
    let second_channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet.pubkey).await;
    payer.wait_until_success(overflow_paid.payment_hash).await;
    let channels = channels_with(&wallet, lsp.pubkey);
    assert_eq!(channels.len(), 2);
    assert!(channels.contains(&channel_id));
    assert!(channels.contains(&second_channel_id));
    wait_for_total_local_balance(
        &wallet,
        &channels,
        balance_after_spend + (overflow_amount - reserve - open_fee),
    )
    .await;
    assert_eq!(fund_calls.load(Ordering::SeqCst), 0);
}

#[derive(Clone, Debug)]
struct GatedFundMiddleware {
    triggered: Arc<std::sync::atomic::AtomicBool>,
    reached: Arc<tokio::sync::Notify>,
    release: tokio::sync::watch::Receiver<bool>,
}

#[ractor::async_trait]
impl fnn::ckb::tests::test_utils::MockChainActorMiddleware for GatedFundMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ractor::ActorRef<fnn::ckb::CkbChainMessage>,
        message: fnn::ckb::CkbChainMessage,
        _state: &mut fnn::ckb::tests::test_utils::MockChainActorState,
    ) -> Result<Option<fnn::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
        if matches!(message, fnn::ckb::CkbChainMessage::Fund(..))
            && !self.triggered.swap(true, Ordering::SeqCst)
        {
            self.reached.notify_one();
            let _ = tokio::time::timeout(
                Duration::from_secs(30),
                self.release.wait_for(|released| *released),
            )
            .await;
        }
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn fnn::ckb::tests::test_utils::MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn max_inflight_opens_rejects_excess_concurrent_open_and_recovers() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();

    let policy_toml = format!(
        r#"
        chain = "testnet"
        open_fee_shannons = 1_000
        min_amount_shannons = 1_000
        max_funding_shannons = {}
        accept_funding_shannons = {}
        max_inflight_opens = 1
        open_failure_cooldown_seconds = 0
        self_funded_reserve = false
        "#,
        u128::from(CELL_RESERVE_SHANNONS) + 100_000,
        u128::from(CELL_RESERVE_SHANNONS) + 50_000,
    );
    let (policy, config) = applied_config(&policy_toml, TESTNET_TEMPLATE);
    let mut lsp = start_lsp(config).await;
    let mut payer = NetworkNode::new_with_node_name("inflight-payer").await;

    let reached = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let middleware = GatedFundMiddleware {
        triggered: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        reached: reached.clone(),
        release: release_rx,
    };
    let lsp_pubkey_hex = hex::encode(lsp.pubkey.serialize());
    let max_amount = u128::from(policy.receiver_max_amount_shannons());
    let max_fee = u128::from(policy.open_fee_shannons);
    let mut wallet_1 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("inflight-wallet-1".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |cfg| {
                cfg.jit.lsp_pubkey = Some(lsp_pubkey_hex);
                cfg.jit.max_amount = Some(max_amount);
                cfg.jit.max_open_fee = Some(max_fee);
            })
            .build(),
    )
    .await;
    let mut wallet_2 = start_wallet(&lsp, &policy).await;

    payer.connect_to(&mut lsp).await;
    open_channel(&mut payer, lsp.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("payer opens a public channel");
    let payer_channel = wait_for_channel(&mut payer, lsp.pubkey).await;
    wait_for_channel(&mut lsp, payer.pubkey).await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    sync_channel_funding_tx(
        &mut payer,
        payer_channel,
        &mut [&mut wallet_1, &mut wallet_2],
    )
    .await;
    wallet_1.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet_1, &mut lsp).await;
    wallet_2.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet_2, &mut lsp).await;

    let amount = 10_000_u128;
    let open_fee = u128::from(policy.open_fee_shannons);
    let invoice_1 = invoice(&wallet_1, amount).await;
    let invoice_2 = invoice(&wallet_2, amount).await;

    let payment_1 = payer
        .send_payment(payment(&invoice_1, amount + open_fee))
        .await
        .expect("send payment 1 to fill max_inflight_opens");
    tokio::time::timeout(Duration::from_secs(15), reached.notified())
        .await
        .expect("wallet_1 fund reached");

    let payment_2 = payer
        .send_payment(payment(&invoice_2, amount + open_fee))
        .await
        .expect("send payment 2 while inflight cap is full");
    payer.wait_until_failed(payment_2.payment_hash).await;
    assert!(channels_with(&wallet_2, lsp.pubkey).is_empty());

    release_tx.send(true).expect("release wallet_1 fund");
    let w1_channel = wait_for_channel(&mut wallet_1, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet_1.pubkey).await;
    payer.wait_until_success(payment_1.payment_hash).await;
    wait_for_local_balance(&wallet_1, w1_channel, amount).await;

    let invoice_3 = invoice(&wallet_2, amount).await;
    let payment_3 = payer
        .send_payment(payment(&invoice_3, amount + open_fee))
        .await
        .expect("send payment 3 after inflight slot freed");
    let w2_channel = wait_for_channel(&mut wallet_2, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet_2.pubkey).await;
    payer.wait_until_success(payment_3.payment_hash).await;
    wait_for_local_balance(&wallet_2, w2_channel, amount).await;
}

#[derive(Clone, Debug)]
struct ToggleFailFundMiddleware {
    fail_fund: Arc<std::sync::atomic::AtomicBool>,
    fund_calls: Arc<AtomicUsize>,
}

#[ractor::async_trait]
impl fnn::ckb::tests::test_utils::MockChainActorMiddleware for ToggleFailFundMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ractor::ActorRef<fnn::ckb::CkbChainMessage>,
        message: fnn::ckb::CkbChainMessage,
        _state: &mut fnn::ckb::tests::test_utils::MockChainActorState,
    ) -> Result<Option<fnn::ckb::CkbChainMessage>, ractor::ActorProcessingErr> {
        if let fnn::ckb::CkbChainMessage::Fund(_tx, _request, reply) = message {
            self.fund_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_fund.load(Ordering::SeqCst) {
                let _ = reply.send(Err(fnn::ckb::FundingError::DeadCell));
                return Ok(None);
            }
            return Ok(Some(fnn::ckb::CkbChainMessage::Fund(_tx, _request, reply)));
        }
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn fnn::ckb::tests::test_utils::MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn open_failure_cooldown_blocks_immediate_retry() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();

    let policy_toml = format!(
        r#"
        chain = "testnet"
        open_fee_shannons = 1_000
        min_amount_shannons = 1_000
        max_funding_shannons = {}
        accept_funding_shannons = {}
        max_inflight_opens = 4
        open_failure_cooldown_seconds = 60
        self_funded_reserve = false
        "#,
        u128::from(CELL_RESERVE_SHANNONS) + 100_000,
        u128::from(CELL_RESERVE_SHANNONS) + 50_000,
    );
    let (policy, config) = applied_config(&policy_toml, TESTNET_TEMPLATE);
    let mut lsp = start_lsp(config).await;
    let mut payer = NetworkNode::new_with_node_name("cooldown-payer").await;

    let fail_fund = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fund_calls = Arc::new(AtomicUsize::new(0));
    let middleware = ToggleFailFundMiddleware {
        fail_fund: fail_fund.clone(),
        fund_calls: fund_calls.clone(),
    };
    let lsp_pubkey_hex = hex::encode(lsp.pubkey.serialize());
    let max_amount = u128::from(policy.receiver_max_amount_shannons());
    let max_fee = u128::from(policy.open_fee_shannons);
    let mut wallet = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("cooldown-wallet".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |cfg| {
                cfg.jit.lsp_pubkey = Some(lsp_pubkey_hex);
                cfg.jit.max_amount = Some(max_amount);
                cfg.jit.max_open_fee = Some(max_fee);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    open_channel(&mut payer, lsp.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("payer opens a public channel");
    let payer_channel = wait_for_channel(&mut payer, lsp.pubkey).await;
    wait_for_channel(&mut lsp, payer.pubkey).await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    sync_channel_funding_tx(&mut payer, payer_channel, &mut [&mut wallet]).await;
    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;

    let amount = 10_000_u128;
    let open_fee = u128::from(policy.open_fee_shannons);
    let invoice_1 = invoice(&wallet, amount).await;
    let payment_1 = payer
        .send_payment(payment(&invoice_1, amount + open_fee))
        .await
        .expect("send payment 1 expecting wallet reserve fund failure");
    payer.wait_until_failed(payment_1.payment_hash).await;
    assert_eq!(fund_calls.load(Ordering::SeqCst), 1);
    assert!(channels_with(&wallet, lsp.pubkey).is_empty());

    fail_fund.store(false, Ordering::SeqCst);
    let invoice_2 = invoice(&wallet, amount).await;
    let payment_2 = payer
        .send_payment(payment(&invoice_2, amount + open_fee))
        .await
        .expect("send payment 2 during cooldown");
    payer.wait_until_failed(payment_2.payment_hash).await;
    assert_eq!(
        fund_calls.load(Ordering::SeqCst),
        1,
        "LSP must reject retry during cooldown without re-sending OpenChannel"
    );
    assert!(channels_with(&wallet, lsp.pubkey).is_empty());
}

fn applied_config(policy_toml: &str, template: &str) -> (Policy, FiberConfig) {
    let policy = Policy::from_toml(policy_toml).expect("policy");
    let rendered = apply::render(&policy, &plant_wallet_keys(template)).expect("apply");
    for key in ["lsp_pubkey", "max_amount", "max_open_fee"] {
        assert!(
            !active_setting(rendered.as_str(), key),
            "{key} is still an active setting"
        );
    }
    let config = parse_fiber(&rendered);
    config.validate().expect("fnn accepts the applied config");
    (policy, config)
}

#[tokio::test(flavor = "multi_thread")]
async fn shipped_testnet_policy_holds_payment_while_zero_ckb_wallet_is_offline() {
    let _turn = NODE_TESTS.lock().await;
    init_tracing();

    let (policy, config) = applied_config(include_str!("../policy/testnet.toml"), TESTNET_TEMPLATE);
    assert_eq!(policy.offline_hold_seconds, 60);
    assert_eq!(policy.registration_ttl_seconds, 604_800);

    let mut lsp = start_lsp(config).await;
    let mut payer = NetworkNode::new_with_node_name("offline-hold-payer").await;
    let lsp_pubkey_hex = hex::encode(lsp.pubkey.serialize());
    let max_amount = u128::from(policy.receiver_max_amount_shannons());
    let max_fee = u128::from(policy.open_fee_shannons);
    let (middleware, fund_calls) = ZeroBalanceWalletMiddleware::new();
    let mut wallet = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("offline-hold-wallet".to_string()))
            .mock_chain_actor_middleware(Box::new(middleware))
            .fiber_config_updater(move |cfg| {
                cfg.jit.lsp_pubkey = Some(lsp_pubkey_hex);
                cfg.jit.max_amount = Some(max_amount);
                cfg.jit.max_open_fee = Some(max_fee);
            })
            .build(),
    )
    .await;

    payer.connect_to(&mut lsp).await;
    open_channel(&mut payer, lsp.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("payer opens a public channel");
    let payer_channel = wait_for_channel(&mut payer, lsp.pubkey).await;
    wait_for_channel(&mut lsp, payer.pubkey).await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    sync_channel_funding_tx(&mut payer, payer_channel, &mut [&mut wallet]).await;
    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;

    let amount = 150 * u128::from(SHANNONS_PER_CKB);
    let open_fee = u128::from(policy.open_fee_shannons);
    let quoted = invoice(&wallet, amount).await;
    assert_eq!(quoted.jit_open_fee(), None);

    // Go offline after registering; LSP holds the payment under shipped offline_hold_seconds = 60.
    wallet.stop().await;
    lsp.expect_debug_event("JitChannelUnregistered").await;

    let paid = payer
        .send_payment(payment(&quoted, 20_000_000))
        .await
        .expect("send payment while 0-CKB wallet is offline");
    lsp.expect_debug_event("JitOfflinePaymentHeld").await;

    // Wallet comes back online and re-registers; held payment opens and settles cleanly.
    wallet.start().await;
    sync_channel_funding_tx(&mut payer, payer_channel, &mut [&mut wallet]).await;
    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;

    let channel_id = wait_for_channel(&mut wallet, lsp.pubkey).await;
    wait_for_channel(&mut lsp, wallet.pubkey).await;
    payer.wait_until_success(paid.payment_hash).await;

    let reserve = u128::from(
        wallet
            .get_channel_actor_state(channel_id)
            .local_reserved_ckb_amount,
    );
    let expected_balance = amount - reserve - open_fee;
    wait_for_local_balance(&wallet, channel_id, expected_balance).await;
    assert_eq!(fund_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn strips_nested_jit_wallet_block_before_parsing_fnn_config() {
    let policy = Policy::from_toml(include_str!("../policy/testnet.toml")).expect("policy");
    let planted = plant_wallet_keys(TESTNET_TEMPLATE);
    let rendered = apply::render(&policy, &planted).expect("apply");
    for key in ["lsp_pubkey", "max_amount", "max_open_fee"] {
        assert!(
            !active_setting(rendered.as_str(), key),
            "{key} is still an active setting"
        );
    }
    let config = parse_fiber(&rendered);
    config.validate().expect("fnn accepts the applied config");
    assert!(config.jit_lsp_pubkey().is_none());
    assert!(config.jit_max_amount().is_none());
    assert!(config.jit_max_open_fee().is_none());
    assert!(config.jit_service_enabled());
}

fn plant_wallet_keys(template: &str) -> String {
    template.replacen(
        "\n  chain:",
        "\n  jit:\n    lsp_pubkey: \"02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n    max_amount: 1\n    max_open_fee: 1\n  chain:",
        1,
    )
}

fn parse_fiber(config_yaml: &str) -> FiberConfig {
    let section = fiber_section(config_yaml);
    let opt: <FiberConfig as ClapSerde>::Opt = serde_yaml::from_str(&section)
        .unwrap_or_else(|error| panic!("fnn rejected the applied config: {error}\n{section}"));
    FiberConfig::from(opt)
}

fn fiber_section(config_yaml: &str) -> String {
    let mut inside = false;
    let mut lines = Vec::new();
    for line in config_yaml.lines() {
        if !inside {
            if line.trim() == "fiber:" {
                inside = true;
            }
            continue;
        }
        if is_top_level_key(line) {
            break;
        }
        if let Some(stripped) = line.strip_prefix("  ") {
            lines.push(stripped.to_string());
        } else {
            lines.push(line.trim_start().to_string());
        }
    }
    assert!(inside, "config has no fiber section");
    lines.join("\n")
}

fn active_setting(config_yaml: &str, key: &str) -> bool {
    let prefix = format!("{key}:");
    config_yaml.lines().any(|line| {
        let trimmed = line.trim_start();
        !trimmed.starts_with('#') && trimmed.starts_with(&prefix)
    })
}

fn is_top_level_key(line: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    let trimmed = line.trim();
    !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed.contains(':')
}

fn copy_lsp_config(target: &mut FiberConfig, parsed: &FiberConfig) {
    target.jit = parsed.jit.clone();
    target.auto_accept_channel_ckb_funding_amount = parsed.auto_accept_channel_ckb_funding_amount;
    target.open_channel_auto_accept_min_ckb_funding_amount =
        parsed.open_channel_auto_accept_min_ckb_funding_amount;
}

async fn start_lsp(parsed: FiberConfig) -> NetworkNode {
    NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("Studio LSP".to_string()))
            .fiber_config_updater(move |config| {
                copy_lsp_config(config, &parsed);
            })
            .build(),
    )
    .await
}

async fn start_wallet(lsp: &NetworkNode, policy: &Policy) -> NetworkNode {
    let pubkey = hex::encode(lsp.pubkey.serialize());
    let max_amount = u128::from(policy.receiver_max_amount_shannons());
    let max_fee = u128::from(policy.open_fee_shannons);
    NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("fiber-wallet".to_string()))
            .fiber_config_updater(move |config| {
                config.jit.lsp_pubkey = Some(pubkey);
                config.jit.max_amount = Some(max_amount);
                config.jit.max_open_fee = Some(max_fee);
            })
            .build(),
    )
    .await
}

async fn sync_channel_funding_tx(
    source: &mut NetworkNode,
    channel_id: Hash256,
    targets: &mut [&mut NetworkNode],
) {
    let funding_outpoint = source
        .get_channel_actor_state(channel_id)
        .must_get_funding_transaction_outpoint();
    let funding_tx = source
        .get_transaction_view_from_hash(funding_outpoint.tx_hash().into())
        .await
        .expect("public channel funding tx");
    for target in targets {
        target.submit_tx(funding_tx.clone()).await;
    }
}

async fn connect_payer_and_wallet(
    config: FiberConfig,
    policy: &Policy,
) -> (NetworkNode, NetworkNode, NetworkNode) {
    let mut lsp = start_lsp(config).await;
    let mut payer = NetworkNode::new_with_node_name("payer").await;
    let mut wallet = start_wallet(&lsp, policy).await;

    payer.connect_to(&mut lsp).await;
    open_channel(&mut payer, lsp.pubkey, HUGE_CKB_AMOUNT, true, Some(0))
        .await
        .expect("payer opens a public channel");
    let payer_channel = wait_for_channel(&mut payer, lsp.pubkey).await;
    wait_for_channel(&mut lsp, payer.pubkey).await;
    wait_for_network_graph_update(&payer, 1).await;
    wait_until_node_supports_trampoline_routing(&payer, &lsp).await;

    sync_channel_funding_tx(&mut payer, payer_channel, &mut [&mut wallet]).await;
    wallet.connect_to(&mut lsp).await;
    wait_for_registration(&mut wallet, &mut lsp).await;
    (payer, lsp, wallet)
}

async fn wait_for_registration(wallet: &mut NetworkNode, lsp: &mut NetworkNode) {
    wallet.expect_debug_event("JitChannelRegisterSent").await;
    lsp.expect_debug_event("JitChannelRegistered").await;
    wallet
        .expect_debug_event("JitChannelRegisterAccepted")
        .await;
}

async fn try_invoice(wallet: &NetworkNode, amount: u128) -> Result<CkbInvoice, String> {
    let rpc = InvoiceRpcServerImpl::new(
        wallet.store.clone(),
        Some(wallet.network_actor.clone()),
        Some(wallet.fiber_config.clone()),
    );
    let result = rpc
        .new_invoice(
            &http::Extensions::new(),
            NewInvoiceParams {
                amount,
                description: Some("studio-lsp".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: None,
                expiry: None,
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: None,
            },
        )
        .await
        .map_err(|err| err.message().to_string())?;
    CkbInvoice::from_str(&result.invoice_address).map_err(|err| err.to_string())
}

async fn invoice(wallet: &NetworkNode, amount: u128) -> CkbInvoice {
    try_invoice(wallet, amount).await.expect("new invoice")
}

fn payment(invoice: &CkbInvoice, max_fee_amount: u128) -> SendPaymentCommand {
    SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_fee_amount: Some(max_fee_amount),
        ..Default::default()
    }
}

async fn accept_channel(node: &mut NetworkNode, peer: Pubkey, funding_amount: u128) {
    let temp_channel_id = node
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, channel_id)
                if *pubkey == peer =>
            {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id,
                funding_amount,
                shutdown_script: None,
                max_tlc_value_in_flight: None,
                max_tlc_number_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: Some(0),
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    };
    call!(node.network_actor, message)
        .expect("node alive")
        .expect("accept channel");
}

async fn open_channel(
    from: &mut NetworkNode,
    to: Pubkey,
    funding_amount: u128,
    public: bool,
    tlc_fee_proportional_millionths: Option<u128>,
) -> Result<(), String> {
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: to,
                funding_amount,
                public,
                one_way: false,
                shutdown_script: None,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths,
                max_tlc_value_in_flight: None,
                max_tlc_number_in_flight: None,
            },
            rpc_reply,
        ))
    };
    call!(from.network_actor, message)
        .expect("node alive")
        .map(|_| ())
}

async fn wait_for_channel(node: &mut NetworkNode, peer: Pubkey) -> Hash256 {
    node.expect_to_process_event(|event| match event {
        NetworkServiceEvent::ChannelReady(pubkey, channel_id, _) if *pubkey == peer => {
            Some(*channel_id)
        }
        _ => None,
    })
    .await
}

fn channels_with(node: &NetworkNode, peer: Pubkey) -> Vec<Hash256> {
    node.store.get_channel_ids_by_pubkey(&peer)
}

async fn wait_for_local_balance(node: &NetworkNode, channel_id: Hash256, expected: u128) {
    let mut got = node.get_local_balance_from_channel(channel_id);
    for _ in 0..250 {
        if got == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        got = node.get_local_balance_from_channel(channel_id);
    }
    assert_eq!(got, expected);
}

async fn wait_for_remote_balance(node: &NetworkNode, channel_id: Hash256, expected: u128) {
    let mut got = node.get_remote_balance_from_channel(channel_id);
    for _ in 0..250 {
        if got == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        got = node.get_remote_balance_from_channel(channel_id);
    }
    assert_eq!(got, expected);
}

async fn wait_for_total_local_balance(node: &NetworkNode, channels: &[Hash256], expected: u128) {
    let mut got = 0;
    for _ in 0..250 {
        got = channels
            .iter()
            .map(|channel_id| node.get_local_balance_from_channel(*channel_id))
            .sum();
        if got == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(got, expected);
}
