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
fn help_states_the_same_user_limitation() {
    let (code, out, _) = cli(&["--help"]);
    assert_eq!(code, 0);
    assert!(out.contains("message adapter SESSION"));
    let (code, out, _) = cli(&["message", "--help"]);
    assert_eq!(code, 0);
    assert!(out.contains("same OS user"), "{out}");
}

#[test]
fn usage_is_checked_before_connecting() {
    let host = format!("mc-message-absent-{}", std::process::id());
    for bad in [
        &["message"][..],
        &["message", "send"],
        &["message", "inspect", "1"],
        &["message", "grant", "1"],
        &["message", "grant", "1", "x"],
        &["message", "revoke"],
        &["message", "cancel", "-1"],
        &["message", "adapter"],
        &["message", "adapter", "x"],
    ] {
        let args: Vec<&str> = ["--host", &host].iter().chain(bad).copied().collect();
        assert_eq!(cli(&args).0, 2, "{bad:?}");
    }
    for good in [
        &["message", "inspect"][..],
        &["message", "grant", "1", "2"],
        &["message", "adapter", "1"],
    ] {
        let args: Vec<&str> = ["--host", &host].iter().chain(good).copied().collect();
        let (code, out, err) = cli(&args);
        assert_eq!(code, 3, "{err}");
        assert!(out.is_empty());
    }
}
