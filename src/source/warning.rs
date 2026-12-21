//! What a source warns of, and what of it a window may carry.
//!
//! Nothing a fetch writes to a window's manifest or its standard output names an item the
//! deployment excludes, or quotes what a server answered or a configured value says; the job
//! log, the fetch's standard error, which only the deployment's operators read, carries the
//! warning whole ([`crate::fetch`]). A built-in source says beside its words what keeps them
//! from the window ([`Warning`]), and the session retains both ([`SourceWarning`]).

use serde::Serialize;

use super::Message;

/// A warning a built-in source raises: the words the window may carry, and what keeps them
/// from it ([this module](self)).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Warning {
    /// The source's own words: no text a server answered or a configured value gave, and no
    /// item but the one `about` names.
    pub message: String,
    /// The pointer, or the start every pointer of a stream shares, of the item `message`
    /// names: the fetch keeps the warning from the window when an exclusion pattern names it.
    pub about: Option<String>,
    /// Whether the source's own exclusions name the item `message` names, so that only the job
    /// log carries the warning.
    pub excluded: bool,
    /// The warning whole, with the words `message` leaves out: only the job log carries it.
    pub detail: Option<String>,
}

impl Warning {
    /// A warning in the source's own words that names no item an exclusion could name.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    /// A warning that names the item at `pointer`, or each item under a pointer start.
    #[must_use]
    pub fn about(pointer: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            about: Some(pointer.into()),
            ..Self::new(message)
        }
    }

    /// This warning, whose whole is `detail`: the source's own words with what a server
    /// answered or a configured value says.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// This warning, which names an item the source's own exclusions name.
    #[must_use]
    pub const fn excluded(mut self) -> Self {
        self.excluded = true;
        self
    }

    /// The warning whole, as the job log carries it.
    #[must_use]
    pub fn whole(&self) -> &str {
        self.detail.as_deref().unwrap_or(&self.message)
    }

    /// The protocol message that reports this warning, of `stream` when it names one.
    #[must_use]
    pub fn into_message(self, stream: Option<String>) -> Message {
        Message::Warning {
            stream,
            message: self.message,
            about: self.about,
            excluded: self.excluded,
            detail: self.detail,
        }
    }
}

impl From<String> for Warning {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

/// A warning retained from a source protocol stream: its stream, and its words with what a
/// built-in source said beside them ([`Warning`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceWarning {
    pub stream: Option<String>,
    pub message: String,
    #[serde(skip)]
    pub about: Option<String>,
    #[serde(skip)]
    pub excluded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl SourceWarning {
    /// The warning whole, as the job log carries it.
    #[must_use]
    pub fn whole(&self) -> &str {
        self.detail.as_deref().unwrap_or(&self.message)
    }
}
