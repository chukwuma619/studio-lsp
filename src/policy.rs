use secp256k1::PublicKey;
use serde::Deserialize;
use thiserror::Error;

pub const SHANNONS_PER_CKB: u64 = 100_000_000;

/// Commitment cell plus shutdown fee. Fiber rejects channel funding below this.
pub const CELL_RESERVE_SHANNONS: u64 = 100 * SHANNONS_PER_CKB;

/// Default inbound peer cap for a public LSP so wallet registrations are not evicted early.
pub const DEFAULT_MAX_INBOUND_PEERS: usize = 256;

/// Default JIT funding negotiation timeout in seconds (matches Fiber's default).
pub const DEFAULT_FUNDING_TIMEOUT_SECONDS: u64 = 180;

/// Default cooldown after a failed or aborted JIT channel open in seconds (matches Fiber's default).
pub const DEFAULT_OPEN_FAILURE_COOLDOWN_SECONDS: u64 = 30;

/// Default timeout waiting for receiver preimage on a pre-broadcast JIT channel (seconds).
pub const DEFAULT_PREIMAGE_TIMEOUT_SECONDS: u64 = 15;

/// Default per-IP limit for concurrent in-flight JIT channel opens.
pub const DEFAULT_MAX_INFLIGHT_OPENS_PER_IP: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub chain: String,
    #[serde(default = "default_node_name")]
    pub announced_node_name: String,
    pub open_fee_shannons: u64,
    pub min_amount_shannons: u64,
    pub max_funding_shannons: u64,
    pub accept_funding_shannons: u64,
    #[serde(default = "default_inflight_opens")]
    pub max_inflight_opens: usize,
    #[serde(default = "default_max_inbound_peers")]
    pub max_inbound_peers: usize,
    #[serde(default = "default_funding_timeout_seconds")]
    pub funding_timeout_seconds: u64,
    #[serde(default = "default_open_failure_cooldown_seconds")]
    pub open_failure_cooldown_seconds: u64,
    #[serde(default)]
    pub sponsor_receiver_reserve: bool,
    #[serde(default)]
    pub sponsor_allowed_peers: Vec<String>,
    #[serde(default)]
    pub sponsor_max_total_ckb_shannons: Option<u64>,
    #[serde(default)]
    pub self_funded_reserve: bool,
    #[serde(default)]
    pub preimage_timeout_seconds: Option<u64>,
    #[serde(default)]
    pub max_inflight_opens_per_ip: Option<usize>,
}

fn default_node_name() -> String {
    "Studio LSP".to_string()
}

/// Characters that would break the double-quoted YAML scalar `apply` writes.
fn invalid_node_name_char(character: char) -> bool {
    character.is_control()
        || character == '"'
        || character == '#'
        || character == '\\'
        || character == '\u{0085}'
        || character == '\u{2028}'
        || character == '\u{2029}'
}

fn default_inflight_opens() -> usize {
    8
}

fn default_max_inbound_peers() -> usize {
    DEFAULT_MAX_INBOUND_PEERS
}

fn default_funding_timeout_seconds() -> u64 {
    DEFAULT_FUNDING_TIMEOUT_SECONDS
}

