use crate::policy::{Policy, CELL_RESERVE_SHANNONS, SHANNONS_PER_CKB};

const FIBER_SERVICE_KEYS: [&str; 4] = [
    "announced_node_name",
    "max_inbound_peers",
    "auto_accept_channel_ckb_funding_amount",
    "open_channel_auto_accept_min_ckb_funding_amount",
];

const JIT_SERVICE_KEYS: [&str; 11] = [
    "service_enabled",
    "open_fee",
    "min_amount",
    "max_funding",
    "inbound_cushion",
    "max_inflight_opens",
    "open_failure_cooldown_seconds",
    "sponsor_receiver_reserve",
    "sponsor_allowed_peers",
    "sponsor_max_total_ckb",
    "self_funded_reserve",
];

/// Smallest wallet funding this service will accept. Matches Fiber's default of 100 CKB.
const MIN_WALLET_FUNDING_SHANNONS: u64 = 100 * SHANNONS_PER_CKB;

/// Wallet-side keys inside `fiber.jit:`. A Studio LSP node serves channels; it does not register as a receiver.
const JIT_RECEIVER_KEYS: [&str; 3] = ["lsp_pubkey", "max_amount", "max_open_fee"];

/// Legacy flat `fiber.jit_*` keys from before Fiber's structured `fiber.jit:` config.
const LEGACY_FLAT_JIT_KEYS: [&str; 21] = [
    "jit_service_enabled",
    "jit_open_fee",
    "jit_min_amount",
    "jit_max_funding",
    "jit_inbound_cushion",
    "jit_max_inflight_opens",
    "jit_funding_timeout_seconds",
    "jit_open_failure_cooldown_seconds",
    "jit_sponsor_receiver_reserve",
    "jit_sponsor_allowed_peers",
    "jit_sponsor_max_total_ckb",
    "jit_self_funded_reserve",
    "jit_preimage_timeout_seconds",
    "jit_max_inflight_opens_per_ip",
    "jit_lsp_pubkey",
    "jit_max_amount",
    "jit_max_open_fee",
    "jit_udt_type_script",
    "jit_udt_min_amount",
    "jit_udt_max_funding",
    "jit_udt_ckb_capacity",
];

#[derive(Debug, PartialEq, Eq)]
pub enum ApplyError {
    MissingFiberSection,
    MissingChain,
    ChainMismatch { found: String, expected: String },
    UnsupportedConfig(String),
    InvalidPolicy(String),
}

