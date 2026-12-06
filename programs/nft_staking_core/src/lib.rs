use anchor_lang::prelude::*;
use anchor_spl::{
    associated_token::AssociatedToken,
    token::{self, Mint, MintTo, Token, TokenAccount},
};
use mpl_core::{
    accounts::BaseAssetV1,
    fetch_collection_plugin, fetch_plugins,
    instructions::{
        AddPluginV1CpiBuilder, BurnV1CpiBuilder, CreateCollectionV2CpiBuilder, CreateV2CpiBuilder,
        RemovePluginV1CpiBuilder, TransferV1CpiBuilder, UpdateCollectionPluginV1CpiBuilder,
        UpdatePluginV1CpiBuilder,
    },
    types::{
        Attribute, Attributes, BurnDelegate, ExternalCheckResult, ExternalPluginAdapterInitInfo,
        ExternalValidationResult, FreezeDelegate, HookableLifecycleEvent, Key as CoreKey,
        OracleInitInfo, OracleValidation, PermanentFreezeDelegate, Plugin, PluginAuthority,
        PluginAuthorityPair, PluginType, UpdateAuthority, ValidationResultsOffset,
    },
};

declare_id!("HkMfuwZan9qrwPcKAHgDmSj2UVQqp9ZpQRPjwdxxiCkP");

const TOTAL_STAKED: &str = "total_staked";
const REWARD_DECIMALS: u8 = 6;
const REWARD_PER_SECOND: u64 = 1_000;
const BURN_BONUS: u64 = 1_000_000_000; // 1,000 tokens at six decimals.

const DAY: i64 = 86_400;
const OPEN: i64 = 9 * 3_600;
const CLOSE: i64 = 17 * 3_600;
const CRANK_WINDOW: i64 = 300;
const CRANK_REWARD: u64 = 50_000;
const CAN_REJECT: u32 = 4;

#[program]
pub mod nft_staking_core {
    use super::*;

    pub fn initialize(
        ctx: Context<Initialize>,
        name: String,
        uri: String,
        oracle_enabled: bool,
    ) -> Result<()> {
        let accounts = ctx.accounts;
        accounts.pool.set_inner(Pool {
            admin: accounts.admin.key(),
            collection: accounts.collection.key(),
            oracle_enabled,
            bump: ctx.bumps.pool,
        });
        accounts.oracle.set_inner(TransferOracle {
            validation: transfer_validation(
                oracle_enabled && window_open(Clock::get()?.unix_timestamp),
            )?,
            last_rewarded_boundary: i64::MIN,
        });

        let core = accounts.core_program.to_account_info();
        let collection = accounts.collection.to_account_info();
        let pool = accounts.pool.to_account_info();
        let payer = accounts.admin.to_account_info();
        let system = accounts.system_program.to_account_info();
        let mut create = CreateCollectionV2CpiBuilder::new(&core);
        create
            .collection(&collection)
            .update_authority(Some(&pool))
            .payer(&payer)
            .system_program(&system)
            .name(name)
            .uri(uri)
            .plugins(vec![PluginAuthorityPair {
                plugin: Plugin::Attributes(Attributes {
                    attribute_list: vec![Attribute {
                        key: TOTAL_STAKED.to_owned(),
                        value: "0".to_owned(),
                    }],
                }),
                authority: None,
            }]);

        if oracle_enabled {
            create.external_plugin_adapters(vec![ExternalPluginAdapterInitInfo::Oracle(
                OracleInitInfo {
                    base_address: accounts.oracle.key(),
                    lifecycle_checks: vec![(
                        HookableLifecycleEvent::Transfer,
                        ExternalCheckResult { flags: CAN_REJECT },
                    )],
                    init_plugin_authority: None,
                    base_address_config: None,
                    results_offset: Some(ValidationResultsOffset::Anchor),
                },
            )]);
        }
        create.invoke()?;
        Ok(())
    }

