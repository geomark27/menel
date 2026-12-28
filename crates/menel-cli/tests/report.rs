use menel_cli::commands::{Io, run};

fn cli(args: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(
        &args,
        &mut Io {
            out: &mut out,
            err: &mut err,
        },
    );
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[test]
fn help_and_usage() {
    let (code, out, _) = cli(&["--help"]);
    assert_eq!(code, 0);
    assert!(out.contains("report [--session ID]"));
    let (code, out, _) = cli(&["report", "--help"]);
    assert_eq!(code, 0);
    assert!(out.contains("MENEL_SESSION_ID"));
    assert_eq!(cli(&["report", "extra"]).0, 2);
    assert_eq!(cli(&["report", "--session", "x"]).0, 2);
}

#[test]
fn the_file_is_checked_before_connecting() {
    let dir = std::env::temp_dir().join(format!("mc-report-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("report.json");
    let path = file.to_str().unwrap();
    let host = format!("mc-report-absent-{}", std::process::id());
    let args = ["--host", &host, "report", "--session", "1", "--file", path];

    let (code, _, err) = cli(&args);
    assert_eq!(code, 1, "{err}");
    std::fs::write(&file, "{}").unwrap();
    let (code, _, err) = cli(&args);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("version"), "{err}");
    std::fs::write(&file, r#"{"version":1,"agent":"claude","state":"idle"}"#).unwrap();
    let (code, out, err) = cli(&args);
    assert_eq!(code, 3, "{err}");
    assert!(out.is_empty());

    std::fs::remove_dir_all(&dir).unwrap();
}
