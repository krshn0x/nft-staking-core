use anchor_lang::{
    prelude::{Clock, Pubkey, Rent},
    solana_program::{instruction::Instruction, system_instruction, system_program},
    AccountDeserialize, InstructionData, ToAccountMetas,
};
use anchor_spl::{associated_token, token};
use litesvm::{types::TransactionResult, LiteSVM};
use mpl_core::{
    accounts::BaseAssetV1,
    instructions::{BurnV1Builder, RevokePluginAuthorityV1Builder, TransferV1Builder},
    types::{Attributes, ExternalValidationResult, FreezeDelegate, OracleValidation, PluginType},
    Asset, Collection,
};
use nft_staking_core as staking;
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;
use std::path::Path;

const OPEN: i64 = 42 * 86_400 + 9 * 3_600;
const CLOSE: i64 = OPEN + 8 * 3_600;

struct Fixture {
    vm: LiteSVM,
    admin: Keypair,
    owner: Keypair,
    recipient: Keypair,
    cranker: Keypair,
    collection: Pubkey,
    pool: Pubkey,
    reward_mint: Pubkey,
    oracle: Pubkey,
    vault: Pubkey,
}

impl Fixture {
    fn new(oracle_enabled: bool) -> Self {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
        let mut vm = LiteSVM::new();
        vm.add_program_from_file(staking::ID, target.join("deploy/nft_staking_core.so"))
            .expect("Run anchor build before the integration tests");
        vm.add_program_from_file(mpl_core::ID, target.join("fixtures/mpl_core.so"))
            .expect("Download the Core binary as described in the README");

        let admin = Keypair::new();
        let owner = Keypair::new();
        let recipient = Keypair::new();
        let cranker = Keypair::new();
        for signer in [&admin, &owner, &recipient, &cranker] {
            vm.airdrop(&signer.pubkey(), 2_000_000_000).unwrap();
        }
        let collection = Keypair::new();
        let pool = pda(b"pool", &collection.pubkey());
        let mut fixture = Self {
            vm,
            admin,
            owner,
            recipient,
            cranker,
            collection: collection.pubkey(),
            pool,
            reward_mint: pda(b"reward-mint", &pool),
            oracle: pda(b"oracle", &pool),
            vault: pda(b"crank-vault", &pool),
        };
        fixture.set_time(OPEN - 1);
        let initialize = instruction(
            staking::accounts::Initialize {
                admin: fixture.admin.pubkey(),
                collection: fixture.collection,
                pool,
                reward_mint: fixture.reward_mint,
                oracle: fixture.oracle,
                vault: fixture.vault,
                core_program: mpl_core::ID,
                token_program: token::ID,
                system_program: system_program::ID,
            },
            staking::instruction::Initialize {
                name: "Test collection".into(),
                uri: "https://example.com/collection.json".into(),
                oracle_enabled,
            },
        );
        fixture.send(initialize, &[&collection]).unwrap();
        fixture
    }

    fn send(&mut self, instruction: Instruction, signers: &[&Keypair]) -> TransactionResult {
        self.vm.expire_blockhash();
        let signers: Vec<_> = std::iter::once(&self.admin)
            .chain(signers.iter().copied())
            .collect();
        self.vm.send_transaction(Transaction::new_signed_with_payer(
            &[instruction],
            Some(&self.admin.pubkey()),
            &signers,
            self.vm.latest_blockhash(),
        ))
    }

    fn set_time(&mut self, timestamp: i64) {
        let mut clock = self.vm.get_sysvar::<Clock>();
        clock.unix_timestamp = timestamp;
        self.vm.set_sysvar(&clock);
    }

    fn mint(&mut self) -> Pubkey {
        let asset = Keypair::new();
        let mint = instruction(
            staking::accounts::MintAsset {
                admin: self.admin.pubkey(),
                pool: self.pool,
                collection: self.collection,
                asset: asset.pubkey(),
                recipient: self.owner.pubkey(),
                core_program: mpl_core::ID,
                system_program: system_program::ID,
            },
            staking::instruction::MintAsset {
                name: "Test NFT".into(),
                uri: "https://example.com/asset.json".into(),
            },
        );
        self.send(mint, &[&asset]).unwrap();
        asset.pubkey()
    }