    pub fn mint_asset(ctx: Context<MintAsset>, name: String, uri: String) -> Result<()> {
        let accounts = ctx.accounts;
        let core = accounts.core_program.to_account_info();
        let asset = accounts.asset.to_account_info();
        let collection = accounts.collection.to_account_info();
        let pool = accounts.pool.to_account_info();
        let payer = accounts.admin.to_account_info();
        let owner = accounts.recipient.to_account_info();
        let system = accounts.system_program.to_account_info();
        let mut create = CreateV2CpiBuilder::new(&core);
        create
            .asset(&asset)
            .collection(Some(&collection))
            .authority(Some(&pool))
            .payer(&payer)
            .owner(Some(&owner))
            .system_program(&system)
            .name(name)
            .uri(uri);

        if accounts.pool.oracle_enabled {
            // The Oracle stores a snapshot. This guard prevents direct Core transfers
            // from relying on a stale "open" snapshot after the UTC window closes.
            create.plugins(vec![PluginAuthorityPair {
                plugin: transfer_guard(true),
                authority: Some(PluginAuthority::Address {
                    address: pool.key(),
                }),
            }]);
        }
        create.invoke_signed(&[&accounts.pool.seeds()])?;
        Ok(())
    }

    pub fn stake(ctx: Context<Stake>) -> Result<()> {
        let accounts = ctx.accounts;
        let core = CoreAssetCpi {
            program: &accounts.core_program,
            asset: &accounts.asset,
            collection: &accounts.collection,
            payer: &accounts.staker.to_account_info(),
            system_program: &accounts.system_program,
            pool: &accounts.pool,
        };
        validate_asset(core.asset, core.collection.key(), core.payer.key())?;
        let now = Clock::get()?.unix_timestamp;
        core.add_plugin(
            staking_freeze(true),
            PluginAuthority::Address {
                address: core.pool.key(),
            },
        )?;
        core.change_total_staked(true)?;

        accounts.position.set_inner(StakePosition {
            pool: accounts.pool.key(),
            asset: accounts.asset.key(),
            staker: accounts.staker.key(),
            last_claimed_at: now,
            bump: ctx.bumps.position,
        });
        Ok(())
    }

    pub fn claim_rewards(ctx: Context<ClaimRewards>) -> Result<()> {
        let accounts = ctx.accounts;
        let now = Clock::get()?.unix_timestamp;
        let reward = accounts.position.pending_rewards(now)?;
        require!(reward > 0, StakingError::NoRewards);
        accounts.mint_rewards(reward)?;
        accounts.position.last_claimed_at = now;
        Ok(())
    }

    pub fn unstake(ctx: Context<ExitStake>) -> Result<()> {
        let accounts = ctx.accounts;
        let core = CoreAssetCpi {
            program: &accounts.core_program,
            asset: &accounts.asset,
            collection: &accounts.collection,
            payer: &accounts.payout.staker.to_account_info(),
            system_program: &accounts.payout.system_program,
            pool: &accounts.payout.pool,
        };
        validate_asset(core.asset, core.collection.key(), core.payer.key())?;
        let reward = accounts
            .payout
            .position
            .pending_rewards(Clock::get()?.unix_timestamp)?;
        core.update_plugin(staking_freeze(false))?;
        // Core protects plugin removal while the permanent guard is frozen.
        if core.pool.oracle_enabled {
            core.update_plugin(transfer_guard(false))?;
        }
        core.remove_plugin(PluginType::FreezeDelegate)?;
        if core.pool.oracle_enabled {
            core.update_plugin(transfer_guard(true))?;
        }
        core.change_total_staked(false)?;
        accounts.payout.mint_rewards(reward)?;
        accounts.payout.position.close(core.payer.clone())
    }

