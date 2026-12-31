# Studio LSP

Studio LSP is a public Fiber liquidity node. [Fiber Studio](https://www.getfiberstudio.com/) connects to it on startup and writes the receiver settings for you. Any other Fiber node can use the same hosted node: `fnn`, [fiber-wasm](https://github.com/nervosnetwork/fiber/tree/main/crates/fiber-wasm), and [@nervosnetwork/fiber-js](https://www.npmjs.com/package/@nervosnetwork/fiber-js). The node is [fnn](https://github.com/nervosnetwork/fiber). This repository only writes that node's liquidity settings. It does not start a node.

A wallet registers with Studio LSP. When someone pays that wallet and it has no inbound channel, Studio LSP opens a private CKB channel and forwards the payment. A send spends CKB the wallet already holds. Studio LSP accepts that channel and locks `accept_funding_shannons` on its own side; the wallet can later receive up to `accept_funding_shannons` minus the 100 CKB cell reserve (900 CKB with the shipped 1,000 CKB policy). A receive with no channel uses a just-in-time open: Studio LSP funds it, up to `max_funding_shannons`. For funded wallets, the sender pays `open_fee_shannons`; with `self_funded_reserve = true` (enabled on both testnet and mainnet), 0-CKB wallets instead carve the 100 CKB cell reserve and `open_fee_shannons` out of their first incoming payment.

## Connect your own Fiber node

Fiber Studio already does this. The steps below are for a node you run yourself.

The hosted node is on **testnet**. Mainnet is not served here.

| | Value |
| --- | --- |
| Pubkey | `0323292c86026e71a3a70d2b1ca5a43dee8f1d6bc3deb990c78799eafa2f71fe1e` |
| Multiaddr | `/ip4/89.167.51.39/tcp/8228/p2p/QmbR399QwPLJTfW8QE3LukD1f5aHZENqw6CkaT2AYhZZZS` |
| Open fee (sender-paid for funded wallets; carved out for 0-CKB wallets under `self_funded_reserve`) | 10 CKB (`1000000000` shannons) |
| Smallest payment that may open a channel | 120 CKB (`12000000000` shannons) |
| Largest funded balance above the 100 CKB reserve | 900 CKB (`90000000000` shannons) |
| CKB Studio LSP locks when you open a channel to send | 1,000 CKB, once your funding is at least 200 CKB total (100 CKB reserve + 100 CKB spendable) |

These match the testnet entry in Fiber Studio's `app/shared/liquidity.json`.

On a testnet `config.yml`, set the receiver keys under `fiber.jit:` and leave the liquidity-node keys (`service_enabled`, `open_fee`, `max_funding`, and the rest) unset. Those belong on Studio LSP, not on your node. Restart after editing.

```yaml
fiber:
  chain: testnet
  jit:
    lsp_pubkey: "0323292c86026e71a3a70d2b1ca5a43dee8f1d6bc3deb990c78799eafa2f71fe1e"
    max_amount: 90000000000
    max_open_fee: 1000000000
```

`jit.max_amount` is the funded balance above the channel reserve and must be strictly positive (`> 0`); leaving it unset or `0` prevents registration and quoting JIT terms. `jit.max_open_fee` is the highest open fee your node will quote. It matches the 10 CKB fee this node charges. With the fee unset, your node accepts only a free open, and a paid receive will not register.

Then dial the node and save it so your node redials after a restart:

```bash
fnn-cli peer connect_peer \
  --address /ip4/89.167.51.39/tcp/8228/p2p/QmbR399QwPLJTfW8QE3LukD1f5aHZENqw6CkaT2AYhZZZS \
  --save true
```

The same call over RPC:

```bash
curl -s http://127.0.0.1:8227 \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"connect_peer","params":[{"address":"/ip4/89.167.51.39/tcp/8228/p2p/QmbR399QwPLJTfW8QE3LukD1f5aHZENqw6CkaT2AYhZZZS","save":true}]}'
```

Once that peer is connected, your node registers for incoming payments on its own. A receive with no channel opens a private channel here. To send, open a private CKB channel to that pubkey (`public: false`) after the peer is connected. Studio LSP accepts it and locks 1,000 CKB on its side.

### fiber-wasm and fiber-js

Put the same three keys in the YAML string you pass to `fiber()` or `Fiber.start`. `getDefaultConfig("testnet", ...)` is the right starting config. After the node is up, `connectPeer` is the same dial:

```js
await fiber.connectPeer({
  address: "/ip4/89.167.51.39/tcp/8228/p2p/QmbR399QwPLJTfW8QE3LukD1f5aHZENqw6CkaT2AYhZZZS",
  save: true,
});
```

That address is TCP. A native `fnn` process dials it directly. A browser build of fiber-wasm dials WebSocket, and this node publishes a TCP address only, so a page cannot open the session until a `/dns4/<host>/tcp/443/wss/p2p/QmbR399QwPLJTfW8QE3LukD1f5aHZENqw6CkaT2AYhZZZS` address is announced for the same pubkey. The receiver keys stay the same either way.

## Policy

Amounts are shannons. 1 CKB is 100,000,000 shannons.

| File | Network |
| --- | --- |
| `policy/testnet.toml` | testnet, 10 CKB open fee, 120 CKB minimum payment, 1,000 CKB maximum funding, 1,000 CKB on a wallet-funded channel, 100 CKB min wallet funding (above reserve), 4 inflight opens, 60s offline hold, 7d registration TTL, `self_funded_reserve = true` |
| `policy/mainnet.toml` | mainnet, 10 CKB open fee, 120 CKB minimum payment, 1,000 CKB maximum funding, 1,000 CKB on a wallet-funded channel, 500 CKB min wallet funding (above reserve), 4 inflight opens, 60s offline hold, 7d registration TTL, `self_funded_reserve = true` |

Edit a policy before you fund the node. `max_funding_shannons` is CKB Studio LSP locks on chain. `open_fee_shannons` is charged when a new channel has to be opened (paid by the sender for funded wallets, or carved out of the first receive for 0-CKB wallets when `self_funded_reserve = true`). An explicit fee of 0 charges nothing. Leaving the fee unset makes `fnn` refuse the open.

```bash
cargo run -- check --policy policy/testnet.toml
```

## Run a node

Install `fnn` and create its data directory before you run `apply`. Start `fnn` once with the official config for that network so it writes `config.yml` and the node key, then stop it. `apply` only fills the service settings in that file. It replaces the managed `fiber.jit:` block (removing wallet settings `jit.lsp_pubkey`, `jit.max_amount`, and `jit.max_open_fee`), refuses to overwrite an existing `fiber.jit.udts:` block containing LSP UDT entries (`min_amount`, `max_funding`, or `ckb_capacity`), and rejects unmanaged `fiber.jit.*` keys rather than dropping them, so this node does not also behave like a Fiber Studio wallet or lose manual settings.

```bash
cargo run -- apply --policy policy/testnet.toml --fnn-config /path/to/config.yml
```

That writes:

- `announced_node_name: "Studio LSP"`
- `max_inbound_peers`
- `jit:` block with:
  - `service_enabled: true`
  - `open_fee`, `min_amount`, `max_funding`, `inbound_cushion`, `max_inflight_opens`
  - `open_failure_cooldown_seconds`, `offline_hold_seconds`, `registration_ttl_seconds`
  - `sponsor_receiver_reserve`, `sponsor_allowed_peers`, `sponsor_max_total_ckb`
  - `self_funded_reserve`
- `auto_accept_channel_ckb_funding_amount` and `open_channel_auto_accept_min_ckb_funding_amount`

Then fund the node's CKB wallet and start `fnn` with that config. The node needs a public listen address in `announced_addrs`. Payments can only open a channel while Studio LSP is online and holds enough CKB under `max_funding_shannons`.

`jit.inbound_cushion` is written for you. It is the spendable part of `accept_funding_shannons`. On a just-in-time receive, Studio LSP locks the payment, the cell reserve, and this cushion, capped by `max_funding_shannons`. After the payment settles, the cushion is still inbound, so the wallet can receive again on that channel.

Read the pubkey and listen multiaddr from `fnn` after the first start. The full server setup, funding, and release steps are in [DEPLOY.md](DEPLOY.md).

## Point Fiber Studio at Studio LSP

```bash
cargo run -- snippet \
  --policy policy/testnet.toml \
  --pubkey 02... \
  --multiaddr /dns4/your-host/tcp/8228/p2p/Qm...
```

Or write that entry straight into the wallet manifest. This replaces only the network named in the policy and leaves the other network as it is.

```bash
cargo run -- publish \
  --policy policy/testnet.toml \
  --pubkey 02... \
  --multiaddr /dns4/your-host/tcp/8228/p2p/Qm... \
  --liquidity-json ../fiber-studio/app/shared/liquidity.json
```

The payment cap is the funding maximum minus the 100 CKB channel reserve (or 200 CKB when `sponsor_receiver_reserve = true`). With `self_funded_reserve = true`, the receiver's reserve is carved out of the incoming payment rather than deducted from `max_funding_shannons`. The open-fee cap equals the Studio LSP fee, which is the highest fee Fiber Studio will accept from this node.

Rebuild and ship Fiber Studio after that change. The next time a Fiber Studio node starts, it connects to Studio LSP only, registers for incoming payments, and opens a private channel with the user's CKB when they send.

## Develop

```bash
cargo test
cargo fmt --all
cargo clippy --all-targets -- -D warnings
```

`cargo test` starts real Fiber nodes. The first build takes several minutes.
