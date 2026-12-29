//! `fs_read_text`, `fs_read_bytes`, `fs_hash` (plan §7.2).

use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};

use super::{hex_lower, map_io_error, resolve_path, sha256_hex, sha256_open_file};
use crate::PathAccess;
use crate::error::{ToolError, ToolErrorCode};
use crate::invocation::InvocationContext;

// ---------------------------------------------------------------------------
// fs_read_text
// ---------------------------------------------------------------------------

/// Typed resume token for `fs_read_text` byte-window reads (ADR 0027 §5.2). It
/// is bound to `fs_read_text` only; a cursor/resume from another tool is
/// rejected at the MCP layer. On resume the toolkit re-hashes the file and
/// compares to `preimage_sha256`; a mismatch (concurrent modification) returns
/// `conflict` instead of splicing inconsistent fragments (ADR 0027 §6.1).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TextResume {
    /// Byte offset where the next window starts.
    pub offset_bytes: u64,
    /// Whole-file SHA-256 (lowercased hex) captured when the resume was issued.
    pub preimage_sha256: String,
    /// The logical line range that produced this window, if any. Its presence
    /// prevents a resume token from silently changing domains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_range: Option<TextLineRange>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TextLineRange {
    pub start_line: u32,
    pub end_line: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", schemars(rename_all = "snake_case"))]
pub enum TextReadFormat {
    #[default]
    Raw,
    Numbered,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FsReadTextRequest {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default)]
    pub include_sha256: bool,
    /// Conditional read validator. A matching whole-file SHA returns metadata
    /// with `not_modified=true` and no content body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_sha256: Option<String>,
    /// Model-visible text projection. Numbered mode uses absolute line numbers
    /// but resume offsets remain in the raw source-byte space.
    #[serde(default)]
    pub format: TextReadFormat,
    /// Byte budget for the returned content window (ADR 0027 §6.1). When set,
    /// the file is read as a byte window cut at a UTF-8 code-point boundary and
    /// the result reports `truncated`/`total_bytes`/`returned_bytes`/
    /// `returned_chars`/`sha256`/`next_resume`. When `None`, the whole file is
    /// returned (current behavior; zero regression). `0` is a legal
    /// metadata-only window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Resume a previous bounded read (ADR 0027 §6.1). The toolkit re-hashes the
    /// file and rejects a stale preimage with `conflict`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<TextResume>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FsReadTextResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default)]
    pub not_modified: bool,
    pub total_lines: u64,
    pub start_line: Option<u32>,
    pub end_line: Option<u32>,
    pub newline_style: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Bytes returned in `content` (bounded window only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_bytes: Option<u64>,
    /// Raw source bytes represented by this window. In raw mode this equals
    /// `returned_bytes`; numbered display prefixes never count toward it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_source_bytes: Option<u64>,
    /// Chars in `content` (bounded window only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_chars: Option<u64>,
    /// Total file size in bytes (bounded window only; from metadata).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// True when `content` is smaller than the remaining file content.
    #[serde(default)]
    pub truncated: bool,
    /// Resume token for the next window (present iff `truncated`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_resume: Option<TextResume>,
    /// Absolute byte bounds of the requested line range in the original file.
    /// These are present only when `start_line` or `end_line` was supplied and
    /// make the range/byte-window composition auditable without rewriting the
    /// selected bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_start_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_end_bytes: Option<u64>,
}