fn default_open_failure_cooldown_seconds() -> u64 {
    DEFAULT_OPEN_FAILURE_COOLDOWN_SECONDS
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("chain must be testnet or mainnet")]
    Chain,
    #[error("announced node name must be a single line without quotes, hashes, or backslashes")]
    NodeName,
    #[error(
        "max funding must cover the {CELL_RESERVE_SHANNONS} shannon cell reserve plus a payment"
    )]
    Funding,
    #[error(
        "max funding must cover both 100 CKB cell reserves ({} shannons) plus a payment when sponsoring receiver reserves",
        2 * CELL_RESERVE_SHANNONS
    )]
    SponsorFunding,
    #[error("minimum payment is larger than the largest payment Studio LSP can fund")]
    Minimum,
    #[error("max in-flight opens must be at least 1")]
    Inflight,
    #[error("max inbound peers must be at least 1")]
    MaxInboundPeers,
    #[error("funding timeout must be at least 1 second")]
    FundingTimeout,
    #[error("accept funding must leave spendable inbound above the cell reserve, and fit under max funding")]
    AcceptFunding,
    #[error("sponsor_receiver_reserve requires a non-empty sponsor_allowed_peers list")]
    SponsorAllowedPeersRequired,
    #[error("invalid pubkey in sponsor_allowed_peers: {0}")]
    InvalidSponsorPeer(String),
    #[error(
        "sponsor_receiver_reserve requires sponsor_max_total_ckb_shannons >= {CELL_RESERVE_SHANNONS} shannons"
    )]
    SponsorBudgetRequired,
    #[error(
        "max funding must cover both 100 CKB cell reserves ({} shannons) plus a payment when self_funded_reserve is enabled",
        2 * CELL_RESERVE_SHANNONS
    )]
    SelfFundedFunding,
    #[error(
        "self_funded_reserve requires min_amount_shannons > channel reserve + open_fee_shannons"
    )]
    SelfFundedMinimum,
    #[error("preimage timeout must be at least 1 second")]
    PreimageTimeout,
    #[error("max in-flight opens per IP must be at least 1")]
    MaxInflightOpensPerIp,
    #[error("self_funded_reserve and sponsor_receiver_reserve cannot both be enabled")]
    SelfFundedAndSponsorConflict,
}

impl Policy {
    pub fn from_toml(raw: &str) -> Result<Self, String> {
        let policy: Self = toml::from_str(raw).map_err(|error| error.to_string())?;
        policy.validate().map_err(|error| error.to_string())?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.chain != "testnet" && self.chain != "mainnet" {
            return Err(PolicyError::Chain);
        }
        let name = self.announced_node_name.trim();
        if name.is_empty() || name.chars().any(invalid_node_name_char) {
            return Err(PolicyError::NodeName);
        }
        if self.max_inflight_opens == 0 {
            return Err(PolicyError::Inflight);
        }
        if self.max_inbound_peers == 0 {
            return Err(PolicyError::MaxInboundPeers);
        }
        if self.funding_timeout_seconds == 0 {
            return Err(PolicyError::FundingTimeout);
        }
        if self.preimage_timeout_seconds == Some(0) {
            return Err(PolicyError::PreimageTimeout);
        }
        if self.max_inflight_opens_per_ip == Some(0) {
            return Err(PolicyError::MaxInflightOpensPerIp);
        }
        if self.max_funding_shannons <= CELL_RESERVE_SHANNONS {
            return Err(PolicyError::Funding);
        }
        for raw in &self.sponsor_allowed_peers {
            if normalize_compressed_pubkey(raw).is_none() {
                return Err(PolicyError::InvalidSponsorPeer(raw.clone()));
            }
        }
        if self.self_funded_reserve && self.sponsor_receiver_reserve {
            return Err(PolicyError::SelfFundedAndSponsorConflict);
        }
        if self.self_funded_reserve {
            if self.max_funding_shannons <= 2 * CELL_RESERVE_SHANNONS {
                return Err(PolicyError::SelfFundedFunding);
            }
            if self.min_amount_shannons
                <= CELL_RESERVE_SHANNONS.saturating_add(self.open_fee_shannons)
            {
                return Err(PolicyError::SelfFundedMinimum);
            }
        }
        if self.sponsor_receiver_reserve {
            if self.max_funding_shannons <= self.required_reserve_shannons() {
                return Err(PolicyError::SponsorFunding);
            }
            if self.sponsor_allowed_peers.is_empty() {
                return Err(PolicyError::SponsorAllowedPeersRequired);
            }
            if self
                .sponsor_max_total_ckb_shannons
                .is_none_or(|cap| cap < CELL_RESERVE_SHANNONS)
            {
                return Err(PolicyError::SponsorBudgetRequired);
            }
        }
        if self.min_amount_shannons > self.receiver_max_amount_shannons() {
            return Err(PolicyError::Minimum);
        }
        if self.accept_funding_shannons <= CELL_RESERVE_SHANNONS
            || self.accept_funding_shannons > self.max_funding_shannons
        {
            return Err(PolicyError::AcceptFunding);
        }
        Ok(())
    }

