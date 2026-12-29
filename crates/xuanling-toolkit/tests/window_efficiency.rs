//! Byte-preserving line windows and whole-file observations.
use std::io::Write;
use std::path::Path;
use xuanling_toolkit::fs::{self, FsReadTextRequest, TextReadFormat};
use xuanling_toolkit::{
    FilesystemScope, InvocationContext, PathContext, ToolErrorCode, ToolkitConfig, ToolkitState,
};

fn fixture(root: &Path) -> (InvocationContext, FsReadTextRequest) {
    let ctx = InvocationContext::new(
        PathContext::new(root),
        FilesystemScope::workspace(root).unwrap(),
        ToolkitState::new(ToolkitConfig::new(root.join("artifacts"))),
    );
    let request = FsReadTextRequest {
        path: "source.txt".into(),
        base_dir: None,
        start_line: Some(2),
        end_line: Some(2),
        include_sha256: true,
        known_sha256: None,
        format: TextReadFormat::Raw,
        max_bytes: None,
        resume: None,
    };
    (ctx, request)
}

#[test]
fn tiny_slice_in_a_dense_file() {
    let root = tempfile::tempdir().unwrap();
    let (ctx, mut request) = fixture(root.path());
    let mut file = std::fs::File::create(root.path().join(&request.path)).unwrap();
    const ROWS: u32 = 1024 * 1024;
    let block = [b'\n'; 16 * 1024];
    for _ in 0..ROWS as usize / block.len() {
        file.write_all(&block).unwrap();
    }
    file.write_all("尾声\r\nend".as_bytes()).unwrap();
    drop(file);
    request.start_line = Some(ROWS + 1);
    request.end_line = request.start_line;
    let result = fs::read_text(&ctx, &request).unwrap();
    assert_eq!(result.total_lines, u64::from(ROWS + 2));
    assert_eq!(result.range_start_bytes, Some(u64::from(ROWS)));
    assert_eq!(result.range_end_bytes, Some(u64::from(ROWS + 8)));
    assert_eq!(result.content.as_deref(), Some("尾声\r\n"));
    assert_eq!(result.newline_style, "crlf");
}

#[test]
fn mixed_terminators_and_unicode_at_chunk_seams() {
    let root = tempfile::tempdir().unwrap();
    let (ctx, mut request) = fixture(root.path());
    let path = root.path().join(&request.path);
    let prefix = format!("{}\r\n", "x".repeat(65_535));
    let selected = format!("{}🦀\rB\nC\r", "y".repeat(65_533));
    let body = format!("{prefix}{selected}after");
    std::fs::write(&path, &body).unwrap();
    let hash = fs::sha256_hex(body.as_bytes());
    request.end_line = Some(4);
    request.max_bytes = Some(65_535);
    let first = fs::read_text(&ctx, &request).unwrap();
    assert_eq!(first.range_start_bytes, Some(prefix.len() as u64));
    assert_eq!(
        first.range_end_bytes,
        Some((prefix.len() + selected.len()) as u64)
    );
    assert_eq!(first.total_lines, 5);
    assert_eq!(first.newline_style, "mixed");
    assert_eq!(first.sha256.as_ref(), Some(&hash));
    assert_eq!(first.returned_source_bytes, Some(65_533));
    assert_eq!(first.returned_bytes, Some(65_533));
    let token = first.next_resume.unwrap();
    assert_eq!(token.offset_bytes, 131_070);
    request.resume = Some(token);
    request.format = TextReadFormat::Numbered;
    request.max_bytes = Some(12);
    let next = fs::read_text(&ctx, &request).unwrap();
    assert_eq!(next.content.as_deref(), Some("     2\t🦀\r"));
    assert_eq!(next.returned_source_bytes, Some(5));
    assert_eq!(next.returned_chars, Some(9));
    assert_eq!(next.next_resume.unwrap().offset_bytes, 131_075);
    request.resume.as_mut().unwrap().offset_bytes += 1;
    assert_eq!(
        fs::read_text(&ctx, &request).unwrap_err().code,
        ToolErrorCode::InvalidInput
    );
    std::fs::write(path, b"bad\n\xff").unwrap();
    assert_eq!(
        fs::read_text(&ctx, &request).unwrap_err().code,
        ToolErrorCode::Conflict
    );
    request.resume = None;
    assert_eq!(
        fs::read_text(&ctx, &request).unwrap_err().code,
        ToolErrorCode::InvalidUtf8
    );
}

#[test]
fn terminal_cr_and_empty_windows_do_not_fabricate_rows() {
    let root = tempfile::tempdir().unwrap();
    let (ctx, mut request) = fixture(root.path());
    let path = root.path().join(&request.path);
    std::fs::write(path, "x\r\r終\r").unwrap();
    request.include_sha256 = false;
    let single = fs::read_text(&ctx, &request).unwrap();
    assert_eq!(single.content.as_deref(), Some("\r"));
    assert_eq!(single.newline_style, "cr");
    assert_eq!(single.total_lines, 3);
    assert_eq!(single.sha256, None);
    request.end_line = Some(0);
    let empty = fs::read_text(&ctx, &request).unwrap();
    assert_eq!(empty.content.as_deref(), Some(""));
    assert_eq!(empty.range_start_bytes, Some(2));
    assert_eq!(empty.range_end_bytes, Some(2));
    request.end_line = Some(u32::MAX);
    request.max_bytes = Some(0);
    let meta = fs::read_text(&ctx, &request).unwrap();
    assert_eq!(meta.total_lines, 3);
    assert_eq!(meta.end_line, Some(3));
    assert_eq!(meta.newline_style, "cr");
    assert_eq!(meta.returned_source_bytes, Some(0));
    assert!(meta.next_resume.is_none());
    assert!(!meta.truncated);
}

#[test]
fn unreturned_bytes_still_participate_in_utf8_and_version_checks() {
    let root = tempfile::tempdir().unwrap();
    let (ctx, mut request) = fixture(root.path());
    let path = root.path().join(&request.path);
    let body = format!("zero\nhello\n{}", "Z".repeat(70_000));
    std::fs::write(&path, &body).unwrap();
    request.max_bytes = Some(2);
    let first = fs::read_text(&ctx, &request).unwrap();
    assert_eq!(first.content.as_deref(), Some("he"));
    assert_eq!(first.sha256, Some(fs::sha256_hex(body.as_bytes())));
    request.known_sha256 = first.sha256;
    let unchanged = fs::read_text(&ctx, &request).unwrap();
    assert!(unchanged.not_modified);
    assert!(unchanged.content.is_none());
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"!").unwrap();
    let changed = fs::read_text(&ctx, &request).unwrap();
    assert_ne!(changed.sha256, request.known_sha256);
    assert_eq!(first.content, changed.content);
    request.known_sha256 = None;
    request.resume = first.next_resume;
    assert_eq!(
        fs::read_text(&ctx, &request).unwrap_err().code,
        ToolErrorCode::Conflict
    );
    file.write_all(&[0xe2, 0x82]).unwrap();
    request.resume = None;
    assert_eq!(
        fs::read_text(&ctx, &request).unwrap_err().code,
        ToolErrorCode::InvalidUtf8
    );
}