    fn position(&self, asset: Pubkey) -> Pubkey {
        Pubkey::find_program_address(
            &[b"position", self.pool.as_ref(), asset.as_ref()],
            &staking::ID,
        )
        .0
    }

    fn stake(&mut self, asset: Pubkey) -> TransactionResult {
        let owner = self.owner.insecure_clone();
        self.send(
            instruction(
                staking::accounts::Stake {
                    staker: owner.pubkey(),
                    pool: self.pool,
                    collection: self.collection,
                    asset,
                    position: self.position(asset),
                    core_program: mpl_core::ID,
                    system_program: system_program::ID,
                },
                staking::instruction::Stake {},
            ),
            &[&owner],
        )
    }

    fn payout(&self, asset: Pubkey, staker: Pubkey) -> staking::accounts::ClaimRewards {
        staking::accounts::ClaimRewards {
            staker,
            pool: self.pool,
            position: self.position(asset),
            reward_mint: self.reward_mint,
            reward_ata: associated_token::get_associated_token_address(&staker, &self.reward_mint),
            token_program: token::ID,
            associated_token_program: associated_token::ID,
            system_program: system_program::ID,
        }
    }

    fn claim(&mut self, asset: Pubkey, signer: &Keypair) -> TransactionResult {
        self.send(
            instruction(
                self.payout(asset, signer.pubkey()),
                staking::instruction::ClaimRewards {},
            ),
            &[signer],
        )
    }

    fn exit(&mut self, asset: Pubkey, burn: bool) -> TransactionResult {
        let owner = self.owner.insecure_clone();
        let accounts = staking::accounts::ExitStake {
            payout: self.payout(asset, owner.pubkey()),
            collection: self.collection,
            asset,
            core_program: mpl_core::ID,
        };
        let exit = if burn {
            instruction(accounts, staking::instruction::BurnStakedNft {})
        } else {
            instruction(accounts, staking::instruction::Unstake {})
        };
        self.send(exit, &[&owner])
    }

    fn token_balance(&self) -> u64 {
        let ata = self
            .payout(Pubkey::default(), self.owner.pubkey())
            .reward_ata;
        let account = self.vm.get_account(&ata).unwrap();
        token::TokenAccount::try_deserialize(&mut account.data.as_slice())
            .unwrap()
            .amount
    }

    fn total_staked(&self) -> u64 {
        let account = self.vm.get_account(&self.collection).unwrap();
        let collection = Collection::from_bytes(&account.data).unwrap();
        let Attributes { attribute_list } = collection.plugin_list.attributes.unwrap().attributes;
        attribute_list
            .iter()
            .find(|attribute| attribute.key == "total_staked")
            .unwrap()
            .value
            .parse()
            .unwrap()
    }

    fn staking_freeze(&self, asset: Pubkey) -> Option<FreezeDelegate> {
        let account = self.vm.get_account(&asset).unwrap();
        Asset::from_bytes(&account.data)
            .unwrap()
            .plugin_list
            .freeze_delegate
            .map(|plugin| plugin.freeze_delegate)
    }

    fn transfer_validation(&self) -> ExternalValidationResult {
        // Read the account exactly as Core does, skipping the Anchor discriminator.
        let record = self.vm.get_account(&self.oracle).unwrap();
        let validation = <OracleValidation as anchor_lang::AnchorDeserialize>::deserialize(
            &mut &record.data[8..],
        )
        .unwrap();
        let OracleValidation::V1 { transfer, .. } = validation else {
            panic!("expected a V1 Oracle record");
        };
        transfer
    }

    fn crank(&mut self) -> TransactionResult {
        let cranker = self.cranker.insecure_clone();
        self.send(
            instruction(
                staking::accounts::CrankOracle {
                    caller: cranker.pubkey(),
                    pool: self.pool,
                    oracle: self.oracle,
                    vault: self.vault,
                },
                staking::instruction::CrankOracle {},
            ),
            &[&cranker],
        )
    }

