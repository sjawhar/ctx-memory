//! The Drive API seam: the calls a fetch makes, and the Google client that answers them.

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::api::client;
use crate::api::google::{self, Google, Text};

/// The file fields every listing asks for. `size` tells a text file longer than
/// `max_export_bytes` before any of it is downloaded, and `capabilities(canDownload)` a text file
/// Drive would not let the caller download. `description`, `permissions(emailAddress)`,
/// `sharingUser` and `driveId` are asked for the content net alone, and the record stores none
/// of them, nor `lastModifyingUser`'s address.
const FILE_FIELDS: &str = "files(id,name,mimeType,size,capabilities(canDownload),modifiedTime,webViewLink,owners(displayName,emailAddress),lastModifyingUser(displayName,emailAddress),sharingUser(displayName,emailAddress),parents,driveId,description,permissions(emailAddress)),nextPageToken";
/// The change fields the changes feed asks for.
const CHANGE_FIELDS: &str = "changes(removed,fileId,file(id,name,mimeType,size,capabilities(canDownload),modifiedTime,trashed,webViewLink,owners(displayName,emailAddress),lastModifyingUser(displayName,emailAddress),sharingUser(displayName,emailAddress),parents,driveId,description,permissions(emailAddress))),nextPageToken,newStartPageToken";

/// One page of the changes feed: the files it carries and the token that follows it.
#[derive(Clone, Debug, Default)]
pub(super) struct Changes {
    pub(super) files: Vec<Value>,
    /// The next page when `more`, else the start of the changes after this page.
    pub(super) next_page_token: String,
    /// Drive named a page after this one.
    pub(super) more: bool,
}

/// Who holds a permission on a file or shared drive, as Drive answered.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Permissions {
    /// The permissions, each with its `emailAddress`.
    Listed(Vec<Value>),
    /// Drive refused to list them for a reason that is the file or drive itself
    /// ([`google::PERMISSION_REFUSALS`]).
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Corpus<'a> {
    User,
    Drive(&'a str),
}

impl Corpus<'_> {
    fn drive_id(self) -> Option<(&'static str, String)> {
        match self {
            Corpus::User => None,
            Corpus::Drive(drive) => Some(("driveId", drive.to_owned())),
        }
    }

    const fn corpora(self) -> &'static str {
        match self {
            Corpus::User => "user",
            Corpus::Drive(_) => "drive",
        }
    }
}