pub fn read_text(
    ctx: &InvocationContext,
    req: &FsReadTextRequest,
) -> Result<FsReadTextResult, ToolError> {
    let path = resolve_path(
        ctx,
        &req.path,
        req.base_dir.as_deref(),
        PathAccess::Read,
        "fs.read_text",
    )?;
    super::require_regular_file(&path, "fs.read_text")?;
    let mut file =
        std::fs::File::open(&path).map_err(|e| map_io_error(&e, "fs.read_text", &path))?;
    let meta = file
        .metadata()
        .map_err(|e| map_io_error(&e, "fs.read_text", &path))?;
    // Reject reading a directory as text.
    if meta.is_dir() {
        return Err(ToolError::new(
            ToolErrorCode::IsDirectory,
            "fs.read_text",
            "fs_read_text target is a directory",
        )
        .with_path(path.to_string_lossy()));
    }
    let total_bytes = meta.len();

    if let Some(known) = &req.known_sha256 {
        validate_known_sha256(known, &path, "fs.read_text")?;
        let facts = scan_text_facts(&mut file, &path)?;
        if known.eq_ignore_ascii_case(&facts.sha256) {
            return Ok(FsReadTextResult {
                content: None,
                not_modified: true,
                total_lines: facts.total_lines,
                start_line: req.start_line,
                end_line: req.end_line,
                newline_style: facts.newline_style,
                sha256: Some(facts.sha256),
                returned_bytes: None,
                returned_source_bytes: None,
                returned_chars: None,
                total_bytes: Some(total_bytes),
                truncated: false,
                next_resume: None,
                range_start_bytes: None,
                range_end_bytes: None,
            });
        }
    }

    // A line range denotes a logical text slice. Resolve it before bounded
    // windowing so `start_line`/`end_line` never disappear just because the
    // public MCP layer selected an output budget.
    if req.start_line.is_some() || req.end_line.is_some() {
        return read_text_line_range(path, &mut file, req, total_bytes);
    }

    // Bounded byte-window path (ADR 0027 §6.1).
    if let Some(max_bytes) = req.max_bytes {
        return read_text_bounded(&path, &mut file, req, max_bytes, total_bytes);
    }

    // Full-read path (current behavior; zero regression).
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| map_io_error(&e, "fs.read_text", &path))?;
    let content = String::from_utf8(bytes).map_err(|_| {
        ToolError::new(
            ToolErrorCode::InvalidUtf8,
            "fs.read_text",
            "file content is not valid UTF-8",
        )
        .with_path(path.to_string_lossy())
    })?;

    let newline_style = detect_newline_style(&content);
    let total_lines = content.lines().count() as u64;

    let sha256 = if req.include_sha256 || req.known_sha256.is_some() {
        Some(sha256_hex(content.as_bytes()))
    } else {
        None
    };

    Ok(FsReadTextResult {
        content: Some(project_complete_text(content, &req.format, 1)),
        not_modified: false,
        total_lines,
        start_line: None,
        end_line: None,
        newline_style,
        sha256,
        returned_bytes: None,
        returned_source_bytes: None,
        returned_chars: None,
        total_bytes: None,
        truncated: false,
        next_resume: None,
        range_start_bytes: None,
        range_end_bytes: None,
    })
}