pub fn render(policy: &Policy, config_yaml: &str) -> Result<String, ApplyError> {
    policy
        .validate()
        .map_err(|error| ApplyError::InvalidPolicy(error.to_string()))?;
    let trailing_newline = config_yaml.ends_with('\n');
    let source: Vec<String> = config_yaml.lines().map(str::to_string).collect();
    let (section_start, section_end) = fiber_section_bounds(&source)?;
    ensure_block_section(&source, section_start, section_end)?;
    let indent = section_indent(&source, section_start, section_end);
    let fiber_child_indent = indent.len();
    let found = required_chain(&source, section_start, section_end, fiber_child_indent)?;
    if found != policy.chain {
        return Err(ApplyError::ChainMismatch {
            found,
            expected: policy.chain.clone(),
        });
    }
    if policy.self_funded_reserve {
        if let Some(tlc_min) = optional_u128_setting(
            &source,
            section_start,
            section_end,
            fiber_child_indent,
            "tlc_min_value",
        )? {
            let min_required = u128::from(CELL_RESERVE_SHANNONS)
                .saturating_add(u128::from(policy.open_fee_shannons))
                .saturating_add(tlc_min.max(1));
            if u128::from(policy.min_amount_shannons) < min_required {
                return Err(ApplyError::InvalidPolicy(format!(
                    "self_funded_reserve requires min_amount_shannons ({}) >= cell reserve + open_fee_shannons + tlc_min_value ({})",
                    policy.min_amount_shannons, min_required
                )));
            }
        }
    }

    let owned: Vec<String> = service_lines(policy, &indent);
    let mut stripped = Vec::with_capacity(source.len());
    let mut skipping_jit_indent: Option<usize> = None;
    let mut skipping_jit_udts_indent: Option<usize> = None;
    let mut skipping_list_indent: Option<usize> = None;
    for (index, line) in source.iter().enumerate() {
        let in_fiber = index > section_start && index < section_end;
        if !in_fiber {
            skipping_jit_indent = None;
            skipping_jit_udts_indent = None;
            skipping_list_indent = None;
            stripped.push(line.clone());
            continue;
        }
        if let Some(jit_indent) = skipping_jit_indent {
            let trimmed = line.trim_start();
            let line_indent = line.len() - trimmed.len();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                let next_is_child = next_significant_line(&source, index + 1, section_end)
                    .is_some_and(|(next_indent, _)| next_indent > jit_indent);
                if next_is_child {
                    continue;
                }
                skipping_jit_indent = None;
                skipping_jit_udts_indent = None;
                stripped.push(line.clone());
                continue;
            } else if line_indent > jit_indent {
                let code = code_portion(line).trim();
                if let Some(udts_indent) = skipping_jit_udts_indent {
                    if line_indent <= udts_indent {
                        skipping_jit_udts_indent = None;
                    } else if contains_key_token(code, "min_amount")
                        || contains_key_token(code, "max_funding")
                        || contains_key_token(code, "ckb_capacity")
                    {
                        return Err(ApplyError::UnsupportedConfig(
                            "existing fiber.jit.udts config contains LSP UDT entries; \
                             remove or manage them separately before running apply"
                                .into(),
                        ));
                    }
                }
                if skipping_jit_udts_indent.is_none() && is_active_key(line, "udts") {
                    skipping_jit_udts_indent = Some(line_indent);
                }
                continue;
            } else {
                skipping_jit_indent = None;
                skipping_jit_udts_indent = None;
            }
        }
        if let Some(parent_indent) = skipping_list_indent {
            let trimmed = line.trim_start();
            let line_indent = line.len() - trimmed.len();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                let next_is_item = next_significant_line(&source, index + 1, section_end)
                    .is_some_and(|(next_indent, next_trimmed)| {
                        next_trimmed.starts_with('-') && next_indent >= parent_indent
                    });
                if next_is_item {
                    continue;
                }
                skipping_list_indent = None;
                stripped.push(line.clone());
                continue;
            }
            if trimmed.starts_with('-') && line_indent >= parent_indent {
                continue;
            }
            skipping_list_indent = None;
        }
        if is_direct_child_key(line, fiber_child_indent, "jit") && is_empty_block_list_header(line)
        {
            skipping_jit_indent = Some(line.len() - line.trim_start().len());
            continue;
        }
        if is_direct_child_key(line, fiber_child_indent, "jit_sponsor_allowed_peers")
            && is_empty_block_list_header(line)
        {
            skipping_list_indent = Some(line.len() - line.trim_start().len());
            continue;
        }
        if is_fiber_owned_key(line, fiber_child_indent)
            || is_legacy_flat_jit_key(line, fiber_child_indent)
        {
            if has_multiline_yaml_value(line, &source, index, section_end) {
                let key = code_portion(line)
                    .trim_start()
                    .split_once(':')
                    .map(|(k, _)| k.trim())
                    .unwrap_or("key");
                return Err(ApplyError::UnsupportedConfig(format!(
                    "cannot safely replace multi-line value for {key}; rewrite it on a single line first"
                )));
            }
            continue;
        }
        stripped.push(line.clone());
    }

    let mut out = Vec::with_capacity(stripped.len() + owned.len());
    let mut inserted = false;
    let mut in_fiber = false;
    for line in stripped {
        if is_top_level_key(&line) {
            in_fiber = is_block_fiber_header(&line);
        }
        let anchor = in_fiber
            && !inserted
            && is_direct_child_key(&line, fiber_child_indent, "listening_addr");
        out.push(line);
        if anchor {
            out.extend(owned.iter().cloned());
            inserted = true;
        }
    }
    if !inserted {
        let mut with_fiber = Vec::with_capacity(out.len() + owned.len());
        for line in out {
            let is_fiber = is_block_fiber_header(&line);
            with_fiber.push(line);
            if is_fiber {
                with_fiber.extend(owned.iter().cloned());
                inserted = true;
            }
        }
        out = with_fiber;
    }
    if !inserted {
        return Err(ApplyError::UnsupportedConfig(
            "could not write service settings into the fiber: section".into(),
        ));
    }

    ensure_written(&out, policy)?;
    let mut rendered = out.join("\n");
    if trailing_newline {
        rendered.push('\n');
    }
    Ok(rendered)
}

