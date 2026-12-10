use repomon_core::agent::approval::{command_from_lines, refresh_path_executables_cache};

#[test]
fn unfilled_path_cache_holds_descriptions_until_filled_off_thread() {
    let dir = tempfile::tempdir().unwrap();
    let perl = dir.path().join("perl5.34");
    std::fs::write(&perl, b"#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&perl, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let prev_path = std::env::var_os("PATH");
    // SAFETY: This integration test binary contains a single test function on one thread
    // before spawning the explicit refresh thread below.
    unsafe {
        std::env::set_var("PATH", dir.path());
    }

    // Single-line Bash commands do not depend on the PATH executable cache.
    assert_eq!(
        command_from_lines(&["cargo build".into()]),
        Some("cargo build".into())
    );

    // Multi-line Bash commands with a description must hold while the cache is unfilled rather
    // than scanning PATH inline on the caller's thread.
    assert_eq!(
        command_from_lines(&["cargo build".into(), "Build workspace".into()]),
        None
    );

    std::thread::spawn(refresh_path_executables_cache)
        .join()
        .unwrap();

    if let Some(prev) = prev_path {
        // SAFETY: The spawned refresh thread has already joined.
        unsafe {
            std::env::set_var("PATH", prev);
        }
    } else {
        // SAFETY: The spawned refresh thread has already joined.
        unsafe {
            std::env::remove_var("PATH");
        }
    }

    assert_eq!(
        command_from_lines(&["cargo build".into(), "Build workspace".into()]),
        Some("cargo build".into())
    );
    assert_eq!(
        command_from_lines(&["ls".into(), "Perl5.34 x.pl".into()]),
        None
    );

    // An empty PATH says nothing about the agent's shell, so descriptions hold again rather than
    // passing against an empty set.
    let prev_path = std::env::var_os("PATH");
    // SAFETY: No other thread of this test binary is running.
    unsafe {
        std::env::set_var("PATH", "");
    }
    std::thread::spawn(refresh_path_executables_cache)
        .join()
        .unwrap();
    if let Some(prev) = prev_path {
        // SAFETY: The spawned refresh thread has already joined.
        unsafe {
            std::env::set_var("PATH", prev);
        }
    }
    assert_eq!(
        command_from_lines(&["cargo build".into(), "Build workspace".into()]),
        None
    );
    assert_eq!(
        command_from_lines(&["cargo build".into()]),
        Some("cargo build".into())
    );
}
