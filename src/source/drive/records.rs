//! Drive file records, and the text each file is stored as.

use anyhow::{anyhow, Context as _, Result};
use base64::engine::general_purpose::STANDARD_PAD_INDIFFERENT;
use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use crate::api::google::Refusal;
use crate::record::Record;
use crate::source::{latest_believable, Warning, CLOCK_SKEW_MARGIN};

use super::super::content_net::{ContentNet, Hit};
use super::api::DriveApi;

/// The kinds stored as the text `read_file_content` makes of them: Google Docs, Sheets and
/// Slides, and PDF.
const READ_MIMES: [&str; 4] = [
    "application/vnd.google-apps.document",
    "application/vnd.google-apps.spreadsheet",
    "application/vnd.google-apps.presentation",
    "application/pdf",
];

/// Uploaded file kinds stored as their own text, downloaded whole when they are at most
/// `max_export_bytes`. Drive names a Markdown file either Markdown type.
const TEXT_MIMES: [&str; 3] = ["text/plain", "text/markdown", "text/x-markdown"];
/// The kind Drive names a file whose kind it was not told. Such a file is text when its name ends
/// in one of [`TEXT_EXTENSIONS`].
const GENERIC_MIME: &str = "application/octet-stream";
const TEXT_EXTENSIONS: [&str; 2] = ["txt", "md"];

/// Where a file's modified time puts it against the window, as of the moment a run read the
/// listing that names it.
#[derive(Clone, Copy)]
pub(super) struct Bounds {
    window_end: DateTime<Utc>,
    /// [`latest_believable`], taken when the run read that listing.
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

/// What reading one file gave: its record, or why the content net withholds its text.
pub(super) enum Read {
    Kept(Box<Record>),
    Withheld(Hit),
}

/// `file` as its record stores it: the file as `search_files` gave it, but, while the net names
/// an address (`strip_addresses`), without the address of the person who last modified it
/// (`lastModifyingUserEmail`), which then only the net reads. With no address set the record
/// keeps it.
fn stored_raw(file: &Value, strip_addresses: bool) -> Value {
    let mut raw = file.clone();
    if strip_addresses {
        if let Some(fields) = raw.as_object_mut() {
            fields.remove("lastModifyingUserEmail");
        }
    }
    raw
}

/// Builds one record: the text Drive reads of a Google document or a PDF ([`read_text`]), cut at
/// `limit` (`max_export_bytes`) with a warning; a text file's downloaded text
/// ([`downloaded_text`]); or metadata with a warning when the file is neither, or Drive refuses
/// to give its text for a reason that is the file itself. The record stores what [`stored_raw`]
/// keeps of the file. [`Read::Withheld`] when the text, all of it Drive gives, names a key or
/// term of `net`: the file is not stored, and no warning names it.
///
/// A listing leaves a file changed after the window ends to the next window, so none reaches
/// here; were one to, it would be a context record, since the window must not carry a record
/// after its end. A file dated later than any clock has reached is stored at the window end,
/// with a warning that names its date.
///
/// Each warning names the file by pointer and title ([`Warning::about`]), so a fetch that drops
/// the file by an exclusion pattern drops its warnings from the window too; what Drive answered
/// to a refused read or download goes to the job log alone.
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
    let title = file.get("title").and_then(Value::as_str);
    let mime = mime_of(file);
    let named = title.unwrap_or("(unnamed)");
    let pointer = format!("{scheme}:{id}");
    let text = if READ_MIMES.contains(&mime) {
        match read_text(file, &pointer, api, warnings)? {
            Some(mut text) => {
                if let Some(hit) = net.hit_in(&text) {
                    return Ok(Read::Withheld(hit));
                }
                // The net reads all of it; the record keeps what the cap allows.
                if text.len() > limit {
                    let mut end = limit;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                    warnings.push(Warning::about(
                        pointer.clone(),
                        format!(
                            "{pointer} {named} is longer than {limit} bytes; its text stops there"
                        ),
                    ));
                }
                text
            }
            None => metadata_text(named, mime),
        }
    } else if is_text(mime, title) {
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
                "{pointer} {named} is {mime}, neither a Google Docs, Sheets, Slides or PDF file nor text; stored as metadata only"
            ),
        ));
        metadata_text(named, mime)
    };
    let (ts, context) = match bounds.place(modified) {
        Place::Inside => (modified, false),
        Place::After => (modified, true),
        Place::Skewed => {
            warnings.push(Warning::about(pointer.clone(), format!(
                "{pointer} {named} is dated {}, more than {} minutes after both the window end and the time this fetch read it; the date is taken for a wrong clock, so this window stores the file at its end ({}) and its raw data keeps the date Drive gave",
                modified.to_rfc3339_opts(SecondsFormat::Secs, true),
                CLOCK_SKEW_MARGIN.num_minutes(),
                bounds.window_end.to_rfc3339_opts(SecondsFormat::Secs, true)
            )));
            (bounds.window_end, false)
        }
    };
    let strip_addresses = net.has_addresses();
    Ok(Read::Kept(Box::new(Record {
        pointer,
        stream: stream.to_owned(),
        ts,
        label: Some("drive".to_owned()),
        author: record_author(file, strip_addresses),
        author_id: None,
        thread: None,
        title: title.map(str::to_owned),
        url: file
            .get("viewUrl")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text,
        aliases: vec![id.to_owned()],
        context,
        raw: stored_raw(file, strip_addresses),
    })))
}