fn service_lines(policy: &Policy, indent: &str) -> Vec<String> {
    let name = yaml_double_quoted(policy.announced_node_name.trim());
    let jit_indent = format!("{indent}  ");
    let allowed_peers = if policy.sponsor_allowed_peers.is_empty() {
        "[]".to_string()
    } else {
        let quoted: Vec<String> = policy
            .normalized_sponsor_allowed_peers()
            .into_iter()
            .map(|peer| format!("\"{peer}\""))
            .collect();
        format!("[{}]", quoted.join(", "))
    };
    vec![
        format!("{indent}announced_node_name: {name}"),
        format!("{indent}max_inbound_peers: {}", policy.max_inbound_peers),
        format!("{indent}jit:"),
        format!("{jit_indent}service_enabled: true"),
        format!("{jit_indent}open_fee: {}", policy.open_fee_shannons),
        format!("{jit_indent}min_amount: {}", policy.min_amount_shannons),
        format!("{jit_indent}max_funding: {}", policy.max_funding_shannons),
        format!(
            "{jit_indent}inbound_cushion: {}",
            policy.inbound_cushion_shannons()
        ),
        format!(
            "{jit_indent}max_inflight_opens: {}",
            policy.max_inflight_opens
        ),
        format!(
            "{jit_indent}open_failure_cooldown_seconds: {}",
            policy.open_failure_cooldown_seconds
        ),
        format!(
            "{jit_indent}sponsor_receiver_reserve: {}",
            policy.sponsor_receiver_reserve
        ),
        format!("{jit_indent}sponsor_allowed_peers: {allowed_peers}"),
        format!(
            "{jit_indent}sponsor_max_total_ckb: {}",
            policy.sponsor_max_total_ckb_shannons.unwrap_or(0)
        ),
        format!(
            "{jit_indent}self_funded_reserve: {}",
            policy.self_funded_reserve
        ),
        format!(
            "{indent}auto_accept_channel_ckb_funding_amount: {}",
            policy.accept_funding_shannons
        ),
        format!(
            "{indent}open_channel_auto_accept_min_ckb_funding_amount: {MIN_WALLET_FUNDING_SHANNONS}"
        ),
    ]
}

fn is_empty_block_list_header(line: &str) -> bool {
    let code = code_portion(line);
    let Some((_, value)) = code.split_once(':') else {
        return false;
    };
    value.trim().is_empty()
}

fn has_multiline_yaml_value(line: &str, lines: &[String], index: usize, end: usize) -> bool {
    let code = code_portion(line);
    let Some((_, value)) = code.split_once(':') else {
        return false;
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        let key_indent = line.len() - line.trim_start().len();
        return next_significant_line(lines, index + 1, end)
            .is_some_and(|(next_indent, _)| next_indent > key_indent);
    }
    if trimmed.starts_with('|') || trimmed.starts_with('>') {
        return true;
    }
    let mut bracket_depth: isize = 0;
    let mut brace_depth: isize = 0;
    let mut quote: Option<u8> = None;
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        match quote {
            Some(b'"') => {
                if ch == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if ch == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if ch == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    quote = None;
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                b'"' | b'\'' => quote = Some(ch),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth -= 1,
                b'{' => brace_depth += 1,
                b'}' => brace_depth -= 1,
                _ => {}
            },
        }
        i += 1;
    }
    quote.is_some() || bracket_depth > 0 || brace_depth > 0
}

/// Escape `\` and `"` so a name cannot close or extend the YAML scalar.
fn yaml_double_quoted(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            _ => escaped.push(character),
        }
    }
    format!("\"{escaped}\"")
}

fn fiber_section_bounds(lines: &[String]) -> Result<(usize, usize), ApplyError> {
    let mut start = None;
    for (index, line) in lines.iter().enumerate() {
        if is_block_fiber_header(line) {
            if start.is_some() {
                return Err(ApplyError::UnsupportedConfig(
                    "config has more than one fiber: section".into(),
                ));
            }
            start = Some(index);
        } else if is_inline_fiber(line) {
            return Err(ApplyError::UnsupportedConfig(
                "fiber: must be a block, not an inline map".into(),
            ));
        }
    }
    let start = start.ok_or(ApplyError::MissingFiberSection)?;
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| is_top_level_key(line))
        .map(|(index, _)| index)
        .unwrap_or(lines.len());
    Ok((start, end))
}

fn ensure_block_section(lines: &[String], start: usize, end: usize) -> Result<(), ApplyError> {
    for line in &lines[start + 1..end] {
        if is_inline_jit(line) {
            return Err(ApplyError::UnsupportedConfig(
                "jit: must be a block, not an inline map".into(),
            ));
        }
        if let Some(key) = buried_managed_key(line) {
            return Err(ApplyError::UnsupportedConfig(format!(
                "cannot safely edit {key}; keep it as its own line in the fiber: section"
            )));
        }
        if buried_chain(line) {
            return Err(ApplyError::UnsupportedConfig(
                "cannot safely read chain; keep chain as its own line in the fiber: section".into(),
            ));
        }
    }
    Ok(())
}