    pub fn burn_staked_nft(ctx: Context<ExitStake>) -> Result<()> {
        let accounts = ctx.accounts;
        let core = CoreAssetCpi {
            program: &accounts.core_program,
            asset: &accounts.asset,
            collection: &accounts.collection,
            payer: &accounts.payout.staker.to_account_info(),
            system_program: &accounts.payout.system_program,
            pool: &accounts.payout.pool,
        };
        validate_asset(core.asset, core.collection.key(), core.payer.key())?;
        let reward = accounts
            .payout
            .position
            .pending_rewards(Clock::get()?.unix_timestamp)?
            .checked_add(BURN_BONUS)
            .ok_or(StakingError::Arithmetic)?;

        core.update_plugin(staking_freeze(false))?;
        if core.pool.oracle_enabled {
            core.update_plugin(transfer_guard(false))?;
        }
        // An owner may already have a BurnDelegate. Replace it only within this burn.
        let plugins = fetch_plugins(&core.asset.try_borrow_data()?)
            .map_err(|_| error!(StakingError::InvalidAsset))?;
        if plugins
            .iter()
            .any(|plugin| plugin.plugin_type == PluginType::BurnDelegate)
        {
            core.remove_plugin(PluginType::BurnDelegate)?;
        }
        core.add_plugin(
            Plugin::BurnDelegate(BurnDelegate {}),
            PluginAuthority::Address {
                address: core.pool.key(),
            },
        )?;
        BurnV1CpiBuilder::new(core.program)
            .asset(core.asset)
            .collection(Some(core.collection))
            .payer(core.payer)
            .authority(Some(&core.pool.to_account_info()))
            .system_program(Some(core.system_program))
            .invoke_signed(&[&core.pool.seeds()])?;

        core.change_total_staked(false)?;
        accounts.payout.mint_rewards(reward)?;
        accounts.payout.position.close(core.payer.clone())
    }

    pub fn crank_oracle(ctx: Context<CrankOracle>) -> Result<()> {
        let accounts = ctx.accounts;
        require!(accounts.pool.oracle_enabled, StakingError::OracleDisabled);
        let now = Clock::get()?.unix_timestamp;
        accounts.oracle.validation = transfer_validation(window_open(now))?;
        if let Some(boundary) = recent_boundary(now) {
            if boundary > accounts.oracle.last_rewarded_boundary {
                let minimum =
                    Rent::get()?.minimum_balance(accounts.vault.to_account_info().data_len());
                if accounts.vault.get_lamports().saturating_sub(minimum) >= CRANK_REWARD {
                    accounts.vault.sub_lamports(CRANK_REWARD)?;
                    accounts.caller.add_lamports(CRANK_REWARD)?;
                    accounts.oracle.last_rewarded_boundary = boundary;
                }
            }
        }
        Ok(())
    }

