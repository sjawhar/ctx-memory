//! The Drive seam: the tools of Google's Drive MCP server a fetch calls, and the client that
//! answers them.

use anyhow::Result;
use serde_json::{json, Value};

use crate::api::google::{Mcp, Product, Refusal, ToolError, Usage};
use crate::source::FetchRequest;

/// The files one `search_files` page asks for.
const PAGE_SIZE: u32 = 100;

/// The reasons Drive gives for refusing a file for what the file itself is, as its REST API names
/// them: its owner turned off download (`cannotExportFile`, `cannotDownloadFile`), it is too large
/// to export (`exportSizeLimitExceeded`) or of a kind Drive does not export (`fileNotExportable`),
/// Drive flags it as malware or spam (`cannotDownloadAbusiveFile`), the user may not read it
/// (`insufficientFilePermissions`), or it is gone (`notFound`).
const FILE_REASONS: [&str; 7] = [
    "cannotExportFile",
    "exportSizeLimitExceeded",
    "fileNotExportable",
    "cannotDownloadFile",
    "cannotDownloadAbusiveFile",
    "insufficientFilePermissions",
    "notFound",
];

/// What a call about one file answered: its result, or Drive's refusal for a reason that is the
/// file itself ([`refused_for_the_file`]).
pub(super) type Answer = std::result::Result<Value, Refusal>;

pub(super) trait DriveApi {
    /// Every file `search_files` lists for `query`, page after page, as Google gave each: the
    /// least recently changed first, with no content snippet, and with the names of its owner
    /// and of whoever last modified it. Google may name a file on more than one page.
    fn search(&self, query: &str) -> Result<Vec<Value>>;
    /// What `read_file_content` answers for the file `id`: in `fileContent`, the text Drive
    /// makes of a Google document, sheet or presentation, or of a PDF.
    fn read(&self, id: &str) -> Result<Answer>;
    /// What `download_file_content` answers for the file `id`: in `content`, its bytes in
    /// base64.
    fn download(&self, id: &str) -> Result<Answer>;
    /// What `get_file_permissions` answers for the file or shared drive `id`: in `permissions`,
    /// who holds one, each with the `emailAddress` of a user or group.
    fn permissions(&self, id: &str) -> Result<Answer>;
}

/// The Drive MCP server, called with the `google` credential and counted in the data directory.
pub(super) struct McpDriveApi {
    mcp: Mcp,
}

impl McpDriveApi {
    /// A client of the Drive MCP server for the fetch `request`.
    ///
    /// # Errors
    ///
    /// Returns an error when no credential is configured or it cannot be exchanged for an access
    /// token.
    pub(super) fn load(request: &FetchRequest) -> Result<Self> {
        Mcp::load(Product::Drive, Usage::for_fetch(request)).map(Self::new)
    }

    pub(super) const fn new(mcp: Mcp) -> Self {
        Self { mcp }
    }

    /// Calls `tool` about the file or shared drive `id`, answering a refusal about it as a
    /// [`Refusal`].
    fn about(&self, tool: &str, id: &str) -> Result<Answer> {
        self.mcp
            .call_unless_refused(tool, json!({"fileId": id}), |error| {
                refused_for_the_file(error, id)
            })
    }
}

impl DriveApi for McpDriveApi {
    fn search(&self, query: &str) -> Result<Vec<Value>> {
        self.mcp.pages(
            "search_files",
            json!({
                "query": query,
                "pageSize": PAGE_SIZE,
                "orderBy": "modifiedTime asc",
                "excludeContentSnippets": true,
                "includeRichMetadata": true,
            }),
            "files",
        )
    }

    fn read(&self, id: &str) -> Result<Answer> {
        self.about("read_file_content", id)
    }

    fn download(&self, id: &str) -> Result<Answer> {
        self.about("download_file_content", id)
    }

    fn permissions(&self, id: &str) -> Result<Answer> {
        self.about("get_file_permissions", id)
    }
}