fn read_text_line_range(
    path: std::path::PathBuf,
    file: &mut std::fs::File,
    req: &FsReadTextRequest,
    whole_file_bytes: u64,
) -> Result<FsReadTextResult, ToolError> {
    let first = req.start_line.unwrap_or(1).max(1);
    let last = req.end_line.unwrap_or(u32::MAX);
    let resume_offset = req.resume.as_ref().map_or(0, |token| token.offset_bytes);
    // As in the whole-file bounded path, retain at most three extra bytes so
    // a budget cutting a UTF-8 scalar can report the minimum required size.
    let capacity = req.max_bytes.unwrap_or(u64::MAX).saturating_add(3);
    let mut window = Vec::new();
    let mut source = Newlines::default();
    let mut selected = Newlines::default();
    let mut range_start = 0_u64;
    let mut range_end = 0_u64;
    let mut absolute_line = 1_u64;
    let mut position = 0_u64;
    let hash = req.include_sha256
        || req.known_sha256.is_some()
        || req.max_bytes.is_some()
        || req.resume.is_some();
    // The body, range offsets and digest all describe the same bytes. Never
    // seek back to materialize a range after computing its preimage.
    let scan = scan_text_stream(file, &path, hash, |chunk| {
        for &byte in chunk {
            let line = source.push(byte);
            if line < u64::from(first) {
                range_start = position + 1;
            } else if line <= u64::from(last) {
                range_end = position + 1;
                selected.push(byte);
                if position >= resume_offset && (window.len() as u64) < capacity {
                    window.push(byte);
                }
            }
            // Numbered display is LF-based, including when a CR-only source
            // terminator is treated as a separate logical range boundary.
            if byte == b'\n' && position < resume_offset.max(range_start) {
                absolute_line += 1;
            }
            position += 1;
        }
    })?;
    let sha256 = scan.sha256;
    if let (Some(resume), Some(actual)) = (&req.resume, &sha256)
        && resume.preimage_sha256 != *actual
    {
        return Err(ToolError::new(
            ToolErrorCode::Conflict,
            "fs.read_text",
            "resume rejected: file changed since the previous window",
        )
        .with_path(path.to_string_lossy())
        .with_details(serde_json::json!({
            "reason": "resume_preimage_mismatch",
            "expected_sha256": resume.preimage_sha256,
            "actual_sha256": actual,
        })));
    }
    if scan.utf8_error.is_some() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidUtf8,
            "fs.read_text",
            "file content is not valid UTF-8",
        )
        .with_path(path.to_string_lossy()));
    }
    if last > 0 && last < first {
        return Err(ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_text",
            "end_line must be greater than or equal to start_line",
        )
        .with_path(path.to_string_lossy())
        .with_details(serde_json::json!({"reason": "line_range_invalid"})));
    }
    let total_lines = source.logical_lines();
    let available = u32::try_from(total_lines).unwrap_or(u32::MAX);
    let line_range = TextLineRange {
        start_line: first,
        end_line: if first > available {
            available
        } else {
            last.min(available)
        },
    };
    let range_end = range_end.max(range_start);
    let start_line = Some(line_range.start_line);
    let end_line = Some(line_range.end_line);
    if let Some(resume) = &req.resume
        && resume.line_range.as_ref() != Some(&line_range)
    {
        return Err(ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_text",
            "resume token belongs to a different line range",
        )
        .with_path(path.to_string_lossy())
        .with_details(serde_json::json!({"reason": "resume_range_mismatch"})));
    }
    // TextResume offsets are absolute file offsets for both full-file and
    // line-range reads. This avoids a second, ambiguous offset domain.
    let offset = req
        .resume
        .as_ref()
        .map_or(range_start, |resume| resume.offset_bytes);
    if offset < range_start || offset > range_end {
        return Err(ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_text",
            "resume offset is outside the selected line range",
        )
        .with_path(path.to_string_lossy()));
    }
    // Invalid continuation positions are caller errors; malformed source
    // bytes were checked above, including bytes outside the selected window.
    if window.first().is_some_and(|byte| byte & 0xc0 == 0x80) {
        return Err(ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_text",
            "resume offset is not a UTF-8 boundary",
        )
        .with_path(path.to_string_lossy()));
    }
    let valid_len = valid_utf8_prefix_len(&window, &path)?;
    window.truncate(valid_len);
    let mut remaining = String::from_utf8(window).expect("validated UTF-8 window");
    let (preview, returned_source_bytes) = match req.max_bytes {
        Some(budget) if req.format == TextReadFormat::Raw => {
            let count = utf8_prefix_within_budget(&remaining, budget, &path)?;
            remaining.truncate(count);
            (remaining, count as u64)
        }
        Some(budget) => {
            let (rendered, consumed) =
                project_bounded_text(&remaining, &req.format, absolute_line, budget, &path)?;
            (rendered, consumed as u64)
        }
        None => {
            let consumed = remaining.len() as u64;
            (
                project_complete_text(remaining, &req.format, absolute_line),
                consumed,
            )
        }
    };
    let truncated = req.max_bytes.is_some_and(|budget| budget > 0)
        && offset + returned_source_bytes < range_end;
    let next_resume = truncated.then(|| TextResume {
        offset_bytes: offset + returned_source_bytes,
        preimage_sha256: sha256.clone().expect("bounded range reads have a hash"),
        line_range: Some(line_range),
    });
    Ok(FsReadTextResult {
        newline_style: selected.style(),
        not_modified: false,
        total_lines,
        start_line,
        end_line,
        returned_chars: req.max_bytes.map(|_| preview.chars().count() as u64),
        total_bytes: req.max_bytes.map(|_| whole_file_bytes),
        returned_bytes: req.max_bytes.map(|_| preview.len() as u64),
        returned_source_bytes: req.max_bytes.map(|_| returned_source_bytes),
        content: Some(preview),
        sha256,
        truncated,
        next_resume,
        range_start_bytes: Some(range_start),
        range_end_bytes: Some(range_end),
    })
}

