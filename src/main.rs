use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

use clap::{Parser, Subcommand};
use studio_lsp::apply::{self, ApplyError};
use studio_lsp::policy::Policy;
use studio_lsp::snippet::{self, SnippetError};

#[derive(Parser)]
#[command(
    name = "studio-lsp",
    about = "Operate Studio LSP, the Fiber liquidity service for Fiber Studio."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show the fee and funding limits in a policy file.
    Check {
        #[arg(long)]
        policy: PathBuf,
    },
    /// Write Studio LSP's JIT service settings into an fnn config.yml.
    Apply {
        #[arg(long)]
        policy: PathBuf,
        #[arg(long)]
        fnn_config: PathBuf,
    },
    /// Print the Fiber Studio liquidity.json entry for this node.
    Snippet {
        #[arg(long)]
        policy: PathBuf,
        #[arg(long)]
        pubkey: String,
        #[arg(long)]
        multiaddr: String,
    },
    /// Write this node into Fiber Studio's liquidity.json for the policy network.
    Publish {
        #[arg(long)]
        policy: PathBuf,
        #[arg(long)]
        pubkey: String,
        #[arg(long)]
        multiaddr: String,
        #[arg(long)]
        liquidity_json: PathBuf,
    },
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Check { policy } => match load_policy(&policy) {
            Ok(policy) => {
                println!("{}", summary(&policy));
                ExitCode::SUCCESS
            }
            Err(message) => fail(message),
        },
        Command::Apply { policy, fnn_config } => match apply_policy(&policy, &fnn_config) {
            Ok(()) => {
                println!(
                    "Wrote Studio LSP service settings to {}",
                    fnn_config.display()
                );
                ExitCode::SUCCESS
            }
            Err(message) => fail(message),
        },
        Command::Snippet {
            policy,
            pubkey,
            multiaddr,
        } => match load_policy(&policy).and_then(|policy| {
            snippet::studio_entry(&policy, &pubkey, &multiaddr).map_err(snippet_message)
        }) {
            Ok(entry) => {
                println!("{entry}");
                ExitCode::SUCCESS
            }
            Err(message) => fail(message),
        },
        Command::Publish {
            policy,
            pubkey,
            multiaddr,
            liquidity_json,
        } => match publish(&policy, &pubkey, &multiaddr, &liquidity_json) {
            Ok(()) => {
                println!("Wrote the Studio LSP entry to {}", liquidity_json.display());
                ExitCode::SUCCESS
            }
            Err(message) => fail(message),
        },
    }
}

fn publish(
    policy_path: &PathBuf,
    pubkey: &str,
    multiaddr: &str,
    liquidity_json: &PathBuf,
) -> Result<(), String> {
    let policy = load_policy(policy_path)?;
    let current = fs::read_to_string(liquidity_json)
        .map_err(|error| format!("failed to read {}: {error}", liquidity_json.display()))?;
    let rendered = snippet::merge_liquidity_manifest(&policy, pubkey, multiaddr, &current)
        .map_err(snippet_message)?;
    atomic_write_preserving_metadata(liquidity_json, &rendered)
}