/// Whether Drive's error result `error`, of a call about the file or shared drive `id`, refuses
/// it for what it is, the MCP counterpart of the REST refusals about a file: it is gone (`404`,
/// `NOT_FOUND`), Drive names one of the [`FILE_REASONS`], or Drive refuses it as a client error
/// (`400`, `403`, or no code at all) in words that name `id` itself, as it answers for a file it
/// holds ineligible for AI tools ("Item metadata cannot be retrieved for item `<id>` because it
/// is ineligible to be used in generative AI contexts.").
///
/// A refusal of the credential (`401`, `UNAUTHENTICATED`), of its quota (`429`,
/// `RESOURCE_EXHAUSTED`), a server error, and a `403` that does not name the file, such as a
/// token without the Drive scope, are about the caller: the file's text is still there for a
/// later run. Google's daily limit never reaches here: the client fails it as its own error.
pub(super) fn refused_for_the_file(error: &ToolError, id: &str) -> bool {
    let code = error.code();
    let status = error.status();
    if matches!(code, Some(401 | 429))
        || code.is_some_and(|code| code >= 500)
        || matches!(status, Some("UNAUTHENTICATED" | "RESOURCE_EXHAUSTED"))
    {
        return false;
    }
    code == Some(404)
        || status == Some("NOT_FOUND")
        || error
            .reason()
            .is_some_and(|reason| FILE_REASONS.contains(&reason))
        || (matches!(code, None | Some(400 | 403))
            && !id.is_empty()
            && (error.text.contains(id) || error.message().contains(id)))
}

#[cfg(test)]
mod tests {
    use anyhow::{Context as _, Result};
    use chrono::{DateTime, Utc};
    use serde_json::{json, Value};

    use super::{refused_for_the_file, DriveApi, McpDriveApi};
    use crate::api::google::fake_google::{FakeGoogle, McpReply, McpRoute};
    use crate::api::google::{Mcp, Product, Refusal, ToolError, Usage};

    const FILE: &str = "1QuarterlyPlanExample0000000";

    /// The Drive seam over the fake Google `server`, counting in `dir`.
    fn drive(server: &FakeGoogle, dir: &std::path::Path) -> McpDriveApi {
        McpDriveApi::new(Mcp::for_test(
            Product::Drive,
            server.base(),
            "ya29.test",
            "0123456789ab",
            Usage::new(dir.to_path_buf(), "drive".to_owned()),
            || DateTime::<Utc>::UNIX_EPOCH,
        ))
    }

    /// An error result of `tool` with `text` and, when given, `google.com/error`.
    fn tool_error(text: &str, error: Option<Value>) -> ToolError {
        ToolError {
            tool: "read_file_content".to_owned(),
            text: text.to_owned(),
            error,
        }
    }

    /// A listing asks `search_files` for metadata alone, with the names of the owner and the last
    /// modifier, a hundred files a page, the least recently changed first, and follows every
    /// page.
    #[test]
    fn a_listing_asks_for_rich_metadata_oldest_first_and_reads_every_page() -> Result<()> {
        let server = FakeGoogle::start_mcp(vec![
            McpRoute::new(
                "drive",
                "search_files",
                McpReply::Structured(json!({"files": [{"id": "b"}]})),
            )
            .when(|arguments| arguments.get("pageToken") == Some(&json!("page-2"))),
            McpRoute::new(
                "drive",
                "search_files",
                McpReply::Structured(json!({"files": [{"id": "a"}], "nextPageToken": "page-2"})),
            ),
        ])?;
        let dir = tempfile::tempdir()?;
        let files = drive(&server, dir.path()).search("modifiedTime > '2026-10-25T17:00:00Z'")?;

        assert_eq!(files, [json!({"id": "a"}), json!({"id": "b"})]);
        let calls = server.mcp_calls()?;
        let first = calls.first().context("the listing called search_files")?;
        assert_eq!(
            first.arguments,
            json!({
                "query": "modifiedTime > '2026-10-25T17:00:00Z'",
                "pageSize": 100,
                "orderBy": "modifiedTime asc",
                "excludeContentSnippets": true,
                "includeRichMetadata": true,
            })
        );
        assert_eq!(calls.len(), 2);
        Ok(())
    }