/// Bounded byte-window read for `fs_read_text` (ADR 0027 §6.1).
///
/// - Hashes the whole file as a streaming pass (never cached) to produce/validate
///   the preimage hash.
/// - On resume, a stale preimage hash (concurrent modification) is `conflict`.
/// - Reads `[offset, offset+max_bytes)` and truncates the buffer at the last
///   valid UTF-8 boundary so `content` is always valid UTF-8 and reassembles to
///   the original bytes.
/// - `max_bytes=0` is a metadata-only window (empty content, full metadata).
fn read_text_bounded(
    path: &std::path::Path,
    file: &mut std::fs::File,
    req: &FsReadTextRequest,
    max_bytes: u64,
    total_bytes: u64,
) -> Result<FsReadTextResult, ToolError> {
    // Determine the read offset.
    let offset = req.resume.as_ref().map(|r| r.offset_bytes).unwrap_or(0);
    if req
        .resume
        .as_ref()
        .is_some_and(|resume| resume.line_range.is_some())
    {
        return Err(ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_text",
            "resume token belongs to a line-range read",
        )
        .with_path(path.to_string_lossy())
        .with_details(serde_json::json!({"reason": "resume_range_mismatch"})));
    }
    if offset > total_bytes {
        return Err(ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_text",
            format!("resume offset_bytes={offset} is past end of file (total_bytes={total_bytes})"),
        )
        .with_path(path.to_string_lossy()));
    }
    let numbered_facts = matches!(req.format, TextReadFormat::Numbered)
        .then(|| scan_text_facts(file, path))
        .transpose()?;
    let resume_preimage = if let Some(resume) = &req.resume {
        let actual = match &numbered_facts {
            Some(facts) => facts.sha256.clone(),
            None => sha256_open_file(file).map_err(|e| map_io_error(&e, "fs.read_text", path))?,
        };
        if resume.preimage_sha256 != actual {
            return Err(ToolError::new(
                ToolErrorCode::Conflict,
                "fs.read_text",
                "resume rejected: file changed since the previous window \
                 (preimage hash mismatch); re-read from the start",
            )
            .with_path(path.to_string_lossy())
            .with_details(serde_json::json!({
                "reason": "resume_preimage_mismatch",
                "expected_sha256": resume.preimage_sha256,
                "actual_sha256": actual,
            })));
        }
        Some(actual)
    } else {
        None
    };
    if req.resume.is_some() && offset < total_bytes {
        let mut probe = [0_u8; 1];
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| map_io_error(&e, "fs.read_text", path))?;
        file.read_exact(&mut probe)
            .map_err(|e| map_io_error(&e, "fs.read_text", path))?;
        if probe[0] & 0b1100_0000 == 0b1000_0000 {
            return Err(ToolError::new(
                ToolErrorCode::InvalidInput,
                "fs.read_text",
                "resume offset is not a UTF-8 boundary",
            )
            .with_path(path.to_string_lossy())
            .with_details(serde_json::json!({"reason": "resume_offset_invalid"})));
        }
    }

    // Read the requested window plus up to three look-ahead bytes. The preview
    // itself never exceeds `max_bytes`, but look-ahead lets a nonzero budget
    // advance over a multi-byte scalar instead of repeatedly returning the
    // same offset (e.g. `€` with a one-byte budget).
    let requested = max_bytes.min(total_bytes - offset);
    let want_u64 = requested.saturating_add(3).min(total_bytes - offset);
    let want = usize::try_from(want_u64).map_err(|_| {
        ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_text",
            "requested output window is too large for this platform",
        )
        .with_path(path.to_string_lossy())
    })?;
    let mut buf = vec![0u8; want];
    if want > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| map_io_error(&e, "fs.read_text", path))?;
        let mut filled = 0usize;
        while filled < want {
            let n = file
                .read(&mut buf[filled..])
                .map_err(|e| map_io_error(&e, "fs.read_text", path))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
    }

    // The window may be cut in a scalar. A malformed sequence is a file-level
    // invalid_utf8 error; an unfinished final scalar is simply outside this
    // window and is excluded until a larger window is requested.
    let valid_len = valid_utf8_prefix_len(&buf, path)?;
    buf.truncate(valid_len);
    let valid = std::str::from_utf8(&buf).expect("valid_utf8_prefix_len validated prefix");
    let absolute_line = if matches!(req.format, TextReadFormat::Numbered) {
        line_number_at_file_offset(file, offset, path)?
    } else {
        1
    };
    let (content, returned_source_bytes) =
        project_bounded_text(valid, &req.format, absolute_line, max_bytes, path)?;

    let returned_bytes = content.len() as u64;
    let returned_chars = content.chars().count() as u64;
    let end_offset = offset + returned_source_bytes as u64;
    // max_bytes=0 is a metadata-only probe, not a resumable truncation. It
    // deliberately returns no same-offset token; callers can request a
    // positive budget from offset zero on the next call.
    let truncated = max_bytes > 0 && end_offset < total_bytes;

    // Determine sha256 + resume token.
    // PERF: only call sha256_file (streaming whole-file I/O pass) when actually
    // needed — for resume validation or for a truncated read's resume token.
    // For the common case (first read, not truncated, small file), hash the
    // content bytes already in memory (O(content), no extra I/O).  This was the
    // #1 dogfood performance blocker: every fs_read_text was doing a full-file
    // hash pass even for <1KB source files.
    let (sha256, next_resume) = if resume_preimage.is_some()
        || numbered_facts.is_some()
        || req.known_sha256.is_some()
        || truncated
        || max_bytes == 0
    {
        let preimage = match resume_preimage {
            Some(preimage) => preimage,
            None => match &numbered_facts {
                Some(facts) => facts.sha256.clone(),
                None => {
                    sha256_open_file(file).map_err(|e| map_io_error(&e, "fs.read_text", path))?
                }
            },
        };
        let resume = if truncated {
            Some(TextResume {
                offset_bytes: end_offset,
                preimage_sha256: preimage.clone(),
                line_range: None,
            })
        } else {
            None
        };
        (Some(preimage), resume)
    } else {
        // First read, not truncated: content bytes ARE the whole file from offset 0.
        (Some(sha256_hex(content.as_bytes())), None)
    };
    let newline_style = numbered_facts
        .as_ref()
        .map(|facts| facts.newline_style.clone())
        .unwrap_or_else(|| detect_newline_style(&content));
    // For a bounded window we report the lines present in the returned content
    // (NOT the whole file — ADR 0027 §6.1: total over the full file is only
    // reported when the whole file is scanned).
    let total_lines = numbered_facts
        .as_ref()
        .map(|facts| facts.total_lines)
        .unwrap_or_else(|| content.lines().count() as u64);

    Ok(FsReadTextResult {
        content: Some(content),
        not_modified: false,
        total_lines,
        start_line: None,
        end_line: None,
        newline_style,
        sha256,
        returned_bytes: Some(returned_bytes),
        returned_source_bytes: Some(returned_source_bytes as u64),
        returned_chars: Some(returned_chars),
        total_bytes: Some(total_bytes),
        truncated,
        next_resume,
        range_start_bytes: None,
        range_end_bytes: None,
    })
}