    pub fn transfer_nft(ctx: Context<TransferNft>) -> Result<()> {
        let accounts = ctx.accounts;
        let core = CoreAssetCpi {
            program: &accounts.core_program,
            asset: &accounts.asset,
            collection: &accounts.collection,
            payer: &accounts.owner.to_account_info(),
            system_program: &accounts.system_program,
            pool: &accounts.pool,
        };
        validate_asset(core.asset, core.collection.key(), core.payer.key())?;

        let oracle = accounts.oracle.to_account_info();
        let recipient = accounts.recipient.to_account_info();
        let mut transfer = TransferV1CpiBuilder::new(core.program);
        transfer
            .asset(core.asset)
            .collection(Some(core.collection))
            .payer(core.payer)
            .authority(Some(core.payer))
            .new_owner(&recipient)
            .system_program(Some(core.system_program));

        if core.pool.oracle_enabled {
            require!(
                window_open(Clock::get()?.unix_timestamp),
                StakingError::OutsideTransferHours
            );
            accounts.oracle.validation = transfer_validation(true)?;
            // Commit the refreshed result before Core reads the account in the CPI.
            accounts.oracle.exit(&crate::ID)?;
            core.update_plugin(transfer_guard(false))?;
            transfer.add_remaining_account(&oracle, false, false);
        }

        transfer.invoke()?;

        if core.pool.oracle_enabled {
            core.update_plugin(transfer_guard(true))?;
        }
        Ok(())
    }
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(mut)]
    pub collection: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Pool::INIT_SPACE, seeds = [b"pool", collection.key().as_ref()], bump)]
    pub pool: Account<'info, Pool>,
    #[account(init, payer = admin, seeds = [b"reward-mint", pool.key().as_ref()], bump,
        mint::decimals = REWARD_DECIMALS, mint::authority = pool)]
    pub reward_mint: Account<'info, Mint>,
    #[account(init, payer = admin, space = TransferOracle::SPACE, seeds = [b"oracle", pool.key().as_ref()], bump)]
    pub oracle: Account<'info, TransferOracle>,
    #[account(init, payer = admin, space = 8, seeds = [b"crank-vault", pool.key().as_ref()], bump)]
    pub vault: Account<'info, CrankVault>,
    /// CHECK: The Metaplex Core program address and executable flag are enforced.
    #[account(address = mpl_core::ID, executable)]
    pub core_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct MintAsset<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(seeds = [b"pool", collection.key().as_ref()], bump = pool.bump, has_one = admin, has_one = collection)]
    pub pool: Account<'info, Pool>,
    /// CHECK: The pool binds the address and Core validates the collection.
    #[account(mut, owner = mpl_core::ID)]
    pub collection: UncheckedAccount<'info>,
    #[account(mut)]
    pub asset: Signer<'info>,
    /// CHECK: Core records this account's address as the new asset owner.
    pub recipient: UncheckedAccount<'info>,
    /// CHECK: The Metaplex Core program address and executable flag are enforced.
    #[account(address = mpl_core::ID, executable)]
    pub core_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Stake<'info> {
    #[account(mut)]
    pub staker: Signer<'info>,
    #[account(seeds = [b"pool", collection.key().as_ref()], bump = pool.bump, has_one = collection)]
    pub pool: Account<'info, Pool>,
    /// CHECK: The pool binds the address and Core validates the collection.
    #[account(mut, owner = mpl_core::ID)]
    pub collection: UncheckedAccount<'info>,
    /// CHECK: The handler validates the Core asset type, owner, and collection.
    #[account(mut, owner = mpl_core::ID)]
    pub asset: UncheckedAccount<'info>,
    #[account(init, payer = staker, space = 8 + StakePosition::INIT_SPACE,
        seeds = [b"position", pool.key().as_ref(), asset.key().as_ref()], bump)]
    pub position: Account<'info, StakePosition>,
    /// CHECK: The Metaplex Core program address and executable flag are enforced.
    #[account(address = mpl_core::ID, executable)]
    pub core_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct ClaimRewards<'info> {
    #[account(mut)]
    pub staker: Signer<'info>,
    #[account(seeds = [b"pool", pool.collection.as_ref()], bump = pool.bump)]
    pub pool: Account<'info, Pool>,
    #[account(mut, seeds = [b"position", pool.key().as_ref(), position.asset.as_ref()],
        bump = position.bump, has_one = pool, has_one = staker)]
    pub position: Account<'info, StakePosition>,
    #[account(mut, seeds = [b"reward-mint", pool.key().as_ref()], bump, mint::authority = pool)]
    pub reward_mint: Account<'info, Mint>,
    #[account(init_if_needed, payer = staker, associated_token::mint = reward_mint,
        associated_token::authority = staker, associated_token::token_program = token_program)]
    pub reward_ata: Account<'info, TokenAccount>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

impl ClaimRewards<'_> {
    fn mint_rewards(&self, amount: u64) -> Result<()> {
        if amount == 0 {
            return Ok(());
        }
        token::mint_to(
            CpiContext::new_with_signer(
                self.token_program.key(),
                MintTo {
                    mint: self.reward_mint.to_account_info(),
                    to: self.reward_ata.to_account_info(),
                    authority: self.pool.to_account_info(),
                },
                &[&self.pool.seeds()],
            ),
            amount,
        )
    }
}

#[derive(Accounts)]
pub struct ExitStake<'info> {
    pub payout: ClaimRewards<'info>,
    /// CHECK: The pool binds the address and Core validates the collection.
    #[account(mut, owner = mpl_core::ID, address = payout.pool.collection)]
    pub collection: UncheckedAccount<'info>,
    /// CHECK: The position binds the address and the handler verifies Core asset ownership.
    #[account(mut, owner = mpl_core::ID, address = payout.position.asset)]
    pub asset: UncheckedAccount<'info>,
    /// CHECK: The Metaplex Core program address and executable flag are enforced.
    #[account(address = mpl_core::ID, executable)]
    pub core_program: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct CrankOracle<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,
    #[account(seeds = [b"pool", pool.collection.as_ref()], bump = pool.bump)]
    pub pool: Account<'info, Pool>,
    #[account(mut, seeds = [b"oracle", pool.key().as_ref()], bump)]
    pub oracle: Account<'info, TransferOracle>,
    #[account(mut, seeds = [b"crank-vault", pool.key().as_ref()], bump)]
    pub vault: Account<'info, CrankVault>,
}

