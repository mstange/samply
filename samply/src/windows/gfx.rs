use windows::core::GUID;

use super::elevated_helper::ElevatedRecordingProps;
use super::etw_session::EtwProvider;

const DXGKRNL_PROVIDER_GUID: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);

pub fn gfx_providers(props: &ElevatedRecordingProps) -> Vec<EtwProvider> {
    let mut providers = vec![];

    if !props.gfx {
        return providers;
    }

    const DXGKRNL_BASE_KEYWORD: u64 = 0x1;

    // er I don't know what level 1 is.
    let level_1_dxgkrnl_keywords = DXGKRNL_BASE_KEYWORD;

    if level_1_dxgkrnl_keywords != 0 {
        providers.push(EtwProvider::new(
            DXGKRNL_PROVIDER_GUID,
            level_1_dxgkrnl_keywords,
            1,
        ));
    }

    providers
}