    /// A call about a file names it by `fileId`, and Drive's refusal about the file comes back
    /// as a [`Refusal`] with its code and words; an error result about the caller fails the call.
    #[test]
    fn a_refusal_about_the_file_is_answered_and_any_other_error_fails() -> Result<()> {
        let gone = json!({"code": 404, "status": "NOT_FOUND", "message": format!("File not found: {FILE}.")});
        let scope = json!({
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": "Request had insufficient authentication scopes.",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "ACCESS_TOKEN_SCOPE_INSUFFICIENT"
            }]
        });
        let server = FakeGoogle::start_mcp(vec![
            McpRoute::new(
                "drive",
                "read_file_content",
                McpReply::ToolError {
                    text: format!("File not found: {FILE}."),
                    google_error: Some(gone),
                },
            ),
            McpRoute::new(
                "drive",
                "download_file_content",
                McpReply::ToolError {
                    text: "Request had insufficient authentication scopes.".to_owned(),
                    google_error: Some(scope),
                },
            ),
            McpRoute::new(
                "drive",
                "get_file_permissions",
                McpReply::Structured(json!({"permissions": [{"emailAddress": "ada@example.org"}]})),
            ),
        ])?;
        let dir = tempfile::tempdir()?;
        let api = drive(&server, dir.path());

        assert_eq!(
            api.read(FILE)?,
            Err(Refusal {
                status: 404,
                message: format!("File not found: {FILE}.")
            })
        );
        let error = api
            .download(FILE)
            .err()
            .context("a refusal of the credential is no refusal of the file")?;
        assert!(
            format!("{error:#}").contains("insufficient authentication scopes"),
            "{error:#}"
        );
        assert_eq!(
            api.permissions(FILE)?,
            Ok(json!({"permissions": [{"emailAddress": "ada@example.org"}]}))
        );
        for call in server.mcp_calls()? {
            assert_eq!(call.arguments, json!({"fileId": FILE}), "{}", call.tool);
        }
        Ok(())
    }

    /// A refusal is about the file when Drive says it is gone, names a reason that is the file,
    /// or refuses it in words that name the file, as it answers for a file it holds ineligible.
    /// Control: the credential, its quota, a server error and a `403` that does not name the file
    /// are about the caller.
    #[test]
    fn a_refusal_is_about_the_file_when_drive_says_so_or_names_it() {
        let reason = |code: i64, reason: &str, message: &str| {
            Some(json!({
                "code": code,
                "message": message,
                "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason}]
            }))
        };
        let ineligible = format!("Item metadata cannot be retrieved for item {FILE} because it is ineligible to be used in generative AI contexts.");
        for (label, error, about_the_file) in [
            (
                "gone",
                tool_error(
                    "Not found.",
                    Some(json!({"code": 404, "message": "Not found."})),
                ),
                true,
            ),
            (
                "NOT_FOUND",
                tool_error("Not found.", Some(json!({"status": "NOT_FOUND"}))),
                true,
            ),
            (
                "cannotExportFile",
                tool_error(
                    "This file cannot be exported by the user.",
                    reason(
                        403,
                        "cannotExportFile",
                        "This file cannot be exported by the user.",
                    ),
                ),
                true,
            ),
            ("ineligible, no code", tool_error(&ineligible, None), true),
            (
                "ineligible, 400",
                tool_error(
                    &ineligible,
                    Some(
                        json!({"code": 400, "status": "FAILED_PRECONDITION", "message": ineligible}),
                    ),
                ),
                true,
            ),
            (
                "the scope",
                tool_error(
                    "Request had insufficient authentication scopes.",
                    reason(
                        403,
                        "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
                        "Request had insufficient authentication scopes.",
                    ),
                ),
                false,
            ),
            (
                "the credential",
                tool_error(
                    &format!("Unauthenticated for {FILE}."),
                    Some(json!({"code": 401, "status": "UNAUTHENTICATED"})),
                ),
                false,
            ),
            (
                "a minute's quota",
                tool_error(
                    &format!("Rate limited reading {FILE}."),
                    Some(json!({"code": 429, "status": "RESOURCE_EXHAUSTED"})),
                ),
                false,
            ),
            (
                "a server error",
                tool_error(
                    &format!("Internal error reading {FILE}."),
                    Some(json!({"code": 500, "status": "INTERNAL"})),
                ),
                false,
            ),
            (
                "no words of the file",
                tool_error("Internal error encountered.", None),
                false,
            ),
        ] {
            assert_eq!(
                refused_for_the_file(&error, FILE),
                about_the_file,
                "{label}"
            );
        }
    }
}