/// Return the valid UTF-8 prefix of a read buffer. An incomplete trailing
/// scalar is expected at a bounded-read seam; any other malformed sequence is
/// an invalid_utf8 error for the text tool.
fn valid_utf8_prefix_len(buf: &[u8], path: &std::path::Path) -> Result<usize, ToolError> {
    match std::str::from_utf8(buf) {
        Ok(_) => Ok(buf.len()),
        Err(error) if error.error_len().is_none() => Ok(error.valid_up_to()),
        Err(_) => Err(ToolError::new(
            ToolErrorCode::InvalidUtf8,
            "fs.read_text",
            "file content is not valid UTF-8",
        )
        .with_path(path.to_string_lossy())),
    }
}

/// Return the largest UTF-8 prefix that fits inside `budget` raw bytes. A
/// positive budget smaller than the next complete scalar is rejected instead
/// of returning an empty window with an unchanged resume offset or exceeding
/// the protocol's byte budget.
fn utf8_prefix_within_budget(
    text: &str,
    budget: u64,
    path: &std::path::Path,
) -> Result<usize, ToolError> {
    if budget == 0 || text.is_empty() {
        return Ok(0);
    }
    let mut end = 0usize;
    for (start, scalar) in text.char_indices() {
        let scalar_end = start + scalar.len_utf8();
        if scalar_end as u64 > budget {
            if end == 0 {
                return Err(ToolError::new(
                    ToolErrorCode::InvalidInput,
                    "fs.read_text",
                    "max_bytes is smaller than the next complete UTF-8 scalar",
                )
                .with_path(path.to_string_lossy())
                .with_details(serde_json::json!({
                    "reason": "text_window_too_small",
                    "minimum_next_window_bytes": scalar.len_utf8(),
                })));
            }
            break;
        }
        end = scalar_end;
    }
    Ok(end)
}

#[derive(Clone, Debug)]
struct TextFileFacts {
    sha256: String,
    total_lines: u64,
    newline_style: String,
}

fn validate_known_sha256(
    value: &str,
    path: &std::path::Path,
    operation: &str,
) -> Result<(), ToolError> {
    if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(());
    }
    Err(ToolError::new(
        ToolErrorCode::InvalidInput,
        operation,
        "known_sha256 must be exactly 64 hexadecimal characters",
    )
    .with_path(path.to_string_lossy())
    .with_details(serde_json::json!({"reason": "known_sha256_invalid"})))
}

#[derive(Default)]
struct Newlines {
    last: Option<u8>,
    crlf: u64,
    lf: u64,
    cr: u64,
}

impl Newlines {
    /// The LF in CRLF belongs to the same logical line as the CR, even
    /// when they arrive in separate chunks. A final CR already counts.
    fn push(&mut self, byte: u8) -> u64 {
        let mut line = self.crlf + self.lf + self.cr + 1;
        match byte {
            b'\n' if self.last == Some(b'\r') => {
                self.cr -= 1;
                self.crlf += 1;
                line -= 1;
            }
            b'\n' => self.lf += 1,
            b'\r' => self.cr += 1,
            _ => {}
        }
        self.last = Some(byte);
        line
    }

    fn logical_lines(&self) -> u64 {
        self.crlf + self.lf + self.cr + u64::from(!matches!(self.last, None | Some(b'\r' | b'\n')))
    }

    fn style(&self) -> String {
        newline_style_from_counts(self.crlf, self.lf, self.cr)
    }
}

struct TextScan {
    sha256: Option<String>,
    // A changed resume preimage takes precedence over malformed replacement bytes.
    utf8_error: Option<&'static str>,
}

