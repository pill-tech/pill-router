//! What a panic leaves on stderr, seen from outside: each in a process of its
//! own.

use std::process::{Command, Stdio};

/// Names the panic [`panics_when_asked`] makes.
const HOW: &str = "PANIC_HOOK_TEST";
/// Put into the formatted ones, as if it came from a provider's reply.
const MARKER: &str = "hunter2";
const LITERAL: &str = "a text that is compiled in";

/// Not a test by itself: [`stderr_of`] runs it in a child process.
#[test]
fn panics_when_asked() {
    let Ok(how) = std::env::var(HOW) else {
        return;
    };
    pill_router::panic_hook::install();
    let marker = std::hint::black_box(MARKER);
    let failed: Result<(), &str> = std::hint::black_box(Err(marker));
    let work = move || match how.as_str() {
        "literal" => std::panic::panic_any(LITERAL),
        "formatted" => panic!("cannot read reply {marker}"),
        "error" => failed.unwrap(),
        "no text" => std::panic::panic_any(7),
        how => panic!("unknown: {how}"),
    };
    let work = std::thread::Builder::new()
        .name("some-work".into())
        .spawn(work);
    assert!(work.unwrap().join().is_err(), "it did not panic");
}

fn stderr_of(how: &str, backtrace: bool) -> String {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "panics_when_asked", "--nocapture"])
        .env(HOW, how)
        .env_remove("RUST_LIB_BACKTRACE")
        .env_remove("RUST_BACKTRACE");
    if backtrace {
        child.env("RUST_BACKTRACE", "1");
    }
    let out = child.output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{how}: {said}");
    said
}

#[test]
fn a_panic_shows_its_place_and_only_a_text_that_is_compiled_in() {
    for how in ["literal", "formatted", "error", "no text"] {
        let said = stderr_of(how, false);
        let place = format!("thread 'some-work' panicked at {}:", file!());
        let at = said.lines().find_map(|l| l.strip_prefix(&place));
        let at = at.unwrap_or_else(|| panic!("{how}: no place in {said}"));
        let numbers: Vec<_> = at.trim_end_matches(':').split(':').collect();
        assert_eq!(numbers.len(), 2, "{how}: line and column in {at}");
        assert!(numbers.iter().all(|n| n.parse::<u32>().is_ok()), "{at}");

        assert!(!said.contains(MARKER), "{how}: {said}");
        assert_eq!(said.contains(LITERAL), how == "literal", "{said}");
        assert_eq!(said.contains("text left out"), how != "literal", "{said}");
        assert!(!said.contains("stack backtrace:"), "{said}");
    }
}

#[test]
fn a_backtrace_is_there_when_asked_for() {
    let said = stderr_of("formatted", true);
    assert!(said.contains("stack backtrace:"), "{said}");
    assert!(!said.contains(MARKER), "{said}");
}

/// The router itself: it cannot write to its closed stdout, which is a panic
/// with a formatted text.
#[test]
fn the_binary_has_the_hook() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_pill-router"))
        .arg("version")
        .env_remove("RUST_BACKTRACE")
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("thread 'main' panicked at "), "{said}");
    assert!(said.contains("text left out"), "{said}");
    assert!(!said.contains("failed printing"), "{said}");
}
