//! Drive file record rendering, exports and text downloads.

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use crate::api::google::Text;
use crate::record::Record;
use crate::source::{latest_believable, Warning, CLOCK_SKEW_MARGIN};

use super::super::content_net::{ContentNet, Hit};
use super::api::DriveApi;

/// Google document kinds and the text export each one is stored as.
const EXPORTS: [(&str, &str); 3] = [
    ("application/vnd.google-apps.document", "text/plain"),
    ("application/vnd.google-apps.spreadsheet", "text/csv"),
    ("application/vnd.google-apps.presentation", "text/plain"),
];

/// The most text Drive exports of one document: "exported content is limited to 10MB" (Drive
/// API v3 `files.export`), and a larger document is refused. While a content net is set, an
/// export is read this far, so the net checks all of it, and the record keeps the first
/// `max_export_bytes`.
const DRIVE_EXPORT_CEILING: usize = 10 * 1024 * 1024;

/// Uploaded file kinds stored as their own text, downloaded whole when they are at most
/// `max_export_bytes`. Drive names a Markdown file either Markdown type.
const TEXT_MIMES: [&str; 3] = ["text/plain", "text/markdown", "text/x-markdown"];
/// The kind Drive names a file whose kind it was not told. Such a file is text when its name ends
/// in one of [`TEXT_EXTENSIONS`].
const GENERIC_MIME: &str = "application/octet-stream";
const TEXT_EXTENSIONS: [&str; 2] = ["txt", "md"];

/// Where a file's modified time puts it against the window, as of the moment a run read the
/// listing or page that names it.
#[derive(Clone, Copy)]
pub(super) struct Bounds {
    window_end: DateTime<Utc>,
    /// [`latest_believable`], taken when the run read that listing or page.
    believable: DateTime<Utc>,
}

/// What a file's modified time says about the window that stores it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Place {
    /// Changed by the window end.
    Inside,
    /// Changed after the window end: the next window stores it.
    After,
    /// Dated later than [`latest_believable`]: no clock has reached that date, so the
    /// date is wrong and the file did not change after the window. Holding the cursor for it
    /// would hold every later change until the clock passed the date, so this window stores it
    /// at its end, and the record's raw data keeps the date Drive gave.
    Skewed,
}

impl Bounds {
    pub(super) fn read_now(window_end: DateTime<Utc>) -> Self {
        Self {
            window_end,
            believable: latest_believable(window_end),
        }
    }

    pub(super) fn place(self, modified: DateTime<Utc>) -> Place {
        if modified <= self.window_end {
            Place::Inside
        } else if modified <= self.believable {
            Place::After
        } else {
            Place::Skewed
        }
    }
}

/// What reading one file gave: its record, or why the content net withholds its export.
pub(super) enum Read {
    Kept(Box<Record>),
    Withheld(Hit),
}

/// The fields a listing asks for the content net alone, which a record never stores.
const NET_ONLY_FIELDS: [&str; 4] = ["description", "permissions", "sharingUser", "driveId"];

/// `file` as its record stores it: none of the [`NET_ONLY_FIELDS`], which the listing asks for the
/// net alone; and, while the net names an address (`strip_addresses`), no address of the person
/// who last modified it, which then only the net reads. With no address set the record keeps it,
/// as it did before the net.
fn stored_raw(file: &Value, strip_addresses: bool) -> Value {
    let mut raw = file.clone();
    if let Some(fields) = raw.as_object_mut() {
        for field in NET_ONLY_FIELDS {
            fields.remove(field);
        }
        if strip_addresses {
            if let Some(Value::Object(user)) = fields.get_mut("lastModifyingUser") {
                user.remove("emailAddress");
            }
        }
    }
    raw
}

