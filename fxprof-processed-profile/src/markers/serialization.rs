use std::io::Write;

use super::types::MarkerLocations;
use crate::writer::Writer;

pub(super) fn write_schema_display<W: Write>(
    w: &mut Writer<W>,
    locations: MarkerLocations,
) -> std::io::Result<()> {
    w.array(|w| {
        if locations.contains(MarkerLocations::MARKER_CHART) {
            w.string_value("marker-chart")?;
        }
        if locations.contains(MarkerLocations::MARKER_TABLE) {
            w.string_value("marker-table")?;
        }
        if locations.contains(MarkerLocations::TIMELINE_OVERVIEW) {
            w.string_value("timeline-overview")?;
        }
        if locations.contains(MarkerLocations::TIMELINE_MEMORY) {
            w.string_value("timeline-memory")?;
        }
        if locations.contains(MarkerLocations::TIMELINE_IPC) {
            w.string_value("timeline-ipc")?;
        }
        if locations.contains(MarkerLocations::TIMELINE_FILEIO) {
            w.string_value("timeline-fileio")?;
        }
        if locations.contains(MarkerLocations::TIMELINE_NETWORK) {
            w.string_value("timeline-network")?;
        }
        Ok(())
    })
}
