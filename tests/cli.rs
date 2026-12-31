use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use secp256k1::{PublicKey, SecretKey, SECP256K1};
use serde_json::Value;

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_studio-lsp")
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(bin_path())
        .current_dir(manifest_dir())
        .args(args)
        .output()
        .expect("run studio-lsp binary")
}

fn test_identity(seed: u8) -> (String, String) {
    let secret = SecretKey::from_slice(&[seed; 32]).expect("secret");
    let pubkey = PublicKey::from_secret_key(SECP256K1, &secret);
    let bytes = pubkey.serialize();
    let pubkey_hex = hex::encode(bytes);
    let peer_id = tentacle_secio::PeerId::from_public_key(
        &tentacle_secio::PublicKey::from_raw_key(bytes.to_vec()),
    )
    .to_base58();
    let multiaddr = format!("/dns4/lsp.example/tcp/8228/p2p/{peer_id}");
    (pubkey_hex, multiaddr)
}

#[test]
fn cli_check_succeeds_for_shipped_policies_and_fails_on_errors() {
    for (policy_path, network, min_wallet_funding) in [
        ("policy/testnet.toml", "testnet", "10000000000"),
        ("policy/mainnet.toml", "mainnet", "50000000000"),
    ] {
        let output = run_cli(&["check", "--policy", policy_path]);
        assert!(
            output.status.success(),
            "check failed for {policy_path}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
        assert!(
            stdout.contains(&format!("Studio LSP on {network}")),
            "{stdout}"
        );
        assert!(stdout.contains("self-funded reserve: true"), "{stdout}");
        assert!(stdout.contains("open fee: 1000000000 shannons"), "{stdout}");
        assert!(
            stdout.contains(&format!(
                "min wallet funding (above reserve): {min_wallet_funding} shannons"
            )),
            "{stdout}"
        );
        assert!(stdout.contains("offline hold: 60s"), "{stdout}");
        assert!(stdout.contains("registration ttl: 604800s"), "{stdout}");
        assert!(
            stdout.contains("wallet payment cap: 90000000000 shannons"),
            "{stdout}"
        );
    }

    let missing = run_cli(&["check", "--policy", "policy/does-not-exist.toml"]);
    assert!(!missing.status.success());
    let missing_stderr = String::from_utf8(missing.stderr).expect("utf8 stderr");
    assert!(
        missing_stderr.contains("failed to read"),
        "{missing_stderr}"
    );

    let dir = TempDir::new("studio-lsp-cli-check");
    let bad_policy = dir.path().join("bad.toml");
    fs::write(&bad_policy, "chain = \"devnet\"\n").expect("write bad policy");
    let invalid = run_cli(&["check", "--policy", bad_policy.to_str().unwrap()]);
    assert!(!invalid.status.success());
    assert!(!invalid.stderr.is_empty());
}

#[test]
fn cli_apply_updates_config_idempotently_and_rejects_chain_mismatch() {
    let dir = TempDir::new("studio-lsp-cli-apply");
    let config_path = dir.path().join("config.yml");
    fs::copy(
        manifest_dir().join("tests/fixtures/testnet.yml"),
        &config_path,
    )
    .expect("copy testnet fixture");
    let config_arg = config_path.to_str().unwrap();

    let first = run_cli(&[
        "apply",
        "--policy",
        "policy/testnet.toml",
        "--fnn-config",
        config_arg,
    ]);
    assert!(
        first.status.success(),
        "apply failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let stdout = String::from_utf8(first.stdout).expect("utf8 stdout");
    assert!(
        stdout.contains("Wrote Studio LSP service settings"),
        "{stdout}"
    );
    let rendered_once = fs::read_to_string(&config_path).expect("read config");
    assert!(rendered_once.contains("self_funded_reserve: true"));
    assert!(rendered_once.contains("max_inbound_peers: 256"));

    let second = run_cli(&[
        "apply",
        "--policy",
        "policy/testnet.toml",
        "--fnn-config",
        config_arg,
    ]);
    assert!(
        second.status.success(),
        "second apply failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let rendered_twice = fs::read_to_string(&config_path).expect("read config again");
    assert_eq!(rendered_once, rendered_twice);

    let mismatch = run_cli(&[
        "apply",
        "--policy",
        "policy/mainnet.toml",
        "--fnn-config",
        config_arg,
    ]);
    assert!(!mismatch.status.success());
    let mismatch_stderr = String::from_utf8(mismatch.stderr).expect("utf8 stderr");
    assert!(
        mismatch_stderr.contains("config chain is testnet, policy chain is mainnet"),
        "{mismatch_stderr}"
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("read config after mismatch"),
        rendered_once
    );
}

#[test]
fn cli_snippet_and_publish_validate_inputs_and_preserve_other_network() {
    let (pubkey, multiaddr) = test_identity(11);
    let (_other_pubkey, other_multiaddr) = test_identity(12);

    let snippet = run_cli(&[
        "snippet",
        "--policy",
        "policy/testnet.toml",
        "--pubkey",
        &pubkey,
        "--multiaddr",
        &multiaddr,
    ]);
    assert!(
        snippet.status.success(),
        "snippet failed: {}",
        String::from_utf8_lossy(&snippet.stderr)
    );
    let entry: Value = serde_json::from_slice(&snippet.stdout).expect("parse snippet json");
    assert_eq!(entry["mode"], "lsp");
    assert_eq!(entry["label"], "Studio LSP");
    assert_eq!(entry["pubkey"], pubkey);
    assert_eq!(entry["multiaddr"], multiaddr);
    assert_eq!(entry["maxAmountShannons"], "90000000000");
    assert_eq!(entry["maxOpenFeeShannons"], "1000000000");

    let dir = TempDir::new("studio-lsp-cli-publish");
    let manifest_path = dir.path().join("liquidity.json");
    fs::write(
        &manifest_path,
        "{\n  \"testnet\": { \"mode\": \"hub\", \"relayId\": \"old\" },\n  \"mainnet\": { \"mode\": \"hub\", \"relayId\": \"keep\" }\n}\n",
    )
    .expect("write liquidity.json");

    let publish = run_cli(&[
        "publish",
        "--policy",
        "policy/testnet.toml",
        "--pubkey",
        &pubkey,
        "--multiaddr",
        &multiaddr,
        "--liquidity-json",
        manifest_path.to_str().unwrap(),
    ]);
    assert!(
        publish.status.success(),
        "publish failed: {}",
        String::from_utf8_lossy(&publish.stderr)
    );
    let updated_raw = fs::read_to_string(&manifest_path).expect("read liquidity.json");
    assert!(updated_raw.ends_with('\n'));
    let updated: Value = serde_json::from_str(&updated_raw).expect("parse liquidity.json");
    assert_eq!(updated["testnet"]["mode"], "lsp");
    assert_eq!(updated["testnet"]["pubkey"], pubkey);
    assert_eq!(updated["testnet"]["multiaddr"], multiaddr);
    assert_eq!(updated["mainnet"]["mode"], "hub");
    assert_eq!(updated["mainnet"]["relayId"], "keep");

    let bad_peer = run_cli(&[
        "snippet",
        "--policy",
        "policy/testnet.toml",
        "--pubkey",
        &pubkey,
        "--multiaddr",
        &other_multiaddr,
    ]);
    assert!(!bad_peer.status.success());
    let bad_peer_stderr = String::from_utf8(bad_peer.stderr).expect("utf8 stderr");
    assert!(
        bad_peer_stderr.contains("does not match"),
        "{bad_peer_stderr}"
    );

    let bad_pubkey = run_cli(&[
        "snippet",
        "--policy",
        "policy/testnet.toml",
        "--pubkey",
        "02aa",
        "--multiaddr",
        &multiaddr,
    ]);
    assert!(!bad_pubkey.status.success());
    let bad_pubkey_stderr = String::from_utf8(bad_pubkey.stderr).expect("utf8 stderr");
    assert!(
        bad_pubkey_stderr.contains("compressed secp256k1 public key"),
        "{bad_pubkey_stderr}"
    );
}