    fn transfer(&mut self, asset: Pubkey) -> TransactionResult {
        let owner = self.owner.insecure_clone();
        self.send(
            instruction(
                staking::accounts::TransferNft {
                    owner: owner.pubkey(),
                    pool: self.pool,
                    collection: self.collection,
                    asset,
                    recipient: self.recipient.pubkey(),
                    oracle: self.oracle,
                    core_program: mpl_core::ID,
                    system_program: system_program::ID,
                },
                staking::instruction::TransferNft {},
            ),
            &[&owner],
        )
    }
}

fn pda(prefix: &[u8], address: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[prefix, address.as_ref()], &staking::ID).0
}

fn instruction(accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    Instruction {
        program_id: staking::ID,
        accounts: accounts.to_account_metas(None),
        data: data.data(),
    }
}

#[test]
fn claim_twice_without_thawing_then_unstake_and_restake() {
    let mut fixture = Fixture::new(false);
    let owner = fixture.owner.insecure_clone();
    let other = fixture.recipient.insecure_clone();
    let asset = fixture.mint();
    assert_eq!(fixture.total_staked(), 0);
    fixture.set_time(OPEN);
    fixture.stake(asset).unwrap();
    assert!(fixture.stake(asset).is_err());
    assert_eq!(fixture.total_staked(), 1);

    let revoke = RevokePluginAuthorityV1Builder::new()
        .asset(asset)
        .collection(Some(fixture.collection))
        .payer(owner.pubkey())
        .authority(Some(owner.pubkey()))
        .plugin_type(PluginType::FreezeDelegate)
        .instruction();
    assert!(fixture.send(revoke, &[&owner]).is_err());
    let burn = BurnV1Builder::new()
        .asset(asset)
        .collection(Some(fixture.collection))
        .payer(owner.pubkey())
        .authority(Some(owner.pubkey()))
        .system_program(Some(system_program::ID))
        .instruction();
    assert!(fixture.send(burn, &[&owner]).is_err());

    fixture.set_time(OPEN + 10);
    assert!(fixture.claim(asset, &other).is_err());
    fixture.claim(asset, &owner).unwrap();
    assert!(fixture.claim(asset, &owner).is_err());
    fixture.set_time(OPEN + 17);
    fixture.claim(asset, &owner).unwrap();
    assert_eq!(fixture.token_balance(), 17_000);
    assert!(fixture.staking_freeze(asset).unwrap().frozen);
    assert_eq!(fixture.total_staked(), 1);
    assert!(fixture.transfer(asset).is_err());

    fixture.set_time(OPEN + 20);
    fixture.exit(asset, false).unwrap();
    assert_eq!(fixture.token_balance(), 20_000);
    assert!(fixture.staking_freeze(asset).is_none());
    assert!(fixture.vm.get_account(&fixture.position(asset)).is_none());
    assert_eq!(fixture.total_staked(), 0);

    fixture.stake(asset).unwrap();
    fixture.exit(asset, false).unwrap();
    assert_eq!(fixture.token_balance(), 20_000);
    assert_eq!(fixture.total_staked(), 0);
    fixture.transfer(asset).unwrap();
}

#[test]
fn burning_pays_remaining_rewards_and_one_bonus_and_decrements_collection() {
    let mut fixture = Fixture::new(true);
    let owner = fixture.owner.insecure_clone();
    let asset = fixture.mint();
    let remaining_asset = fixture.mint();
    fixture.set_time(OPEN);
    fixture.stake(asset).unwrap();
    fixture.stake(remaining_asset).unwrap();
    assert_eq!(fixture.total_staked(), 2);
    fixture.set_time(OPEN + 5);
    fixture.claim(asset, &owner).unwrap();
    fixture.set_time(CLOSE);
    fixture.exit(asset, true).unwrap();
    assert_eq!(
        fixture.token_balance(),
        1_000_000_000 + ((CLOSE - OPEN) as u64 * 1_000)
    );
    assert!(fixture.vm.get_account(&fixture.position(asset)).is_none());
    let burned = fixture.vm.get_account(&asset).unwrap();
    assert!(BaseAssetV1::from_bytes(&burned.data).is_err());
    assert!(fixture.exit(asset, true).is_err());
    assert_eq!(fixture.total_staked(), 1);
    assert!(fixture.staking_freeze(remaining_asset).unwrap().frozen);
}

