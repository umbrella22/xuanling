//! Filesystem contract red tests (plan §7.2, §10 W0/W2).
//!
//! These pin the "no hidden truncation / no hidden cap" invariants. In W0 the
//! `fs_read_text`/`fs_search` operations return `Unsupported` (behavior not yet
//! implemented), so these tests FAIL — the failure points at the missing
//! behavior, not at a fixture/build error. W2 makes them green by returning
//! the complete content / all matches.

use xuanling_toolkit::fs::{FsReadTextRequest, FsSearchRequest};
use xuanling_toolkit::{InvocationContext, PathContext, fs};

fn ctx() -> InvocationContext {
    InvocationContext::new(
        PathContext::new(std::path::PathBuf::from(".")),
        xuanling_toolkit::FilesystemScope::Unrestricted,
        crate::support::state(),
    )
}

#[test]
fn fs_read_text_without_range_returns_complete_file() {
    // Write a fixture larger than any plausible default cap.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("big.txt");
    let body = "line\n".repeat(10_000);
    std::fs::write(&path, &body).expect("write fixture");

    let req = FsReadTextRequest {
        path: path.to_string_lossy().into_owned(),
        base_dir: None,
        start_line: None,
        end_line: None,
        include_sha256: false,
        known_sha256: None,
        format: xuanling_toolkit::fs::TextReadFormat::Raw,
        max_bytes: None,
        resume: None,
    };
    let result = fs::read_text(&ctx(), &req).expect("fs_read_text should succeed (W2)");

    // No range was requested, so the FULL content must come back — not a
    // silently truncated prefix.
    assert_eq!(
        result.content,
        Some(body),
        "content must not be silently truncated"
    );
    assert_eq!(result.total_lines, 10_000);
}

#[test]
fn fs_search_without_limit_returns_all_matches() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("haystack.txt");
    // 500 matches; well above any plausible hidden cap.
    let body = "target\n".repeat(500);
    std::fs::write(&path, &body).expect("write fixture");

    let req = FsSearchRequest {
        path: path.to_string_lossy().into_owned(),
        pattern: "target".to_string(),
        literal: true,
        case_sensitive: true,
        limit: None,
        cursor: None,
        max_output_bytes: None,
    };
    let result = fs::search(&ctx(), &req).expect("fs_search should succeed (W2)");

    // No limit requested -> ALL 500 matches returned, no hidden cap.
    assert_eq!(
        result.matches.len(),
        500,
        "search must return every match when limit is absent"
    );
}

