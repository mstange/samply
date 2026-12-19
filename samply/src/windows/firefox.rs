use bitflags::bitflags;

use windows::core::GUID;

use super::elevated_helper::ElevatedRecordingProps;
use super::etw_session::{EtwProvider, TRACE_LEVEL_VERBOSE};

// From https://searchfox.org/mozilla-central/rev/0e7394a77cdbe1df5e04a1d4171d6da67b57fa17/mozglue/baseprofiler/public/BaseProfilerMarkersPrerequisites.h#355-360
pub const PHASE_INSTANT: u8 = 0;
pub const PHASE_INTERVAL: u8 = 1;
pub const PHASE_INTERVAL_START: u8 = 2;
pub const PHASE_INTERVAL_END: u8 = 3;

/// The Firefox provider GUID, which is a hash of the string "Mozilla.FirefoxTraceLogger".
/// https://searchfox.org/mozilla-central/rev/010ccb86d48fa23b2874d1a7cbe6957ec78538c3/tools/profiler/core/ETWTools.cpp#14-32
pub const FIREFOX_PROVIDER_GUID: GUID = GUID::from_u128(0xc923f508_96e4_5515_e32c_7539d1b10504);

pub const JSCRIPT_PROVIDER_GUID: GUID = GUID::from_u128(0x57277741_3638_4a4b_bdba_0ac6e45da56c);

bitflags! {
    // https://searchfox.org/mozilla-central/rev/010ccb86d48fa23b2874d1a7cbe6957ec78538c3/mozglue/baseprofiler/public/BaseProfilerMarkersPrerequisites.h#779-790
    #[derive(PartialEq, Eq)]
    pub struct EtwMarkerGroup: u64 {
        const Generic = 1;
        const UserMarkers = 1 << 1;
        const Memory = 1 << 2;
        const Scheduling = 1 << 3;
        const Text = 1 << 4;
        const Tracing = 1 << 5;
    }
}

pub fn firefox_providers(props: &ElevatedRecordingProps) -> Vec<EtwProvider> {
    let mut providers = vec![];

    if !props.browsers {
        return providers;
    }

    // JIT symbols
    providers.push(EtwProvider::new(
        JSCRIPT_PROVIDER_GUID,
        0x3,
        TRACE_LEVEL_VERBOSE,
    ));

    // UserTiming + GC markers
    let bits = (EtwMarkerGroup::UserMarkers | EtwMarkerGroup::Memory).bits();
    providers.push(EtwProvider::new(
        FIREFOX_PROVIDER_GUID,
        bits,
        TRACE_LEVEL_VERBOSE,
    ));

    providers
}