    pub fn normalized_sponsor_allowed_peers(&self) -> Vec<String> {
        self.sponsor_allowed_peers
            .iter()
            .filter_map(|raw| normalize_compressed_pubkey(raw))
            .collect()
    }

    /// Channel reserve(s) deducted from `max_funding_shannons` for an open.
    pub fn required_reserve_shannons(&self) -> u64 {
        if self.sponsor_receiver_reserve || self.self_funded_reserve {
            CELL_RESERVE_SHANNONS.saturating_mul(2)
        } else {
            CELL_RESERVE_SHANNONS
        }
    }

    /// Largest payment this node can fund for a receiver.
    /// The required channel reserve(s) are deducted before funding.
    pub fn receiver_max_amount_shannons(&self) -> u64 {
        self.max_funding_shannons
            .saturating_sub(self.required_reserve_shannons())
    }

    /// Spendable CKB left on this node's side after a just-in-time payment settles.
    pub fn inbound_cushion_shannons(&self) -> u64 {
        self.accept_funding_shannons
            .saturating_sub(CELL_RESERVE_SHANNONS)
    }
}

fn normalize_compressed_pubkey(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex_str = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex_str.len() != 66 || !hex_str.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let decoded = hex::decode(hex_str).ok()?;
    let bytes: [u8; 33] = decoded.try_into().ok()?;
    if bytes[0] != 0x02 && bytes[0] != 0x03 {
        return None;
    }
    PublicKey::from_slice(&bytes).ok()?;
    Some(hex_str.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_policies_fund_a_payment_above_the_reserve() {
        for raw in [
            include_str!("../policy/testnet.toml"),
            include_str!("../policy/mainnet.toml"),
        ] {
            let policy = Policy::from_toml(raw).expect("shipped policy");
            assert_eq!(policy.announced_node_name, "Studio LSP");
            assert!(policy.open_fee_shannons > 0);
            assert!(policy.receiver_max_amount_shannons() >= policy.min_amount_shannons);
            assert!(policy.max_funding_shannons > policy.receiver_max_amount_shannons());
            assert!(policy.accept_funding_shannons > CELL_RESERVE_SHANNONS);
            assert_eq!(
                policy.inbound_cushion_shannons() + CELL_RESERVE_SHANNONS,
                policy.accept_funding_shannons
            );
        }
    }

    #[test]
    fn rejects_a_funding_cap_that_cannot_cover_the_reserve() {
        let error = Policy::from_toml(
            r#"
            chain = "testnet"
            open_fee_shannons = 0
            min_amount_shannons = 0
            max_funding_shannons = 1
            accept_funding_shannons = 1
            "#,
        )
        .unwrap_err();
        assert!(error.contains("cell reserve"));
    }

    #[test]
    fn rejects_an_unknown_field_instead_of_using_a_default() {
        let error = Policy::from_toml(
            r#"
            chain = "testnet"
            open_fee_shannons = 1
            min_amount_shannon = 1
            min_amount_shannons = 1
            max_funding_shannons = 20000000000
            accept_funding_shannons = 20000000000
            "#,
        )
        .unwrap_err();
        assert!(error.contains("min_amount_shannon"));
    }

    #[test]
    fn rejects_a_missing_minimum_payment() {
        let error = Policy::from_toml(
            r#"
            chain = "testnet"
            open_fee_shannons = 1
            max_funding_shannons = 20000000000
            accept_funding_shannons = 20000000000
            "#,
        )
        .unwrap_err();
        assert!(error.contains("min_amount_shannons"));
    }

    #[test]
    fn rejects_a_name_that_can_break_out_of_a_yaml_string() {
        for name in ["lsp\\", "lsp\"", "lsp#", "a\u{2028}b", "a\nb"] {
            let error = Policy {
                announced_node_name: name.to_string(),
                ..shipped_amounts()
            }
            .validate()
            .unwrap_err();
            assert_eq!(error, PolicyError::NodeName, "{name:?}");
        }
        let error = Policy::from_toml(
            r#"
            chain = "testnet"
            announced_node_name = "lsp\\"
            open_fee_shannons = 1
            min_amount_shannons = 1
            max_funding_shannons = 20000000000
            accept_funding_shannons = 20000000000
            "#,
        )
        .unwrap_err();
        assert!(error.contains("node name"), "{error}");
    }

    fn shipped_amounts() -> Policy {
        Policy {
            chain: "testnet".to_string(),
            announced_node_name: "Studio LSP".to_string(),
            open_fee_shannons: 1,
            min_amount_shannons: 1,
            max_funding_shannons: 30_000_000_000,
            accept_funding_shannons: 20_000_000_000,
            max_inflight_opens: 8,
            max_inbound_peers: DEFAULT_MAX_INBOUND_PEERS,
            funding_timeout_seconds: DEFAULT_FUNDING_TIMEOUT_SECONDS,
            open_failure_cooldown_seconds: DEFAULT_OPEN_FAILURE_COOLDOWN_SECONDS,
            sponsor_receiver_reserve: false,
            sponsor_allowed_peers: Vec::new(),
            sponsor_max_total_ckb_shannons: None,
            self_funded_reserve: false,
            preimage_timeout_seconds: None,
            max_inflight_opens_per_ip: None,
        }
    }

    #[test]
    fn rejects_zero_max_inbound_peers_or_funding_timeout_and_allows_zero_cooldown() {
        let err_inbound = Policy {
            max_inbound_peers: 0,
            ..shipped_amounts()
        }
        .validate()
        .unwrap_err();
        assert_eq!(err_inbound, PolicyError::MaxInboundPeers);

        let err_timeout = Policy {
            funding_timeout_seconds: 0,
            ..shipped_amounts()
        }
        .validate()
        .unwrap_err();
        assert_eq!(err_timeout, PolicyError::FundingTimeout);

        Policy {
            open_failure_cooldown_seconds: 0,
            ..shipped_amounts()
        }
        .validate()
        .expect("cooldown 0 disables cooldown and should be allowed");
    }

    #[test]
    fn sponsored_policy_requires_valid_allowlist_and_positive_budget() {
        let secret = secp256k1::SecretKey::from_slice(&[7u8; 32]).expect("secret");
        let pubkey_hex = hex::encode(
            secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &secret).serialize(),
        );

        let err_sponsor_funding = Policy {
            sponsor_receiver_reserve: true,
            sponsor_allowed_peers: vec![pubkey_hex.clone()],
            sponsor_max_total_ckb_shannons: Some(50_000_000_000),
            max_funding_shannons: 2 * CELL_RESERVE_SHANNONS,
            ..shipped_amounts()
        }
        .validate()
        .unwrap_err();
        assert_eq!(err_sponsor_funding, PolicyError::SponsorFunding);

        let err_sponsor_minimum = Policy {
            sponsor_receiver_reserve: true,
            sponsor_allowed_peers: vec![pubkey_hex.clone()],
            sponsor_max_total_ckb_shannons: Some(50_000_000_000),
            max_funding_shannons: 2 * CELL_RESERVE_SHANNONS + 500,
            min_amount_shannons: 501,
            ..shipped_amounts()
        }
        .validate()
        .unwrap_err();
        assert_eq!(err_sponsor_minimum, PolicyError::Minimum);

        let err_empty = Policy {
            sponsor_receiver_reserve: true,
            sponsor_max_total_ckb_shannons: Some(50_000_000_000),
            ..shipped_amounts()
        }
        .validate()
        .unwrap_err();
        assert_eq!(err_empty, PolicyError::SponsorAllowedPeersRequired);

        let err_bad_peer = Policy {
            sponsor_receiver_reserve: true,
            sponsor_allowed_peers: vec!["not-a-pubkey".to_string()],
            sponsor_max_total_ckb_shannons: Some(50_000_000_000),
            ..shipped_amounts()
        }
        .validate()
        .unwrap_err();
        assert_eq!(
            err_bad_peer,
            PolicyError::InvalidSponsorPeer("not-a-pubkey".to_string())
        );

        for cap in [None, Some(0), Some(CELL_RESERVE_SHANNONS - 1)] {
            let err_budget = Policy {
                sponsor_receiver_reserve: true,
                sponsor_allowed_peers: vec![pubkey_hex.clone()],
                sponsor_max_total_ckb_shannons: cap,
                ..shipped_amounts()
            }
            .validate()
            .unwrap_err();
            assert_eq!(err_budget, PolicyError::SponsorBudgetRequired);
        }

        let valid = Policy {
            sponsor_receiver_reserve: true,
            sponsor_allowed_peers: vec![format!("0X{}", pubkey_hex.to_ascii_uppercase())],
            sponsor_max_total_ckb_shannons: Some(50_000_000_000),
            ..shipped_amounts()
        };
        valid.validate().expect("valid sponsored policy");
        assert_eq!(valid.normalized_sponsor_allowed_peers(), vec![pubkey_hex]);
        assert_eq!(
            valid.receiver_max_amount_shannons(),
            valid.max_funding_shannons - 2 * CELL_RESERVE_SHANNONS
        );
    }

    #[test]
    fn self_funded_reserve_policy_needs_no_allowlist_and_validates_bounds() {
        let valid = Policy {
            self_funded_reserve: true,
            min_amount_shannons: 110 * SHANNONS_PER_CKB,
            max_funding_shannons: 400 * SHANNONS_PER_CKB,
            preimage_timeout_seconds: Some(15),
            max_inflight_opens_per_ip: Some(2),
            ..shipped_amounts()
        };
        valid.validate().expect("valid self-funded reserve policy");
        assert_eq!(valid.required_reserve_shannons(), 2 * CELL_RESERVE_SHANNONS);

        assert_eq!(
            Policy {
                self_funded_reserve: true,
                open_fee_shannons: 2 * SHANNONS_PER_CKB,
                min_amount_shannons: CELL_RESERVE_SHANNONS + 2 * SHANNONS_PER_CKB,
                max_funding_shannons: 300 * SHANNONS_PER_CKB,
                ..shipped_amounts()
            }
            .validate()
            .unwrap_err(),
            PolicyError::SelfFundedMinimum
        );
        assert_eq!(
            Policy {
                self_funded_reserve: true,
                min_amount_shannons: 110 * SHANNONS_PER_CKB,
                max_funding_shannons: 2 * CELL_RESERVE_SHANNONS,
                ..shipped_amounts()
            }
            .validate()
            .unwrap_err(),
            PolicyError::SelfFundedFunding
        );
        assert_eq!(
            Policy {
                preimage_timeout_seconds: Some(0),
                ..shipped_amounts()
            }
            .validate()
            .unwrap_err(),
            PolicyError::PreimageTimeout
        );
        assert_eq!(
            Policy {
                max_inflight_opens_per_ip: Some(0),
                ..shipped_amounts()
            }
            .validate()
            .unwrap_err(),
            PolicyError::MaxInflightOpensPerIp
        );
        assert_eq!(
            Policy {
                self_funded_reserve: true,
                sponsor_receiver_reserve: true,
                sponsor_allowed_peers: vec![
                    "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
                        .to_string(),
                ],
                sponsor_max_total_ckb_shannons: Some(50 * SHANNONS_PER_CKB),
                min_amount_shannons: 110 * SHANNONS_PER_CKB,
                max_funding_shannons: 400 * SHANNONS_PER_CKB,
                ..shipped_amounts()
            }
            .validate()
            .unwrap_err(),
            PolicyError::SelfFundedAndSponsorConflict
        );
    }
}