fn load_policy(path: &PathBuf) -> Result<Policy, String> {
    let raw = fs::read_to_string(path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    Policy::from_toml(&raw)
}

fn apply_policy(policy_path: &PathBuf, config_path: &PathBuf) -> Result<(), String> {
    let policy = load_policy(policy_path)?;
    let raw = fs::read_to_string(config_path)
        .map_err(|error| format!("failed to read {}: {error}", config_path.display()))?;
    let rendered = apply::render(&policy, &raw).map_err(apply_message)?;
    atomic_write_preserving_metadata(config_path, &rendered)
}

fn atomic_write_preserving_metadata(target: &Path, content: &str) -> Result<(), String> {
    let dest = if fs::symlink_metadata(target)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::canonicalize(target)
            .map_err(|error| format!("failed to resolve symlink {}: {error}", target.display()))?
    } else {
        target.to_path_buf()
    };
    let existing_permissions = fs::metadata(&dest).ok().map(|meta| meta.permissions());
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = dest.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_result = (|| -> Result<(), String> {
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("failed to create {}: {error}", temporary.display()))?;
        file.write_all(content.as_bytes())
            .map_err(|error| format!("failed to write {}: {error}", temporary.display()))?;
        file.sync_all()
            .map_err(|error| format!("failed to sync {}: {error}", temporary.display()))?;
        drop(file);
        if let Some(permissions) = existing_permissions {
            fs::set_permissions(&temporary, permissions).map_err(|error| {
                format!(
                    "failed to preserve permissions on {}: {error}",
                    temporary.display()
                )
            })?;
        }
        fs::rename(&temporary, &dest)
            .map_err(|error| format!("failed to replace {}: {error}", dest.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

fn summary(policy: &Policy) -> String {
    let mut text = format!(
        "{} on {}\nopen fee: {} shannons\nminimum payment: {} shannons\nmaximum funding: {} shannons\naccept funding: {} shannons\nmin wallet funding (above reserve): {} shannons\ninbound cushion: {} shannons\nwallet payment cap: {} shannons\nchannels opening at once: {}\nmax inbound peers: {}\nopen failure cooldown: {}s\noffline hold: {}s\nregistration ttl: {}s\nself-funded reserve: {}\nsponsor receiver reserve: {}",
        policy.announced_node_name.trim(),
        policy.chain,
        policy.open_fee_shannons,
        policy.min_amount_shannons,
        policy.max_funding_shannons,
        policy.accept_funding_shannons,
        policy.min_wallet_funding_shannons,
        policy.inbound_cushion_shannons(),
        policy.receiver_max_amount_shannons(),
        policy.max_inflight_opens,
        policy.max_inbound_peers,
        policy.open_failure_cooldown_seconds,
        policy.offline_hold_seconds,
        policy.registration_ttl_seconds,
        policy.self_funded_reserve,
        policy.sponsor_receiver_reserve,
    );
    if policy.sponsor_receiver_reserve {
        text.push_str(&format!(
            "\nsponsor allowed peers: {}\nsponsor max total: {} shannons",
            policy.normalized_sponsor_allowed_peers().join(", "),
            policy.sponsor_max_total_ckb_shannons.unwrap_or(0),
        ));
    }
    text
}

fn apply_message(error: ApplyError) -> String {
    match error {
        ApplyError::MissingFiberSection => "config is missing a fiber: section".to_string(),
        ApplyError::MissingChain => "config fiber section is missing chain".to_string(),
        ApplyError::ChainMismatch { found, expected } => {
            format!("config chain is {found}, policy chain is {expected}")
        }
        ApplyError::UnsupportedConfig(message) | ApplyError::InvalidPolicy(message) => message,
    }
}

fn snippet_message(error: SnippetError) -> String {
    match error {
        SnippetError::InvalidPolicy(message) => message,
        SnippetError::InvalidPubkey => {
            "pubkey must be a compressed secp256k1 public key (66 hex characters)".to_string()
        }
        SnippetError::InvalidMultiaddr(message) => message,
        SnippetError::InvalidManifest(message) => message,
    }
}

fn fail(message: String) -> ExitCode {
    eprintln!("{message}");
    ExitCode::from(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_shows_node_name_and_self_funded_reserve() {
        let mut policy = Policy::from_toml(include_str!("../policy/testnet.toml")).unwrap();
        policy.announced_node_name = "My Test LSP".to_string();
        let text = summary(&policy);
        assert!(text.starts_with("My Test LSP on testnet\n"), "{text}");
        assert!(
            text.contains("\nmin wallet funding (above reserve): 10000000000 shannons\n"),
            "{text}"
        );
        assert!(text.contains("\noffline hold: 60s\n"), "{text}");
        assert!(text.contains("\nregistration ttl: 604800s\n"), "{text}");
        assert!(text.contains("\nself-funded reserve: true\n"), "{text}");
        assert!(text.contains("\nsponsor receiver reserve: false"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn apply_policy_preserves_0600_mode_and_symlinks_without_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("studio-lsp-perm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let real_config = dir.join("config.yml");
        fs::write(
            &real_config,
            "fiber:\n  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"\n  chain: testnet\n",
        )
        .unwrap();
        fs::set_permissions(&real_config, fs::Permissions::from_mode(0o600)).unwrap();

        let link = dir.join("config-link.yml");
        std::os::unix::fs::symlink(&real_config, &link).unwrap();

        let policy_path = PathBuf::from("policy/testnet.toml");
        apply_policy(&policy_path, &link).unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let mode = fs::metadata(&real_config).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected mode 0600, got {:o}", mode);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