#[derive(Accounts)]
pub struct TransferNft<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(seeds = [b"pool", collection.key().as_ref()], bump = pool.bump, has_one = collection)]
    pub pool: Account<'info, Pool>,
    /// CHECK: The pool binds the address and Core validates the collection.
    #[account(mut, owner = mpl_core::ID)]
    pub collection: UncheckedAccount<'info>,
    /// CHECK: The handler validates the Core asset type, owner, and collection.
    #[account(mut, owner = mpl_core::ID)]
    pub asset: UncheckedAccount<'info>,
    /// CHECK: Core records this account's address as the new asset owner.
    pub recipient: UncheckedAccount<'info>,
    #[account(mut, seeds = [b"oracle", pool.key().as_ref()], bump)]
    pub oracle: Account<'info, TransferOracle>,
    /// CHECK: The Metaplex Core program address and executable flag are enforced.
    #[account(address = mpl_core::ID, executable)]
    pub core_program: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[account]
#[derive(InitSpace)]
pub struct Pool {
    pub admin: Pubkey,
    pub collection: Pubkey,
    pub oracle_enabled: bool,
    pub bump: u8,
}

impl Pool {
    fn seeds(&self) -> [&[u8]; 3] {
        [
            b"pool",
            self.collection.as_ref(),
            std::slice::from_ref(&self.bump),
        ]
    }
}

#[account]
#[derive(InitSpace)]
pub struct StakePosition {
    pub pool: Pubkey,
    pub asset: Pubkey,
    pub staker: Pubkey,
    pub last_claimed_at: i64,
    pub bump: u8,
}

impl StakePosition {
    fn pending_rewards(&self, now: i64) -> Result<u64> {
        let elapsed = now
            .checked_sub(self.last_claimed_at)
            .ok_or(StakingError::Arithmetic)?;
        u64::try_from(elapsed.max(0))
            .ok()
            .and_then(|seconds| seconds.checked_mul(REWARD_PER_SECOND))
            .ok_or_else(|| error!(StakingError::Arithmetic))
    }
}

#[account]
pub struct TransferOracle {
    // Core expects the five-byte OracleValidation::V1 record immediately after the discriminator.
    pub validation: [u8; 5],
    pub last_rewarded_boundary: i64,
}

impl TransferOracle {
    const SPACE: usize = 8 + 5 + 8;
}

#[account]
pub struct CrankVault {}

struct CoreAssetCpi<'a, 'info> {
    program: &'a AccountInfo<'info>,
    asset: &'a AccountInfo<'info>,
    collection: &'a AccountInfo<'info>,
    payer: &'a AccountInfo<'info>,
    system_program: &'a AccountInfo<'info>,
    pool: &'a Account<'info, Pool>,
}

impl CoreAssetCpi<'_, '_> {
    fn add_plugin(&self, plugin: Plugin, authority: PluginAuthority) -> Result<()> {
        AddPluginV1CpiBuilder::new(self.program)
            .asset(self.asset)
            .collection(Some(self.collection))
            .payer(self.payer)
            .authority(Some(self.payer))
            .system_program(self.system_program)
            .plugin(plugin)
            .init_authority(authority)
            .invoke()?;
        Ok(())
    }

    fn update_plugin(&self, plugin: Plugin) -> Result<()> {
        UpdatePluginV1CpiBuilder::new(self.program)
            .asset(self.asset)
            .collection(Some(self.collection))
            .payer(self.payer)
            .authority(Some(&self.pool.to_account_info()))
            .system_program(self.system_program)
            .plugin(plugin)
            .invoke_signed(&[&self.pool.seeds()])?;
        Ok(())
    }

