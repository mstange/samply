use std::io::Write;

use crate::writer::Writer;

/// The field format for marker fields of kind [`MarkerFieldKind::String`](super::types::MarkerFieldKind::String).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerStringFieldFormat {
    // ----------------------------------------------------
    // String types.
    /// A URL, supports PII sanitization
    Url,

    /// A file path, supports PII sanitization.
    FilePath,

    /// A regular string, supports PII sanitization.
    /// Concretely this means that these strings are stripped when uploading
    /// profiles if you uncheck "Include resource URLs and paths".
    SanitizedString,

    /// A plain String, never sanitized for PII.
    ///
    /// Important: Do not put URL or file path information here, as it will not
    /// be sanitized during profile upload. Please be careful with including
    /// other types of PII here as well.
    String,
}

impl MarkerStringFieldFormat {
    pub(crate) fn from_json_str(s: &str) -> Option<Self> {
        [
            Self::Url,
            Self::FilePath,
            Self::SanitizedString,
            Self::String,
        ]
        .into_iter()
        .find(|v| v.as_json_str() == s)
    }

    fn as_json_str(&self) -> &'static str {
        match self {
            MarkerStringFieldFormat::Url => "url",
            MarkerStringFieldFormat::FilePath => "file-path",
            MarkerStringFieldFormat::SanitizedString => "sanitized-string",
            MarkerStringFieldFormat::String => "unique-string",
        }
    }

    pub(crate) fn write_json<W: Write>(&self, w: &mut Writer<W>) -> std::io::Result<()> {
        w.string_value(self.as_json_str())
    }
}

/// The field format for marker fields of kind [`MarkerFieldKind::Number`](super::types::MarkerFieldKind::Number).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerNumberFieldFormat {
    // ----------------------------------------------------
    // Numeric types
    /// For time data that represents a duration of time.
    /// The value is given in float milliseconds and will be displayed
    /// in a unit that is picked based on the magnitude of the number.
    /// e.g. "Label: 5s, 5ms, 5μs"
    Duration,

    /// A timestamp, relative to the start of the profile. The value is given in
    /// float milliseconds.
    ///
    ///  e.g. "Label: 15.5s, 20.5ms, 30.5μs"
    Time,

    /// Display a millisecond value as seconds, regardless of the magnitude of the number.
    ///
    /// e.g. "Label: 5s" for a value of 5000.0
    Seconds,

    /// Display a millisecond value as milliseconds, regardless of the magnitude of the number.
    ///
    /// e.g. "Label: 5ms" for a value of 5.0
    Milliseconds,

    /// Display a millisecond value as microseconds, regardless of the magnitude of the number.
    ///
    /// e.g. "Label: 5μs" for a value of 0.0005
    Microseconds,

    /// Display a millisecond value as seconds, regardless of the magnitude of the number.
    ///
    /// e.g. "Label: 5ns" for a value of 0.0000005
    Nanoseconds,

    /// Display a bytes value in a unit that's appropriate for the number's magnitude.
    ///
    /// e.g. "Label: 5.55mb, 5 bytes, 312.5kb"
    Bytes,

    /// This should be a value between 0 and 1.
    /// e.g. "Label: 50%" for a value of 0.5
    Percentage,

    /// A generic integer number.
    /// Do not use it for time information.
    ///
    /// "Label: 52, 5,323, 1,234,567"
    Integer,

    /// A generic floating point number.
    /// Do not use it for time information.
    ///
    /// "Label: 52.23, 0.0054, 123,456.78"
    Decimal,
}

impl MarkerNumberFieldFormat {
    pub(crate) fn from_json_str(s: &str) -> Option<Self> {
        [
            Self::Duration,
            Self::Time,
            Self::Seconds,
            Self::Milliseconds,
            Self::Microseconds,
            Self::Nanoseconds,
            Self::Bytes,
            Self::Percentage,
            Self::Integer,
            Self::Decimal,
        ]
        .into_iter()
        .find(|v| v.as_json_str() == s)
    }

    fn as_json_str(&self) -> &'static str {
        match self {
            MarkerNumberFieldFormat::Duration => "duration",
            MarkerNumberFieldFormat::Time => "time",
            MarkerNumberFieldFormat::Seconds => "seconds",
            MarkerNumberFieldFormat::Milliseconds => "milliseconds",
            MarkerNumberFieldFormat::Microseconds => "microseconds",
            MarkerNumberFieldFormat::Nanoseconds => "nanoseconds",
            MarkerNumberFieldFormat::Bytes => "bytes",
            MarkerNumberFieldFormat::Percentage => "percentage",
            MarkerNumberFieldFormat::Integer => "integer",
            MarkerNumberFieldFormat::Decimal => "decimal",
        }
    }

    pub(crate) fn write_json<W: Write>(&self, w: &mut Writer<W>) -> std::io::Result<()> {
        w.string_value(self.as_json_str())
    }
}

/// The field format for marker fields of kind [`MarkerFieldKind::Flow`](super::types::MarkerFieldKind::Flow).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerFlowFieldFormat {
    /// A flow is a u64 identifier that's unique across processes. All of
    /// the markers with same flow id before a terminating flow id will be
    /// considered part of the same "flow" and linked together.
    Flow,

    /// A terminating flow ends a flow of a particular id and allows that id
    /// to be reused again. It often makes sense for destructors to create
    /// a marker with a field of this type.
    TerminatingFlow,
}

impl MarkerFlowFieldFormat {
    pub(crate) fn from_json_str(s: &str) -> Option<Self> {
        [Self::Flow, Self::TerminatingFlow]
            .into_iter()
            .find(|v| v.as_json_str() == s)
    }

    fn as_json_str(&self) -> &'static str {
        match self {
            MarkerFlowFieldFormat::Flow => "flow-id",
            MarkerFlowFieldFormat::TerminatingFlow => "terminating-flow-id",
        }
    }

    pub(crate) fn write_json<W: Write>(&self, w: &mut Writer<W>) -> std::io::Result<()> {
        w.string_value(self.as_json_str())
    }
}