/// Back-merged from xl-tools (native fs edit): replacing a file through the
/// atomic temp+rename path must keep the target's permission bits.
#[cfg(unix)]
#[test]
fn atomic_rewrites_preserve_permission_bits() {
    use std::os::unix::fs::PermissionsExt;
    use xuanling_toolkit::fs::{
        FsEditRequest, FsWriteTextRequest, WriteMode, fs_edit, fs_write_text,
    };

    let dir = tempfile::tempdir().unwrap();
    let ctx = InvocationContext::new(
        PathContext::new(dir.path()),
        xuanling_toolkit::FilesystemScope::workspace(dir.path()).unwrap(),
        crate::support::state(),
    );
    let mode_of = |name: &str| {
        std::fs::metadata(dir.path().join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    };

    let script = dir.path().join("run.sh");
    std::fs::write(&script, "echo before\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o751)).unwrap();
    fs_edit(
        &ctx,
        &FsEditRequest {
            path: "run.sh".to_string(),
            old: "before".to_string(),
            new: "after".to_string(),
            replace_all: false,
            base_dir: None,
            expected_sha256: None,
            dry_run: false,
            reversible: false,
            include_diff: false,
        },
    )
    .expect("edit");
    assert_eq!(std::fs::read_to_string(&script).unwrap(), "echo after\n");
    assert_eq!(mode_of("run.sh"), 0o751, "fs_edit must keep the mode");

    let private_file = dir.path().join("private.txt");
    std::fs::write(&private_file, "old").unwrap();
    std::fs::set_permissions(&private_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    fs_write_text(
        &ctx,
        &FsWriteTextRequest {
            path: "private.txt".to_string(),
            base_dir: None,
            content: "new".to_string(),
            mode: WriteMode::Overwrite,
            create_parents: false,
            expected_sha256: None,
            newline_mode: Default::default(),
        },
    )
    .expect("overwrite");
    assert_eq!(std::fs::read_to_string(&private_file).unwrap(), "new");
    assert_eq!(
        mode_of("private.txt"),
        0o600,
        "overwrite must keep the mode"
    );

    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".xuanling-tmp-")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
}

/// Back-merged from xl-tools (native fs `require_regular`): a FIFO must be
/// rejected before it is opened. Without the guard, opening it for reading
/// blocks until a writer appears, so each call runs on a helper thread with a
/// deadline instead of hanging the test binary.
#[cfg(unix)]
#[test]
fn fifo_targets_are_rejected_before_open() {
    use std::sync::mpsc;
    use std::time::Duration;
    use xuanling_toolkit::ToolErrorCode;
    use xuanling_toolkit::fs::{
        FsEditRequest, FsHashRequest, FsWriteTextRequest, WriteMode, fs_edit, fs_hash,
        fs_write_text, read_text,
    };

    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo")
            .success()
    );
    let root = dir.path().to_path_buf();
    let ctx = move || {
        InvocationContext::new(
            PathContext::new(&root),
            xuanling_toolkit::FilesystemScope::workspace(&root).unwrap(),
            crate::support::state(),
        )
    };
    type Call = Box<dyn FnOnce(InvocationContext) -> Option<ToolErrorCode> + Send>;
    let calls: Vec<(&str, Call)> = vec![
        (
            "read_text",
            Box::new(|ctx| {
                read_text(
                    &ctx,
                    &FsReadTextRequest {
                        path: "pipe".to_string(),
                        base_dir: None,
                        start_line: None,
                        end_line: None,
                        include_sha256: false,
                        known_sha256: None,
                        format: xuanling_toolkit::fs::TextReadFormat::Raw,
                        max_bytes: None,
                        resume: None,
                    },
                )
                .err()
                .map(|e| e.code)
            }),
        ),
        (
            "fs_hash",
            Box::new(|ctx| {
                fs_hash(
                    &ctx,
                    &FsHashRequest {
                        path: "pipe".to_string(),
                        base_dir: None,
                        algorithm: "sha256".to_string(),
                    },
                )
                .err()
                .map(|e| e.code)
            }),
        ),
        (
            "fs_edit",
            Box::new(|ctx| {
                fs_edit(
                    &ctx,
                    &FsEditRequest {
                        path: "pipe".to_string(),
                        old: "x".to_string(),
                        new: "y".to_string(),
                        replace_all: false,
                        base_dir: None,
                        expected_sha256: None,
                        dry_run: false,
                        reversible: false,
                        include_diff: false,
                    },
                )
                .err()
                .map(|e| e.code)
            }),
        ),
        (
            "fs_write_text",
            Box::new(|ctx| {
                fs_write_text(
                    &ctx,
                    &FsWriteTextRequest {
                        path: "pipe".to_string(),
                        base_dir: None,
                        content: "y".to_string(),
                        mode: WriteMode::Overwrite,
                        create_parents: false,
                        expected_sha256: None,
                        newline_mode: Default::default(),
                    },
                )
                .err()
                .map(|e| e.code)
            }),
        ),
    ];
    for (name, call) in calls {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx();
        std::thread::spawn(move || {
            let _ = tx.send(call(ctx));
        });
        let code = rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("{name} blocked on a FIFO"));
        assert_eq!(code, Some(ToolErrorCode::Unsupported), "{name}");
    }
    // Release any thread still blocked in open() (only without the guard).
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo);
    }
    {
        use std::os::unix::fs::FileTypeExt;
        assert!(
            std::fs::symlink_metadata(&fifo)
                .unwrap()
                .file_type()
                .is_fifo(),
            "the FIFO itself must not be replaced"
        );
    }
}