    fn remove_plugin(&self, plugin_type: PluginType) -> Result<()> {
        RemovePluginV1CpiBuilder::new(self.program)
            .asset(self.asset)
            .collection(Some(self.collection))
            .payer(self.payer)
            .authority(Some(self.payer))
            .system_program(self.system_program)
            .plugin_type(plugin_type)
            .invoke()?;
        Ok(())
    }

    fn change_total_staked(&self, increase: bool) -> Result<()> {
        let (_, mut attributes, _) =
            fetch_collection_plugin::<Attributes>(self.collection, PluginType::Attributes)
                .map_err(|_| error!(StakingError::InvalidCollectionCount))?;
        let total = attributes
            .attribute_list
            .iter_mut()
            .find(|attribute| attribute.key == TOTAL_STAKED)
            .ok_or(StakingError::InvalidCollectionCount)?;
        let count = total
            .value
            .parse::<u64>()
            .map_err(|_| error!(StakingError::InvalidCollectionCount))?;
        let count = if increase {
            count.checked_add(1)
        } else {
            count.checked_sub(1)
        }
        .ok_or(StakingError::Arithmetic)?;
        total.value = count.to_string();

        UpdateCollectionPluginV1CpiBuilder::new(self.program)
            .collection(self.collection)
            .payer(self.payer)
            .authority(Some(&self.pool.to_account_info()))
            .system_program(self.system_program)
            .plugin(Plugin::Attributes(attributes))
            .invoke_signed(&[&self.pool.seeds()])?;
        Ok(())
    }
}

fn validate_asset(account: &AccountInfo, collection: Pubkey, owner: Pubkey) -> Result<()> {
    let asset = BaseAssetV1::try_from(account).map_err(|_| error!(StakingError::InvalidAsset))?;
    require!(asset.key == CoreKey::AssetV1, StakingError::InvalidAsset);
    require!(
        asset.update_authority == UpdateAuthority::Collection(collection),
        StakingError::WrongCollection
    );
    require_keys_eq!(asset.owner, owner, StakingError::WrongOwner);
    Ok(())
}

fn staking_freeze(frozen: bool) -> Plugin {
    Plugin::FreezeDelegate(FreezeDelegate { frozen })
}

fn transfer_guard(frozen: bool) -> Plugin {
    Plugin::PermanentFreezeDelegate(PermanentFreezeDelegate { frozen })
}

fn window_open(timestamp: i64) -> bool {
    (OPEN..CLOSE).contains(&timestamp.rem_euclid(DAY))
}

fn transfer_validation(open: bool) -> Result<[u8; 5]> {
    let result = OracleValidation::V1 {
        create: ExternalValidationResult::Pass,
        transfer: if open {
            ExternalValidationResult::Pass
        } else {
            ExternalValidationResult::Rejected
        },
        burn: ExternalValidationResult::Pass,
        update: ExternalValidationResult::Pass,
    };
    let mut bytes = [0; 5];
    result
        .serialize(&mut bytes.as_mut_slice())
        .map_err(|_| error!(StakingError::InvalidOracleResult))?;
    Ok(bytes)
}

fn recent_boundary(timestamp: i64) -> Option<i64> {
    let second = timestamp.rem_euclid(DAY);
    let boundary = [OPEN, CLOSE]
        .into_iter()
        .find(|&boundary| (boundary..boundary + CRANK_WINDOW).contains(&second))?;
    timestamp.checked_sub(second - boundary)
}

#[error_code]
pub enum StakingError {
    #[msg("The account is not a live Metaplex Core asset.")]
    InvalidAsset,
    #[msg("The asset does not belong to this pool's collection.")]
    WrongCollection,
    #[msg("The signer does not own this asset.")]
    WrongOwner,
    #[msg("There are no new rewards to claim.")]
    NoRewards,
    #[msg("The collection is missing a valid total_staked attribute.")]
    InvalidCollectionCount,
    #[msg("Reward or staking arithmetic failed.")]
    Arithmetic,
    #[msg("This pool has no transfer Oracle.")]
    OracleDisabled,
    #[msg("The transfer Oracle result could not be serialized.")]
    InvalidOracleResult,
    #[msg("Transfers are allowed from 09:00 up to 17:00 UTC.")]
    OutsideTransferHours,
}
