//! Assemble only the documentation tests. Prose and fixtures live in separate files.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=..");
    let mut tests = fs::read_to_string("cases.rs").unwrap();
    println!("cargo:rerun-if-changed=../../README.md");
    let mut guides = vec![PathBuf::from("../../README.md")];
    for entry in fs::read_dir("..")
        .unwrap()
        .chain(fs::read_dir("../wiki").unwrap())
    {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "md") {
            guides.push(path);
        }
    }

    for path in guides {
        let guide = fs::read_to_string(&path).unwrap();
        let mut lines = guide.lines().enumerate();
        let mut previous = "";
        while let Some((i, line)) = lines.next() {
            if line.trim_start().starts_with("```rust") {
                let name = previous
                    .strip_prefix("<!-- example: ")
                    .and_then(|s| s.strip_suffix(" -->"))
                    .unwrap_or_else(|| {
                        panic!("{}:{} needs an example name", path.display(), i + 1)
                    });
                let marker = format!("example!({name});");
                assert!(
                    tests.contains(&marker),
                    "missing fixture or duplicate example {name} in {}",
                    path.display()
                );
                let mut code = String::new();
                loop {
                    let (_, line) = lines
                        .next()
                        .unwrap_or_else(|| panic!("unclosed example {name}"));
                    if line.trim() == "```" {
                        break;
                    }
                    code.push_str(line);
                    code.push('\n');
                }
                tests = tests.replace(&marker, &code);
            }
            previous = line.trim();
        }
    }
    if let Some(missing) = tests.lines().find(|line| line.contains("example!(")) {
        panic!("missing guide block for {}", missing.trim());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("cases.rs"), tests).unwrap();
}