/// Builds one record: a Google document's exported text, a text file's downloaded text
/// ([`downloaded_text`]), or metadata with a warning when the file is neither, or Drive will not
/// export or download this file. The record stores what [`stored_raw`] keeps of the file.
/// [`Read::Withheld`] when the export, all of it Drive gives, or the downloaded text names a key
/// or term of `net`: the file is not stored, and no warning names it.
///
/// A file changed after the window ends is a context record: the window must not carry a
/// record after its end, and the file is still searchable and citable. A file dated later than
/// any clock has reached is stored at the window end, with a warning that names its date.
///
/// Each warning names the file by pointer and title ([`Warning::about`]), so a fetch that drops
/// the file by an exclusion pattern drops its warnings from the window too; what Drive answered
/// to a refused export or download goes to the job log alone.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_from_file<C: DriveApi + ?Sized>(
    file: &Value,
    stream: &str,
    scheme: &str,
    api: &C,
    limit: usize,
    net: &ContentNet,
    bounds: Bounds,
    warnings: &mut Vec<Warning>,
) -> Result<Read> {
    let modified = file_timestamp(file, "modifiedTime")?;
    let id = required_file_string(file, "id")?;
    let name = file.get("name").and_then(Value::as_str);
    let mime = mime_of(file);
    let named = name.unwrap_or("(unnamed)");
    let pointer = format!("{scheme}:{id}");
    let text = if let Some(export) = export_mime(mime) {
        let read = if net.has_text_net() {
            limit.max(DRIVE_EXPORT_CEILING)
        } else {
            limit
        };
        match api
            .export(id, export, read)
            .with_context(|| format!("exporting {pointer} {named}"))?
        {
            Text::Body {
                mut text,
                mut truncated,
            } => {
                if let Some(hit) = net.hit_in(&text) {
                    return Ok(Read::Withheld(hit));
                }
                // Read past the cap for the net alone: the record keeps what the cap allows.
                if read > limit && text.len() > limit {
                    let mut end = limit;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                    truncated = true;
                }
                if truncated {
                    warnings.push(Warning::about(
                        pointer.clone(),
                        format!("{pointer} {named} is longer than {limit} bytes; its export stops there"),
                    ));
                }
                text
            }
            // Drive will not export this file (download restricted, too large, of a kind Drive
            // does not export, not readable by the user) or no longer has it. Waiting for it would
            // stop the stream on every run, so its name is stored.
            Text::Refused { status, message } => {
                warnings.push(refused(&pointer, named, "exported", status, &message));
                metadata_text(named, mime)
            }
        }
    } else if is_text(mime, name) {
        match downloaded_text(file, &pointer, api, limit, warnings)? {
            Some(text) => {
                if let Some(hit) = net.hit_in(&text) {
                    return Ok(Read::Withheld(hit));
                }
                text
            }
            None => metadata_text(named, mime),
        }
    } else {
        warnings.push(Warning::about(
            pointer.clone(),
            format!(
                "{pointer} {named} is {mime}, neither a Google Docs, Sheets or Slides file nor text; stored as metadata only"
            ),
        ));
        metadata_text(named, mime)
    };
    let (ts, context) = match bounds.place(modified) {
        Place::Inside => (modified, false),
        Place::After => (modified, true),
        Place::Skewed => {
            warnings.push(Warning::about(format!("{scheme}:{id}"), format!(
                "{scheme}:{id} {named} is dated {}, more than {} minutes after both the window end and the time this fetch read it; the date is taken for a wrong clock, so this window stores the file at its end ({}) and its raw data keeps the date Drive gave",
                modified.to_rfc3339_opts(SecondsFormat::Secs, true),
                CLOCK_SKEW_MARGIN.num_minutes(),
                bounds.window_end.to_rfc3339_opts(SecondsFormat::Secs, true)
            )));
            (bounds.window_end, false)
        }
    };
    let strip_addresses = net.has_addresses();
    let author = record_author(file, strip_addresses);
    let raw = stored_raw(file, strip_addresses);
    Ok(Read::Kept(Box::new(Record {
        pointer: format!("{scheme}:{id}"),
        stream: stream.to_owned(),
        ts,
        label: Some("drive".to_owned()),
        author,
        author_id: None,
        thread: None,
        title: name.map(str::to_owned),
        url: file
            .get("webViewLink")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text,
        aliases: vec![id.to_owned()],
        context,
        raw,
    })))
}

/// The text export a Google document kind is stored as.
fn export_mime(mime: &str) -> Option<&'static str> {
    EXPORTS
        .iter()
        .find(|(kind, _)| *kind == mime)
        .map(|(_, export)| *export)
}

