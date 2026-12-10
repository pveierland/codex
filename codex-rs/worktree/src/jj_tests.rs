use super::*;
use pretty_assertions::assert_eq;

#[test]
fn first_unused_name_prefers_the_requested_name() {
    assert_eq!(
        first_unused_name(&["default".to_owned()], "codex-a1b2"),
        "codex-a1b2"
    );
}

#[test]
fn first_unused_name_skips_every_taken_suffix() {
    let taken = ["codex-a1b2", "codex-a1b2-2", "codex-a1b2-4"].map(str::to_owned);
    assert_eq!(first_unused_name(&taken, "codex-a1b2"), "codex-a1b2-3");
}

#[test]
fn metadata_paths_are_limited_to_the_top_level_jj_directory() {
    assert!(is_metadata_path(b".jj"));
    assert!(is_metadata_path(b".jj/repo"));
    assert!(!is_metadata_path(b".jjrc"));
    assert!(!is_metadata_path(b"nested/.jj/repo"));
    assert!(!is_metadata_path(b".env"));
}
