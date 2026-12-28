//! Private, reusable live test fixtures. No adapter depends on this code at runtime.
#[cfg(feature = "mongo")]
pub mod mongo;
#[cfg(feature = "postgres")]
pub mod postgres;

use std::hash::{BuildHasher, RandomState};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Only explicit selection authorizes even a probe. Once selected,
/// connection failures must propagate to the test.
pub fn endpoint(key: &str, required: &[&str]) -> Option<String> {
    match std::env::var(key) {
        Ok(uri) if !uri.trim().is_empty() => return Some(uri.trim().to_owned()),
        Err(std::env::VarError::NotUnicode(_)) => panic!("{key} is not Unicode"),
        _ => {}
    }
    for flag in required {
        assert_ne!(
            std::env::var(*flag).as_deref(),
            Ok("1"),
            "{flag}=1 requires {key}"
        );
    }
    eprintln!("SKIPPED live tests because {key} is unset");
    None
}

pub fn qdrant_uri() -> Option<String> {
    endpoint(
        "LINQR_TEST_QDRANT_URI",
        &["LINQR_REQUIRE_QDRANT", "LINQR_REQUIRE_LIVE_DATABASES"],
    )
}

pub fn pgvector_uri() -> Option<String> {
    endpoint("LINQR_TEST_PGVECTOR_URI", &["LINQR_REQUIRE_PGVECTOR"])
}

/// Keep run and fixture identity ahead of any suffix an engine might truncate.
pub fn unique_name(tag: &str) -> String {
    static RUN: OnceLock<u64> = OnceLock::new();
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let run = RUN.get_or_init(|| RandomState::new().hash_one(std::process::id()));
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("lr_{run:016x}_{id:x}_{tag}")
}

/// Preserve the original failure if cleanup also fails while unwinding.
pub fn check_cleanup<E: std::fmt::Display>(result: Result<(), E>) {
    if let Err(error) = result {
        assert!(std::thread::panicking(), "fixture cleanup failed: {error}");
        eprintln!("fixture cleanup also failed: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_selection() {
        // Isolate environment changes from concurrent tests and real services.
        const CHILD: &str = "LINQR_SELECTION_TEST";
        if let Ok(mode) = std::env::var(CHILD) {
            let uri = qdrant_uri();
            #[cfg(feature = "mongo")]
            assert!(crate::mongo::discover_uri().is_none());
            if mode == "selected" {
                std::net::TcpStream::connect(uri.unwrap()).unwrap();
            } else {
                assert!(uri.is_none());
            }
            println!("selected {}", unique_name("fixture"));
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut names = std::collections::HashSet::new();
        for mode in ["absent", "blank", "required", "selected"] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "tests::endpoint_selection", "--nocapture"])
                .env(CHILD, mode)
                .env_remove("LINQR_TEST_MONGODB_URI")
                .env_remove("LINQR_TEST_QDRANT_URI")
                .env_remove("LINQR_REQUIRE_LIVE_DATABASES")
                .env_remove("LINQR_REQUIRE_QDRANT");
            match mode {
                "blank" => {
                    cmd.env("LINQR_TEST_QDRANT_URI", " ");
                }
                "required" => {
                    cmd.env("LINQR_REQUIRE_QDRANT", "1");
                }
                "selected" => {
                    cmd.env(
                        "LINQR_TEST_QDRANT_URI",
                        format!(" {} ", listener.local_addr().unwrap()),
                    );
                }
                _ => {}
            }
            let out = cmd.output().unwrap();
            if mode == "required" {
                assert!(!out.status.success());
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains("requires LINQR_TEST_QDRANT_URI")
                );
            } else {
                assert!(out.status.success(), "{out:?}");
                let stdout = String::from_utf8(out.stdout).unwrap();
                let name = stdout
                    .lines()
                    .find_map(|l| l.strip_prefix("selected "))
                    .unwrap();
                assert!(names.insert(name.to_owned()));
            }
            assert_eq!(listener.accept().is_ok(), mode == "selected");
        }
        assert_ne!(unique_name("x"), unique_name("x"));
    }

    #[test]
    #[should_panic(expected = "fixture cleanup failed: refused")]
    fn cleanup_errors_fail_the_suite() {
        check_cleanup(Err("refused"));
    }
}