pub(super) trait DriveApi {
    fn start_page_token(&self, corpus: Corpus<'_>) -> Result<String>;
    fn changes(&self, corpus: Corpus<'_>, page_token: &str) -> Result<Option<Changes>>;
    fn files(&self, corpus: Corpus<'_>, query: &str) -> Result<Vec<Value>>;
    /// The text export of one Google document, or Drive's refusal to make it.
    fn export(&self, id: &str, mime: &str, limit: usize) -> Result<Text>;
    /// The content of one uploaded file, read up to `limit` bytes, or Drive's refusal to give it.
    fn download(&self, id: &str, limit: usize) -> Result<Text>;
    /// The permissions on the file, or the shared drive, `id` names: what a listing leaves out
    /// for a shared-drive file or one the caller may only view, or Drive's refusal to list them.
    fn permissions(&self, id: &str) -> Result<Permissions>;
}

pub(super) struct GoogleDriveApi {
    google: Google,
}

impl GoogleDriveApi {
    pub(super) fn load() -> Result<Self> {
        Ok(Self {
            google: Google::load()?,
        })
    }
}

impl DriveApi for GoogleDriveApi {
    fn start_page_token(&self, corpus: Corpus<'_>) -> Result<String> {
        let mut parameters = vec![
            ("supportsAllDrives", "true".to_owned()),
            ("includeItemsFromAllDrives", "true".to_owned()),
        ];
        parameters.extend(corpus.drive_id());
        let response = self
            .google
            .get("drive/v3/changes/startPageToken", &parameters)?;
        response
            .get("startPageToken")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("the Drive changes start has no startPageToken"))
    }

    fn changes(&self, corpus: Corpus<'_>, page_token: &str) -> Result<Option<Changes>> {
        let mut parameters = vec![
            ("pageToken", page_token.to_owned()),
            ("pageSize", google::page_size().to_string()),
            ("fields", CHANGE_FIELDS.to_owned()),
            ("includeRemoved", "false".to_owned()),
            ("supportsAllDrives", "true".to_owned()),
            ("includeItemsFromAllDrives", "true".to_owned()),
        ];
        parameters.extend(corpus.drive_id());
        let (status, page) = self.google.reply("drive/v3/changes", &parameters)?;
        // Drive answers a token it does not accept with 400 `invalid` at `pageToken`.
        if google::invalid_parameter(status, &page, "pageToken") {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            bail!("Google drive/v3/changes returned {status}: {page}");
        }
        let files = page
            .get("changes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|change| change.get("removed").and_then(Value::as_bool) != Some(true))
            .filter_map(|change| change.get("file"))
            .filter(|file| file.get("trashed").and_then(Value::as_bool) != Some(true))
            .cloned()
            .collect();
        let token = |field: &str| {
            page.get(field)
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
        };
        Ok(Some(match token("nextPageToken") {
            Some(next_page_token) => Changes {
                files,
                next_page_token,
                more: true,
            },
            None => Changes {
                files,
                next_page_token: token("newStartPageToken")
                    .unwrap_or_else(|| page_token.to_owned()),
                more: false,
            },
        }))
    }

    fn files(&self, corpus: Corpus<'_>, query: &str) -> Result<Vec<Value>> {
        let mut parameters = vec![
            ("q", query.to_owned()),
            ("pageSize", google::page_size().to_string()),
            ("fields", FILE_FIELDS.to_owned()),
            ("supportsAllDrives", "true".to_owned()),
            ("includeItemsFromAllDrives", "true".to_owned()),
            ("corpora", corpus.corpora().to_owned()),
        ];
        parameters.extend(corpus.drive_id());
        let pages = self
            .google
            .paginate("drive/v3/files", &parameters, "files")?;
        Ok(pages.items)
    }

    fn export(&self, id: &str, mime: &str, limit: usize) -> Result<Text> {
        self.google.get_text(
            &format!("drive/v3/files/{}/export", client::percent_encode(id)),
            &[("mimeType", mime.to_owned())],
            limit,
        )
    }

    fn download(&self, id: &str, limit: usize) -> Result<Text> {
        self.google.get_text(
            &format!("drive/v3/files/{}", client::percent_encode(id)),
            &[
                ("alt", "media".to_owned()),
                ("supportsAllDrives", "true".to_owned()),
            ],
            limit,
        )
    }

    fn permissions(&self, id: &str) -> Result<Permissions> {
        let listed = self.google.paginate_unless_refused(
            &format!("drive/v3/files/{}/permissions", client::percent_encode(id)),
            &[
                ("supportsAllDrives", "true".to_owned()),
                ("pageSize", "100".to_owned()),
                (
                    "fields",
                    "permissions(emailAddress),nextPageToken".to_owned(),
                ),
            ],
            "permissions",
            &google::PERMISSION_REFUSALS,
        )?;
        Ok(match listed {
            Ok(pages) => Permissions::Listed(pages.items),
            Err(_) => Permissions::Refused,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{CHANGE_FIELDS, FILE_FIELDS};

    /// Both listings ask Drive for the fields the content net reads, on the changes feed and on
    /// a listing alike: Drive answers only the fields a request names.
    #[test]
    fn both_listings_ask_for_the_fields_the_net_reads() {
        for fields in [FILE_FIELDS, CHANGE_FIELDS] {
            for wanted in [
                "lastModifyingUser(displayName,emailAddress)",
                "sharingUser(displayName,emailAddress)",
                ",driveId,",
                ",description,permissions(emailAddress))",
            ] {
                assert!(fields.contains(wanted), "{wanted}: {fields}");
            }
        }
    }

    /// Both listings ask Drive for each file's size, which tells a text file longer than
    /// `max_export_bytes` before any of it is downloaded, and whether the caller may download
    /// it, which tells a download Drive would refuse before it is asked for.
    #[test]
    fn both_listings_ask_for_each_files_size_and_whether_it_may_be_downloaded() {
        for fields in [FILE_FIELDS, CHANGE_FIELDS] {
            for wanted in [",size,", ",capabilities(canDownload),"] {
                assert!(fields.contains(wanted), "{wanted}: {fields}");
            }
        }
    }
}
