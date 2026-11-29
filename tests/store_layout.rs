#[test]
fn store_seeds_and_spaces_match_the_proxy() {
    use gmsol_evm_proxy as evm_proxy;
    use gmsol_programs::anchor_lang::Discriminator;
    use gmsol_store::states::{
        user::{ReferralCodeV2, UserHeader},
        Seed,
    };
    use gmsol_utils::InitSpace;

    assert_eq!(gmsol_programs::constants::USER_SEED, UserHeader::SEED);
    assert_eq!(
        gmsol_programs::constants::REFERRAL_CODE_SEED,
        ReferralCodeV2::SEED
    );
    assert_eq!(
        evm_proxy::STORE_USER_SPACE,
        UserHeader::DISCRIMINATOR.len() + UserHeader::space(0)
    );
    assert_eq!(
        evm_proxy::STORE_REFERRAL_CODE_SPACE,
        ReferralCodeV2::DISCRIMINATOR.len() + ReferralCodeV2::INIT_SPACE
    );
}