/// Read each byte once, hashing the exact chunks passed to the window.
/// Carry only the incomplete final scalar into the next UTF-8 check.
fn scan_text_stream(
    file: &mut std::fs::File,
    path: &std::path::Path,
    hash: bool,
    mut visit: impl FnMut(&[u8]),
) -> Result<TextScan, ToolError> {
    use sha2::{Digest, Sha256};

    let mut hasher = hash.then(Sha256::new);
    let mut buffer = [0_u8; 64 * 1024];
    let mut carry = 0;
    let mut utf8_error = None;
    loop {
        let n = match file.read(&mut buffer[carry..]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.map_err(|error| map_io_error(&error, "fs.read_text", path))?,
        };
        if n == 0 {
            break;
        }
        let filled = carry + n;
        let chunk = &buffer[carry..filled];
        if let Some(hasher) = &mut hasher {
            hasher.update(chunk);
        }
        if utf8_error.is_some() {
            continue;
        }
        visit(chunk);
        match std::str::from_utf8(&buffer[..filled]) {
            Ok(_) => carry = 0,
            Err(error) if error.error_len().is_none() => {
                buffer.copy_within(error.valid_up_to()..filled, 0);
                carry = filled - error.valid_up_to();
            }
            Err(_) => {
                utf8_error = Some("file content is not valid UTF-8");
                carry = 0;
            }
        }
    }
    if carry != 0 {
        utf8_error = Some("file content ends with an incomplete UTF-8 sequence");
    }
    Ok(TextScan {
        sha256: hasher.map(|digest| hex_lower(&digest.finalize())),
        utf8_error,
    })
}

/// Conditional and numbered whole-file reads count LF-delimited display lines.
fn scan_text_facts(
    file: &mut std::fs::File,
    path: &std::path::Path,
) -> Result<TextFileFacts, ToolError> {
    file.rewind()
        .map_err(|error| map_io_error(&error, "fs.read_text", path))?;
    let mut source = Newlines::default();
    let scan = scan_text_stream(file, path, true, |chunk| {
        for &byte in chunk {
            source.push(byte);
        }
    })?;
    if let Some(message) = scan.utf8_error {
        return Err(
            ToolError::new(ToolErrorCode::InvalidUtf8, "fs.read_text", message)
                .with_path(path.to_string_lossy()),
        );
    }
    file.rewind()
        .map_err(|error| map_io_error(&error, "fs.read_text", path))?;
    let total_lines =
        source.crlf + source.lf + u64::from(!matches!(source.last, None | Some(b'\n')));
    Ok(TextFileFacts {
        sha256: scan.sha256.expect("whole-file facts include a digest"),
        total_lines,
        newline_style: source.style(),
    })
}

fn newline_style_from_counts(crlf: u64, lf_only: u64, cr_only: u64) -> String {
    if crlf == 0 && lf_only == 0 && cr_only == 0 {
        "none"
    } else if lf_only > 0 && crlf == 0 && cr_only == 0 {
        "lf"
    } else if crlf > 0 && lf_only == 0 && cr_only == 0 {
        "crlf"
    } else if cr_only > 0 && crlf == 0 && lf_only == 0 {
        "cr"
    } else {
        "mixed"
    }
    .to_string()
}

fn line_number_at_file_offset(
    file: &mut std::fs::File,
    offset: u64,
    path: &std::path::Path,
) -> Result<u64, ToolError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| map_io_error(&error, "fs.read_text", path))?;
    let mut remaining = offset;
    let mut lines = 1_u64;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let read = file
            .read(&mut buffer[..want])
            .map_err(|error| map_io_error(&error, "fs.read_text", path))?;
        if read == 0 {
            break;
        }
        lines += buffer[..read].iter().filter(|byte| **byte == b'\n').count() as u64;
        remaining -= read as u64;
    }
    Ok(lines)
}

fn numbered_prefix(line: u64) -> String {
    format!("{line:>6}\t")
}

fn project_complete_text(raw: String, format: &TextReadFormat, start_line: u64) -> String {
    if matches!(format, TextReadFormat::Raw) || raw.is_empty() {
        return raw;
    }
    let mut output = String::with_capacity(raw.len() + raw.lines().count() * 8);
    let mut line = start_line;
    for segment in raw.split_inclusive('\n') {
        output.push_str(&numbered_prefix(line));
        output.push_str(segment);
        if segment.ends_with('\n') {
            line += 1;
        }
    }
    output
}