fn required_chain(
    lines: &[String],
    start: usize,
    end: usize,
    child_indent: usize,
) -> Result<String, ApplyError> {
    let mut values = Vec::new();
    for line in &lines[start + 1..end] {
        if is_direct_child_key(line, child_indent, "chain") {
            let value = assignment_value(line, "chain").ok_or(ApplyError::MissingChain)?;
            values.push(value);
        }
    }
    match values.as_slice() {
        [value] => Ok(value.clone()),
        [] => Err(ApplyError::MissingChain),
        _ => Err(ApplyError::UnsupportedConfig(
            "fiber section has more than one chain".into(),
        )),
    }
}

fn optional_u128_setting(
    lines: &[String],
    start: usize,
    end: usize,
    child_indent: usize,
    key: &str,
) -> Result<Option<u128>, ApplyError> {
    let mut seen = false;
    let mut found = None;
    for line in &lines[start + 1..end] {
        if is_direct_child_key(line, child_indent, key) {
            if seen {
                return Err(ApplyError::UnsupportedConfig(format!(
                    "fiber section has more than one {key}"
                )));
            }
            seen = true;
            if let Some(raw) = assignment_value(line, key) {
                if matches!(raw.as_str(), "null" | "Null" | "NULL" | "~") {
                    continue;
                }
                let normalized = raw.replace('_', "");
                let parsed = if let Some(hex) = normalized
                    .strip_prefix("0x")
                    .or_else(|| normalized.strip_prefix("0X"))
                {
                    u128::from_str_radix(hex, 16)
                } else if let Some(oct) = normalized
                    .strip_prefix("0o")
                    .or_else(|| normalized.strip_prefix("0O"))
                {
                    u128::from_str_radix(oct, 8)
                } else {
                    normalized.parse::<u128>()
                };
                let value = parsed.map_err(|_| {
                    ApplyError::UnsupportedConfig(format!(
                        "could not parse {key} value '{raw}' as an unsigned integer"
                    ))
                })?;
                found = Some(value);
            }
        }
    }
    Ok(found)
}

fn ensure_written(lines: &[String], policy: &Policy) -> Result<(), ApplyError> {
    let (start, end) = fiber_section_bounds(lines)?;
    ensure_block_section(lines, start, end)?;
    let fiber_child_indent = section_indent(lines, start, end).len();
    let found = required_chain(lines, start, end, fiber_child_indent)?;
    if found != policy.chain {
        return Err(ApplyError::ChainMismatch {
            found,
            expected: policy.chain.clone(),
        });
    }
    for key in FIBER_SERVICE_KEYS {
        let count = count_direct_child(lines, start, end, fiber_child_indent, key);
        if count != 1 {
            return Err(ApplyError::UnsupportedConfig(format!(
                "expected one {key} line in the fiber: section, found {count}"
            )));
        }
    }
    for key in LEGACY_FLAT_JIT_KEYS {
        let count = count_direct_child(lines, start, end, fiber_child_indent, key);
        if count != 0 {
            return Err(ApplyError::UnsupportedConfig(format!(
                "legacy setting {key} is still active"
            )));
        }
    }
    let jit_starts: Vec<usize> = (start + 1..end)
        .filter(|&index| is_direct_child_key(&lines[index], fiber_child_indent, "jit"))
        .collect();
    let [jit_start] = jit_starts.as_slice() else {
        return Err(ApplyError::UnsupportedConfig(format!(
            "expected one jit: block in the fiber: section, found {}",
            jit_starts.len()
        )));
    };
    let jit_indent = lines[*jit_start].len() - lines[*jit_start].trim_start().len();
    let mut jit_end = end;
    for index in jit_start + 1..end {
        let trimmed = lines[index].trim_start();
        let line_indent = lines[index].len() - trimmed.len();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            let next_is_child = next_significant_line(lines, index + 1, end)
                .is_some_and(|(next_indent, _)| next_indent > jit_indent);
            if !next_is_child {
                jit_end = index;
                break;
            }
        } else if line_indent <= jit_indent {
            jit_end = index;
            break;
        }
    }
    let jit_child_indent = section_indent(lines, *jit_start, jit_end).len();
    for key in JIT_SERVICE_KEYS {
        let count = count_direct_child(lines, *jit_start, jit_end, jit_child_indent, key);
        if count != 1 {
            return Err(ApplyError::UnsupportedConfig(format!(
                "expected one {key} line in the fiber.jit: section, found {count}"
            )));
        }
    }
    for key in JIT_RECEIVER_KEYS {
        let count = count_direct_child(lines, *jit_start, jit_end, jit_child_indent, key);
        if count != 0 {
            return Err(ApplyError::UnsupportedConfig(format!(
                "wallet setting {key} is still active"
            )));
        }
    }
    Ok(())
}

