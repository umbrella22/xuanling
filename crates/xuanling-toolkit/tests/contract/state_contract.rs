//! Caller-owned toolkit state (0.12.0): every piece of cross-call state lives
//! in the `ToolkitState` the caller hands to the context, and nothing leaks
//! between two states in one process.

use std::path::{Path, PathBuf};

use xuanling_toolkit::fs::{self, ChangeSetState, FsEditRequest, FsListRequest};
use xuanling_toolkit::process::{
    SessionCloseRequest, SessionOpenRequest, session_close, session_open,
};
use xuanling_toolkit::{
    InvocationContext, PathContext, ToolErrorCode, ToolkitConfig, ToolkitState,
};

fn fresh_state(artifacts: &Path) -> ToolkitState {
    ToolkitState::new(ToolkitConfig::new(artifacts))
}

fn ctx(state: &ToolkitState) -> InvocationContext {
    InvocationContext::new(
        PathContext::new(PathBuf::from(".")),
        xuanling_toolkit::FilesystemScope::Unrestricted,
        state.clone(),
    )
}

fn reversible_edit(ctx: &InvocationContext, path: &Path) -> String {
    fs::fs_edit(
        ctx,
        &FsEditRequest {
            path: path.to_string_lossy().into_owned(),
            old: "before".to_string(),
            new: "after".to_string(),
            replace_all: false,
            base_dir: None,
            expected_sha256: None,
            dry_run: false,
            reversible: true,
            include_diff: false,
        },
    )
    .expect("reversible edit")
    .change_id
    .expect("reversible edit returns a change id")
}

#[test]
fn changeset_ids_do_not_resolve_through_another_state() {
    let dir = tempfile::tempdir().unwrap();
    let a = fresh_state(&dir.path().join("artifacts-a"));
    let b = fresh_state(&dir.path().join("artifacts-b"));
    let target = dir.path().join("t.txt");
    std::fs::write(&target, "before").unwrap();

    let id = reversible_edit(&ctx(&a), &target);
    assert_eq!(fs::change::state_of(&b, &id), None);
    let err = fs::changeset_rollback(&b, &id).expect_err("foreign state");
    assert_eq!(err.code, ToolErrorCode::NotFound);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");

    assert_eq!(
        fs::changeset_rollback(&a, &id).expect("owning state rolls back"),
        ChangeSetState::RolledBack
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "before");
}

#[test]
fn clones_share_one_state() {
    let dir = tempfile::tempdir().unwrap();
    let a = fresh_state(&dir.path().join("artifacts"));
    let clone = a.clone();
    assert!(a.ptr_eq(&clone));
    assert!(!a.ptr_eq(&fresh_state(&dir.path().join("artifacts"))));

    let target = dir.path().join("t.txt");
    std::fs::write(&target, "before").unwrap();
    let id = reversible_edit(&ctx(&a), &target);
    assert_eq!(
        fs::changeset_commit(&clone, &id).expect("clone resolves the id"),
        ChangeSetState::Committed
    );
}

#[test]
fn session_ids_do_not_resolve_through_another_state() {
    let dir = tempfile::tempdir().unwrap();
    let a = fresh_state(&dir.path().join("artifacts-a"));
    let b = fresh_state(&dir.path().join("artifacts-b"));
    let opened = session_open(
        &ctx(&a),
        &SessionOpenRequest {
            cwd: None,
            env: Default::default(),
            inherit_env: false,
        },
    )
    .expect("open");
    let close = SessionCloseRequest {
        session_id: opened.session_id.clone(),
    };
    let err = session_close(&ctx(&b), &close).expect_err("foreign state");
    assert_eq!(err.code, ToolErrorCode::NotFound);
    session_close(&ctx(&a), &close).expect("owning state closes");
}

#[test]
fn list_cursors_do_not_resolve_through_another_state() {
    let dir = tempfile::tempdir().unwrap();
    let a = fresh_state(&dir.path().join("artifacts-a"));
    let b = fresh_state(&dir.path().join("artifacts-b"));
    let tree = dir.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    for i in 0..4 {
        std::fs::write(tree.join(format!("f{i}.txt")), "x").unwrap();
    }
    let request = |cursor: Option<String>| FsListRequest {
        path: tree.to_string_lossy().into_owned(),
        base_dir: None,
        recursive: false,
        max_depth: None,
        limit: Some(2),
        cursor,
        include_hidden: false,
        respect_gitignore: false,
        follow_symlinks: false,
        max_output_bytes: None,
    };
    let first = fs::fs_list(&ctx(&a), &request(None)).expect("first page");
    let cursor = first.next_cursor.expect("paged listing has a cursor");

    let err = fs::fs_list(&ctx(&b), &request(Some(cursor.clone()))).expect_err("foreign state");
    assert_eq!(err.code, ToolErrorCode::InvalidInput);
    assert_eq!(err.details["reason"], "snapshot_unavailable");

    let second = fs::fs_list(&ctx(&a), &request(Some(cursor))).expect("owning state resumes");
    assert_eq!(second.entries.len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn artifacts_spill_into_the_configured_root() {
    use std::collections::BTreeMap;
    use xuanling_toolkit::process::{
        ArtifactReadRequest, ProcessRunRequest, ProcessStreamMode, artifact_read, process_run,
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("my-artifacts");
    let state = fresh_state(&root);
    let res = process_run(
        &ctx(&state),
        &ProcessRunRequest {
            deterministic: false,
            program: "printf".to_string(),
            args: vec!["%s".to_string(), "0123456789".to_string()],
            cwd: None,
            env: BTreeMap::new(),
            remove_env: Vec::new(),
            inherit_env: false,
            stdin: None,
            stdout: ProcessStreamMode::Inline,
            stderr: ProcessStreamMode::Null,
            preview_max_bytes: Some(4),
            timeout_ms: None,
            env_seed: None,
        },
    )
    .await
    .expect("printf runs");
    let artifact = res.stdout_artifact.expect("overflow spills");
    assert!(
        root.join("records")
            .join(format!("{}.json", artifact.id))
            .is_file(),
        "record lives under the configured root"
    );
    let read = ArtifactReadRequest {
        id: artifact.id.clone(),
        read_capability: artifact.read_capability.clone(),
        offset: None,
        length: None,
    };
    artifact_read(&state, &read).expect("owning root reads");
    let other = fresh_state(&dir.path().join("elsewhere"));
    let err = artifact_read(&other, &read).expect_err("a different root has no record");
    assert_eq!(err.details["reason"], "artifact_unavailable");
}
