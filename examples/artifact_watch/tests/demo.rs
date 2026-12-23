use std::process::Command;

fn run(args: &[&str]) -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_artifact_watch"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn signing_reacts_before_the_next_poll() {
    let lines = run(&["--signing-only"]);
    assert!(lines.windows(3).any(|w| w
        == [
            "Received cli.zip",
            "Signing: cli.zip is unsigned",
            "Polling after ID 2",
        ]));
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("Signing:"))
            .count(),
        2
    );
    assert!(!lines.iter().any(|line| line.starts_with("Storage:")));
}

#[test]
fn one_http_stream_reaches_both_handlers() {
    let lines = run(&[]);
    let desktop = lines
        .iter()
        .filter(|line| line.contains("desktop.zip"))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let readme = include_str!("../../../README.md").replace("\r\n", "\n");
    assert!(readme.contains(&format!("```text\n{desktop}\n```")));
    assert_eq!(
        lines,
        [
            "Polling after ID 0",
            "Received draft.zip",
            "Polling after ID 1",
            "Received cli.zip",
            "Signing: cli.zip is unsigned",
            "Polling after ID 2",
            "Received assets.zip",
            "Storage: assets.zip is 140 MB",
            "Polling after ID 3",
            "Received desktop.zip",
            "Storage: desktop.zip is 180 MB",
            "Signing: desktop.zip is unsigned",
            "Polling after ID 4",
            "Received docs.zip",
        ]
    );
}