fn section_indent(lines: &[String], start: usize, end: usize) -> String {
    lines[start + 1..end]
        .iter()
        .find_map(|line| {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let indent_len = line.len() - line.trim_start().len();
            Some(line[..indent_len].to_string())
        })
        .unwrap_or_else(|| "  ".to_string())
}

fn next_significant_line(lines: &[String], from: usize, end: usize) -> Option<(usize, &str)> {
    lines[from..end].iter().find_map(|next| {
        let next_trimmed = next.trim_start();
        if next_trimmed.is_empty() || next_trimmed.starts_with('#') {
            None
        } else {
            Some((next.len() - next_trimmed.len(), next_trimmed))
        }
    })
}

fn is_direct_child_key(line: &str, expected_indent: usize, key: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return false;
    }
    (line.len() - trimmed.len()) == expected_indent && is_active_key(line, key)
}

fn count_direct_child(
    lines: &[String],
    start: usize,
    end: usize,
    expected_indent: usize,
    key: &str,
) -> usize {
    lines[start + 1..end]
        .iter()
        .filter(|line| is_direct_child_key(line, expected_indent, key))
        .count()
}

fn is_block_fiber_header(line: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    let trimmed = line.trim();
    if trimmed == "fiber:" {
        return true;
    }
    trimmed
        .strip_prefix("fiber:")
        .is_some_and(|rest| rest.trim_start().starts_with('#'))
}

fn is_inline_fiber(line: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    let trimmed = line.trim();
    trimmed.starts_with("fiber:") && !is_block_fiber_header(line)
}

fn is_top_level_key(line: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    let trimmed = line.trim();
    !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed.contains(':')
}

fn is_active_key(line: &str, key: &str) -> bool {
    let code = code_portion(line);
    let Some(rest) = code.strip_prefix(key) else {
        return false;
    };
    rest.starts_with(':')
}

fn is_inline_jit(line: &str) -> bool {
    is_active_key(line, "jit") && !is_empty_block_list_header(line)
}

fn is_fiber_owned_key(line: &str, expected_indent: usize) -> bool {
    FIBER_SERVICE_KEYS
        .iter()
        .any(|key| is_direct_child_key(line, expected_indent, key))
}

fn is_legacy_flat_jit_key(line: &str, expected_indent: usize) -> bool {
    LEGACY_FLAT_JIT_KEYS
        .iter()
        .any(|key| is_direct_child_key(line, expected_indent, key))
}

fn buried_managed_key(line: &str) -> Option<&'static str> {
    let code = code_portion(line);
    if code.is_empty() {
        return None;
    }
    FIBER_SERVICE_KEYS
        .into_iter()
        .chain(std::iter::once("jit"))
        .chain(LEGACY_FLAT_JIT_KEYS)
        .find(|key| contains_key_token(code, key) && !is_active_key(line, key))
}

fn buried_chain(line: &str) -> bool {
    let code = code_portion(line);
    !code.is_empty() && contains_key_token(code, "chain") && !is_active_key(line, "chain")
}

/// True when `key` is used as a YAML key (`key:`) outside quoted strings.
fn contains_key_token(code: &str, key: &str) -> bool {
    let bytes = code.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let ch = bytes[index];
        match quote {
            Some(b'"') => {
                if ch == b'\\' && index + 1 < bytes.len() {
                    index += 2;
                    continue;
                }
                if ch == b'"' {
                    quote = None;
                }
                index += 1;
            }
            Some(b'\'') => {
                if ch == b'\'' {
                    if index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                        index += 2;
                        continue;
                    }
                    quote = None;
                }
                index += 1;
            }
            Some(_) => unreachable!(),
            None => {
                if ch == b'"' || ch == b'\'' {
                    quote = Some(ch);
                    index += 1;
                    continue;
                }
                if code[index..].starts_with(key) {
                    let before_ok = index == 0 || {
                        let before = bytes[index - 1];
                        !before.is_ascii_alphanumeric() && before != b'_'
                    };
                    let after = index + key.len();
                    if before_ok && code[after..].starts_with(':') {
                        return true;
                    }
                }
                index += 1;
            }
        }
    }
    false
}

