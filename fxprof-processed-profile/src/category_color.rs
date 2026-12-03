use serde::{Deserialize, Serialize};

/// One of the named colors recognized by the Firefox Profiler for categories.
///
/// The exact color value is determined by the UI.
///
/// By convention, the "Other" category uses [`CategoryColor::Gray`] — see
/// [`Category::OTHER`](crate::Category::OTHER).
///
/// [`CategoryColor::Transparent`] can be used for activity which should not
/// show up in the activity graph in the UI, for example for blocking "wait for
/// next event" functions in an event loop.
#[derive(Debug, Clone, Copy, PartialOrd, Ord, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CategoryColor {
    /// No color; the category does not paint over the default background.
    Transparent,
    /// Light blue.
    LightBlue,
    /// Red.
    Red,
    /// Light red.
    LightRed,
    /// Orange.
    Orange,
    /// Blue.
    Blue,
    /// Green.
    Green,
    /// Purple.
    Purple,
    /// Yellow.
    Yellow,
    /// Brown.
    Brown,
    /// Magenta.
    Magenta,
    /// Light green.
    LightGreen,
    /// Gray. Used by the default "Other" category, see [`Category::OTHER`](crate::Category::OTHER).
    #[serde(rename = "grey")]
    Gray,
    /// Dark gray.
    DarkGray,
}