fn project_bounded_text(
    raw: &str,
    format: &TextReadFormat,
    start_line: u64,
    budget: u64,
    path: &std::path::Path,
) -> Result<(String, usize), ToolError> {
    if matches!(format, TextReadFormat::Raw) {
        let source_bytes = utf8_prefix_within_budget(raw, budget, path)?;
        return Ok((raw[..source_bytes].to_string(), source_bytes));
    }
    if budget == 0 || raw.is_empty() {
        return Ok((String::new(), 0));
    }
    let budget = usize::try_from(budget).unwrap_or(usize::MAX);
    let mut output = String::new();
    let mut source_bytes = 0_usize;
    let mut line = start_line;

    while source_bytes < raw.len() {
        let remaining = &raw[source_bytes..];
        let segment_len = remaining
            .find('\n')
            .map(|index| index + 1)
            .unwrap_or(remaining.len());
        let segment = &remaining[..segment_len];
        let prefix = numbered_prefix(line);
        let available = budget.saturating_sub(output.len());
        if available <= prefix.len() {
            if source_bytes == 0 {
                return Err(numbered_budget_error(path, prefix.len() + 1));
            }
            break;
        }
        let raw_budget = (available - prefix.len()).min(segment.len());
        let mut take = raw_budget;
        while take > 0 && !segment.is_char_boundary(take) {
            take -= 1;
        }
        if take == 0 {
            if source_bytes == 0 {
                let next_scalar = segment.chars().next().map(char::len_utf8).unwrap_or(1);
                return Err(numbered_budget_error(path, prefix.len() + next_scalar));
            }
            break;
        }

        output.push_str(&prefix);
        output.push_str(&segment[..take]);
        source_bytes += take;
        if take < segment.len() {
            break;
        }
        if segment.ends_with('\n') {
            line += 1;
        }
    }
    Ok((output, source_bytes))
}

fn numbered_budget_error(path: &std::path::Path, minimum: usize) -> ToolError {
    ToolError::new(
        ToolErrorCode::InvalidInput,
        "fs.read_text",
        format!(
            "numbered output budget is too small to contain a line prefix and one UTF-8 character; minimum {minimum} bytes"
        ),
    )
    .with_path(path.to_string_lossy())
    .with_details(serde_json::json!({
        "reason": "numbered_output_budget_too_small",
        "minimum_bytes": minimum,
    }))
}

/// `lf`, `crlf`, `cr`, `mixed`, or `none`.
fn detect_newline_style(s: &str) -> String {
    let mut endings = Newlines::default();
    for byte in s.bytes() {
        endings.push(byte);
    }
    endings.style()
}

// ---------------------------------------------------------------------------
// fs_read_bytes
// ---------------------------------------------------------------------------

/// Typed resume token for `fs_read_bytes` (ADR 0027 §5.2/§6.2). Bound to
/// `fs_read_bytes` only. On resume the toolkit re-hashes the file; a mismatch
/// (file replaced/truncated/grown) returns `conflict` instead of silently
/// reading a different file version.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ByteResume {
    /// Byte offset where the next window starts.
    pub offset_bytes: u64,
    /// Whole-file SHA-256 (lowercased hex) captured when the resume was issued.
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FsReadBytesRequest {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    #[serde(default)]
    pub include_sha256: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_sha256: Option<String>,
    /// Resume a previous length-bounded read (ADR 0027 §6.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<ByteResume>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FsReadBytesResult {
    /// base64-encoded bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    #[serde(default)]
    pub not_modified: bool,
    pub offset: u64,
    pub length: u64,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// True when the returned window is smaller than the remaining file content
    /// (ADR 0027 §6.2).
    #[serde(default)]
    pub truncated: bool,
    /// Resume token for the next window (present iff `truncated`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_resume: Option<ByteResume>,
}

