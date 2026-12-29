//! `veytron-adapter --kind opencode|claude-code|codex [--command PATH]`
//! serves one coding CLI as a Veytron external agent over the
//! native protocol on stdio.

use veytron_adapter::{Adapter, AdapterKind};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut kind = None;
    let mut command = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--kind" => {
                kind = args.get(index + 1).and_then(|v| AdapterKind::parse(v));
                index += 2;
            }
            "--command" => {
                command = args.get(index + 1).cloned();
                index += 2;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    let Some(kind) = kind else {
        eprintln!("usage: veytron-adapter --kind opencode|claude-code|codex [--command PATH]");
        std::process::exit(2);
    };
    let mut adapter = Adapter::new(kind, command);
    if let Err(error) = veytron_sdk::serve_stdio(&mut adapter) {
        eprintln!("adapter protocol loop failed: {error}");
        std::process::exit(1);
    }
}