fn assignment_value(line: &str, key: &str) -> Option<String> {
    if !is_active_key(line, key) {
        return None;
    }
    let rest = code_portion(line)
        .strip_prefix(key)?
        .strip_prefix(':')?
        .trim();
    let unquoted = unquote(rest);
    if unquoted.is_empty() {
        None
    } else {
        Some(unquoted.to_string())
    }
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2 {
        let first = value.chars().next().unwrap();
        let last = value.chars().next_back().unwrap();
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            let start = first.len_utf8();
            let end = value.len() - last.len_utf8();
            return &value[start..end];
        }
    }
    value.split_whitespace().next().unwrap_or("")
}

/// YAML code on this line, without a full-line or trailing comment.
fn code_portion(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        return "";
    }
    let bytes = trimmed.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let ch = bytes[index];
        match quote {
            Some(b'"') => {
                if ch == b'\\' && index + 1 < bytes.len() {
                    index += 2;
                    continue;
                }
                if ch == b'"' {
                    quote = None;
                }
                index += 1;
            }
            Some(b'\'') => {
                if ch == b'\'' {
                    if index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                        index += 2;
                        continue;
                    }
                    quote = None;
                }
                index += 1;
            }
            Some(_) => unreachable!(),
            None => {
                if ch == b'"' || ch == b'\'' {
                    quote = Some(ch);
                } else if ch == b'#' && (index == 0 || matches!(bytes[index - 1], b' ' | b'\t')) {
                    return trimmed[..index].trim_end();
                }
                index += 1;
            }
        }
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Policy;

    fn policy() -> Policy {
        Policy::from_toml(include_str!("../policy/testnet.toml")).unwrap()
    }

    #[test]
    fn writes_the_service_and_strips_wallet_keys() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  # jit_service_enabled: false
  max_inbound_peers: 16
  jit_funding_timeout_seconds: 90
  jit_open_failure_cooldown_seconds: 10
  jit_preimage_timeout_seconds: 5
  jit_max_inflight_opens_per_ip: 1
  jit_lsp_pubkey: \"02aa\"
  jit_max_amount: 5
  jit_max_open_fee: 1
  chain: testnet
rpc:
  listening_addr: \"127.0.0.1:8227\"
";
        let rendered = render(&policy(), input).unwrap();
        assert!(rendered.contains("  announced_node_name: \"Studio LSP\""));
        assert!(rendered.contains("  max_inbound_peers: 256"));
        assert!(!rendered.contains("max_inbound_peers: 16"));
        assert!(rendered.contains("  jit:\n    service_enabled: true\n"));
        assert!(rendered.contains("    open_fee: 1000000000"));
        assert!(rendered.contains("    min_amount: 12000000000"));
        assert!(rendered.contains("    max_funding: 100000000000"));
        assert!(rendered.contains("    inbound_cushion: 90000000000"));
        assert!(rendered.contains("    max_inflight_opens: 4"));
        assert!(rendered.contains("    open_failure_cooldown_seconds: 30"));
        assert!(!rendered.contains("open_failure_cooldown_seconds: 10"));
        assert!(rendered.contains("    sponsor_receiver_reserve: false"));
        assert!(rendered.contains("    sponsor_allowed_peers: []"));
        assert!(rendered.contains("    sponsor_max_total_ckb: 0"));
        assert!(rendered.contains("    self_funded_reserve: true"));
        assert!(!rendered.contains("funding_timeout_seconds"));
        assert!(!rendered.contains("preimage_timeout_seconds"));
        assert!(!rendered.contains("max_inflight_opens_per_ip"));
        assert!(rendered.contains("  auto_accept_channel_ckb_funding_amount: 100000000000"));
        assert!(rendered.contains("  open_channel_auto_accept_min_ckb_funding_amount: 10000000000"));
        assert!(rendered.contains("# jit_service_enabled: false"));
        assert!(!rendered.contains("jit_lsp_pubkey"));
        assert!(!rendered.contains("jit_max_amount"));
        assert!(!rendered.contains("jit_max_open_fee"));
        assert!(rendered.contains("listening_addr: \"127.0.0.1:8227\""));
        let again = render(&policy(), &rendered).unwrap();
        assert_eq!(rendered, again);
    }

    #[test]
    fn strips_nested_jit_wallet_block_and_preserves_following_sections() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  jit:
    lsp_pubkey: \"02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"
    max_amount: 100000000000
    max_open_fee: 1000

    udts:
      - name: RUSD
        max_amount: 1000000000

  # unrelated comment
  store_sync_writes: true
rpc:
  listening_addr: \"127.0.0.1:8227\"