pub fn read_bytes(
    ctx: &InvocationContext,
    req: &FsReadBytesRequest,
) -> Result<FsReadBytesResult, ToolError> {
    use base64::Engine;
    let path = resolve_path(
        ctx,
        &req.path,
        req.base_dir.as_deref(),
        PathAccess::Read,
        "fs.read_bytes",
    )?;
    super::require_regular_file(&path, "fs.read_bytes")?;
    let mut file =
        std::fs::File::open(&path).map_err(|e| map_io_error(&e, "fs.read_bytes", &path))?;
    let meta = file
        .metadata()
        .map_err(|e| map_io_error(&e, "fs.read_bytes", &path))?;
    if meta.is_dir() {
        return Err(ToolError::new(
            ToolErrorCode::IsDirectory,
            "fs.read_bytes",
            "fs_read_bytes target is a directory",
        )
        .with_path(path.to_string_lossy()));
    }
    let total = meta.len();

    if let Some(known) = &req.known_sha256 {
        validate_known_sha256(known, &path, "fs.read_bytes")?;
    }

    // A bounded read is one with an explicit `length` OR an active resume. A
    // full read (no length, no resume) returns the whole file from `offset`.
    let bounded = req.length.is_some() || req.resume.is_some();

    // Compute the whole-file hash once: needed for resume validation and/or
    // reported on bounded reads (ADR 0027 §6.2). On a full read without
    // include_sha256 we skip the hash pass entirely (zero regression).
    let need_hash = bounded || req.include_sha256 || req.known_sha256.is_some();
    let file_hash = if need_hash {
        Some(sha256_open_file(&mut file).map_err(|e| map_io_error(&e, "fs.read_bytes", &path))?)
    } else {
        None
    };

    if let (Some(known), Some(actual)) = (&req.known_sha256, &file_hash)
        && known.eq_ignore_ascii_case(actual)
    {
        return Ok(FsReadBytesResult {
            base64: None,
            not_modified: true,
            offset: req.offset.unwrap_or(0).min(total),
            length: 0,
            total_bytes: total,
            sha256: Some(actual.clone()),
            truncated: false,
            next_resume: None,
        });
    }

    // Resolve offset: a resume token's offset wins; otherwise the request offset.
    let offset = match &req.resume {
        Some(r) => {
            let actual = file_hash.as_ref().expect("hash computed for resume");
            if r.sha256 != *actual {
                return Err(ToolError::new(
                    ToolErrorCode::Conflict,
                    "fs.read_bytes",
                    "resume rejected: file changed since the previous window \
                     (hash mismatch); re-read from the start",
                )
                .with_path(path.to_string_lossy())
                .with_details(serde_json::json!({
                    "reason": "resume_hash_mismatch",
                    "expected_sha256": r.sha256,
                    "actual_sha256": *actual,
                })));
            }
            r.offset_bytes
        }
        None => req.offset.unwrap_or(0),
    };
    if offset > total {
        return Err(ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_bytes",
            format!("offset {offset} exceeds file size {total}"),
        )
        .with_path(path.to_string_lossy()));
    }

    // Window end: saturating_add prevents offset+length overflow on hostile
    // requests; `.min(total)` preserves "read up to EOF".
    let end = match req.length {
        Some(len) => offset.saturating_add(len).min(total),
        None => total,
    };
    let want = usize::try_from(end - offset).map_err(|_| {
        ToolError::new(
            ToolErrorCode::InvalidInput,
            "fs.read_bytes",
            "requested byte window is too large for this platform",
        )
        .with_path(path.to_string_lossy())
    })?;

    // Read the window via seek (do not cache the whole file).
    let mut buf = vec![0u8; want];
    if want > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| map_io_error(&e, "fs.read_bytes", &path))?;
        let mut filled = 0usize;
        while filled < want {
            let n = file
                .read(&mut buf[filled..])
                .map_err(|e| map_io_error(&e, "fs.read_bytes", &path))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
    }
    let returned = buf.len() as u64;
    let end_offset = offset + returned;
    let metadata_only = req.length == Some(0);
    let truncated = !metadata_only && end_offset < total;
    let next_resume = if truncated {
        Some(ByteResume {
            offset_bytes: end_offset,
            sha256: file_hash.clone().unwrap_or_default(),
        })
    } else {
        None
    };

    Ok(FsReadBytesResult {
        base64: Some(base64::engine::general_purpose::STANDARD.encode(&buf)),
        not_modified: false,
        offset,
        length: returned,
        total_bytes: total,
        sha256: file_hash,
        truncated,
        next_resume,
    })
}

// ---------------------------------------------------------------------------
// fs_hash
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FsHashRequest {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_dir: Option<String>,
    /// MVP only promises sha256 (plan §7.2).
    #[serde(default = "default_algo")]
    pub algorithm: String,
}

fn default_algo() -> String {
    "sha256".to_string()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FsHashResult {
    pub algorithm: String,
    pub digest: String,
    pub bytes: u64,
}

pub fn fs_hash(ctx: &InvocationContext, req: &FsHashRequest) -> Result<FsHashResult, ToolError> {
    if req.algorithm != "sha256" {
        return Err(ToolError::new(
            ToolErrorCode::Unsupported,
            "fs.hash",
            format!(
                "unsupported hash algorithm `{}`; only sha256 is supported",
                req.algorithm
            ),
        ));
    }
    let path = resolve_path(
        ctx,
        &req.path,
        req.base_dir.as_deref(),
        PathAccess::Read,
        "fs.hash",
    )?;
    super::require_regular_file(&path, "fs.hash")?;
    let bytes = std::fs::read(&path).map_err(|e| map_io_error(&e, "fs.hash", &path))?;
    Ok(FsHashResult {
        algorithm: "sha256".to_string(),
        digest: sha256_hex(&bytes),
        bytes: bytes.len() as u64,
    })
}
