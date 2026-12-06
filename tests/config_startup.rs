use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Home(PathBuf);

/// Tests run in parallel and the clock can be coarser than a nanosecond (it
/// is on macOS), so a counter keeps every test's directory its own.
static HOMES: AtomicUsize = AtomicUsize::new(0);

impl Home {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let serial = HOMES.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "diffreview-config-{}-{serial}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(root.join(".config")).unwrap();
        Self(root)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_diffreview"))
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("XDG_CONFIG_HOME")
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(not(feature = "rig"))]
#[test]
fn the_models_query_reports_an_unavailable_rig_catalog() {
    let home = Home::new();
    for args in [&["models"][..], &["models", "anthropic"][..]] {
        let output = home.run(args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("--features rig"), "{error}");
    }
}

#[cfg(not(feature = "rig"))]
#[test]
fn a_build_without_ai_backends_rejects_explicit_analysis_before_git() {
    let home = Home::new();
    for flag in ["--analyze", "--dump-plan"] {
        let output = home.run(&[flag, "HEAD"]);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("no AI backend was built"), "{error}");
    }
}

#[cfg(feature = "rig")]
#[test]
fn the_models_query_needs_no_config_or_repository() {
    // A fresh home: no config file and not a git repository. The query still
    // answers, from rig's built-in catalog.
    let home = Home::new();
    let output = home.run(&["models"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let listed: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    assert!(listed.len() > 50);
    let mut sorted = listed.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(listed, sorted);
    assert!(listed.iter().all(|line| line.contains('/')), "{listed:?}");
}

#[cfg(feature = "rig")]
#[test]
fn the_models_query_filters_by_vendor_and_checks_its_usage() {
    let home = Home::new();
    let output = home.run(&["models", "anthropic"]);
    assert!(output.status.success());
    let listed: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect();
    assert!(!listed.is_empty());
    assert!(listed.iter().all(|line| line.starts_with("anthropic/")));

    // An unknown vendor is simply an empty list.
    let output = home.run(&["models", "no-such-vendor"]);
    assert!(output.status.success());
    assert!(output.stdout.is_empty());

    // More than a vendor, or any flag: a usage failure, not a silent review.
    for args in [vec!["models", "a", "b"], vec!["models", "--help"]] {
        let output = home.run(&args);
        assert!(!output.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("diffreview models [VENDOR]"), "{error}");
    }
}

#[test]
fn malformed_default_config_is_reported_before_git_and_does_not_echo_secrets() {
    let home = Home::new();
    let config = home.0.join(".config/diffreview");
    fs::write(
        &config,
        "[model]\napi_key = \"fixture-credential-not-for-stderr\" extra\n",
    )
    .unwrap();
    let output = home.run(&[]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(&config.display().to_string()), "{error}");
    assert!(
        !error.contains("fixture-credential-not-for-stderr"),
        "{error}"
    );
}

#[test]
fn explicit_config_error_escapes_terminal_control_characters() {
    let home = Home::new();
    let output = home.run(&["--config", "missing\x1b[31m.toml"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("missing\\u{1b}[31m.toml"), "{error:?}");
    assert!(!error.contains('\x1b'), "{error:?}");
}

#[test]
fn help_and_version_do_not_require_a_valid_config() {
    let home = Home::new();
    fs::write(home.0.join(".config/diffreview"), "not valid TOML").unwrap();
    for flag in ["--help", "--version"] {
        assert!(home.run(&[flag]).status.success(), "{flag}");
    }
}

#[cfg(feature = "rig")]
#[test]
fn unknown_model_vendor_is_reported_with_the_config_and_without_secrets() {
    let home = Home::new();
    let config = home.0.join(".config/diffreview");
    fs::write(
        &config,
        "[model]\nmodel = \"bogus/model\"\napi_key = \"fixture-credential-not-for-stderr\"\n",
    )
    .unwrap();
    let output = home.run(&[]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(&config.display().to_string()), "{error}");
    assert!(error.contains("bogus"), "{error}");
    assert!(
        !error.contains("fixture-credential-not-for-stderr"),
        "{error}"
    );
}

#[test]
fn a_zero_graph_budget_is_rejected() {
    let home = Home::new();
    fs::write(
        home.0.join(".config/diffreview"),
        "[model]\ngraph_tokens = 0\n",
    )
    .unwrap();
    let output = home.run(&[]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("model.graph_tokens must be at least 1"),
        "{error}"
    );
}

/// Capture real HTTP headers without contacting a Forgejo instance or opening
/// a TUI. The test child exits on a non-success API response.
fn capture_pr_auth(home: &Home, yaml: &str, args: &[&str]) -> Option<String> {
    probe_pr_auth(home, yaml, args, false)
}

fn probe_pr_auth(home: &Home, yaml: &str, args: &[&str], redirect: bool) -> Option<String> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let xdg = home.0.join("xdg");
    let config = xdg.join("tea/config.yml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(config, yaml.replace("{addr}", &addr.to_string())).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_diffreview"))
        .current_dir(&home.0)
        .env_clear()
        .env("HOME", &home.0)
        .env("XDG_CONFIG_HOME", xdg)
        .args(args)
        .arg(format!("http://{addr}/o/r/pulls/1"))
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                if child.try_wait().unwrap().is_some() {
                    let output = child.wait_with_output().unwrap();
                    panic!(
                        "diffreview exited before its request: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("diffreview did not connect: {error}");
            }
        }
    };
    drop(listener);
    // On macOS an accepted socket inherits the listener's non-blocking mode.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let headers: Vec<_> = BufReader::new(&stream)
        .lines()
        .map(Result::unwrap)
        .take_while(|line| !line.is_empty())
        .collect();
    let (response, status) = if redirect {
        ("302 Found\r\nLocation: /other", 302)
    } else {
        ("403 Forbidden", 403)
    };
    write!(
        stream,
        "HTTP/1.1 {response}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains(&format!("forgejo returned {status}")),
        "{error}"
    );
    assert_eq!(headers[0], "GET /api/v1/repos/o/r/pulls/1 HTTP/1.1");
    headers
        .iter()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim().to_string())
}

#[test]
fn an_http_pr_does_not_use_the_matching_tea_login() {
    let yaml = "logins:\n- url: http://{addr}/\n  token: fixture-pat\n";
    assert_eq!(capture_pr_auth(&Home::new(), yaml, &[]), None);
}

#[test]
fn an_http_pr_uses_an_explicit_token_and_a_blank_flag_suppresses_it() {
    let home = Home::new();
    fs::create_dir(home.0.join("xdg")).unwrap();
    fs::write(
        home.0.join("xdg/diffreview"),
        "[forgejo]\ntoken = 'from-file'\n",
    )
    .unwrap();
    assert_eq!(
        capture_pr_auth(&home, "", &[]).as_deref(),
        Some("token from-file")
    );
    assert_eq!(
        capture_pr_auth(&home, "", &["--pr-token", "manual"]).as_deref(),
        Some("token manual")
    );
    assert_eq!(capture_pr_auth(&home, "", &["--pr-token", ""]), None);
}

#[test]
fn an_authenticated_pr_does_not_follow_redirects() {
    assert_eq!(
        probe_pr_auth(&Home::new(), "", &["--pr-token", "fixture-pat"], true).as_deref(),
        Some("token fixture-pat")
    );
}