";
        let rendered = render(&policy(), input).unwrap();
        assert_eq!(rendered.matches("  jit:\n").count(), 1);
        assert!(!rendered.contains("lsp_pubkey"));
        assert!(!rendered.contains("max_amount"));
        assert!(!rendered.contains("max_open_fee"));
        assert!(!rendered.contains("RUSD"));
        assert!(rendered.contains("\n\n  # unrelated comment\n  store_sync_writes: true\n"));
        let again = render(&policy(), &rendered).unwrap();
        assert_eq!(rendered, again);
    }

    #[test]
    fn refuses_an_inline_jit_map() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  jit: { service_enabled: false }
";
        assert_eq!(
            render(&policy(), input),
            Err(ApplyError::UnsupportedConfig(
                "jit: must be a block, not an inline map".into()
            ))
        );
    }

    #[test]
    fn strips_a_managed_key_written_without_a_space() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  jit_service_enabled:false
";
        let rendered = render(&policy(), input).unwrap();
        assert!(!rendered.contains("jit_service_enabled:"));
        assert_eq!(rendered.matches("    service_enabled:").count(), 1);
        assert!(rendered.contains("    service_enabled: true"));
    }

    #[test]
    fn refuses_a_mainnet_config_for_a_testnet_policy() {
        let input = "fiber:\n  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"\n  chain: mainnet\n";
        assert_eq!(
            render(&policy(), input),
            Err(ApplyError::ChainMismatch {
                found: "mainnet".into(),
                expected: "testnet".into(),
            })
        );
    }

    #[test]
    fn refuses_a_config_without_chain() {
        let input = "fiber:\n  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"\n";
        assert_eq!(render(&policy(), input), Err(ApplyError::MissingChain));
    }

    #[test]
    fn refuses_an_inline_fiber_section() {
        let input = "fiber: { chain: testnet, listening_addr: \"/ip4/127.0.0.1/tcp/8228\" }\n";
        assert_eq!(
            render(&policy(), input),
            Err(ApplyError::UnsupportedConfig(
                "fiber: must be a block, not an inline map".into()
            ))
        );
    }

    #[test]
    fn refuses_a_managed_key_hidden_in_a_flow_map() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  extra: { jit_service_enabled: false }
";
        assert_eq!(
            render(&policy(), input),
            Err(ApplyError::UnsupportedConfig(
                "cannot safely edit jit_service_enabled; keep it as its own line in the fiber: section".into()
            ))
        );
    }

    #[test]
    fn quotes_a_name_without_letting_a_backslash_escape_the_closer() {
        assert_eq!(yaml_double_quoted(r"a\b"), r#""a\\b""#);
        assert_eq!(yaml_double_quoted("a\"b"), r#""a\"b""#);
    }

    #[test]
    fn renders_sponsorship_settings_and_replaces_multiline_allowlist() {
        let secret = secp256k1::SecretKey::from_slice(&[9u8; 32]).expect("secret");
        let peer_hex = hex::encode(
            secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &secret).serialize(),
        );
        let mut p = policy();
        p.self_funded_reserve = false;
        p.sponsor_receiver_reserve = true;
        p.sponsor_allowed_peers = vec![format!("0x{}", peer_hex.to_ascii_uppercase())];
        p.sponsor_max_total_ckb_shannons = Some(50_000_000_000);

        let legacy_input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  jit_sponsor_receiver_reserve: false
  jit_sponsor_allowed_peers:
    - \"02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"
  jit_sponsor_max_total_ckb: 10
  chain: testnet
";
        let rendered = render(&p, legacy_input).unwrap();
        assert!(rendered.contains("    sponsor_receiver_reserve: true"));
        assert!(rendered.contains(&format!("    sponsor_allowed_peers: [\"{peer_hex}\"]")));
        assert!(rendered.contains("    sponsor_max_total_ckb: 50000000000"));
        assert!(!rendered.contains("02aaaa"));
        let again = render(&p, &rendered).unwrap();
        assert_eq!(rendered, again);

        let nested_input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  jit:
    sponsor_receiver_reserve: false
    sponsor_allowed_peers:
      - \"02bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"
    sponsor_max_total_ckb: 10
  chain: testnet
";
        let rendered_nested = render(&p, nested_input).unwrap();
        assert!(rendered_nested.contains("    sponsor_receiver_reserve: true"));
        assert!(rendered_nested.contains(&format!("    sponsor_allowed_peers: [\"{peer_hex}\"]")));
        assert!(rendered_nested.contains("    sponsor_max_total_ckb: 50000000000"));
        assert!(!rendered_nested.contains("02bbbb"));
        assert_eq!(rendered_nested, render(&p, &rendered_nested).unwrap());
    }

    #[test]
    fn strips_jit_block_and_legacy_list_containing_comments() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  jit:
# comment at column 0 inside jit block
  # comment at jit indent inside jit block
    lsp_pubkey: \"02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"
    max_amount: 100
  jit_sponsor_allowed_peers:
# comment before first item
    - \"02bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"

    # comment between items
    - \"02cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc\"
  # trailing unrelated comment
  store_sync_writes: true
";
        let rendered = render(&policy(), input).unwrap();
        assert_eq!(rendered.matches("  jit:\n").count(), 1);
        assert!(!rendered.contains("lsp_pubkey"));
        assert!(!rendered.contains("max_amount"));
        assert!(!rendered.contains("02bbbb"));
        assert!(!rendered.contains("02cccc"));
        assert!(rendered.contains("  # trailing unrelated comment\n  store_sync_writes: true"));
        assert_eq!(rendered, render(&policy(), &rendered).unwrap());
    }

    #[test]
    fn allows_colons_inside_quoted_announced_node_name() {
        let mut p = policy();
        p.announced_node_name = "Studio jit: 1".to_string();
        let input = "fiber:\n  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"\n  chain: testnet\n";
        let rendered = render(&p, input).unwrap();
        assert!(rendered.contains("announced_node_name: \"Studio jit: 1\""));
        assert_eq!(rendered, render(&p, &rendered).unwrap());

        p.announced_node_name = "My chain: testnet".to_string();
        let rendered2 = render(&p, &rendered).unwrap();
        assert!(rendered2.contains("announced_node_name: \"My chain: testnet\""));
    }

    #[test]
    fn ignores_nested_keys_with_same_name_and_checks_tlc_min_value() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  extra:
    chain: mainnet
    max_inbound_peers: 1
