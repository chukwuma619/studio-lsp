# Deploy Studio LSP

Studio LSP is one public Fiber node. Fiber Studio wallets stay on users' machines. You lock CKB so those wallets can receive. Each user locks their own CKB when they want to send.

Install `fnn` from the pinned public Fiber commit [`fce76d979379ca693d37d9c9d4b2f3748888ac05`](https://github.com/chukwuma619/fiber/commit/fce76d979379ca693d37d9c9d4b2f3748888ac05) (`https://github.com/chukwuma619/fiber.git`, branch `feat/jit-channel`) before you run Studio LSP. Studio LSP, `fiber-ffi`, the gateway, the watchtower node, and the test payer all pin this commit and take upgrades from `develop` only explicitly after re-running the tests. Studio LSP only edits that node's `config.yml`. It does not start `fnn`. The `fnn` you install has to understand the structured `fiber.jit:` block (including `jit.inbound_cushion`).

Amounts below are the shipped policies. 1 CKB is 100,000,000 shannons.

| | Testnet | Mainnet |
| --- | --- | --- |
| Open fee (sender-paid for funded wallets; carved out for 0-CKB wallets under `self_funded_reserve`) | 10 CKB | 10 CKB |
| Smallest payment that may open a channel | 120 CKB | 120 CKB |
| Self-funded reserve carve-out | Enabled (`self_funded_reserve = true`) | Enabled (`self_funded_reserve = true`) |
| Most CKB this node will lock in one channel | 1,000 CKB | 1,000 CKB |
| CKB this node adds when a wallet opens a channel to send | 1,000 CKB | 1,000 CKB |
| Minimum wallet funding above the 100 CKB reserve (`min_wallet_funding_shannons`) | 100 CKB (200 CKB total) | 500 CKB (600 CKB total) |
| Offline payment hold (`offline_hold_seconds`) | 60s | 60s |
| Persisted JIT registration TTL (`registration_ttl_seconds`) | 7 days (`604,800s`) | 7 days (`604,800s`) |
| Inbound left after a just-in-time payment | Up to `min(900 CKB, net payment)` (for self-funded 0-CKB receives, `net payment = payment - 100 CKB - open_fee`), capped by the 1,000 CKB channel limit | Up to `min(900 CKB, net payment)` (for self-funded 0-CKB receives, `net payment = payment - 100 CKB - open_fee`), capped by the 1,000 CKB channel limit |

Both `policy/testnet.toml` and `policy/mainnet.toml` share the exact same settings except for `chain` and `min_wallet_funding_shannons` (500 CKB above reserve on mainnet vs 100 CKB on testnet). Edit both before you fund the node if you change other limits. Mainnet spends real CKB.

## 1. Host

Use a machine with a public DNS name or IP. Open TCP 8228 to the internet. Keep RPC on localhost port 8227.

Point `ckb.rpc_url` in the fnn config at a CKB node for the same network. The stock testnet template uses `https://testnet.ckbapp.dev/`. Mainnet needs a mainnet endpoint.

## 2. Create the node

Install `fnn`, then create the node. From an empty data directory, start once with the official Fiber config for that network so `fnn` writes `config.yml` and the key. Copying `config/testnet/config.yml` or `config/mainnet/config.yml` from the Fiber repository into the data directory works too. Stop `fnn`, then from this directory:

```bash
cargo run -- apply --policy policy/testnet.toml --fnn-config /var/lib/studio-lsp/config.yml
cargo run -- check --policy policy/testnet.toml
```

In `config.yml`, set a public address. Use your DNS name or public IP, and the port you opened:

```yaml
fiber:
  announced_addrs:
    - "/dns4/lsp.example.com/tcp/8228"
```

`apply` replaces the managed `fiber.jit:` block (removing wallet keys `jit.lsp_pubkey`, `jit.max_amount`, and `jit.max_open_fee` if they are present), refuses to overwrite an existing `fiber.jit.udts:` block that contains LSP UDT entries (`min_amount`, `max_funding`, or `ckb_capacity`), and rejects unmanaged `fiber.jit.*` keys instead of dropping them. This node serves channels. It does not also register as a wallet. It also sets `max_inbound_peers` (`256` by default, above Fiber's default of `16`) so concurrent no-channel wallets are not evicted before opening a channel. Uncomment `store_sync_writes: true` in `fiber:` on production nodes that hold others' funds.

To sponsor 0-CKB receivers' 100 CKB channel reserves (such as mobile wallets before on-chain funding), first disable `self_funded_reserve` (set it to `false` or remove it, since the two options are mutually exclusive), then uncomment `sponsor_receiver_reserve`, `sponsor_allowed_peers`, and `sponsor_max_total_ckb_shannons` in `policy/testnet.toml` or `policy/mainnet.toml` before running `apply` and `check`. Sponsorship deducts both 100 CKB reserves from `max_funding_shannons` (requiring `max_funding_shannons > 200 CKB` plus a payment), requires `sponsor_max_total_ckb_shannons >= 100 CKB`, is limited to once per peer, and persists cumulative sponsored spend across restarts.

## 3. Fund the CKB wallet

Start `fnn` once and read the CKB address it logs for the node wallet. Send it enough CKB to cover:

- one channel per expected receiver, up to `max_funding_shannons`
- the 1,000 CKB it locks on every wallet-opened channel
- on-chain fees

A receive fails while the node is offline or the wallet cannot cover the next channel. Leave headroom above a single channel.

## 4. Run it

Example systemd unit. Change the paths to your `fnn` binary and data directory.

```ini
[Unit]
Description=Studio LSP
After=network-online.target

[Service]
ExecStart=/usr/local/bin/fnn -c /var/lib/studio-lsp/config.yml -d /var/lib/studio-lsp
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Confirm RPC answers on the server:

```bash
curl -s http://127.0.0.1:8227 \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"node_info","params":[]}'
```

`node_id` is the 66-character pubkey. The startup log prints the listen multiaddr that ends in `/p2p/Qm...`. Build the public multiaddr from that peer id and the DNS name you announced, for example `/dns4/lsp.example.com/tcp/8228/p2p/Qm...`.

## 5. Point Fiber Studio at this node

From this directory, with the pubkey and multiaddr from the running node:

```bash
cargo run -- publish \
  --policy policy/testnet.toml \
  --pubkey 02abc... \
  --multiaddr /dns4/lsp.example.com/tcp/8228/p2p/Qm... \
  --liquidity-json ../fiber-studio/app/shared/liquidity.json
```

Repeat with `policy/mainnet.toml` when the mainnet node is funded. `publish` changes only the network named in the policy.

Rebuild Fiber Studio and ship that build. `liquidity.json` is compiled into the app. On the next launch each wallet:

- dials Studio LSP and keeps retrying
- registers so incoming payments can open a channel
- moves the user's CKB into a private channel when they send
- lets Studio LSP fund a private channel when they receive

Wallets still learn the public graph from Fiber bootnodes. Payment channels go through Studio LSP.

The same pubkey and multiaddr are how a Fiber node outside Fiber Studio connects. `fnn`, fiber-wasm, and fiber-js set `jit.lsp_pubkey`, `jit.max_amount`, and `jit.max_open_fee` under `fiber.jit:`, then dial this node. Fiber Studio writes those for its own wallets. The current testnet values and the dial commands are in [README.md](README.md). When you move the node, update that section along with `liquidity.json`.

## 6. Check a wallet

On testnet, with a Fiber Studio build that includes the published entry:

1. Start the wallet. The log should say payments can open a receive channel with Studio LSP. The network page should show Studio LSP connected without anyone pasting an address.
2. Create a CKB invoice before any channel exists. Pay it from another wallet that already has a route to this node. For funded wallets, the sender pays the 10 CKB open fee. For 0-CKB wallets (`self_funded_reserve = true` on both testnet and mainnet), the receiver carves its 100 CKB reserve and the 10 CKB open fee out of the incoming payment instead. This node locks the payment, the 100 CKB channel reserve, and spare inbound up to the cushion.
3. From a wallet with on-chain CKB and no channel, send a payment. Fiber Studio opens a private channel funded by that user. This node accepts and locks its own 1,000 CKB on the far side; after the 100 CKB cell reserve, the user can later receive up to 900 CKB on that channel.

## Operating

Keep the process up. A stopped node cannot open receive channels.

Watch the CKB balance. When it drops near one `max_funding_shannons`, fund it again before the next receive.

`min_wallet_funding_shannons` (500 CKB above reserve = 600 CKB total on mainnet; 100 CKB above reserve = 200 CKB total on testnet) controls the minimum wallet funding required before Studio LSP auto-accepts an inbound channel and locks `accept_funding_shannons` (1,000 CKB). `offline_hold_seconds` (60s) and `registration_ttl_seconds` (7 days) enable short offline payment holding when registered mobile/desktop wallets briefly disconnect; set `offline_hold_seconds = 0` to disable holding.

`max_inflight_opens` is how many channels may be waiting for confirmation at once (4 on both testnet and mainnet). Extra receives wait or fail until one of those confirms. Funding negotiation timeout uses `fnn`'s built-in 180s default, and `open_failure_cooldown_seconds` (default 30s) rate-limits repeated opens to a failing peer.

To change fees or caps, edit the policy, run `apply` again, restart `fnn`, then `publish` and ship a new Fiber Studio build so wallets pick up the new caps.
