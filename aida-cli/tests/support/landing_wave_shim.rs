// trace:TASK-4367 | ai:codex
use std::{env, fs};

const CHANGE: &str = r#"{"number":1,"title":"Ready wave member (TASK-0-1)","headRefName":"wave-TASK-0-1","headRefOid":"1111111111111111111111111111111111111111","baseRefName":"main","state":"OPEN","mergeable":"MERGEABLE","reviewDecision":"APPROVED","statusCheckRollup":[],"labels":[],"isDraft":false,"createdAt":"2026-01-01T00:00:00Z"}"#;

fn main() {
    let path = env::current_exe().unwrap();
    let home = path.parent().unwrap();
    let launched = home.join("coordinator");
    if path.ends_with("claude") {
        fs::write(launched, []).unwrap();
        if env::var_os("WAVE_CHANGE_STORE").is_some() {
            let config = ".aida/config.toml";
            let text = fs::read_to_string(config).unwrap();
            fs::write(config, text.replace("'.aida-store'", "'alternate'")).unwrap();
        }
        return;
    }
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version"] => println!("gh version 2.75.0"),
        ["pr", "list", ..] => {
            let opens = launched.exists()
                && fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(home.join("listed"))
                    .is_ok();
            if opens {
                println!("[{CHANGE}]");
            } else {
                println!("[]");
            }
        }
        ["pr", "view", ..] if args.contains(&"-q") => {
            println!("OPEN\tMERGEABLE\tAPPROVED\t1111111111111111111111111111111111111111");
        }
        ["pr", "view", ..] => println!("{CHANGE}"),
        ["repo", "view", ..] => println!(r#"{{"defaultBranchRef":{{"name":"main"}}}}"#),
        ["api", ..] => println!("[]"),
        _ => std::process::exit(1),
    }
}