";
        let rendered = render(&policy(), input).unwrap();
        assert!(rendered.contains("    chain: mainnet"));
        assert!(rendered.contains("    max_inbound_peers: 1"));
        assert!(rendered.contains("  max_inbound_peers: 256"));

        let too_high_tlc_min = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  tlc_min_value: 2000000000
";
        let err = render(&policy(), too_high_tlc_min).unwrap_err();
        assert!(matches!(err, ApplyError::InvalidPolicy(_)), "{err:?}");
    }

    #[test]
    fn rejects_multiline_values_on_stripped_keys() {
        let flow = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  jit_sponsor_allowed_peers: [
    \"0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798\"
  ]
";
        assert!(matches!(
            render(&policy(), flow),
            Err(ApplyError::UnsupportedConfig(_))
        ));

        let block = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  jit_udt_type_script: >-
    {\"code_hash\": \"0x00\"}
";
        assert!(matches!(
            render(&policy(), block),
            Err(ApplyError::UnsupportedConfig(_))
        ));

        let next_line = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  announced_node_name:
    \"Old LSP\"
";
        assert!(matches!(
            render(&policy(), next_line),
            Err(ApplyError::UnsupportedConfig(_))
        ));
    }

    #[test]
    fn optional_u128_accepts_null_tilde_and_hex() {
        for raw in ["null", "~", "0x10000000"] {
            let input = format!(
                "fiber:\n  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"\n  chain: testnet\n  tlc_min_value: {raw}\n"
            );
            assert!(render(&policy(), &input).is_ok(), "failed for {raw}");
        }
        let high_hex = "fiber:\n  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"\n  chain: testnet\n  tlc_min_value: 0x77359400\n";
        assert!(matches!(
            render(&policy(), high_hex),
            Err(ApplyError::InvalidPolicy(_))
        ));
    }

    #[test]
    fn code_portion_handles_escaped_quotes_before_comments() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  onion:
    tor_password: \"abc\\\"def\" # chain: testnet
    note: \"xyz\\\"w\" # jit: disabled
";
        let rendered = render(&policy(), input).unwrap();
        assert!(rendered.contains("tor_password: \"abc\\\"def\""));
        assert!(rendered.contains("note: \"xyz\\\"w\""));
    }

    #[test]
    fn rejects_lsp_side_jit_udts_block() {
        let input = "\
fiber:
  listening_addr: \"/ip4/0.0.0.0/tcp/8228\"
  chain: testnet
  jit:
    service_enabled: true
    udts:
      - name: USDI
        min_amount: 100
        max_funding: 10000
        ckb_capacity: 20000000000
";
        let err = render(&policy(), input).unwrap_err();
        assert!(matches!(err, ApplyError::UnsupportedConfig(_)), "{err:?}");
    }
}