/// The kind Drive names `file`, or nothing.
fn mime_of(file: &Value) -> &str {
    file.get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Whether a file of `mime` named `name`, which is not a Google document, is stored as its
/// text: Drive names it one of [`TEXT_MIMES`], or names only [`GENERIC_MIME`] and the name ends
/// in `.txt` or `.md`, in any case.
fn is_text(mime: &str, name: Option<&str>) -> bool {
    TEXT_MIMES.contains(&mime)
        || (mime == GENERIC_MIME
            && name
                .and_then(|name| name.rsplit_once('.'))
                .is_some_and(|(_, extension)| {
                    TEXT_EXTENSIONS
                        .iter()
                        .any(|text| extension.eq_ignore_ascii_case(text))
                }))
}

/// The whole text of `file`, a text file, downloaded when both it and its decoded text are at
/// most `limit` bytes (`max_export_bytes`); `None`, with one warning, when the file is stored as
/// its metadata instead. A file longer than `limit` is told by the size Drive names, before any
/// of it is downloaded; by a download `limit` cut short, when Drive names no size or too small a
/// one; or by its decoded text, which can be longer than its bytes. It is not cut to `limit`,
/// since a part of a transcript reads as the whole of it. A file the listing says the caller may
/// not download (`capabilities.canDownload` false) is not asked for, a file Drive will not let
/// the caller download for a reason that is the file itself is stored the same way, so one such
/// file cannot stop the stream on every run, and so is a file whose content is not text
/// ([`is_binary`]).
///
/// # Errors
///
/// Returns an error when the download fails for any other reason, such as a spent limit, so the
/// stream ends before the file and its cursor stays.
fn downloaded_text<C: DriveApi + ?Sized>(
    file: &Value,
    pointer: &str,
    api: &C,
    limit: usize,
    warnings: &mut Vec<Warning>,
) -> Result<Option<String>> {
    let id = required_file_string(file, "id")?;
    let named = file
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("(unnamed)");
    let mime = mime_of(file);
    let metadata_only = |why: String| {
        Warning::about(
            pointer.to_owned(),
            format!("{pointer} {named} is {mime}{why}; stored as metadata only"),
        )
    };
    if file
        .pointer("/capabilities/canDownload")
        .and_then(Value::as_bool)
        == Some(false)
    {
        warnings.push(metadata_only(
            " that Drive does not let this account download (capabilities.canDownload is false)"
                .to_owned(),
        ));
        return Ok(None);
    }
    // Drive names the size of an uploaded file as a decimal string.
    let size = file
        .get("size")
        .and_then(Value::as_str)
        .and_then(|size| size.parse::<u64>().ok());
    // Names `size` only when it is the size Drive gave and that size passes the cap.
    let longer = |size: Option<u64>| {
        let of = size.map_or_else(String::new, |size| format!(" of {size} bytes"));
        metadata_only(format!(
            "{of}, longer than max_export_bytes ({limit} bytes)"
        ))
    };
    if size.is_some_and(|size| size > u64::try_from(limit).unwrap_or(u64::MAX)) {
        warnings.push(longer(size));
        return Ok(None);
    }
    match api
        .download(id, limit)
        .with_context(|| format!("downloading {pointer} {named}"))?
    {
        Text::Body {
            text,
            truncated: false,
        } => {
            if is_binary(&text) {
                warnings.push(metadata_only(
                    ", but its content is not text (more than 1% of it is NUL or not valid in its encoding)"
                        .to_owned(),
                ));
                Ok(None)
            } else if text.len() > limit {
                warnings.push(longer(None));
                Ok(None)
            } else {
                Ok(Some(text))
            }
        }
        Text::Body {
            truncated: true, ..
        } => {
            warnings.push(longer(None));
            Ok(None)
        }
        Text::Refused { status, message } => {
            warnings.push(refused(pointer, named, "downloaded", status, &message));
            Ok(None)
        }
    }
}

/// Whether `text`, a downloaded file's, is not text a reader can read: more than 1% of its
/// characters are NUL or U+FFFD, the mark of a byte that was not valid in its encoding, as in a
/// binary file named `.txt` or UTF-16 with no byte-order mark read as UTF-8.
fn is_binary(text: &str) -> bool {
    let (characters, unreadable) = text.chars().fold((0_usize, 0_usize), |(all, bad), c| {
        (
            all + 1,
            bad + usize::from(matches!(c, '\0' | char::REPLACEMENT_CHARACTER)),
        )
    });
    unreadable * 100 > characters
}

/// The warning that Drive refused to export or download (`verb`) the file `pointer` names, for a
/// reason that is the file itself. Drive's own words, which can name anything, go to the job log
/// alone.
fn refused(pointer: &str, named: &str, verb: &str, status: u16, message: &str) -> Warning {
    Warning::about(
        pointer.to_owned(),
        format!(
            "{pointer} {named} could not be {verb} (Drive answered {status}); stored as metadata only"
        ),
    )
    .with_detail(format!(
        "{pointer} {named} could not be {verb} (Drive answered {status}: {message}); stored as metadata only"
    ))
}

/// The text of a record that stores a file as its metadata alone: its name and kind.
fn metadata_text(named: &str, mime: &str) -> String {
    format!("{named} ({mime})")
}

pub(super) fn required_file_string<'a>(file: &'a Value, field: &str) -> Result<&'a str> {
    file.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("Drive file is missing {field}"))
}

pub(super) fn file_timestamp(file: &Value, field: &str) -> Result<DateTime<Utc>> {
    let value = required_file_string(file, field)?;
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .with_context(|| format!("parsing Drive file {field} {value:?}"))
}

/// The author of `file`'s record: whoever last modified it, by display name, else by address,
/// else its first owner the same way. While the net names an address (`strip_addresses`) the last
/// modifier is named by display name alone, since the record then keeps no address of that
/// person.
fn record_author(file: &Value, strip_addresses: bool) -> Option<String> {
    let last = file.get("lastModifyingUser");
    let by_last = if strip_addresses {
        last.and_then(|user| user.get("displayName"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    } else {
        display_name(last)
    };
    by_last.or_else(|| {
        file.get("owners")
            .and_then(Value::as_array)
            .and_then(|owners| owners.first())
            .and_then(|owner| display_name(Some(owner)))
    })
}

fn display_name(user: Option<&Value>) -> Option<String> {
    user.and_then(|user| {
        user.get("displayName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                user.get("emailAddress")
                    .and_then(Value::as_str)
                    .filter(|email| !email.is_empty())
            })
    })
    .map(str::to_owned)
}