#[test]
fn oracle_enforces_utc_boundaries_and_pays_once_per_funded_boundary() {
    let mut fixture = Fixture::new(true);
    let asset = fixture.mint();
    let stale_asset = fixture.mint();
    let collection_account = fixture.vm.get_account(&fixture.collection).unwrap();
    let collection = Collection::from_bytes(&collection_account.data).unwrap();
    let oracles = collection.external_plugin_adapter_list.oracles;
    assert_eq!(oracles.len(), 1);
    assert_eq!(oracles[0].base_address, fixture.oracle);
    assert_eq!(
        fixture.transfer_validation(),
        ExternalValidationResult::Rejected
    );
    assert!(fixture.transfer(asset).is_err());

    let cranker = fixture.cranker.pubkey();
    let start_balance = fixture.vm.get_balance(&cranker).unwrap();
    let vault_rent = fixture.vm.get_sysvar::<Rent>().minimum_balance(8);
    fixture.set_time(OPEN);
    fixture.crank().unwrap();
    assert_eq!(
        fixture.transfer_validation(),
        ExternalValidationResult::Pass
    );
    assert_eq!(fixture.vm.get_balance(&cranker), Some(start_balance));

    fixture
        .send(
            system_instruction::transfer(&fixture.admin.pubkey(), &fixture.vault, 150_000),
            &[],
        )
        .unwrap();
    fixture.crank().unwrap();
    fixture.crank().unwrap();
    assert_eq!(
        fixture.vm.get_balance(&cranker),
        Some(start_balance + 50_000)
    );
    assert_eq!(
        fixture.vm.get_balance(&fixture.vault),
        Some(vault_rent + 100_000)
    );

    fixture.set_time(CLOSE - 1);
    fixture.stake(asset).unwrap();
    assert!(fixture.transfer(asset).is_err());
    fixture.exit(asset, false).unwrap();
    fixture.transfer(asset).unwrap();
    let transferred = fixture.vm.get_account(&asset).unwrap();
    assert_eq!(
        BaseAssetV1::from_bytes(&transferred.data).unwrap().owner,
        fixture.recipient.pubkey()
    );

    fixture.set_time(CLOSE);
    assert_eq!(
        fixture.transfer_validation(),
        ExternalValidationResult::Pass
    );
    assert!(fixture.transfer(stale_asset).is_err());
    let owner = fixture.owner.insecure_clone();
    let raw_transfer = TransferV1Builder::new()
        .asset(stale_asset)
        .collection(Some(fixture.collection))
        .payer(owner.pubkey())
        .authority(Some(owner.pubkey()))
        .new_owner(fixture.recipient.pubkey())
        .system_program(Some(system_program::ID))
        .add_remaining_account(
            anchor_lang::solana_program::instruction::AccountMeta::new_readonly(
                fixture.oracle,
                false,
            ),
        )
        .instruction();
    assert!(fixture.send(raw_transfer, &[&owner]).is_err());
    fixture.crank().unwrap();
    fixture.crank().unwrap();
    assert_eq!(
        fixture.transfer_validation(),
        ExternalValidationResult::Rejected
    );
    assert_eq!(
        fixture.vm.get_balance(&cranker),
        Some(start_balance + 100_000)
    );

    fixture.set_time(OPEN + 86_400 + 300);
    fixture.transfer(stale_asset).unwrap();
    fixture.crank().unwrap();
    assert_eq!(
        fixture.transfer_validation(),
        ExternalValidationResult::Pass
    );
    assert_eq!(
        fixture.vm.get_balance(&cranker),
        Some(start_balance + 100_000)
    );
    assert_eq!(
        fixture.vm.get_balance(&fixture.vault),
        Some(vault_rent + 50_000)
    );
}