/// The kind Drive names `file`, or nothing.
fn mime_of(file: &Value) -> &str {
    file.get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Whether a file of `mime` titled `title`, which is not of the [`READ_MIMES`], is stored as its
/// text: Drive names it one of [`TEXT_MIMES`], or names only [`GENERIC_MIME`] and the title ends
/// in `.txt` or `.md`, in any case.
fn is_text(mime: &str, title: Option<&str>) -> bool {
    TEXT_MIMES.contains(&mime)
        || (mime == GENERIC_MIME
            && title
                .and_then(|title| title.rsplit_once('.'))
                .is_some_and(|(_, extension)| {
                    TEXT_EXTENSIONS
                        .iter()
                        .any(|text| extension.eq_ignore_ascii_case(text))
                }))
}

/// The whole text `read_file_content` makes of `file`, a Google document, sheet or presentation
/// or a PDF; `None`, with one warning, when the file is stored as its metadata instead: Drive
/// makes no text of it (`textFormattingNotSupported`), or refuses to read it for a reason that is
/// the file itself, so one such file cannot stop the stream on every run.
///
/// # Errors
///
/// Returns an error when the read fails for any other reason, so the stream ends before the
/// file and its cursor stays.
fn read_text<C: DriveApi + ?Sized>(
    file: &Value,
    pointer: &str,
    api: &C,
    warnings: &mut Vec<Warning>,
) -> Result<Option<String>> {
    let id = required_file_string(file, "id")?;
    let named = file
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("(unnamed)");
    let mut answer = match api
        .read(id)
        .with_context(|| format!("reading {pointer} {named}"))?
    {
        Ok(answer) => answer,
        Err(refusal) => {
            warnings.push(refused(pointer, named, "read", &refusal));
            return Ok(None);
        }
    };
    if answer
        .get("textFormattingNotSupported")
        .and_then(Value::as_bool)
        == Some(true)
    {
        warnings.push(Warning::about(
            pointer.to_owned(),
            format!(
                "{pointer} {named} is {}, of which Drive makes no text (textFormattingNotSupported); stored as metadata only",
                mime_of(file)
            ),
        ));
        return Ok(None);
    }
    Ok(Some(match answer.get_mut("fileContent").map(Value::take) {
        Some(Value::String(text)) => text,
        _ => String::new(),
    }))
}

/// The whole text of `file`, a text file, downloaded with `download_file_content`, which gives
/// the file's own bytes, when both they and their decoded text are at most `limit` bytes
/// (`max_export_bytes`); `None`, with one warning, when the file is stored as its metadata
/// instead. A file longer than `limit` is told by the size Drive names (`fileSize`), before any
/// of it is downloaded; by its bytes, when Drive names no size or too small a one; or by its
/// decoded text, which can be longer than its bytes. It is not cut to `limit`, since a part of a
/// transcript reads as the whole of it. A file Drive will not let the caller download for a
/// reason that is the file itself is stored the same way, so one such file cannot stop the
/// stream on every run, and so is a file whose content is not text ([`is_binary`]).
///
/// # Errors
///
/// Returns an error when the download fails for any other reason, such as a spent limit, or
/// answers content that is not base64, so the stream ends before the file and its cursor stays.
fn downloaded_text<C: DriveApi + ?Sized>(
    file: &Value,
    pointer: &str,
    api: &C,
    limit: usize,
    warnings: &mut Vec<Warning>,
) -> Result<Option<String>> {
    let id = required_file_string(file, "id")?;
    let named = file
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("(unnamed)");
    let mime = mime_of(file);
    let metadata_only = |why: String| {
        Warning::about(
            pointer.to_owned(),
            format!("{pointer} {named} is {mime}{why}; stored as metadata only"),
        )
    };
    // Drive names the size of an uploaded file as a decimal string.
    let size = file
        .get("fileSize")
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
    let answer = match api
        .download(id)
        .with_context(|| format!("downloading {pointer} {named}"))?
    {
        Ok(answer) => answer,
        Err(refusal) => {
            warnings.push(refused(pointer, named, "downloaded", &refusal));
            return Ok(None);
        }
    };
    let content = answer
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let bytes = STANDARD_PAD_INDIFFERENT.decode(content).with_context(|| {
        format!(
            "Google's download_file_content gave {pointer} {named} as content that is not base64"
        )
    })?;
    if bytes.len() > limit {
        warnings.push(longer(None));
        return Ok(None);
    }
    let text = decoded(&bytes);
    if is_binary(&text) {
        warnings.push(metadata_only(
            ", but its content is not text (more than 1% of it is NUL or not valid in its encoding)"
                .to_owned(),
        ));
        return Ok(None);
    }
    if text.len() > limit {
        warnings.push(longer(None));
        return Ok(None);
    }
    Ok(Some(text))
}

/// The text of a downloaded file's bytes: UTF-16 when they begin with a UTF-16 byte-order mark,
/// as a text file a recorder or a Windows program saves can, and UTF-8 otherwise; the text keeps
/// no byte-order mark, and each unit that is not valid in its encoding, as a trailing odd byte of
/// UTF-16 is not, reads as U+FFFD.
fn decoded(bytes: &[u8]) -> String {
    encoding_rs::UTF_8.decode(bytes).0.into_owned()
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

/// The warning that Drive refused to give the text of (`verb`) the file `pointer` names, for a
/// reason that is the file itself. Drive's own words, which can name anything, go to the job log
/// alone.
fn refused(pointer: &str, named: &str, verb: &str, refusal: &Refusal) -> Warning {
    let answered = match refusal.status {
        0 => "Drive refused it".to_owned(),
        status => format!("Drive answered {status}"),
    };
    Warning::about(
        pointer.to_owned(),
        format!("{pointer} {named} could not be {verb} ({answered}); stored as metadata only"),
    )
    .with_detail(format!(
        "{pointer} {named} could not be {verb} ({answered}: {}); stored as metadata only",
        refusal.message
    ))
}

/// The text of a record that stores a file as its metadata alone: its title and kind.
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

/// The author of `file`'s record: whoever last modified it, by name (`lastModifyingUserName`),
/// else by address (`lastModifyingUserEmail`), else its owner the same way (`ownerName`, then
/// `owner`). While the net names an address (`strip_addresses`) the last modifier is named by
/// name alone, since the record then keeps no address of that person.
fn record_author(file: &Value, strip_addresses: bool) -> Option<String> {
    let field = |name: &str| {
        file.get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    field("lastModifyingUserName")
        .or_else(|| {
            if strip_addresses {
                None
            } else {
                field("lastModifyingUserEmail")
            }
        })
        .or_else(|| field("ownerName"))
        .or_else(|| field("owner"))
        .map(str::to_owned)
}
