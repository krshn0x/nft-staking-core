# NFT Staking Core

An Anchor program for staking Metaplex Core NFTs, claiming SPL rewards while staked, and burning a staked NFT for a one-time bonus. Each pool owns a Core collection and a six-decimal SPL reward mint.

## Staking

| Instruction | Behavior |
| --- | --- |
| `initialize` | Creates a collection, a pool PDA, a reward mint, and the Oracle and crank-vault accounts. Pass `oracle_enabled = true` to enable the collection transfer policy. |
| `mint_asset` | Lets the pool admin mint an eligible collection NFT to a specified owner. |
| `stake` | Freezes the NFT with the Core FreezeDelegate, records the owner and claim timestamp, and increments the collection's `total_staked` attribute. The NFT stays in the owner's wallet. |
| `claim_rewards` | Mints accrued rewards to the staker's associated token account, creating it if needed. The position stays open and the NFT stays frozen. |
| `unstake` | Pays remaining rewards, thaws the staking freeze, removes the FreezeDelegate, closes the position, and decrements `total_staked`. |
| `burn_staked_nft` | Thaws the NFT and installs a BurnDelegate for the pool PDA, which burns it in the same transaction. The program pays remaining rewards plus 1,000 tokens, closes the position, and decrements `total_staked`. |

Rewards accrue at 1,000 base units per second, or 3.6 tokens per hour. Each claim advances the accrual timestamp. The collection's Core Attributes plugin stores `total_staked` as a decimal string. The pool PDA controls collection updates and SPL minting. The pool admin controls which NFTs enter the collection through minting.

## Optional transfer Oracle

Oracle-enabled pools allow transfers from 09:00 UTC inclusive to 17:00 UTC exclusive, every day. The collection's Oracle adapter checks only `Transfer` with reject capability. The Oracle PDA provides the Core V1 validation record, with `Pass` in the open window and `Rejected` outside it.

Call `transfer_nft` as the NFT owner. It reads the on-chain clock, refreshes the Oracle when the window is open, and passes the Oracle PDA to Core as a remaining account. Oracle-enabled NFTs carry a pool-controlled PermanentFreezeDelegate that the instruction thaws and restores around the transfer CPI. This prevents a direct Core transfer from using a stale open result if the close crank is delayed. The staking freeze blocks transfers independently.

The permanent guard also blocks direct Core burns and plugin removal while frozen. The staking program temporarily lifts it for `unstake` and `burn_staked_nft`, which remain available around the clock.

Anyone can call `crank_oracle`. The first funded crank in the five minutes starting at each opening or closing boundary earns 50,000 lamports. Fund the vault PDA with a normal SOL transfer. The payout preserves the vault's rent reserve, and an empty vault still allows Oracle updates. Inside an open window, `transfer_nft` can refresh the Oracle even if nobody has cranked.

## Program addresses

| Account | PDA seeds |
| --- | --- |
| Pool | `["pool", collection]` |
| Reward mint | `["reward-mint", pool]` |
| Stake position | `["position", pool, asset]` |
| Transfer Oracle | `["oracle", pool]` |
| Crank vault | `["crank-vault", pool]` |

## Local verification

Install Anchor CLI 1.2.2, Solana CLI 3.1.10, and Rust. Build the program and load both compiled programs into LiteSVM for integration tests.

```sh
anchor build --ignore-keys --tools-version v1.52 --arch v0
mkdir -p target/fixtures
solana program dump -u mainnet-beta CoREENxT6tW1HoK8ypY1SxRMZTcVPm7R94rH4PZNhX7d target/fixtures/mpl_core.so
cargo test --locked --test lifecycle
```

The tests exercise real Core and SPL Token instructions in a local VM. They cover repeated claims, delegated freezes, unstaking, burn rewards, collection counts, UTC transfer boundaries, stale Oracle results, and crank payouts. For a deployment under your own program keypair, run `anchor keys sync` and rebuild before deploying.
