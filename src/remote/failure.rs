//! Why a request to the server failed, as a fixed cause and the status of the server's last
//! answer. A caller that logs a failure names these, never the error's text, which can carry
//! the server's own words and so a record's.

use std::fmt;

/// The cause of a failed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The server answered `4xx`, or the command it ran exited with an error.
    Refused,
    /// No answer that the request could use: `5xx`, a gateway's answer or a deferral past the
    /// client's bounds, or a connection that failed.
    Unavailable,
    /// The server did not answer within the client's timeout, past the resend budget.
    Timeout,
    /// A successful answer that was not what its route answers: not JSON, or JSON of another
    /// shape, or a command that printed no data.
    Malformed,
}

impl Cause {
    /// The cause's name, as a log line writes it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
            Self::Malformed => "malformed",
        }
    }
}

/// A failed request: its cause, the status of the server's last answer or the exit code of the
/// command it ran, when there was one, and the error's text.
#[derive(Debug)]
pub struct Failure {
    pub cause: Cause,
    pub status: Option<Status>,
    message: String,
}

/// What the server last said of a failed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The HTTP status of its answer.
    Http(u16),
    /// The exit code of the command it ran.
    Exit(u8),
}

impl Failure {
    /// The error of a request that failed with `cause`, `status` and the text `message`.
    #[must_use]
    pub fn error(cause: Cause, status: Option<Status>, message: String) -> anyhow::Error {
        anyhow::Error::new(Self {
            cause,
            status,
            message,
        })
    }

    /// The error of an answer the server gave with the unsuccessful `status`: refused for a
    /// `4xx`, unavailable for any other.
    #[must_use]
    pub fn answered(status: reqwest::StatusCode, message: String) -> anyhow::Error {
        let cause = if status.is_client_error() {
            Cause::Refused
        } else {
            Cause::Unavailable
        };
        Self::error(cause, Some(Status::Http(status.as_u16())), message)
    }

    /// The failure `error` carries, as its error or as a context added to it.
    #[must_use]
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref::<Self>()
    }

    /// The failure of a request that never reached the server at `url`, as the context of its
    /// connection's error: unavailable, with no status.
    #[must_use]
    pub fn unreached(url: &str) -> Self {
        Self {
            cause: Cause::Unavailable,
            status: None,
            message: format!("asking {url}"),
        }
    }

    /// `value` read as `T`, or a malformed failure naming `what` and `status` when it has
    /// another shape.
    ///
    /// # Errors
    ///
    /// Returns the malformed failure.
    pub fn decode<T: serde::de::DeserializeOwned>(
        value: serde_json::Value,
        status: Option<Status>,
        what: &str,
    ) -> anyhow::Result<T> {
        serde_json::from_value(value).map_err(|error| {
            Self::error(
                Cause::Malformed,
                status,
                format!("decoding {what}: {error}"),
            )
        })
    }

    /// The cause and status as a log line names them: `refused (400)`, `refused (exit 2)`,
    /// `timeout`.
    #[must_use]
    pub fn named(&self) -> String {
        match self.status {
            Some(Status::Http(status)) => format!("{} ({status})", self.cause.name()),
            Some(Status::Exit(code)) => format!("{} (exit {code})", self.cause.name()),
            None => self.cause.name().to_owned(),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// The cause and status `error` names, for a log line: its [`Failure`]'s, or `unknown` for an
/// error that carries none.
#[must_use]
pub fn named(error: &anyhow::Error) -> String {
    Failure::of(error).map_or_else(|| "unknown".to_owned(), Failure::named)
}
